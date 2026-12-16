//! Process evidence for the native Windows T3 Code desktop backend.

use super::process::{ProcessInfo, ProcessTable, StartClock};
use std::path::{Path, PathBuf};

const SERVER_ENTRY: &str = "apps/server/dist/bin.mjs";
const SERVER_ARCHIVES: [&str; 2] = ["server.asar", "app.asar"];

pub(super) fn windows_path(path: &Path) -> String {
    let path = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    match path.strip_prefix("//?/") {
        Some(path) => path.to_owned(),
        None => path,
    }
}

/// Default Electron installer layouts: the product directory used by older
/// installers, or the vendor's `t3code` directory. A portable binary or one
/// copied into a project directory does not identify the desktop host.
pub(super) fn windows_app(executable: &Path) -> bool {
    let path = windows_path(executable);
    let mut components = path.split('/');
    let Some(drive) = components.next() else {
        return false;
    };
    if !matches!(drive.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic()) {
        return false;
    }
    let components: Vec<_> = components.collect();
    let (directory, image) = match components.as_slice() {
        ["users", user, "appdata", "local", "programs", product, image]
            if !matches!(*user, "" | "." | "..") =>
        {
            (product, image)
        }
        ["program files" | "program files (x86)", product, image] => (product, image),
        _ => return false,
    };
    let Some(product) = image.strip_suffix(".exe") else {
        return false;
    };
    (*directory == product || *directory == "t3code")
        && (product == "t3 code"
            || product
                .strip_prefix("t3 code (")
                .and_then(|channel| channel.strip_suffix(')'))
                .is_some_and(|channel| {
                    !channel.is_empty() && channel.chars().all(char::is_alphanumeric)
                }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Backend {
    pub process: ProcessInfo,
    pub executable: PathBuf,
    pub entry: PathBuf,
}

/// The native backend runs the installed Electron image as Node, with the
/// packaged server entry in argv, under the desktop's own process.
pub(super) fn windows_backend(table: &dyn ProcessTable, uid: u32, pid: i32) -> Option<Backend> {
    if table.start_clock() != StartClock::Windows {
        return None;
    }
    let table = table.uncached().unwrap_or(table);
    let process = table
        .process(pid)
        .filter(|p| p.uid == uid && p.parent > 1)?;
    let executable = table.executable(pid).filter(|path| windows_app(path))?;
    let app = table.process(process.parent).filter(|p| p.uid == uid)?;
    let app_executable = table.executable(app.pid)?;
    if windows_path(&app_executable) != windows_path(&executable) {
        return None;
    }
    let directory = windows_path(&executable);
    let (directory, _) = directory.rsplit_once('/')?;
    let arguments = table.arguments(pid);
    // The packaged backend optionally puts its compile-cache preload first.
    let argv = arguments.get(1..)?;
    let packaged = if let [flag, preload, remaining @ ..] = argv {
        if flag == "--require" {
            let preload = windows_path(Path::new(preload));
            if ![
                "dist-electron/compilecache.cjs",
                "apps/desktop/dist-electron/compilecache.cjs",
            ]
            .iter()
            .any(|entry| preload == format!("{directory}/resources/app.asar/{entry}"))
            {
                return None;
            }
            remaining
        } else {
            argv
        }
    } else {
        argv
    };
    let [first, flag, fd] = packaged else {
        return None;
    };
    if flag != "--bootstrap-fd" || fd != "3" {
        return None;
    }
    let entry = windows_path(Path::new(first));
    (SERVER_ARCHIVES
        .iter()
        .any(|archive| entry == format!("{directory}/resources/{archive}/{SERVER_ENTRY}"))
        && table.process(pid) == Some(process)
        && table.process(app.pid) == Some(app)
        && !table.zombie(pid)
        && !table.zombie(app.pid))
    .then_some(Backend {
        process,
        executable,
        entry: PathBuf::from(first),
    })
}

/// Accept at most four npm/shell wrappers, never an arbitrary ancestor walk.
/// `excluded` stops at another registered chat, including unreadable records.
/// Every observed process is rechecked after the backend proof is collected.
pub(super) fn windows_backend_for_agent(
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    excluded: &dyn Fn(i32) -> bool,
) -> Result<Backend, &'static str> {
    if table.start_clock() != StartClock::Windows {
        return Err("wrong start clock");
    }
    let table = table.uncached().unwrap_or(table);
    let agent = table
        .process(pid)
        .filter(|p| p.uid == uid)
        .ok_or("agent missing or different uid")?;
    let mut observed = vec![agent];
    let mut child = agent;
    for depth in 0..=4 {
        let parent = child.parent;
        if parent <= 1 || observed.iter().any(|p| p.pid == parent) {
            return Err("ancestry ended or cycled");
        }
        if excluded(parent) {
            return Err("nested registered session");
        }
        let process = table
            .process(parent)
            .filter(|p| p.uid == uid)
            .ok_or("ancestor missing or different uid")?;
        if process.start > child.start || table.zombie(parent) {
            return Err("ancestor exited or start time is newer than child");
        }
        observed.push(process);
        if let Some(backend) = windows_backend(table, uid, parent) {
            if observed
                .iter()
                .all(|p| table.process(p.pid) == Some(*p) && !table.zombie(p.pid))
            {
                return Ok(backend);
            }
            return Err("process incarnation changed");
        }
        if depth == 4 {
            return Err("wrapper depth exceeded");
        }
        if !windows_wrapper(table, parent) {
            return Err("unrecognized wrapper or invalid T3 backend");
        }
        child = process;
    }
    Err("wrapper depth exceeded")
}

fn windows_wrapper(table: &dyn ProcessTable, pid: i32) -> bool {
    let Some(executable) = table.executable(pid) else {
        return false;
    };
    let executable = windows_path(&executable);
    if !matches!(executable.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic()) {
        return false;
    }
    // cmd hosts npm's .cmd shim. Node is allowed only for the provider's
    // launcher script: an unrelated Node SDK host must remain automation.
    match executable.rsplit('/').next() {
        Some("cmd.exe") => true,
        Some("node.exe") => table.arguments(pid).get(1).is_some_and(|script| {
            let Some(script) = windows_launcher_path(Path::new(script)) else {
                return false;
            };
            script.ends_with("/node_modules/@openai/codex/bin/codex.js")
                || script.ends_with("/node_modules/@anthropic-ai/claude-code/cli.js")
        }),
        _ => false,
    }
}

// npm's project-local .cmd shim passes `<project>/node_modules/.bin/../…`.
// Normalize lexically because discovery tests run on Unix too; Path's native
// component parser there does not understand Windows drives or separators.
fn windows_launcher_path(path: &Path) -> Option<String> {
    let path = windows_path(path);
    if !matches!(path.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic()) {
        return None;
    }
    let mut normalized = vec![&path[..2]];
    for component in path[3..].split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if normalized.len() == 1 {
                    return None;
                }
                normalized.pop();
            }
            component => normalized.push(component),
        }
    }
    Some(normalized.join("/"))
}

pub(super) fn rejected(provider: &'static str, pid: i32, reason: &'static str) {
    // Discovery polls frequently. Emit each unchanged rejection once per
    // bounded cache window, rather than rotating core.log on every scan.
    type Rejections = std::collections::BTreeMap<(&'static str, i32), &'static str>;
    static SEEN: std::sync::OnceLock<std::sync::Mutex<Rejections>> = std::sync::OnceLock::new();
    let mut seen = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if seen.get(&(provider, pid)) == Some(&reason) {
        return;
    }
    if seen.len() >= 128 {
        seen.clear();
    }
    seen.insert((provider, pid), reason);
    drop(seen);
    // Deliberately omit argv, paths, profile and chat identifiers.
    crate::relay::diagnostics::write(format_args!(
        "[t3-code] info: {provider} candidate pid={pid} rejected: {reason}"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};

    #[test]
    fn bounded_wrappers_require_same_user_live_ordered_processes() {
        let host = r"C:\Program Files\t3code\T3 Code.exe";
        let entry = r"C:\Program Files\t3code\resources\app.asar\apps\server\dist\bin.mjs";
        for (wrappers, accepted) in [
            (vec![], true),
            (vec!["cmd.exe"], true),
            (vec!["node.exe", "cmd.exe"], true),
            (vec!["cmd.exe"; 4], true),
            (vec!["cmd.exe"; 5], false),
            (vec!["foreign.exe"], false),
        ] {
            let table = FakeProcesses {
                clock: Some(StartClock::Windows),
                ..Default::default()
            };
            table.insert(
                10,
                FakeProcess {
                    parent: 1,
                    uid: 42,
                    start: 10,
                    executable: Some(host.into()),
                    ..Default::default()
                },
            );
            table.insert(
                11,
                FakeProcess {
                    parent: 10,
                    uid: 42,
                    start: 11,
                    executable: Some(host.into()),
                    arguments: [host, entry, "--bootstrap-fd", "3"]
                        .map(str::to_owned)
                        .to_vec(),
                    ..Default::default()
                },
            );
            let mut parent = 11;
            for (index, wrapper) in wrappers.iter().rev().enumerate() {
                let pid = 20 + index as i32;
                table.insert(
                    pid,
                    FakeProcess {
                        parent,
                        uid: 42,
                        start: 12,
                        executable: Some(format!(r"C:\Program Files\nodejs\{wrapper}").into()),
                        arguments: vec![
                            (*wrapper).into(),
                            r"C:\npm\node_modules\@openai\codex\bin\codex.js".into(),
                        ],
                        ..Default::default()
                    },
                );
                parent = pid;
            }
            table.insert(
                100,
                FakeProcess {
                    parent,
                    uid: 42,
                    start: 100,
                    ..Default::default()
                },
            );
            let check = || windows_backend_for_agent(&table, 42, 100, &|_| false).is_ok();
            assert_eq!(check(), accepted, "{wrappers:?}");
            if accepted {
                assert!(windows_backend_for_agent(&table, 42, 100, &|pid| pid == parent).is_err());
                for pid in [10, 11, parent, 100] {
                    table.processes.lock().unwrap().get_mut(&pid).unwrap().uid = 99;
                    assert!(!check(), "different uid at {pid}");
                    table.processes.lock().unwrap().get_mut(&pid).unwrap().uid = 42;
                    table
                        .processes
                        .lock()
                        .unwrap()
                        .get_mut(&pid)
                        .unwrap()
                        .zombie = true;
                    assert!(!check(), "exited process {pid}");
                    table
                        .processes
                        .lock()
                        .unwrap()
                        .get_mut(&pid)
                        .unwrap()
                        .zombie = false;
                }
                table
                    .processes
                    .lock()
                    .unwrap()
                    .get_mut(&parent)
                    .unwrap()
                    .start = 101;
                assert!(!check(), "reused parent pid newer than child");
            }
        }
    }

    #[test]
    fn npm_launchers_accept_local_shim_paths_and_normalize_before_matching() {
        let table = FakeProcesses::default();
        for (script, accepted) in [
            (
                r"C:\project\node_modules\.bin\..\@openai\codex\bin\codex.js",
                true,
            ),
            (
                r"C:\project\node_modules\.bin\..\@anthropic-ai\claude-code\cli.js",
                true,
            ),
            (
                r"C:\project\node_modules\@openai\codex\bin\..\..\..\..\sdk.js",
                false,
            ),
            (r"C:\..\node_modules\@openai\codex\bin\codex.js", false),
        ] {
            table.insert(
                20,
                FakeProcess {
                    executable: Some(r"C:\Program Files\nodejs\node.exe".into()),
                    arguments: vec!["node.exe".into(), script.into()],
                    ..Default::default()
                },
            );
            assert_eq!(windows_wrapper(&table, 20), accepted, "{script}");
        }
    }

    #[test]
    fn arbitrary_node_hosts_are_not_npm_launchers() {
        let table = FakeProcesses::default();
        for script in [r"C:\project\sdk.js", "codex.js", "-e"] {
            table.insert(
                20,
                FakeProcess {
                    executable: Some(r"C:\Program Files\nodejs\node.exe".into()),
                    arguments: vec!["node.exe".into(), script.into()],
                    ..Default::default()
                },
            );
            assert!(!windows_wrapper(&table, 20));
        }
    }

    #[test]
    fn recognizes_installer_layouts_but_not_portable_or_mismatched_images() {
        for path in [
            r"C:\Users\me\AppData\Local\Programs\t3code\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\t3code\T3 Code.exe",
            r"C:\Program Files\t3code\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\T3 Code (Beta)\T3 Code (Beta).exe",
            r"C:\Program Files\T3 Code\T3 Code.exe",
        ] {
            assert!(windows_app(Path::new(path)), "{path}");
        }
        for path in [
            r"C:\scratch\t3code\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\other\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\t3code\other.exe",
            r"C:\Users\me\AppData\Local\Programs\T3 Code\T3 Code (Beta).exe",
            r"C:\Users\me\AppData\Local\Programs\t3code\T3 Code ().exe",
        ] {
            assert!(!windows_app(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn backend_accepts_both_packaged_preloads_and_rejects_foreign_paths() {
        let host = r"C:\Users\me\AppData\Local\Programs\t3code\T3 Code (Beta).exe";
        let entry = r"C:\Users\me\AppData\Local\Programs\t3code\resources\server.asar\apps\server\dist\bin.mjs";
        let table = FakeProcesses {
            clock: Some(StartClock::Windows),
            ..Default::default()
        };
        table.insert(
            10,
            FakeProcess {
                parent: 1,
                start: 10,
                uid: 42,
                executable: Some(host.into()),
                ..Default::default()
            },
        );
        for (preload, accepted) in [
            (
                r"C:\Users\me\AppData\Local\Programs\t3code\resources\app.asar\dist-electron\compileCache.cjs",
                true,
            ),
            (
                r"C:\Users\me\AppData\Local\Programs\t3code\resources\app.asar\apps\desktop\dist-electron\compileCache.cjs",
                true,
            ),
            (r"C:\scratch\compileCache.cjs", false),
            (
                r"C:\Users\me\AppData\Local\Programs\other\resources\app.asar\apps\desktop\dist-electron\compileCache.cjs",
                false,
            ),
        ] {
            table.insert(
                11,
                FakeProcess {
                    parent: 10,
                    start: 11,
                    uid: 42,
                    executable: Some(host.into()),
                    arguments: [host, "--require", preload, entry, "--bootstrap-fd", "3"]
                        .map(str::to_owned)
                        .to_vec(),
                    ..Default::default()
                },
            );
            assert_eq!(
                windows_backend(&table, 42, 11).is_some(),
                accepted,
                "{preload}"
            );
        }
    }
}
