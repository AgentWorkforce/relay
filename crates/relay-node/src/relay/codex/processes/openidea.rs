//! OpenIDEA runs a stdio Codex app-server per task. A readable launcher
//! (including an integrated terminal) can sit between them. Ancestry tells
//! us the host, not which UI opened a thread. Only its writer can receive it.

use super::{hosts::is_stdio_app_server, CodexProcessSession};
use crate::relay::codex::{stop_hook::trust::live, CodexConfig};
use crate::relay::process::{
    codex_thread_of_lock, lock_in_home, ProcessInfo, ProcessTable, MAX_ANCESTRY,
};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// OpenIDEA's executable on this platform, as reported by the kernel.
/// Windows executable names are case-insensitive; macOS uses the bundle
/// path and Linux the installed executable's name.
pub fn is_app(executable: &Path) -> bool {
    if cfg!(target_os = "macos") {
        return executable.ends_with("OpenIDEA.app/Contents/MacOS/openidea");
    }
    let Some(name) = executable.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if cfg!(windows) {
        name.eq_ignore_ascii_case("openidea.exe")
    } else {
        name == "openidea"
    }
}

/// Never cross a second Codex or an uninspectable launcher. A discovery
/// snapshot may outlive the processes it contains, so check the chain again
/// against the live table before accepting the server.
fn under_app(table: &dyn ProcessTable, child: ProcessInfo) -> bool {
    let mut chain = Vec::new();
    let mut pid = child.parent;
    for _ in 1..MAX_ANCESTRY {
        let Some(parent) = table.process(pid).filter(|p| p.uid == child.uid && pid > 1) else {
            return false;
        };
        let Some(executable) = table.executable(pid) else {
            return false;
        };
        let host = is_app(&executable);
        if !host && table.is_trusted_codex(&executable) {
            return false;
        }
        chain.push((parent, executable));
        if host {
            let fresh = table.uncached().unwrap_or(table);
            return fresh.process(child.pid) == Some(child)
                && chain.iter().all(|(p, exe)| {
                    fresh.process(p.pid) == Some(*p)
                        && fresh.executable(p.pid).as_ref() == Some(exe)
                });
        }
        pid = parent.parent;
    }
    false
}

/// A launcher may supply global Codex overrides before the subcommand.
/// Consume their values as well, so an option value or an exec prompt
/// named "app-server" never selects the queue.
fn stdio_task(args: &[String]) -> bool {
    let mut rest = args.get(1..).unwrap_or_default();
    while let Some((arg, tail)) = rest.split_first() {
        if arg == "app-server" {
            return is_stdio_app_server(rest)
                && !tail.iter().any(|arg| {
                    matches!(
                        arg.as_str(),
                        "proxy" | "daemon" | "generate-ts" | "generate-json-schema" | "help"
                    )
                });
        }
        let (option, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        rest = match option {
            "--strict-config" | "--no-daemon" if value.is_none() => tail,
            "-c" | "--config" | "--enable" | "--disable" | "-p" | "--profile" | "-m"
            | "--model" | "-C" | "--cd" | "-s" | "--sandbox" | "-a" | "--ask-for-approval"
            | "--add-dir" => {
                if value.is_some() {
                    tail
                } else {
                    tail.get(1..).unwrap_or_default()
                }
            }
            _ if option.starts_with("-c") && value.is_some() => tail,
            _ => return false,
        };
    }
    false
}

#[derive(PartialEq)]
pub(in crate::relay::codex) struct Server {
    process: ProcessInfo,
    pub(in crate::relay::codex) executable: PathBuf,
}

pub(super) fn server(table: &dyn ProcessTable, uid: u32, pid: i32) -> Option<Server> {
    let process = table
        .process(pid)
        .filter(|p| p.uid == uid && p.parent > 1)?;
    let args = table.arguments(pid);
    if !stdio_task(&args) {
        return None;
    }
    let executable = table.executable(pid)?;
    if !table.is_trusted_codex(&executable) || !under_app(table, process) {
        return None;
    }
    let fresh = table.uncached().unwrap_or(table);
    (!fresh.zombie(pid) && fresh.executable(pid)? == executable).then_some(Server {
        process,
        executable,
    })
}

pub(super) fn writer(
    table: &dyn ProcessTable,
    uid: u32,
    session: &CodexProcessSession,
    config: &CodexConfig,
) -> Option<Server> {
    if session.authorizes_callers {
        return None;
    }
    let server = server(table, uid, session.pid)?;
    if server.process.start != session.start {
        return None;
    }
    server
        .holds(table, config, &session.thread)
        .then_some(server)
}

impl Server {
    /// The queue probe may take seconds. Don't execute a replacement
    /// process's binary or send a message after the task dropped its lock.
    pub(in crate::relay::codex) fn current(
        &self,
        table: &dyn ProcessTable,
        config: &CodexConfig,
        thread: &str,
    ) -> bool {
        let fresh = table.uncached().unwrap_or(table);
        server(fresh, self.process.uid, self.process.pid).as_ref() == Some(self)
            && self.holds(fresh, config, thread)
    }

    pub(super) fn holds(
        &self,
        table: &dyn ProcessTable,
        config: &CodexConfig,
        thread: &str,
    ) -> bool {
        let pid = self.process.pid;
        let Ok(home) = config.home.canonicalize() else {
            return false;
        };
        let Ok(files) = table.scan_open_files(pid) else {
            return false;
        };
        let mut locks = files.iter().filter(|path| {
            codex_thread_of_lock(path).is_some_and(|id| id.eq_ignore_ascii_case(thread))
        });
        locks.next().is_some_and(|path| lock_in_home(path, &home))
            && locks.all(|path| lock_in_home(path, &home))
            && self.matches_profile(table, &home, &config.sqlite_home)
    }

    /// Check the whole profile in one complete file scan per task. A
    /// duplicate outside the selected home disqualifies just that thread.
    pub(super) fn threads_in_home(
        &self,
        table: &dyn ProcessTable,
        home: &Path,
        sqlite_home: &Path,
    ) -> BTreeSet<String> {
        let mut held = BTreeSet::new();
        let mut outside = BTreeSet::new();
        let Ok(files) = table.scan_open_files(self.process.pid) else {
            return held;
        };
        for path in files {
            let Some(thread) = codex_thread_of_lock(&path) else {
                continue;
            };
            if lock_in_home(&path, home) {
                held.insert(thread);
            } else {
                outside.insert(thread);
            }
        }
        held.retain(|thread| !outside.contains(thread));
        if !held.is_empty() && !self.matches_profile(table, home, sqlite_home) {
            held.clear();
        }
        held
    }

    fn matches_profile(&self, table: &dyn ProcessTable, home: &Path, sqlite_home: &Path) -> bool {
        let pid = self.process.pid;
        table.environment_readable(pid)
            && live::sqlite_home(table, pid, home)
                .is_ok_and(|sqlite| sqlite_home.canonicalize().as_ref().ok() == Some(&sqlite))
            && table.uncached().unwrap_or(table).process(pid) == Some(self.process)
    }
}

#[cfg(test)]
pub(in crate::relay::codex) mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};
    use std::path::PathBuf;

    fn under_app(table: &dyn ProcessTable, uid: u32, pid: i32) -> bool {
        table
            .process(pid)
            .filter(|p| p.uid == uid)
            .is_some_and(|child| super::under_app(table, child))
    }

    pub fn app() -> PathBuf {
        if cfg!(target_os = "macos") {
            "/Applications/OpenIDEA.app/Contents/MacOS/openidea".into()
        } else if cfg!(windows) {
            r"C:\Program Files\OpenIDEA\openidea.exe".into()
        } else {
            "/opt/openidea/openidea".into()
        }
    }

    #[test]
    fn the_platform_executable_names_the_host() {
        assert!(is_app(&app()));
        assert!(!is_app(Path::new("/tmp/not-openidea")));
        assert!(!is_app(&app().join("helper")));
        assert!(!is_app(Path::new("/")));
        #[cfg(target_os = "macos")]
        {
            assert!(is_app(Path::new(
                "/Users/me/Applications/OpenIDEA.app/Contents/MacOS/openidea"
            )));
            assert!(!is_app(Path::new("/usr/local/bin/openidea")));
            assert!(!is_app(Path::new(
                "/Applications/Other.app/Contents/MacOS/openidea"
            )));
        }
        #[cfg(windows)]
        {
            assert!(is_app(Path::new(r"C:\Apps\OpenIDEA\OpenIDEA.EXE")));
            assert!(is_app(Path::new("C:/Apps/OpenIDEA/openidea.exe")));
            assert!(!is_app(Path::new(r"C:\Apps\openidea.exe.backup")));
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            assert!(is_app(Path::new("/usr/bin/openidea")));
            assert!(!is_app(Path::new("/usr/bin/OpenIDEA")));
            assert!(!is_app(Path::new("/usr/bin/openidea.exe")));
        }
    }

    #[test]
    fn ancestry_requires_this_users_host_without_an_intervening_codex() {
        let table = FakeProcesses::default();
        let process = |parent, uid, executable| FakeProcess {
            parent,
            uid,
            start: 1,
            executable,
            ..FakeProcess::default()
        };
        table.insert(10, process(1, 501, Some(app())));
        table.insert(20, process(10, 501, Some("/bin/sh".into())));
        table.insert(30, process(20, 501, Some("/opt/codex".into())));
        assert!(under_app(&table, 501, 30));
        assert!(!under_app(&table, 501, 10), "not its own ancestor");
        assert!(!under_app(&table, 502, 30));
        table.insert(10, process(1, 502, Some(app())));
        assert!(!under_app(&table, 501, 30), "another user's host");
        table.insert(10, process(1, 501, Some(app())));
        table.trust("/opt/codex");
        table.insert(40, process(30, 501, Some("/bin/sh".into())));
        table.insert(50, process(40, 501, Some("/opt/codex".into())));
        assert!(!under_app(&table, 501, 50), "a nested tool run");
        table.remove(20);
        assert!(!under_app(&table, 501, 30), "an unreadable ancestor");
        table.insert(20, process(30, 501, Some("/bin/sh".into())));
        assert!(!under_app(&table, 501, 30), "an ancestry cycle");
    }

    #[test]
    fn a_present_ancestor_with_an_unreadable_executable_blocks_the_host() {
        use crate::relay::codex::processes::tests::{codex_process, process, trusted_table, UID};
        let table = trusted_table();
        table.insert(
            500,
            FakeProcess {
                executable: Some(app()),
                ..process(1, 5)
            },
        );
        // The process exists, but its executable cannot be inspected. It
        // could be another Codex between OpenIDEA and a nested tool run.
        table.insert(550, process(500, 6));
        table.insert(
            600,
            FakeProcess {
                parent: 550,
                ..codex_process(10, &["codex", "app-server"])
            },
        );
        assert!(!under_app(&table, UID, 600));
    }
}

#[cfg(test)]
mod checks {
    use super::super::tests::{
        codex_process, process, trusted_table, writer as lock_file, SESSION, UID,
    };
    use super::super::{queue_drained_in_profile, queue_host, terminal_live};
    use super::*;
    use crate::relay::codex::threads::tests::config;
    use crate::relay::process::{FakeProcess, FakeProcesses, OpenFilesError};

    fn task(home: &Path) -> (FakeProcesses, FakeProcess) {
        let table = trusted_table();
        table.insert(
            500,
            FakeProcess {
                executable: Some(tests::app()),
                ..process(1, 5)
            },
        );
        let task = FakeProcess {
            parent: 500,
            open_files: vec![lock_file(home, SESSION)],
            ..codex_process(10, &["codex", "app-server", "--listen=stdio://"])
        };
        table.insert(600, task.clone());
        (table, task)
    }

    #[test]
    fn only_stdio_servers_can_queue_even_with_the_lock() {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        let (table, task) = task(home.path());
        assert!(terminal_live(&table, UID, SESSION, Some(&config)));
        for tail in [
            &["app-server", "--listen", "unix://"][..],
            &["app-server", "--listen=ws://127.0.0.1:8333"],
            &["app-server", "--listen"],
            &["app-server", "proxy"],
            &["app-server", "daemon"],
            &["app-server", "--strict-config", "proxy"],
            &["-p", "app-server"],
            &["exec", "app-server"],
            &["--enable", "app-server"],
            &["-c", "model=example", "exec", "app-server"],
            &["--config=model=example", "app-server", "proxy"],
            &["--enable", "app-server", "app-server", "daemon"],
            &["--", "app-server"],
        ] {
            let mut candidate = task.clone();
            candidate.arguments = std::iter::once("codex")
                .chain(tail.iter().copied())
                .map(String::from)
                .collect();
            table.insert(600, candidate);
            assert!(
                !terminal_live(&table, UID, SESSION, Some(&config)),
                "{tail:?}"
            );
            assert!(
                queue_host(&table, UID, SESSION, &config).is_none(),
                "{tail:?}"
            );
        }
    }

    #[test]
    fn global_overrides_before_the_stdio_subcommand_preserve_the_writer() {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        let (table, mut task) = task(home.path());
        for args in [
            &["codex", "-c", "features.code_mode_host=true", "app-server"][..],
            &[
                "codex",
                "--strict-config",
                "--profile",
                "work",
                "app-server",
            ],
            &[
                "codex",
                "--config",
                "model=example",
                "--enable",
                "feature",
                "app-server",
                "--listen=stdio://",
            ],
            &[
                "codex",
                "--config=model=example",
                "-cfoo=true",
                "app-server",
            ],
        ] {
            task.arguments = args.iter().copied().map(String::from).collect();
            table.insert(600, task.clone());
            assert!(
                terminal_live(&table, UID, SESSION, Some(&config)),
                "{args:?}"
            );
            assert!(
                queue_host(&table, UID, SESSION, &config).is_some(),
                "{args:?}"
            );
        }
    }

    #[test]
    fn a_copy_in_another_home_or_an_incomplete_scan_cannot_supply_the_binary() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let (table, mut task) = task(home.path());
        let config = config(other.path());
        let listed = |sqlite_home: &Path| {
            queue_drained_in_profile(&table, UID, &config.home, sqlite_home).contains(SESSION)
        };
        let refused = || {
            assert!(!listed(&config.sqlite_home));
            assert!(!terminal_live(&table, UID, SESSION, Some(&config)));
            assert!(queue_host(&table, UID, SESSION, &config).is_none());
        };
        refused();
        task.open_files.push(lock_file(other.path(), SESSION));
        table.insert(600, task.clone());
        refused();
        task.open_files.remove(0);
        task.environment.insert(
            "CODEX_SQLITE_HOME".into(),
            home.path().display().to_string(),
        );
        table.insert(600, task.clone());
        refused();
        assert!(listed(home.path()), "the explicitly selected SQLite store");
        task.environment.clear();
        table.insert(600, task);
        assert!(listed(&config.sqlite_home));
        assert!(queue_host(&table, UID, SESSION, &config).is_some());
        table
            .open_files_errors
            .lock()
            .unwrap()
            .insert(600, OpenFilesError::TimedOut);
        refused();
    }

    #[test]
    fn a_reused_pid_cannot_supply_the_previous_writer() {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        let (table, task) = task(home.path());
        let mut session = CodexProcessSession {
            thread: SESSION.into(),
            pid: 600,
            start: task.start,
            authorizes_callers: false,
        };
        assert!(writer(&table, UID, &session, &config).is_some());
        session.start -= 1;
        assert!(writer(&table, UID, &session, &config).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn bundled_openidea_requires_the_same_profile_even_with_a_caller_tag() {
        use super::super::QueueHost;
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let (table, mut task) = task(home.path());
        let bundled = PathBuf::from("/Applications/OpenIDEA.app/Contents/Resources/codex");
        table.trust(&bundled);
        task.executable = Some(bundled);
        table.insert(
            500,
            FakeProcess {
                executable: Some("/Applications/OpenIDEA.app/Contents/MacOS/openidea".into()),
                ..process(1, 5)
            },
        );
        for tagged in [false, true] {
            if tagged {
                task.environment
                    .insert("CODEX_THREAD_ID".into(), SESSION.into());
            }
            table.insert(600, task.clone());
            for wrong in [
                config(other.path()),
                CodexConfig {
                    sqlite_home: other.path().into(),
                    ..config(home.path())
                },
            ] {
                assert!(!terminal_live(&table, UID, SESSION, Some(&wrong)));
                assert!(queue_host(&table, UID, SESSION, &wrong).is_none());
            }
            assert!(matches!(
                queue_host(&table, UID, SESSION, &config(home.path())),
                Some(QueueHost::OpenIdea(_))
            ));
        }
    }

    #[test]
    fn an_exec_without_a_pid_or_start_change_invalidates_the_ancestry() {
        let home = tempfile::tempdir().unwrap();
        for pid in [500, 550] {
            let (table, mut task) = task(home.path());
            task.parent = 550;
            table.insert(600, task);
            table.insert(
                550,
                FakeProcess {
                    executable: Some("/bin/sh".into()),
                    ..process(500, 6)
                },
            );
            let mut replacement = table.processes.lock().unwrap()[&pid].clone();
            replacement.executable = Some("/bin/other".into());
            table
                .replace_after_executable
                .lock()
                .unwrap()
                .insert(pid, replacement);
            assert!(server(&table, UID, 600).is_none(), "changed ancestor {pid}");
        }
    }

    #[test]
    fn reject_a_host_replaced_while_reading_its_executable() {
        let home = tempfile::tempdir().unwrap();
        let (table, _) = task(home.path());
        table.replace_after_executable.lock().unwrap().insert(
            500,
            FakeProcess {
                executable: Some(tests::app()),
                ..process(1, 110)
            },
        );
        assert!(server(&table, UID, 600).is_none());
    }
}
