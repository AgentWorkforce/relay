//! Where Aside keeps things on each platform, and how its daemon is
//! recognized there.
//!
//! macOS was read off a real install. Windows was not: its paths come from
//! Aside's own CLI (2.26.1222) and its published installer and help pages,
//! as noted at each. Linux has no Aside browser, so no chats: the CLI Aside
//! ships there only drives a browser on another computer.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Windows,
    /// Linux, and anything else.
    Linux,
}

impl Platform {
    pub const HERE: Platform = if cfg!(target_os = "macos") {
        Platform::MacOs
    } else if cfg!(windows) {
        Platform::Windows
    } else {
        Platform::Linux
    };

    /// Why there are no Aside chats here, where there are none.
    pub fn unsupported(self) -> Option<&'static str> {
        (self == Platform::Linux).then_some(
            "Aside has no browser for Linux, so there are no Aside chats on this computer.",
        )
    }

    /// Whether `executable` has the name of Aside's daemon. On Windows that
    /// name is inferred from macOS's, so it is never needed there.
    fn names_daemon(self, executable: &Path) -> bool {
        let name = executable.file_name().and_then(|name| name.to_str());
        name.is_some_and(|name| match self {
            Platform::Windows => {
                let name = name.to_ascii_lowercase();
                name.strip_suffix(".exe").unwrap_or(&name) == "aside-daemon"
            }
            _ => name == "aside-daemon",
        })
    }

    /// Whether `pid` looks like Aside's daemon: by its name, and on Windows
    /// also by holding the address the daemon answers on.
    pub(super) fn looks_like_daemon(self, table: &dyn ProcessTable, pid: i32) -> bool {
        table
            .executable(pid)
            .is_some_and(|executable| self.names_daemon(&executable))
            || self == Platform::Windows && answers(table, pid)
    }

    /// The longest message handed over. The CLI takes it as an argument:
    /// macOS limits all of them together to 1 MiB with the environment,
    /// Windows a whole command line to 32,767 UTF-16 units.
    pub fn fits(self, text: &str) -> bool {
        match self {
            Platform::Windows => {
                // Quoting can double each quote and backslash.
                let quoted = text.bytes().filter(|b| matches!(b, b'"' | b'\\')).count();
                text.encode_utf16().count() + quoted <= 30_000
            }
            _ => text.len() <= 120_000,
        }
    }
}

/// Whether `pid` holds the one address Aside's CLI looks for the daemon at.
pub(super) fn answers(table: &dyn ProcessTable, pid: i32) -> bool {
    table.owns_tcp_listener(pid, HOST, PORT)
}

/// Aside's data folder: `ASIDE_HOME`, which its daemon honours, else
/// `.aside` in the home folder (`%USERPROFILE%\.aside` on Windows, by
/// Aside's help pages and its daemon's code). A relative `ASIDE_HOME` would
/// be relative to the daemon's folder, not this one, so it is not followed.
pub(super) fn state(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    folder(env, "ASIDE_HOME").unwrap_or_else(|| home.join(".aside"))
}

fn folder(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<PathBuf> {
    env(key)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Where the `aside` command may be, in order. The core runs without the
/// person's shell `PATH`, so Aside's own places come first. On Windows they
/// are the ones Aside's daemon and `install.ps1` name: a `current` link in
/// the CLI's install folder.
pub(super) fn cli_files(
    platform: Platform,
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let program = match platform {
        Platform::Windows => {
            let local = folder(env, "LOCALAPPDATA").unwrap_or_else(|| home.join("AppData/Local"));
            files.extend(
                folder(env, "ASIDE_CLI_INSTALL_DIR")
                    .into_iter()
                    .chain([local.join("Aside/CLI")])
                    .map(|install| install.join("current/aside.exe")),
            );
            "aside.exe"
        }
        _ => "aside",
    };
    let mut folders = vec![home.join(".local/bin"), home.join(".aside/bin")];
    if platform != Platform::Windows {
        folders.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
    }
    if let Some(path) = env("PATH") {
        folders.extend(std::env::split_paths(&path).filter(|folder| folder.is_absolute()));
    }
    files.extend(folders.into_iter().map(|folder| folder.join(program)));
    files
}

/// Whether the file at `path` can be run. Windows has no mode bits; there a
/// program is told by its name, which `cli_files` gives.
pub(super) fn runnable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| {
        #[cfg(unix)]
        let marked = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
        #[cfg(not(unix))]
        let marked = true;
        meta.is_file() && marked
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};
    use std::collections::HashMap;

    fn config(platform: Platform, home: &Path, env: &[(&str, &Path)]) -> AsideConfig {
        let env: HashMap<&str, String> = env
            .iter()
            .map(|(key, value)| (*key, value.to_string_lossy().into_owned()))
            .collect();
        AsideConfig::on(platform, &|key| env.get(key).cloned(), home)
    }

    #[test]
    fn the_data_folder_is_asides_own_or_the_one_it_was_told() {
        let dir = tempfile::tempdir().unwrap();
        let (home, moved) = (dir.path().join("me"), dir.path().join("moved"));
        for platform in [Platform::MacOs, Platform::Windows] {
            assert_eq!(config(platform, &home, &[]).state, home.join(".aside"));
            let told = config(platform, &home, &[("ASIDE_HOME", &moved)]);
            assert_eq!(told.state, moved);
            let relative = config(platform, &home, &[("ASIDE_HOME", Path::new("moved"))]);
            assert_eq!(relative.state, home.join(".aside"));
        }
    }

    #[test]
    fn the_command_line_tool_is_looked_for_where_each_platform_puts_it() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("me");
        let (local, install, tools) = (
            dir.path().join("Local"),
            dir.path().join("CLI"),
            dir.path().join("tools"),
        );
        let env: [(&str, &Path); 3] = [
            ("LOCALAPPDATA", &local),
            ("ASIDE_CLI_INSTALL_DIR", &install),
            ("PATH", &tools),
        ];
        assert_eq!(
            config(Platform::Windows, &home, &env).cli_files,
            [
                install.join("current/aside.exe"),
                local.join("Aside/CLI/current/aside.exe"),
                home.join(".local/bin/aside.exe"),
                home.join(".aside/bin/aside.exe"),
                tools.join("aside.exe"),
            ]
        );
        assert_eq!(
            config(Platform::Windows, &home, &[]).cli_files[0],
            home.join("AppData/Local/Aside/CLI/current/aside.exe")
        );
        assert_eq!(
            config(Platform::MacOs, &home, &env).cli_files,
            [
                home.join(".local/bin/aside"),
                home.join(".aside/bin/aside"),
                "/opt/homebrew/bin/aside".into(),
                "/usr/local/bin/aside".into(),
                tools.join("aside"),
            ]
        );
    }

    #[test]
    fn a_file_that_is_there_is_run_and_a_folder_is_not() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!runnable(dir.path()));
        assert!(!runnable(&dir.path().join("missing")));
        // Runnable on every platform.
        assert!(runnable(&std::env::current_exe().unwrap()));
    }

    #[test]
    fn only_linux_is_unsupported() {
        assert!(Platform::Linux.unsupported().is_some());
        for platform in [Platform::MacOs, Platform::Windows] {
            assert_eq!(platform.unsupported(), None);
        }
        assert_eq!(
            Platform::HERE.unsupported().is_none(),
            cfg!(any(target_os = "macos", windows))
        );
    }

    #[test]
    fn a_message_must_fit_the_platforms_command_line() {
        assert!(Platform::MacOs.fits(&"x".repeat(120_000)));
        assert!(!Platform::MacOs.fits(&"x".repeat(120_001)));
        assert!(Platform::Windows.fits(&"x".repeat(30_000)));
        assert!(!Platform::Windows.fits(&"x".repeat(30_001)));
        // Quoted, it is twice as long.
        assert!(!Platform::Windows.fits(&"\"".repeat(16_000)));
        assert!(!Platform::Windows.fits(&"\\".repeat(16_000)));
        // Sixteen channel posts within the shared budget are too long there.
        let posts = "x".repeat(16 * 2_000);
        assert!(posts.len() < 48 * 1024);
        assert!(!Platform::Windows.fits(&posts) && Platform::MacOs.fits(&posts));
    }

    #[test]
    fn a_walk_up_a_callers_ancestry_ends_at_what_looks_like_the_daemon() {
        let table = FakeProcesses::default();
        let process = |executable: &str, listens: bool| FakeProcess {
            executable: Some(executable.into()),
            tcp_listeners: listens.then(|| (HOST.into(), PORT)).into_iter().collect(),
            ..Default::default()
        };
        table.insert(1, process("/a/aside-daemon", false));
        table.insert(2, process("/a/Aside-Daemon.exe", false));
        table.insert(3, process("/a/unknown.exe", true));
        table.insert(4, process("/a/aside.exe", false));
        let looks = |platform: Platform| -> Vec<i32> {
            (1..=4)
                .filter(|pid| platform.looks_like_daemon(&table, *pid))
                .collect()
        };
        assert_eq!(looks(Platform::MacOs), [1]);
        assert_eq!(looks(Platform::Windows), [1, 2, 3]);
    }
}
