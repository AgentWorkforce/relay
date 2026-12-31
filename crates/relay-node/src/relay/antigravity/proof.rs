//! Antigravity's runtimes, the desktop app's bundled `language_server` and
//! the `agy` CLI, and the open conversation databases
//! (`conversations/<uuid>.db`) they hold in the kernel.
//!
//! Where Google's own packages put a genuine install (Antigravity 2.38, read
//! from its update feed's `.zip`, `.deb` and NSIS installer):
//! - macOS: `Antigravity.app/Contents/MacOS/Antigravity`, with its runtime at
//!   `Contents/Resources/bin/language_server`, under Google's code signature.
//! - Linux (`.deb`): `/opt/Antigravity/antigravity`, with its runtime at
//!   `/opt/Antigravity/resources/bin/language_server`, both owned by root.
//! - Windows (the per-user NSIS installer):
//!   `%LOCALAPPDATA%\Programs\antigravity\Antigravity.exe`, with its runtime
//!   at `resources\bin\language_server.exe`, both Authenticode-signed by
//!   Google LLC.
//!
//! Where Google's CLI installer (`antigravity.google/cli/install.sh` and
//! `install.ps1`, 1.5.25) puts `agy`: `~/.local/bin/agy` on macOS and Linux
//! (from Google's update feed, checked against its SHA-512), and
//! `%LOCALAPPDATA%\agy\bin\agy.exe` on Windows; `--dir` moves it. It is a
//! single Go binary that is its own language server: it holds its
//! conversations' databases itself, in `~/.gemini/antigravity-cli`, and runs
//! `hooks.json` commands itself.
//!
//! How `language_server` and `agy` run a `hooks.json` command (their shared
//! `hookexec` package): `sh -c <command>` on macOS and Linux, and on Windows
//! `cmd` with the raw command line `cmd /s /c "<command>"`, in the folder
//! that holds `hooks.json`.
use super::AntigravityConfig;
use crate::relay::process::{file_birth_ns, ProcessInfo, ProcessTable};
use crate::relay::store::is_uuid;
use std::cell::RefCell;
use std::path::{Path, PathBuf};

/// The platform whose install layout and hook launch the proof follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Linux,
    Windows,
    Unsupported,
}

pub const PLATFORM: Platform = if cfg!(target_os = "macos") {
    Platform::MacOs
} else if cfg!(target_os = "linux") {
    // Google publishes the desktop app for Linux on x64 only, and the CLI
    // on x64 and arm64. An arm64 desktop install is never found: no
    // package puts one at the layout the proof wants.
    Platform::Linux
} else if cfg!(windows) {
    Platform::Windows
} else {
    Platform::Unsupported
};

/// Each of macOS, Linux and Windows has an installed-origin proof:
/// Google's code signature on macOS, root-owned package folders (and, for the
/// CLI, its installer's folders) on Linux, Google's Authenticode signature
/// in its install folder on Windows.
pub const SUPPORTED: bool = !matches!(PLATFORM, Platform::Unsupported);

/// What a person is told where no proof exists.
pub const UNSUPPORTED: &str =
    "Antigravity hook delivery is available only on macOS, Linux and Windows.";

/// The Windows environment variable `run_command` passes a tool command in
/// (`cmd /d /v:off /c %_AGY_CMD%`). A hook launch never carries it, so a
/// shell that does is a tool's, not the hook's.
const TOOL_COMMAND_VAR: &str = "_AGY_CMD";

/// Which Antigravity runs a conversation: the desktop app's bundled
/// `language_server`, or the `agy` CLI. Each keeps its conversations in its
/// own data folder (`AntigravityConfig::data_dir_of`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Host {
    Desktop,
    Cli,
}

impl Host {
    /// How a session row names the app hosting the conversation.
    pub fn label(self) -> &'static str {
        match self {
            Host::Desktop => "Antigravity",
            Host::Cli => "Antigravity CLI",
        }
    }
}

/// An install's root folder (`Antigravity.app`, `/opt/Antigravity` or
/// `…\Programs\antigravity`) and its main executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Install {
    pub root: PathBuf,
    pub main: PathBuf,
}

/// The install whose bundled runtime `runtime` is, by layout alone. Whether
/// that install is Google's is the process table's to prove.
pub fn install_of(platform: Platform, runtime: &Path) -> Option<Install> {
    match platform {
        Platform::MacOs => {
            let contents = runtime
                .ancestors()
                .find(|p| p.file_name().is_some_and(|n| n == "Contents"))
                .filter(|p| {
                    p.parent()
                        .is_some_and(|p| p.file_name().is_some_and(|n| n == "Antigravity.app"))
                })?;
            (runtime == contents.join("Resources/bin/language_server")).then(|| Install {
                root: contents.parent().unwrap_or(contents).to_path_buf(),
                main: contents.join("MacOS/Antigravity"),
            })
        }
        Platform::Linux => {
            let root = runtime.parent()?.parent()?.parent()?;
            (runtime == root.join("resources/bin/language_server")).then(|| Install {
                root: root.to_path_buf(),
                main: root.join("antigravity"),
            })
        }
        Platform::Windows => {
            const SUFFIX: &str = "\\resources\\bin\\language_server.exe";
            let path = runtime.to_string_lossy().replace('/', "\\");
            let cut = path.len().checked_sub(SUFFIX.len())?;
            if cut == 0 || !path.is_char_boundary(cut) || !path[cut..].eq_ignore_ascii_case(SUFFIX)
            {
                return None;
            }
            let root = &path[..cut];
            Some(Install {
                root: PathBuf::from(root),
                main: PathBuf::from(format!("{root}\\Antigravity.exe")),
            })
        }
        Platform::Unsupported => None,
    }
}

/// `path` as Windows compares it: without a `\\?\` prefix, with backslashes,
/// no trailing separator, in one case.
pub(crate) fn windows_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    let text = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
    };
    text.trim_end_matches('\\').to_lowercase()
}

/// Whether the Windows path `executable` lies inside one of the install
/// folders `roots`, compared as Windows compares paths. A `..` step never
/// counts.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_in_install(executable: &Path, roots: &[PathBuf]) -> bool {
    let key = windows_key(executable);
    !key.split('\\').any(|part| part == "..")
        && roots.iter().any(|root| {
            let root = windows_key(root);
            !root.is_empty()
                && key.len() > root.len() + 1
                && key.starts_with(&root)
                && key[root.len()..].starts_with('\\')
        })
}

/// Whether the Windows path `executable` is where Google's installer
/// (`install.ps1`) puts the CLI: `<local_app_data>\agy\bin\agy.exe`,
/// compared as Windows compares paths. A `..` step never counts. Google
/// signs other programs too, so the signature alone could be met by one of
/// them renamed `agy.exe`; like the desktop app's install folder, the
/// location narrows that to a program already running as this user, which
/// Windows does not isolate from the user's other programs anyway.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_agy_install(executable: &Path, local_app_data: &Path) -> bool {
    let key = windows_key(executable);
    let root = windows_key(local_app_data);
    !root.is_empty()
        && !key.split('\\').any(|part| part == "..")
        && key == format!("{root}\\agy\\bin\\agy.exe")
}

/// Whether two paths name the same place on `platform`: case and separators
/// do not count on Windows.
pub(crate) fn same_path(platform: Platform, left: &Path, right: &Path) -> bool {
    match platform {
        Platform::Windows => windows_key(left) == windows_key(right),
        _ => left == right,
    }
}

/// Whether `pid` is a trusted Antigravity runtime: a `language_server`
/// running under Antigravity's own installed desktop app, or Google's `agy`
/// CLI.
pub fn runtime(table: &dyn ProcessTable, pid: i32, uid: u32) -> Option<ProcessInfo> {
    runtime_on(PLATFORM, table, pid, uid)
}

pub(crate) fn runtime_on(
    platform: Platform,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> Option<ProcessInfo> {
    host_on(platform, table, pid, uid).map(|(process, _)| process)
}

/// `runtime`, with which host it is.
pub fn host(table: &dyn ProcessTable, pid: i32, uid: u32) -> Option<(ProcessInfo, Host)> {
    host_on(PLATFORM, table, pid, uid)
}

pub(crate) fn host_on(
    platform: Platform,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> Option<(ProcessInfo, Host)> {
    if let Some(process) = desktop_runtime_on(platform, table, pid, uid) {
        return Some((process, Host::Desktop));
    }
    cli_runtime_on(platform, table, pid, uid).map(|process| (process, Host::Cli))
}

/// The CLI's executable name: `agy`, or `agy.exe` in any case on Windows.
pub(crate) fn cli_named(platform: Platform, executable: &Path) -> bool {
    match platform {
        Platform::MacOs | Platform::Linux => executable.file_name().is_some_and(|n| n == "agy"),
        Platform::Windows => executable
            .to_string_lossy()
            .rsplit(['\\', '/'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case("agy.exe")),
        Platform::Unsupported => false,
    }
}

/// Whether `pid` is Google's `agy` CLI running as this user.
///
/// `agy` is a single binary that serves its own conversations, so unlike the
/// desktop app there is no outer app to vouch for it: the binary's own origin
/// is the proof (`ProcessTable::is_trusted_antigravity_cli`). On macOS that is
/// Google's Developer ID signature (team `EQHXZ8M8AV`, identifier `cli`),
/// checked on the file and on the running code; the binary has the hardened
/// runtime and no entitlements, so no other process of this user can load
/// code into it or debug it. On Linux it is the installer's folders, and on
/// Windows Google's Authenticode signature.
fn cli_runtime_on(
    platform: Platform,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> Option<ProcessInfo> {
    let process = table.process(pid)?;
    if process.uid != uid || table.zombie(pid) {
        return None;
    }
    let exe = table.executable(pid)?;
    if !cli_named(platform, &exe) || !table.is_trusted_antigravity_cli(pid, &exe) {
        return None;
    }
    (table.process(pid) == Some(process)).then_some(process)
}

fn desktop_runtime_on(
    platform: Platform,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> Option<ProcessInfo> {
    let process = table.process(pid)?;
    if process.uid != uid || table.zombie(pid) {
        return None;
    }
    let exe = table.executable(pid)?;
    let install = install_of(platform, &exe)?;
    let args = table.arguments(pid);
    let named_antigravity = args.windows(2).any(|pair| {
        (pair[0] == "--override_ide_name" && pair[1] == "antigravity")
            || (pair[0] == "--app_data_dir" && pair[1].starts_with("antigravity"))
    });
    if !named_antigravity
        || args.iter().any(|a| a.starts_with("--inspect"))
        || !table.is_trusted_antigravity(pid, &exe)
    {
        return None;
    }
    let main = trusted_main(platform, table, process.parent, uid, &install)?;
    (table.process(main.pid) == Some(main) && table.process(process.pid) == Some(process))
        .then_some(process)
}

fn trusted_main(
    platform: Platform,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    install: &Install,
) -> Option<ProcessInfo> {
    let main = table.process(pid)?;
    let main_exe = table.executable(main.pid)?;
    if main.uid != uid
        || !same_path(platform, &main_exe, &install.main)
        || !table.is_trusted_antigravity(main.pid, &main_exe)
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
    trusted_bundle(table, &install.root).then_some(main)
}

/// The bundles one `lookup` has proven so far.
struct Proven {
    /// The table that proved them (`table_id`).
    table: usize,
    bundles: Vec<PathBuf>,
}

thread_local! {
    /// What this thread's `lookup` has proven, if one runs.
    static PROVEN: RefCell<Option<Proven>> = const { RefCell::new(None) };
}

/// Which table answers for `table`: a `ProcessSnapshot` and the table it reads
/// are one, as it passes on every question about a signature.
fn table_id(table: &dyn ProcessTable) -> usize {
    let table = table.uncached().unwrap_or(table);
    std::ptr::from_ref(table).cast::<()>().addr()
}

/// Runs `look`, in which `table` verifies each app bundle once.
///
/// Naming one caller identifies the runtime about ten times, as every read of
/// a process is checked against a pid reused meanwhile. On macOS each of those
/// also verified the whole app's seal, about 0.3 seconds a time, so a caller
/// waited 4 seconds for its name and blocked other chats' commands until then.
/// The seal is about the files on disk, not about a pid, and a change to them
/// during the lookup means no more than one just after it. The rest of the
/// proof, the live process's own signature included, is still read every time.
/// The next lookup asks the table again, which on macOS verifies the seal anew
/// only once a file of the bundle has changed or its verdict has aged out.
///
/// `table` is borrowed throughout, so no other can take its address.
pub(crate) fn lookup<T>(table: &dyn ProcessTable, look: impl FnOnce() -> T) -> T {
    /// Ends the lookup, also when `look` panics.
    struct Ends;
    impl Drop for Ends {
        fn drop(&mut self) {
            PROVEN.set(None);
        }
    }
    if PROVEN.with_borrow(Option::is_some) {
        // Part of a lookup already. Another table's answers are not kept.
        return look();
    }
    PROVEN.set(Some(Proven {
        table: table_id(table),
        bundles: Vec::new(),
    }));
    let _ends = Ends;
    look()
}

/// Whether `table` finds the bundle at `root` to be Google's, kept for the
/// rest of its `lookup` once it is. One that is not is never remembered.
fn trusted_bundle(table: &dyn ProcessTable, root: &Path) -> bool {
    let id = table_id(table);
    let proven = PROVEN.with_borrow(|proven| {
        let proven = proven.as_ref().filter(|proven| proven.table == id);
        proven.is_some_and(|proven| proven.bundles.iter().any(|bundle| bundle == root))
    });
    if proven {
        return true;
    }
    let trusted = table.is_trusted_antigravity_bundle(root);
    if trusted {
        PROVEN.with_borrow_mut(|proven| {
            if let Some(proven) = proven.as_mut().filter(|proven| proven.table == id) {
                proven.bundles.push(root.to_owned());
            }
        });
    }
    trusted
}

pub fn is_antigravity_process(table: &dyn ProcessTable, pid: i32, uid: u32) -> bool {
    runtime(table, pid, uid).is_some()
}

/// Conversation UUIDs the runtime `pid` holds open, verified against the
/// current directory entry's inode birth time: its
/// `<conversations>/<uuid>.db` files in its host's data folder, and its
/// `presence/<uuid>.lock` files there. Both the CLI and the desktop app
/// (2.38 on) close a conversation's database after a while idle but hold its
/// presence lock until the conversation is closed or the runtime exits.
pub fn held(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> Vec<String> {
    host(table, pid, uid)
        .map(|(runtime, kind)| held_by(config, table, runtime, kind, uid))
        .unwrap_or_default()
}

/// The conversations `held` returns that can have started a tool command
/// the runtime `pid` runs now, for telling which chat a caller is. The CLI
/// runs a command only for a conversation it holds, and it counts either
/// file. The desktop app keeps every chat open in it under a presence lock,
/// idle ones included, so there only an open database counts, as a chat's is
/// for as long as it runs a turn: an idle chat beside it then never makes a
/// running chat's command ambiguous.
pub fn attributable(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> Vec<String> {
    host(table, pid, uid)
        .map(|(runtime, kind)| held_with(config, table, runtime, kind, uid, kind == Host::Cli))
        .unwrap_or_default()
}

/// The conversations `runtime`, identified as `kind`, holds, read from that
/// host's folders. Empty unless its pid is still that same runtime of that
/// same kind after its open files are read: the same pid and start time then
/// mean the same process throughout, so a pid reused since `runtime` was
/// identified cannot pair one host with another process's conversations.
///
/// The open files and that re-identification are read from the kernel, past
/// any `ProcessSnapshot`: a cached answer would repeat what was read before
/// the pid could have been reused, and so prove nothing about it.
pub fn held_by(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    runtime: ProcessInfo,
    kind: Host,
    uid: u32,
) -> Vec<String> {
    held_with(config, table, runtime, kind, uid, true)
}

/// `held_by`, counting presence locks only when `presence` is set.
fn held_with(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    runtime: ProcessInfo,
    kind: Host,
    uid: u32,
    presence: bool,
) -> Vec<String> {
    let table = table.uncached().unwrap_or(table);
    let same = || host(table, runtime.pid, uid) == Some((runtime, kind));
    let host = kind;
    let pid = runtime.pid;
    let folders: Vec<([PathBuf; 2], &str)> =
        std::iter::once((config.conversations_of(host), ".db"))
            .chain(
                config
                    .presence_of(host)
                    .filter(|_| presence)
                    .map(|dir| (dir, ".lock")),
            )
            .map(|(dir, suffix)| {
                let canonical = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
                ([dir, canonical], suffix)
            })
            .collect();
    let mut sessions = Vec::new();
    for file in table.opened_files(pid) {
        let Some(name) = file.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(parent) = file.path.parent() else {
            continue;
        };
        let Some(sid) = folders
            .iter()
            .filter(|(roots, _)| roots.iter().any(|root| same_path(PLATFORM, parent, root)))
            .find_map(|(_, suffix)| name.strip_suffix(suffix))
            .filter(|s| is_uuid(s))
        else {
            continue;
        };
        if file.birth_ns.is_some() && file.birth_ns == file_birth_ns(&file.path) {
            sessions.push(sid.to_owned());
        }
    }
    if !same() {
        return Vec::new();
    }
    sessions.sort();
    sessions.dedup();
    sessions
}

/// The Antigravity `language_server` that invoked the managed command hook
/// process `pid` for `event` (`start`, `pre`, `post` or `stop`).
///
/// On macOS and Linux the managed hook uses `exec`, so `sh` replaces itself
/// with the helper and `language_server` is its direct parent. Allowing a
/// shell parent there would let a `run_command` pipeline invoke the helper
/// and forge another conversation's hook payload.
///
/// Windows has no `exec`: `cmd` stays the helper's parent. That `cmd` must
/// be the system's, a direct child of `language_server`, and started with
/// exactly the command line Antigravity gives this event's managed hook
/// (`cmd /s /c "<command>"`). `run_command` starts its shells as
/// `cmd /d /v:off /c %_AGY_CMD%` or PowerShell, so a tool command, and any
/// `cmd` it starts, has another command line or another parent.
pub fn hook_runtime(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    event: &str,
) -> Option<ProcessInfo> {
    hook_runtime_on(PLATFORM, config, table, pid, uid, event)
}

pub(crate) fn hook_runtime_on(
    platform: Platform,
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    event: &str,
) -> Option<ProcessInfo> {
    let hook = table
        .process(pid)
        .filter(|p| p.uid == uid && !table.zombie(p.pid))?;
    let rt = if platform == Platform::Windows {
        let command = super::settings::installed_command(config, event)?;
        let shell = windows_hook_shell(table, hook.parent, uid, &command)?;
        let rt = runtime_on(platform, table, shell.parent, uid)?;
        (table.process(shell.pid) == Some(shell)).then_some(rt)?
    } else {
        runtime_on(platform, table, hook.parent, uid)?
    };
    (table.process(pid) == Some(hook)).then_some(rt)
}

/// The system `cmd.exe`, in the Windows folder the system reports rather
/// than the one `SystemRoot` names, which any process environment can set.
/// Off Windows (in tests) the folder is `C:\Windows`. None when the system
/// does not say, so no shell passes.
pub(crate) fn windows_cmd() -> Option<PathBuf> {
    windows_folder().map(|folder| PathBuf::from(format!("{folder}\\System32\\cmd.exe")))
}

/// The system's Windows PowerShell, in the same folder as `windows_cmd`.
pub(crate) fn windows_powershell() -> Option<PathBuf> {
    windows_folder().map(|folder| {
        PathBuf::from(format!(
            "{folder}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"
        ))
    })
}

#[cfg(windows)]
fn windows_folder() -> Option<String> {
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut buffer = [0u16; 260];
    // SAFETY: the buffer is writable for its stated length in UTF-16 units.
    let length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    let length = usize::try_from(length)
        .ok()
        .filter(|n| *n > 0 && *n < buffer.len())?;
    Some(String::from_utf16_lossy(&buffer[..length]))
}

#[cfg(not(windows))]
fn windows_folder() -> Option<String> {
    Some(r"C:\Windows".to_string())
}

/// The `cmd` Antigravity started for the managed hook `command`.
fn windows_hook_shell(
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    command: &str,
) -> Option<ProcessInfo> {
    let shell = table
        .process(pid)
        .filter(|p| p.uid == uid && !table.zombie(p.pid))?;
    let exe = table.executable(pid)?;
    if !windows_cmd().is_some_and(|cmd| same_path(Platform::Windows, &exe, &cmd)) {
        return None;
    }
    let line = table.command_line(pid);
    let expected = windows_argv(&format!("cmd /s /c \"{command}\""));
    (line.environment.is_some()
        && line.arguments == expected
        && line.var(TOOL_COMMAND_VAR).is_none()
        && line.var("ANTIGRAVITY_SOURCE_METADATA").is_none())
    .then_some(shell)
}

/// A Windows command line split as `CommandLineToArgvW` splits it, which is
/// how the process table reads another process's arguments. The program
/// name ends at the next quote if it starts with one, else at whitespace;
/// the rest follow the documented backslash and quote rules, including a
/// tripled quote inside a quoted argument.
pub(crate) fn windows_argv(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut args = Vec::new();
    let mut i = 0;
    let mut program = String::new();
    if chars.first() == Some(&'"') {
        i = 1;
        while i < chars.len() && chars[i] != '"' {
            program.push(chars[i]);
            i += 1;
        }
        i += 1;
    } else {
        while i < chars.len() && chars[i] != ' ' && chars[i] != '\t' {
            program.push(chars[i]);
            i += 1;
        }
    }
    args.push(program);
    while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    if i >= chars.len() {
        return args;
    }
    let mut current = String::new();
    let mut quotes = 0u32;
    let mut backslashes = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if (c == ' ' || c == '\t') && quotes == 0 {
            args.push(std::mem::take(&mut current));
            backslashes = 0;
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if i >= chars.len() {
                return args;
            }
            continue;
        }
        if c == '\\' {
            current.push('\\');
            backslashes += 1;
            i += 1;
            continue;
        }
        if c == '"' {
            if backslashes % 2 == 0 {
                for _ in 0..backslashes / 2 {
                    current.pop();
                }
                quotes += 1;
            } else {
                for _ in 0..backslashes / 2 + 1 {
                    current.pop();
                }
                current.push('"');
            }
            i += 1;
            backslashes = 0;
            while i < chars.len() && chars[i] == '"' {
                quotes += 1;
                if quotes == 3 {
                    current.push('"');
                    quotes = 0;
                }
                i += 1;
            }
            if quotes == 2 {
                quotes = 0;
            }
            continue;
        }
        current.push(c);
        backslashes = 0;
        i += 1;
    }
    args.push(current);
    args
}

/// Confirm the hook process environment and working directory match an
/// Antigravity `hooks.json` invocation rather than an agent `run_command` tool
/// invocation:
/// - the helper's environment must be readable (it is not an Apple SIP binary)
/// - on macOS and Linux, the helper must not be attached to a terminal
///   (`run_command` runs in a PTY whereas `hooks.json` invokes commands
///   non-interactively). Windows cannot tell a console from a pipe from
///   outside; its `cmd` parent's command line is checked instead.
/// - `ANTIGRAVITY_SOURCE_METADATA` (set on `run_command` tool shells) and
///   `_AGY_CMD` (Windows `run_command`'s command) must be absent
/// - if `ANTIGRAVITY_CONVERSATION_ID` is present, it must match `sid`
/// - the hook's working directory must be `config.config_dir` (`hooks.json`
///   always executes with CWD set to the directory containing `hooks.json`)
pub fn hook_environment_ok(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    pid: i32,
    sid: &str,
) -> bool {
    hook_environment_ok_on(PLATFORM, config, table, pid, sid)
}

pub(crate) fn hook_environment_ok_on(
    platform: Platform,
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    pid: i32,
    sid: &str,
) -> bool {
    if !table.environment_readable(pid) {
        return false;
    }
    if platform != Platform::Windows {
        if table.has_terminal(pid) {
            return false;
        }
        // Also reject if any open descriptor (e.g. stdout/stderr after
        // redirecting stdin) is still attached to a TTY device.
        if table.open_files(pid).iter().any(|path| {
            let s = path.to_string_lossy();
            s.starts_with("/dev/tty") || s.starts_with("/dev/pts/")
        }) {
            return false;
        }
    }
    if table
        .environment_var(pid, "ANTIGRAVITY_SOURCE_METADATA")
        .is_some()
        || table.environment_var(pid, TOOL_COMMAND_VAR).is_some()
    {
        return false;
    }
    if let Some(tagged) = table.environment_var(pid, "ANTIGRAVITY_CONVERSATION_ID") {
        if tagged.trim() != sid {
            return false;
        }
    }
    let Some(cwd) = table.cwd(pid) else {
        return false;
    };
    let expected =
        std::fs::canonicalize(&config.config_dir).unwrap_or_else(|_| config.config_dir.clone());
    let actual = std::fs::canonicalize(&cwd).unwrap_or(cwd);
    same_path(platform, &actual, &expected)
}

pub fn hook_holds(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    sid: &str,
    event: &str,
) -> bool {
    let Some(rt) = hook_runtime(config, table, pid, uid, event) else {
        return false;
    };
    hook_environment_ok(config, table, pid, sid)
        && held(config, table, rt.pid, uid).iter().any(|id| id == sid)
        && table.process(rt.pid) == Some(rt)
}
