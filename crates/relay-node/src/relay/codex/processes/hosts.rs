//! Host classification and executable lookup for live Codex processes.

use super::{collect_pid_sessions, openidea, CodexProcessSession, Trust};
use crate::relay::codex::CodexConfig;
use crate::relay::process::{is_codex_tui, CodexRuntimeProof, ProcessTable};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Whether `pid` is a trusted Codex that runs queued messages for the
/// threads it holds: the TUI, a Conductor or Paseo session's app-server, an
/// Orca native Chat's app-server (macOS and Windows), or the Codex desktop
/// app's own app-server. OpenIDEA needs a specific writer and profile,
/// so a PID alone cannot qualify it.
pub fn drains_queue(table: &dyn ProcessTable, uid: u32, pid: i32) -> bool {
    is_terminal_codex(table, pid)
        || is_conductor_codex(table, uid, pid)
        || is_paseo_codex(table, uid, pid)
        || (cfg!(target_os = "macos") && is_orca_codex(table, uid, pid))
        || (cfg!(windows)
            && windows_local_app_data()
                .is_some_and(|local| is_windows_orca_codex(table, uid, pid, &local)))
        || is_codex_app_codex(table, uid, pid)
}

/// A session can also be a caller or a legacy resume. Neither is a
/// substitute for the target thread's writer lock in an OpenIDEA task.
pub(in crate::relay::codex) fn session_drains_queue(
    table: &dyn ProcessTable,
    uid: u32,
    session: &CodexProcessSession,
    config: Option<&CodexConfig>,
) -> bool {
    drains_queue(table, uid, session.pid) || openidea::writer(table, uid, session, config).is_some()
}

/// A runtime proof binds a rollout to its writer. An alternate home's
/// OpenIDEA task must also be draining that home's SQLite queue.
pub(crate) fn runtime_drains_queue(
    table: &dyn ProcessTable,
    uid: u32,
    proof: &CodexRuntimeProof,
    config: &CodexConfig,
) -> bool {
    let pid = proof.process_id();
    drains_queue(table, uid, pid)
        || openidea::server(table, uid, pid)
            .is_some_and(|server| server.holds(table, config, proof.thread()))
}

/// `process_sessions` among this user's trusted Codex processes alone. A
/// caller that keeps only such a process (`drains_queue` and every host
/// check here need one) loses nothing, and its walk does not read the
/// environment of everything else this user runs.
pub(super) fn codex_sessions(
    table: &dyn ProcessTable,
    uid: u32,
    threads: &BTreeSet<String>,
) -> Vec<CodexProcessSession> {
    let mut trust = Trust::default();
    let mut found = Vec::new();
    for pid in table.all_pids() {
        let codex = table.process(pid).is_some_and(|p| p.uid == uid)
            && table
                .executable(pid)
                .is_some_and(|exe| trust.trusted(table, &exe));
        if codex {
            collect_pid_sessions(table, uid, pid, threads, None, &mut trust, &mut found);
        }
    }
    found
}

/// The helper Orca's native Chat starts its Codex under on macOS.
pub(super) const ORCA_PROVIDER_EXEC: &str =
    "/Applications/Orca.app/Contents/MacOS/orca-provider-exec";

/// Whether `pid` is the trusted Codex app-server an Orca native Chat runs on
/// macOS: a stdio `app-server` of this user's, started directly by this
/// user's `orca-provider-exec` helper in `/Applications/Orca.app`. Like
/// Conductor's, it runs a chat's queued messages once the chat is idle (Orca
/// 1.4.310). Orca's terminal tabs run the TUI instead (`is_terminal_codex`).
/// This is liveness for queue delivery only: it never authorizes a caller.
/// Only `drains_queue` on macOS consults it.
pub(super) fn is_orca_codex(table: &dyn ProcessTable, uid: u32, pid: i32) -> bool {
    is_orca_chat_codex(table, uid, pid, |parent| {
        parent == Path::new(ORCA_PROVIDER_EXEC)
    })
}

/// Whether `pid` is the trusted Codex app-server an Orca native Chat runs on
/// Windows: a stdio `app-server` of this user's, started directly by this
/// user's Orca daemon host (`is_windows_orca_daemon_host`). Orca 1.4.310
/// runs each native chat's Codex under that daemon rather than a helper,
/// and it runs a chat's queued messages once the chat is idle. This is
/// liveness for queue delivery only: it never authorizes a caller. Only
/// `drains_queue` on Windows consults it.
pub(super) fn is_windows_orca_codex(
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    local_app_data: &Path,
) -> bool {
    is_orca_chat_codex(table, uid, pid, |parent| {
        is_windows_orca_daemon_host(parent, local_app_data)
    })
}

/// The checks Orca's native Chat Codex passes on every platform: this user's
/// trusted Codex stdio `app-server`, whose direct parent is this user's and
/// runs an executable `trusted_parent` accepts, with both processes the same
/// ones once the slow checks are done.
fn is_orca_chat_codex(
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    trusted_parent: impl Fn(&Path) -> bool,
) -> bool {
    let Some(child) = table.process(pid).filter(|p| p.uid == uid && p.parent > 1) else {
        return false;
    };
    let Some(parent) = table.process(child.parent).filter(|p| p.uid == uid) else {
        return false;
    };
    table
        .executable(child.parent)
        .is_some_and(|exe| trusted_parent(&exe))
        && is_stdio_app_server(&table.arguments(pid))
        && table
            .executable(pid)
            .is_some_and(|exe| table.is_trusted_codex(&exe))
        // Neither process was replaced while the slow checks ran, judged by
        // the live table rather than a discovery snapshot's cached view.
        && {
            let fresh = table.uncached().unwrap_or(table);
            fresh.process(child.parent) == Some(parent) && fresh.process(pid) == Some(child)
        }
}

/// This user's `%LOCALAPPDATA%`, where Orca keeps its daemon host on
/// Windows; none when unset or not an absolute path.
pub(super) fn windows_local_app_data() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn is_hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_orca_version(text: &str) -> bool {
    let (release, prerelease) = match text.split_once('-') {
        Some((release, prerelease)) => (release, Some(prerelease)),
        None => (text, None),
    };
    let parts: Vec<&str> = release.split('.').collect();
    (3..=4).contains(&parts.len())
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        && prerelease.is_none_or(|prerelease| {
            !prerelease.is_empty()
                && prerelease
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.')
        })
}

/// Whether the Windows path `executable` is the Orca daemon host Orca
/// installs for this user, compared as Windows compares paths:
/// `<local_app_data>\Orca\daemon-host-profiles\<profile>\<version>\build-<id>\Orca.exe`,
/// where `<profile>` is the 16 hex digits Orca derives from its user data
/// folder, `<version>` the app version, and `<id>` the 12 random hex digits
/// of that build. Orca copies its own signed app there and runs native chats
/// under it. Any other folder (the temp folder, another user's profile, a
/// `..` step or a name of another shape) is not the daemon host.
pub(super) fn is_windows_orca_daemon_host(executable: &Path, local_app_data: &Path) -> bool {
    use crate::relay::antigravity::proof::windows_key;
    let root = windows_key(local_app_data);
    let key = windows_key(executable);
    // An absolute Windows root, judged as Windows judges it on every
    // platform (`Path::is_absolute` rejects `C:\` elsewhere), before
    // `windows_key` trims a drive root's separator: a drive (`c:\`), a UNC
    // share (`\\server\share`) or a verbatim path (`\\?\c:\`).
    let raw = local_app_data.to_string_lossy().replace('/', "\\");
    let root_is_absolute = match raw.as_bytes() {
        [drive, b':', b'\\', ..] => drive.is_ascii_alphabetic(),
        [b'\\', b'\\', ..] => true,
        _ => false,
    };
    if root.is_empty() || !root_is_absolute {
        return false;
    }
    let Some(rest) = key
        .strip_prefix(&root)
        .and_then(|rest| rest.strip_prefix(r"\orca\daemon-host-profiles\"))
    else {
        return false;
    };
    match rest.split('\\').collect::<Vec<_>>()[..] {
        [profile, release, build, "orca.exe"] => {
            is_hex(profile, 16)
                && is_orca_version(release)
                && build
                    .strip_prefix("build-")
                    .is_some_and(|id| is_hex(id, 12))
        }
        _ => false,
    }
}

/// Whether `pid` is the Codex desktop app's own app-server (the ChatGPT
/// desktop app, `com.openai.codex`): a trusted Codex `app-server` over stdio
/// whose parent runs from the same app bundle as its executable. It holds
/// every chat the app has open and, like Conductor's, runs a chat's queued
/// messages as soon as the chat is idle, which the app shows as a turn
/// (verified with the ChatGPT app 26.1120 and its Codex 0.171, and the
/// Windows Codex app 26.1212). The app no longer runs the window router
/// (`ipc`), so the queue is the route into its chats. On Windows, only the
/// Codex MSIX package's own app-server and parent are recognised in the
/// system-protected default install folder.
pub fn is_codex_app_codex(table: &dyn ProcessTable, uid: u32, pid: i32) -> bool {
    let Some(process) = table.process(pid).filter(|p| p.uid == uid) else {
        return false;
    };
    let Some(executable) = table.executable(pid) else {
        return false;
    };
    // OpenIDEA can ship a trusted Codex inside its own bundle. Its task
    // still needs the profile check and writer revalidation after probing.
    let bundle = outer_app_bundle(&executable).filter(|_| {
        !executable
            .components()
            .any(|part| part.as_os_str() == "OpenIDEA.app")
    });
    let windows_package = windows_codex_app_package(&executable);
    if bundle.is_none() && windows_package.is_none() {
        return false;
    }
    if !is_stdio_app_server(&table.arguments(pid)) || !table.is_trusted_codex(&executable) {
        return false;
    }
    table
        .process(process.parent)
        .filter(|parent| parent.uid == uid && process.parent > 1)
        .and_then(|_| table.executable(process.parent))
        .is_some_and(|parent| {
            bundle
                .as_ref()
                .is_some_and(|bundle| outer_app_bundle(&parent).as_ref() == Some(bundle))
                || windows_package.as_ref().is_some_and(|package| {
                    parent
                        .to_string_lossy()
                        .replace('\\', "/")
                        .to_ascii_lowercase()
                        == format!("{package}/app/chatgpt.exe")
                })
        })
        && table.process(pid) == Some(process)
}

/// The executable of the Codex desktop app's app-server that holds
/// `thread` (`is_codex_app_codex`): the `codex` to queue that thread's
/// messages with, the same build as the one draining them.
pub fn codex_app_executable(table: &dyn ProcessTable, uid: u32, thread: &str) -> Option<PathBuf> {
    let thread = thread.to_lowercase();
    if !crate::relay::store::is_uuid(&thread) {
        return None;
    }
    let sessions = codex_sessions(table, uid, &BTreeSet::from([thread]));
    host_executable(table, uid, &sessions, is_codex_app_codex)
}

/// Whether `arguments` start a Codex `app-server` that talks over stdio:
/// no `--listen` address other than `stdio://`, and not its `proxy` or
/// `daemon` commands.
pub(in crate::relay::codex) fn is_stdio_app_server(arguments: &[String]) -> bool {
    let Some(at) = arguments.iter().position(|a| a == "app-server") else {
        return false;
    };
    if arguments
        .get(at + 1)
        .is_some_and(|next| next == "proxy" || next == "daemon")
    {
        return false;
    }
    arguments
        .iter()
        .enumerate()
        .filter_map(|(at, argument)| match argument.strip_prefix("--listen=") {
            Some(address) => Some(Some(address)),
            None if argument == "--listen" => Some(arguments.get(at + 1).map(String::as_str)),
            None => None,
        })
        .all(|address| address == Some("stdio://"))
}

/// The outermost macOS app bundle `path` lies in: the path up to its first
/// component ending in `.app`.
pub(super) fn outer_app_bundle(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut bundle = PathBuf::new();
    for component in path.components() {
        bundle.push(component);
        if let std::path::Component::Normal(name) = component {
            if name.to_str().is_some_and(|name| name.ends_with(".app")) {
                return (bundle != path).then_some(bundle);
            }
        }
    }
    None
}

/// The default protected MSIX folder containing the Windows Codex app's own
/// app-server. A package-shaped path on another drive is not proof that
/// Windows installed it there, so other volumes fail closed until their
/// package identity can be verified. Both relative executable paths match.
pub(super) fn windows_codex_app_package(executable: &Path) -> Option<String> {
    let path = executable
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let (drive, rest) = path.split_once(":/program files/windowsapps/")?;
    if drive != "c" {
        return None;
    }
    let (package, relative) = rest.split_once('/')?;
    if !package.starts_with("openai.codex_")
        || !package.ends_with("__2p2nqsd0c76g0")
        || relative != "app/resources/codex.exe"
    {
        return None;
    }
    Some(format!("{drive}:/program files/windowsapps/{package}"))
}

/// A trusted Codex app-server owned by Paseo. Paseo keeps one such server
/// per active agent, and it consumes queued turns for the writer lock it
/// holds just as Conductor's per-session app-server does.
pub fn is_paseo_codex(table: &dyn ProcessTable, uid: u32, pid: i32) -> bool {
    let Some(process) = table.process(pid).filter(|p| p.uid == uid) else {
        return false;
    };
    table
        .executable(pid)
        .is_some_and(|exe| table.is_trusted_codex(&exe))
        && table.arguments(pid).iter().any(|a| a == "app-server")
        && crate::relay::paseo::under_daemon(table, uid, pid)
        && table.process(pid) == Some(process)
}

/// Threads hosted by Paseo among a shared `process_sessions` scan. A
/// non-authorizing entry is a writer lock found only after that process's
/// Codex executable was trusted, so this classification does not repeat the
/// slow executable and signature checks for every thread.
pub fn paseo_threads(
    table: &dyn ProcessTable,
    uid: u32,
    sessions: &[CodexProcessSession],
) -> BTreeSet<String> {
    sessions
        .iter()
        .filter(|session| {
            !session.authorizes_callers
                && table
                    .process(session.pid)
                    .is_some_and(|process| process.uid == uid && process.start == session.start)
                && table
                    .arguments(session.pid)
                    .iter()
                    .any(|argument| argument == "app-server")
                && crate::relay::paseo::under_daemon(table, uid, session.pid)
        })
        .map(|session| session.thread.clone())
        .collect()
}

/// The executable of the Conductor Codex app-server that holds `thread`,
/// already verified as a trusted Codex: the `codex` to queue that thread's
/// messages with. Conductor bundles its own Codex, which may be the only one
/// installed, and that app-server is the one that drains the queue.
pub fn conductor_executable(table: &dyn ProcessTable, uid: u32, thread: &str) -> Option<PathBuf> {
    let thread = thread.to_lowercase();
    if !crate::relay::store::is_uuid(&thread) {
        return None;
    }
    let sessions = codex_sessions(table, uid, &BTreeSet::from([thread]));
    host_executable(table, uid, &sessions, is_conductor_codex)
}

/// Whether `pid` is the trusted Codex app-server Conductor runs for one of
/// its sessions: started over stdio by this user's Conductor sidecar, it
/// holds that session's thread and, once a turn ends, runs the thread's
/// queued messages as the TUI does. Conductor shows them in its chat.
pub fn is_conductor_codex(table: &dyn ProcessTable, uid: u32, pid: i32) -> bool {
    let Some(process) = table.process(pid).filter(|p| p.uid == uid) else {
        return false;
    };
    let trusted = table
        .executable(pid)
        .is_some_and(|exe| table.is_trusted_codex(&exe));
    if !trusted || !table.arguments(pid).iter().any(|a| a == "app-server") {
        return false;
    }
    crate::relay::conductor::is_sidecar(table, uid, process.parent)
        && table.process(pid) == Some(process)
}

/// Whether `pid` is a trusted Codex running interactively: the TUI that
/// takes turns and drains `codex queue`, not its app-server, `exec` or
/// `queue` commands, and not a command running below it.
pub fn is_terminal_codex(table: &dyn ProcessTable, pid: i32) -> bool {
    table
        .executable(pid)
        .is_some_and(|exe| table.is_trusted_codex(&exe))
        && is_codex_tui(table, pid)
}

/// Whether `pid` is the Codex app-server daemon `codex app-server proxy`
/// reaches: one listening on the default control socket (`unix://`, no
/// path). An app-server on its own socket path, or over stdio (the Codex
/// app's own, Conductor's, Paseo's), is not asked.
pub fn is_proxied_app_server(table: &dyn ProcessTable, pid: i32) -> bool {
    let arguments = table.arguments(pid);
    arguments.iter().any(|a| a == "app-server")
        && arguments
            .iter()
            .enumerate()
            .filter_map(|(at, argument)| match argument.strip_prefix("--listen=") {
                Some(address) => Some(address),
                None if argument == "--listen" => arguments.get(at + 1).map(String::as_str),
                None => None,
            })
            .any(|address| address == "unix://")
}

/// The executable of a trusted live Codex of this user to run `app-server
/// proxy` with: the app-server daemon's own when it runs (its native
/// binary speaks its proxy protocol), else any. `None` when no Codex runs,
/// and so no app-server hosts a thread.
pub fn running_executable(table: &dyn ProcessTable, uid: u32) -> Option<PathBuf> {
    let mut trust = Trust::default();
    let mut first = None;
    for pid in table.all_pids() {
        if table.process(pid).filter(|p| p.uid == uid).is_none() {
            continue;
        }
        let Some(executable) = table.executable(pid) else {
            continue;
        };
        if !trust.trusted(table, &executable) {
            continue;
        }
        if table.arguments(pid).iter().any(|a| a == "app-server") {
            return Some(executable);
        }
        first.get_or_insert(executable);
    }
    first
}

/// The executable of a trusted live app-server daemon of this user, when one
/// is running: one `app-server proxy` reaches (`--listen unix://`). A
/// terminal Codex is not one: its binary may be an older command-line
/// install that cannot speak the managed daemon's protocol. Nor is a stdio
/// or custom-socket app-server, which the proxy cannot reach.
pub fn running_app_server_executable(table: &dyn ProcessTable, uid: u32) -> Option<PathBuf> {
    let mut trust = Trust::default();
    for pid in table.all_pids() {
        if table.process(pid).filter(|p| p.uid == uid).is_none() {
            continue;
        }
        let Some(executable) = table.executable(pid) else {
            continue;
        };
        if trust.trusted(table, &executable) && is_proxied_app_server(table, pid) {
            return Some(executable);
        }
    }
    None
}

/// The home a Codex process runs in: its `CODEX_HOME`, else `implicit`
/// (`~/.codex`). `None` when its environment cannot be read.
fn process_home(table: &dyn ProcessTable, pid: i32, implicit: &Path) -> Option<PathBuf> {
    if !table.environment_readable(pid) {
        return None;
    }
    Some(
        table
            .environment_var(pid, "CODEX_HOME")
            // As Codex reads it: untrimmed, empty meaning unset.
            .filter(|home| !home.is_empty())
            .map_or_else(|| implicit.to_path_buf(), PathBuf::from),
    )
}

/// The trusted app-server daemons of this user `app-server proxy` reaches,
/// with the home each runs in (`None`: environment unreadable).
fn proxied_app_servers(
    table: &dyn ProcessTable,
    uid: u32,
    implicit: &Path,
) -> Vec<(i32, PathBuf, Option<PathBuf>)> {
    let mut trust = Trust::default();
    let mut found = Vec::new();
    for pid in table.all_pids() {
        if table.process(pid).filter(|p| p.uid == uid).is_none() {
            continue;
        }
        let Some(executable) = table.executable(pid) else {
            continue;
        };
        if trust.trusted(table, &executable) && is_proxied_app_server(table, pid) {
            found.push((pid, executable, process_home(table, pid, implicit)));
        }
    }
    found
}

/// The executable of the app-server daemon running in `home`, read from
/// its environment (`CODEX_HOME`, else `implicit`): the one whose control
/// socket `app-server proxy` reaches for that home. Another home's daemon
/// may be another version, so it is not used.
pub fn running_app_server_in(
    table: &dyn ProcessTable,
    uid: u32,
    home: &Path,
    implicit: &Path,
) -> Option<PathBuf> {
    proxied_app_servers(table, uid, implicit)
        .into_iter()
        .find(|(_, _, served)| {
            served
                .as_deref()
                .is_some_and(|served| crate::relay::local::same_codex_home(served, home))
        })
        .map(|(_, executable, _)| executable)
}

/// Why a spawn that chose the login in `home` must not run on an app-server
/// daemon already up there: one whose environment carries a login override
/// (`OPENAI_API_KEY`, `CODEX_API_KEY`, `CODEX_ACCESS_TOKEN`) would run the
/// thread on that key instead, and one whose environment cannot be read may
/// be such a daemon. `None` when no daemon runs there, or every one is clean.
pub fn app_server_login_problem(
    table: &dyn ProcessTable,
    uid: u32,
    home: &Path,
    implicit: &Path,
) -> Option<String> {
    for (pid, _, served) in proxied_app_servers(table, uid, implicit) {
        let Some(served) = served else {
            return Some(format!(
                "a Codex app-server is running whose environment Agent Relay cannot read, so it cannot tell whether it uses the login in {}. Stop Codex's app-server daemon (codex app-server daemon stop), then retry.",
                home.display()
            ));
        };
        if !crate::relay::local::same_codex_home(&served, home) {
            continue;
        }
        let overrides: Vec<&str> = crate::relay::codex::runner::LOGIN_OVERRIDES
            .iter()
            .copied()
            .filter(|key| {
                table
                    .environment_var(pid, key)
                    .is_some_and(|value| !value.trim().is_empty())
            })
            .collect();
        if !overrides.is_empty() {
            return Some(format!(
                "the Codex app-server already running in {} was started with {} set, so the thread would not use that login. Stop Codex's app-server daemon (codex app-server daemon stop), then retry.",
                home.display(),
                overrides.join(", ")
            ));
        }
    }
    None
}

fn host_executable(
    table: &dyn ProcessTable,
    uid: u32,
    sessions: &[CodexProcessSession],
    matches: fn(&dyn ProcessTable, u32, i32) -> bool,
) -> Option<PathBuf> {
    sessions
        .iter()
        .filter(|s| !s.authorizes_callers)
        .find(|s| matches(table, uid, s.pid))
        .and_then(|s| table.executable(s.pid))
}

pub(in crate::relay::codex) enum QueueHost {
    Bundled(PathBuf),
    OpenIdea(openidea::Server),
}

/// One trusted-Codex scan for every queue host, in priority order.
/// Never inspect unrelated processes' environments looking for an IDE.
pub(in crate::relay::codex) fn queue_host(
    table: &dyn ProcessTable,
    uid: u32,
    thread: &str,
    config: &CodexConfig,
) -> Option<QueueHost> {
    let sessions = codex_sessions(table, uid, &BTreeSet::from([thread.to_lowercase()]));
    host_executable(table, uid, &sessions, is_conductor_codex)
        .or_else(|| host_executable(table, uid, &sessions, is_codex_app_codex))
        .map(QueueHost::Bundled)
        .or_else(|| {
            sessions.iter().find_map(|session| {
                openidea::writer(table, uid, session, Some(config)).map(QueueHost::OpenIdea)
            })
        })
}
