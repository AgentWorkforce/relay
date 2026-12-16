//! VS Code's bundled Copilot SDK runtime and the native session descriptors it
//! actually holds. A PID filename alone is never evidence of a live session.
use super::CopilotConfig;
use crate::relay::process::{file_birth_ns, ProcessInfo, ProcessTable};
use crate::relay::store::is_uuid;
use std::path::{Path, PathBuf};

/// macOS supplies the installed Microsoft signature proof from the kernel's
/// code identity; Windows from the Authenticode signatures of VS Code's
/// installed files (see `process::windows_signing` for its limits). Other
/// platforms report messaging unavailable while still allowing MCP setup.
pub const SUPPORTED: bool = cfg!(any(target_os = "macos", windows));

/// Where one VS Code install keeps the processes a native runtime runs under.
struct Install {
    /// The utility host that starts the runtime (`--type=utility`).
    host: PathBuf,
    /// VS Code's main process, which starts the host.
    main: PathBuf,
    /// What `is_trusted_vscode_bundle` checks: the `.app` on macOS, the
    /// install folder on Windows.
    bundle: PathBuf,
}

/// Paths compare without regard to case on Windows, as its file systems do,
/// and without the `\\?\` prefix `canonicalize` adds there: an open handle's
/// path reports names as stored, while a configured root keeps its own
/// spelling.
fn same_path(left: &Path, right: &Path) -> bool {
    if cfg!(windows) {
        fn plain(path: &Path) -> String {
            let path = path.as_os_str().to_string_lossy();
            let path = match path.strip_prefix(r"\\?\UNC\") {
                Some(share) => format!(r"\\{share}"),
                None => path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned(),
            };
            path.to_lowercase()
        }
        plain(left) == plain(right)
    } else {
        left == right
    }
}

fn named(path: &Path, name: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case(name))
}

fn named_with_prefix(path: &Path, prefix: &str) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.len() > prefix.len()
            && n.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

/// The installs a Windows runtime path can belong to. VS Code on Windows
/// keeps `Code.exe` in its install folder and the app's resources either
/// beside it or in a folder named for the build's commit:
/// `<install>\[<commit>\]resources\app\node_modules.asar.unpacked\
/// @microsoft\copilot-sdk-win32-<arch>\prebuilds\win32-<arch>\
/// copilot-runtime.exe` (earlier SDKs published under `@github`).
fn windows_installs(exe: &Path) -> Vec<Install> {
    let mut parts = exe.ancestors();
    let checks: [&dyn Fn(&Path) -> bool; 8] = [
        &|p| named(p, "copilot-runtime.exe"),
        &|p| named_with_prefix(p, "win32-"),
        &|p| named(p, "prebuilds"),
        &|p| named_with_prefix(p, "copilot-sdk-win32-"),
        &|p| named(p, "@microsoft") || named(p, "@github"),
        &|p| named(p, "node_modules.asar.unpacked"),
        &|p| named(p, "app"),
        &|p| named(p, "resources"),
    ];
    for check in checks {
        if !parts.next().is_some_and(check) {
            return Vec::new();
        }
    }
    parts
        .take(2)
        .filter(|root| root.file_name().is_some())
        .map(|root| Install {
            host: root.join("Code.exe"),
            main: root.join("Code.exe"),
            bundle: root.to_path_buf(),
        })
        .collect()
}

fn contents(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "Contents"))
        .filter(|p| {
            p.parent()
                .is_some_and(|p| p.file_name().is_some_and(|n| n == "Visual Studio Code.app"))
        })
        .map(Path::to_path_buf)
}

/// A trusted native runtime under VS Code's own utility host and main process.
/// CLI copies, Node scripts, extension tools and recycled PIDs do not pass.
pub fn runtime(table: &dyn ProcessTable, pid: i32, uid: u32) -> Option<ProcessInfo> {
    let process = table.process(pid)?;
    if process.uid != uid || table.zombie(pid) {
        return None;
    }
    let exe = table.executable(pid)?;
    if cfg!(windows) {
        return trusted_runtime(table, process, &exe, &windows_installs(&exe))
            .or_else(|| super::desktop::runtime(table, process, &exe));
    }
    let Some(root) = contents(&exe) else {
        return super::desktop::runtime(table, process, &exe);
    };
    // The bundled SDK moved from @github to @microsoft in newer VS Code
    // builds. Keep both exact scopes under the signed VS Code bundle.
    let relative = ["@github", "@microsoft"].into_iter().find_map(|scope| {
        exe.strip_prefix(
            root.join("Resources/app/node_modules.asar.unpacked")
                .join(scope),
        )
        .ok()
    })?;
    let parts: Vec<_> = relative.iter().map(|s| s.to_string_lossy()).collect();
    if parts.len() != 4
        || !parts[0].starts_with("copilot-sdk-darwin-")
        || parts[1] != "prebuilds"
        || !parts[2].starts_with("darwin-")
        || parts[3] != "copilot-runtime"
    {
        return None;
    }
    let install = Install {
        host: root.join("Frameworks/Code Helper.app/Contents/MacOS/Code Helper"),
        main: root.join("MacOS/Code"),
        bundle: root.parent()?.to_path_buf(),
    };
    trusted_runtime(table, process, &exe, &[install])
}

fn trusted_runtime(
    table: &dyn ProcessTable,
    process: ProcessInfo,
    exe: &Path,
    installs: &[Install],
) -> Option<ProcessInfo> {
    if installs.is_empty() {
        return None;
    }
    let args = table.arguments(process.pid);
    if !args.iter().any(|a| a == "--headless")
        || !args.iter().any(|a| a == "--stdio")
        || args.iter().any(|a| a.starts_with("--inspect"))
        || !table.is_trusted_vscode(process.pid, exe)
    {
        return None;
    }
    let host = table.process(process.parent)?;
    let host_exe = table.executable(host.pid)?;
    let install = installs.iter().find(|i| same_path(&host_exe, &i.host))?;
    if host.uid != process.uid
        || table.zombie(host.pid)
        || !table.is_trusted_vscode(host.pid, &host_exe)
        || !table
            .arguments(host.pid)
            .iter()
            .any(|a| a == "--type=utility")
    {
        return None;
    }
    let main = trusted_main(table, host.parent, process.uid, install)?;
    (table.process(main.pid) == Some(main)
        && table.process(host.pid) == Some(host)
        && table.process(process.pid) == Some(process))
    .then_some(process)
}

fn trusted_main(
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    install: &Install,
) -> Option<ProcessInfo> {
    let main = table.process(pid)?;
    let main_exe = table.executable(main.pid)?;
    if main.uid != uid
        || table.zombie(main.pid)
        || !same_path(&main_exe, &install.main)
        || !table.is_trusted_vscode(main.pid, &main_exe)
        || !table.environment_readable(main.pid)
        || table
            .environment_var(main.pid, "ELECTRON_RUN_AS_NODE")
            .is_some()
        || table.arguments(main.pid).iter().any(|a| {
            a.starts_with("--type=")
                || a.starts_with("--inspect")
                || a.starts_with("--remote-debugging")
        })
    {
        return None;
    }
    table
        .is_trusted_vscode_bundle(&install.bundle)
        .then_some(main)
}

/// Native IDs from descriptors, with the current directory entry's inode birth
/// checked against the open inode. A copied path or replaced hold is rejected.
pub fn held(config: &CopilotConfig, table: &dyn ProcessTable, pid: i32, uid: u32) -> Vec<String> {
    let Some(process) = runtime(table, pid, uid) else {
        return Vec::new();
    };
    let roots = [
        config.sessions(),
        std::fs::canonicalize(config.sessions()).unwrap_or_else(|_| config.sessions()),
    ];
    let filename = format!("inuse.{pid}.hold");
    let mut sessions = Vec::new();
    for file in table.opened_files(pid) {
        if file.path.file_name().is_none_or(|n| n != filename.as_str()) {
            continue;
        }
        let Some(dir) = file.path.parent() else {
            continue;
        };
        let Some(sid) = dir
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| is_uuid(s))
        else {
            continue;
        };
        if !roots
            .iter()
            .any(|root| dir.parent().is_some_and(|parent| same_path(parent, root)))
        {
            continue;
        }
        if file.birth_ns.is_some() && file.birth_ns == file_birth_ns(&file.path) {
            sessions.push(sid.to_owned());
        }
    }
    sessions.sort();
    sessions.dedup();
    if table.process(pid) == Some(process) && !table.zombie(pid) {
        sessions
    } else {
        Vec::new()
    }
}

/// The hook executable must be the runtime's direct child. Ordinary tool shells
/// and an MCP process multiplexing several sessions cannot name a caller.
pub fn hook_holds(
    config: &CopilotConfig,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    sid: &str,
) -> bool {
    table
        .process(pid)
        .filter(|p| p.uid == uid)
        .and_then(|hook| hook_launch(table, &hook))
        .is_some_and(|launch| launch_holds(config, table, &launch, uid, sid))
}

/// One resolution of how a hook was started: the hook process, the shell
/// between it and the runtime on Windows, and the runtime that ran it. A
/// hook request resolves this once, and every later check uses it, so a
/// recycled shell pid cannot lead to a different runtime partway through.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Launch {
    pub hook: ProcessInfo,
    pub shell: Option<ProcessInfo>,
    pub runtime: i32,
}

impl Launch {
    /// Whether the hook and its shell are still the processes resolved.
    pub fn current(&self, table: &dyn ProcessTable) -> bool {
        table.process(self.hook.pid) == Some(self.hook)
            && self
                .shell
                .is_none_or(|shell| table.process(shell.pid) == Some(shell))
    }
}

/// Whether the runtime of `launch` holds `sid`, and the hook and its shell
/// are still the processes resolved.
pub fn launch_holds(
    config: &CopilotConfig,
    table: &dyn ProcessTable,
    launch: &Launch,
    uid: u32,
    sid: &str,
) -> bool {
    held(config, table, launch.runtime, uid)
        .iter()
        .any(|id| id == sid)
        && launch.current(table)
}

/// How a hook was started. On Unix Copilot `exec`s the command, so the
/// hook's parent ran it. On Windows Copilot runs each hook as
/// `powershell.exe -nop -nol -c <command>`, so the parent must be that
/// trusted shell, of the same user and still running, and its own parent
/// ran the hook. The shell's exact command line is the managed hook's,
/// which `settings::caller_is_hook` checks; this names only the processes.
pub fn hook_launch(table: &dyn ProcessTable, hook: &ProcessInfo) -> Option<Launch> {
    if !cfg!(windows) {
        return Some(Launch {
            hook: *hook,
            shell: None,
            runtime: hook.parent,
        });
    }
    let shell = table
        .process(hook.parent)
        .filter(|shell| shell.uid == hook.uid && !table.zombie(shell.pid))?;
    let executable = table.executable(shell.pid)?;
    (table.is_trusted_hook_shell(shell.pid, &executable) && table.process(shell.pid) == Some(shell))
        .then_some(Launch {
            hook: *hook,
            shell: Some(shell),
            runtime: shell.parent,
        })
}

/// The process that ran a hook; see `hook_launch`.
pub fn hook_launcher(table: &dyn ProcessTable, hook: &ProcessInfo) -> Option<i32> {
    hook_launch(table, hook).map(|launch| launch.runtime)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses, OpenedFile};
    const SID: &str = "1069773c-0824-4fad-b7f9-d3dc3c4ed148";
    #[cfg(not(windows))]
    const ROOT: &str = "/Applications/Visual Studio Code.app/Contents";
    #[cfg(not(windows))]
    const BUNDLE: &str = "/Applications/Visual Studio Code.app";
    #[cfg(not(windows))]
    const LAYOUT: [&str; 3] = [
        "MacOS/Code",
        "Frameworks/Code Helper.app/Contents/MacOS/Code Helper",
        "Resources/app/node_modules.asar.unpacked/@github/copilot-sdk-darwin-arm64/prebuilds/darwin-arm64/copilot-runtime",
    ];
    #[cfg(windows)]
    const ROOT: &str = r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code";
    #[cfg(windows)]
    const BUNDLE: &str = ROOT;
    #[cfg(windows)]
    const LAYOUT: [&str; 3] = [
        "Code.exe",
        "Code.exe",
        r"fd90a6deb0\resources\app\node_modules.asar.unpacked\@microsoft\copilot-sdk-win32-arm64\prebuilds\win32-arm64\copilot-runtime.exe",
    ];
    /// Windows PowerShell, which Copilot runs a Windows hook with (pid 105).
    #[cfg(windows)]
    pub(crate) const HOOK_SHELL: &str =
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
    /// VS Code (100) starts its utility host (101), which runs the native
    /// runtime (102) holding `SID`; 103 is a hook the runtime ran. On
    /// Windows the runtime runs hooks through PowerShell (105).
    pub(crate) fn fixture() -> (tempfile::TempDir, CopilotConfig, FakeProcesses, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let config = CopilotConfig::from_env(&|_| None, home.path());
        let lock = config.sessions().join(SID).join("inuse.102.hold");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
        let table = FakeProcesses::default();
        table
            .trusted_vscode_bundles
            .lock()
            .unwrap()
            .insert(BUNDLE.into());
        table
            .trusted_relay_helpers
            .lock()
            .unwrap()
            .insert("/opt/agent-relay-desktop-probe".into());
        for (pid, parent, suffix, args) in [
            (100, 1, LAYOUT[0], vec![]),
            (101, 100, LAYOUT[1], vec!["--type=utility"]),
            (102, 101, LAYOUT[2], vec!["--headless", "--stdio"]),
        ] {
            let executable = Path::new(ROOT).join(suffix);
            table
                .trusted_vscode
                .lock()
                .unwrap()
                .insert(executable.clone());
            table.insert(
                pid,
                FakeProcess {
                    parent,
                    uid: 501,
                    start: pid as u64,
                    executable: Some(executable),
                    arguments: args.into_iter().map(str::to_owned).collect(),
                    ..Default::default()
                },
            );
        }
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&102)
            .unwrap()
            .open_files
            .push(lock.clone());
        #[cfg(windows)]
        let hook_parent = {
            table
                .trusted_hook_shells
                .lock()
                .unwrap()
                .insert(HOOK_SHELL.into());
            table.insert(
                105,
                FakeProcess {
                    parent: 102,
                    uid: 501,
                    start: 105,
                    executable: Some(HOOK_SHELL.into()),
                    ..Default::default()
                },
            );
            105
        };
        #[cfg(not(windows))]
        let hook_parent = 102;
        table.insert(
            103,
            FakeProcess {
                parent: hook_parent,
                uid: 501,
                start: 103,
                ..Default::default()
            },
        );
        (home, config, table, lock)
    }
    #[test]
    fn native_held_descriptor_proves_exact_session_only_to_direct_hook() {
        let (_home, config, table, _) = fixture();
        assert_eq!(held(&config, &table, 102, 501), [SID]);
        assert!(hook_holds(&config, &table, 103, 501, SID));
        assert!(!hook_holds(&config, &table, 103, 999, SID));
        assert!(!hook_holds(
            &config,
            &table,
            103,
            501,
            "69e50b90-b873-4de0-a36d-c9152a45e772"
        ));
        table.insert(
            104,
            FakeProcess {
                parent: 103,
                uid: 501,
                start: 104,
                ..Default::default()
            },
        );
        assert!(!hook_holds(&config, &table, 104, 501, SID));
    }
    #[cfg(not(windows))]
    #[test]
    fn mac_vscode_accepts_both_signed_sdk_package_roots() {
        for package in ["@github", "@microsoft"] {
            let (_home, config, table, _) = fixture();
            let runtime = Path::new(ROOT).join(format!(
                "Resources/app/node_modules.asar.unpacked/{package}/copilot-sdk-darwin-arm64/prebuilds/darwin-arm64/copilot-runtime"
            ));
            table.trusted_vscode.lock().unwrap().insert(runtime.clone());
            table
                .processes
                .lock()
                .unwrap()
                .get_mut(&102)
                .unwrap()
                .executable = Some(runtime.clone());
            assert_eq!(held(&config, &table, 102, 501), [SID], "{package}");

            table.trusted_vscode.lock().unwrap().remove(&runtime);
            assert!(
                held(&config, &table, 102, 501).is_empty(),
                "unsigned {package}"
            );
            table.trusted_vscode.lock().unwrap().insert(runtime);
            table
                .processes
                .lock()
                .unwrap()
                .get_mut(&102)
                .unwrap()
                .parent = 100;
            assert!(
                held(&config, &table, 102, 501).is_empty(),
                "wrong parent {package}"
            );
        }

        let (_home, config, table, _) = fixture();
        let other = Path::new(ROOT).join(
            "Resources/app/node_modules.asar.unpacked/@other/copilot-sdk-darwin-arm64/prebuilds/darwin-arm64/copilot-runtime",
        );
        table.trusted_vscode.lock().unwrap().insert(other.clone());
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&102)
            .unwrap()
            .executable = Some(other);
        assert!(held(&config, &table, 102, 501).is_empty());
    }

    #[test]
    fn a_named_lock_or_replaced_inode_is_not_a_live_hold() {
        let (_home, config, table, lock) = fixture();
        let old_birth = file_birth_ns(&lock).unwrap();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&102)
            .unwrap()
            .opened_files = Some(vec![OpenedFile {
            path: lock.clone(),
            birth_ns: Some(old_birth - 1),
        }]);
        assert!(held(&config, &table, 102, 501).is_empty());
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&102)
            .unwrap()
            .opened_files = None;
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&102)
            .unwrap()
            .open_files
            .clear();
        assert!(lock.exists());
        assert!(held(&config, &table, 102, 501).is_empty());
    }
    #[test]
    fn a_signed_executable_with_an_invalid_enclosing_bundle_is_rejected() {
        let (_home, config, table, _) = fixture();
        table.trusted_vscode_bundles.lock().unwrap().clear();
        assert!(held(&config, &table, 102, 501).is_empty());
    }
    #[test]
    fn unsigned_runtime_or_node_parent_is_rejected() {
        let (_home, config, table, _) = fixture();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .environment
            .insert("ELECTRON_RUN_AS_NODE".into(), "1".into());
        assert!(held(&config, &table, 102, 501).is_empty());
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .environment
            .clear();
        table.trusted_vscode.lock().unwrap().clear();
        assert!(held(&config, &table, 102, 501).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn windows_runtime_paths_name_their_vscode_install() {
        let roots = |exe: &str| -> Vec<PathBuf> {
            windows_installs(Path::new(exe))
                .into_iter()
                .map(|install| install.bundle)
                .collect()
        };
        let base = r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code";
        // Today's layout: resources in a folder named for the commit.
        assert_eq!(
            roots(&format!(
                r"{base}\fd90a6deb0\resources\app\node_modules.asar.unpacked\@microsoft\copilot-sdk-win32-arm64\prebuilds\win32-arm64\copilot-runtime.exe"
            )),
            [
                PathBuf::from(format!(r"{base}\fd90a6deb0")),
                PathBuf::from(base)
            ]
        );
        // Resources beside Code.exe, an x64 build, an earlier @github SDK and
        // a system install in other letter case.
        assert_eq!(
            roots(
                r"C:\Program Files\Microsoft VS Code\RESOURCES\app\node_modules.asar.unpacked\@github\copilot-sdk-win32-x64\prebuilds\win32-x64\Copilot-Runtime.exe"
            )[0],
            PathBuf::from(r"C:\Program Files\Microsoft VS Code")
        );
        for wrong in [
            r"C:\Code\resources\app\node_modules.asar.unpacked\@microsoft\copilot-sdk-win32-arm64\prebuilds\win32-arm64\extra\copilot-runtime.exe",
            r"C:\Code\resources\app\node_modules.asar.unpacked\@evil\copilot-sdk-win32-arm64\prebuilds\win32-arm64\copilot-runtime.exe",
            r"C:\Code\resources\app\node_modules\@microsoft\copilot-sdk-win32-arm64\prebuilds\win32-arm64\copilot-runtime.exe",
            r"C:\Code\resources\app\node_modules.asar.unpacked\@microsoft\copilot-sdk-darwin-arm64\prebuilds\darwin-arm64\copilot-runtime.exe",
            r"C:\Code\resources\app\node_modules.asar.unpacked\@microsoft\copilot-sdk-win32-arm64\prebuilds\win32-arm64\copilot.exe",
            r"C:\Users\me\AppData\Local\GitHubCopilotCLI\copilot.exe",
        ] {
            assert!(roots(wrong).is_empty(), "{wrong}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_hooks_count_only_behind_the_trusted_powershell() {
        let (_home, config, table, _) = fixture();
        assert_eq!(held(&config, &table, 102, 501), [SID]);
        assert!(hook_holds(&config, &table, 103, 501, SID));
        // The shell itself, or a hook started straight by the runtime, is
        // not the managed hook's process.
        assert!(!hook_holds(&config, &table, 105, 501, SID));
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&103)
            .unwrap()
            .parent = 102;
        assert!(!hook_holds(&config, &table, 103, 501, SID));
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&103)
            .unwrap()
            .parent = 105;
        // An untrusted shell, or one of another user, breaks the chain.
        table.trusted_hook_shells.lock().unwrap().clear();
        assert!(!hook_holds(&config, &table, 103, 501, SID));
        table
            .trusted_hook_shells
            .lock()
            .unwrap()
            .insert(HOOK_SHELL.into());
        table.processes.lock().unwrap().get_mut(&105).unwrap().uid = 999;
        assert!(!hook_holds(&config, &table, 103, 501, SID));
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_session_root_matches_in_any_letter_case() {
        let (home, _, table, _) = fixture();
        let spelled = home
            .path()
            .join(".copilot")
            .to_string_lossy()
            .to_uppercase();
        let config = CopilotConfig::from_env(
            &|key| (key == "COPILOT_HOME").then(|| spelled.clone()),
            home.path(),
        );
        assert_ne!(
            config.sessions(),
            home.path().join(".copilot/session-state")
        );
        assert_eq!(held(&config, &table, 102, 501), [SID]);
        assert!(same_path(
            Path::new(r"\\?\C:\Users\Me\.copilot"),
            Path::new(r"c:\users\me\.COPILOT")
        ));
        assert!(same_path(
            Path::new(r"\\?\UNC\server\share\x"),
            Path::new(r"\\SERVER\share\x")
        ));
        assert!(!same_path(
            Path::new(r"C:\Users\me\.copilot"),
            Path::new(r"C:\Users\me\.copilot2")
        ));
    }

    #[cfg(windows)]
    #[test]
    fn a_resolved_launch_fails_once_its_shell_pid_is_recycled() {
        let (_home, config, table, _) = fixture();
        let hook = table.process(103).unwrap();
        let launch = hook_launch(&table, &hook).unwrap();
        assert_eq!(
            (launch.runtime, launch.shell.map(|s| s.pid)),
            (102, Some(105))
        );
        assert!(launch_holds(&config, &table, &launch, 501, SID));
        // Another PowerShell takes pid 105, started by something else.
        let shell = table
            .processes
            .lock()
            .unwrap()
            .get_mut(&105)
            .unwrap()
            .clone();
        table.insert(
            105,
            FakeProcess {
                start: 999,
                parent: 100,
                ..shell
            },
        );
        assert!(!launch.current(&table));
        assert!(!launch_holds(&config, &table, &launch, 501, SID));
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_runtime_needs_vscode_main_and_utility_host() {
        let (_home, config, table, _) = fixture();
        // A runtime started by VS Code's main process directly, or by a host
        // that is a different program, is not VS Code's bundled runtime.
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&102)
            .unwrap()
            .parent = 100;
        assert!(held(&config, &table, 102, 501).is_empty());
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&102)
            .unwrap()
            .parent = 101;
        let other = PathBuf::from(r"C:\Tools\Code.exe");
        table.trusted_vscode.lock().unwrap().insert(other.clone());
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&101)
            .unwrap()
            .executable = Some(other);
        assert!(held(&config, &table, 102, 501).is_empty());
    }
}

#[cfg(all(test, any(target_os = "macos", windows)))]
#[test]
#[ignore = "manual live VS Code runtime proof; pass RELAY_COPILOT_PROOF_PID"]
fn live_installed_vscode_runtime_holds_native_sessions() {
    let pid = std::env::var("RELAY_COPILOT_PROOF_PID")
        .unwrap()
        .parse()
        .unwrap();
    let home = crate::relay::paths::home().unwrap();
    let config = CopilotConfig::from_env(&|_| None, &home);
    let table = crate::relay::process::SystemProcesses::default();
    assert!(!held(&config, &table, pid, crate::relay::peer::current_uid()).is_empty());
}
