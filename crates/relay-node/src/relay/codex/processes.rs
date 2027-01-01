//! Codex threads as live processes on this computer.
//!
//! A thread is backed by a process when a trusted Codex owned by this user
//! holds its writer lock or runs `resume <thread>`, or when a command below
//! one carries a `CODEX_THREAD_ID` that Codex vouches for
//! (`process::codex_caller_thread`). A writer lock is liveness only: a
//! shared app-server may hold several; a claimed thread still needs its lock.

use crate::relay::process::{
    codex_caller_thread, codex_locked_threads, codex_process_vouches_for_reader,
    codex_process_vouches_for_thread, resume_argument, scan_codex_locked_threads, ProcessTable,
};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

mod hosts;
mod openidea;
pub(super) use hosts::is_stdio_app_server;
pub(crate) use hosts::openidea_runtime_writer;
pub use hosts::{
    app_server_login_problem, codex_app_executable, conductor_executable, drains_queue,
    is_codex_app_codex, is_conductor_codex, is_paseo_codex, is_proxied_app_server,
    is_terminal_codex, paseo_threads, running_app_server_executable, running_app_server_in,
    running_executable,
};
#[cfg(test)]
use hosts::{
    is_orca_codex, is_windows_orca_codex, is_windows_orca_daemon_host, outer_app_bundle,
    windows_codex_app_package, windows_local_app_data, ORCA_PROVIDER_EXEC,
};
pub(super) use hosts::{queue_host, session_drains_queue, QueueHost};
#[cfg(test)]
pub(crate) use openidea::tests::app as openidea_app;

#[cfg(any(windows, test))]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
const POINTER_READER_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);
#[cfg(windows)]
static POINTER_READER_ACTIVE: AtomicBool = AtomicBool::new(false);

/// A live process backing a Codex thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexProcessSession {
    pub thread: String,
    pub pid: i32,
    pub start: u64,
    /// Whether the process identifies a relay-send caller as this thread;
    /// false for a writer lock, which only shows the thread is live.
    pub authorizes_callers: bool,
}

/// Trust verdicts for one pass: signature checks are slow and every Codex
/// process normally runs the same executable.
#[derive(Default)]
pub(super) struct Trust(HashMap<PathBuf, bool>);

impl Trust {
    pub(super) fn trusted(&mut self, table: &dyn ProcessTable, executable: &Path) -> bool {
        if let Some(known) = self.0.get(executable) {
            return *known;
        }
        let trusted = table.is_trusted_codex(executable);
        self.0.insert(executable.to_path_buf(), trusted);
        trusted
    }
}

/// The live processes backing any of `threads` (lowercase thread ids).
pub fn process_sessions(
    table: &dyn ProcessTable,
    uid: u32,
    threads: &BTreeSet<String>,
) -> Vec<CodexProcessSession> {
    scan_sessions(table, uid, threads, None)
}

/// Status and focus need the writer in the selected home. A child tag or a
/// matching thread ID from another store cannot establish that relationship.
pub(crate) fn sessions_in_homes(
    table: &dyn ProcessTable,
    uid: u32,
    homes: &HashMap<String, super::CodexConfig>,
) -> Vec<CodexProcessSession> {
    scan_sessions(table, uid, &homes.keys().cloned().collect(), Some(homes))
}

/// Those of `threads` (lowercase ids) that no process holds, or none when
/// this pass cannot show it: some Codex of this user could not be read, or
/// may hold a thread it does not name. Not finding a thread is no proof.
pub(crate) fn unheld_threads(
    table: &dyn ProcessTable,
    uid: u32,
    threads: &BTreeSet<String>,
) -> BTreeSet<String> {
    let pids = table.all_pids();
    let mut trust = Trust::default();
    if pids.is_empty()
        || pids
            .into_iter()
            .any(|pid| may_hold_unseen_thread(table, uid, pid, &mut trust))
    {
        return BTreeSet::new();
    }
    let held: BTreeSet<_> = process_sessions(table, uid, threads)
        .into_iter()
        .map(|session| session.thread)
        .collect();
    threads.difference(&held).cloned().collect()
}

/// Whether `pid` may be a Codex with a thread open that its locks do not
/// show. A server without locks has no thread loaded, and the Codex app keeps
/// some open all day. Any other Codex without one may be too old to hold
/// locks, or have no thread yet; the two look the same.
fn may_hold_unseen_thread(table: &dyn ProcessTable, uid: u32, pid: i32, trust: &mut Trust) -> bool {
    if table.process(pid).is_none_or(|process| process.uid != uid) || table.zombie(pid) {
        return false;
    }
    let named_codex = |path: &Path| {
        path.file_stem()
            .is_some_and(|name| name.eq_ignore_ascii_case("codex"))
    };
    let Some(executable) = table.executable(pid) else {
        // With neither to go by, it could be anything.
        let arguments = table.arguments(pid);
        return arguments
            .first()
            .is_none_or(|program| named_codex(Path::new(program)));
    };
    if !trust.trusted(table, &executable) {
        return named_codex(&executable);
    }
    match scan_codex_locked_threads(table, pid) {
        Err(_) => true,
        Ok(locked) => {
            locked.is_empty()
                && !table.arguments(pid).iter().any(|argument| {
                    matches!(
                        argument.as_str(),
                        "app-server" | "exec-server" | "mcp-server"
                    )
                })
        }
    }
}

fn scan_sessions(
    table: &dyn ProcessTable,
    uid: u32,
    threads: &BTreeSet<String>,
    homes: Option<&HashMap<String, super::CodexConfig>>,
) -> Vec<CodexProcessSession> {
    let mut found = Vec::new();
    if threads.is_empty() {
        return found;
    }
    let mut trust = Trust::default();
    for pid in table.all_pids() {
        collect_pid_sessions(table, uid, pid, threads, homes, &mut trust, &mut found);
    }
    found
}

fn collect_pid_sessions(
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    threads: &BTreeSet<String>,
    homes: Option<&HashMap<String, super::CodexConfig>>,
    trust: &mut Trust,
    found: &mut Vec<CodexProcessSession>,
) {
    let Some(process) = table.process(pid).filter(|p| p.uid == uid) else {
        return;
    };
    // An OpenIDEA server can have an authorized thread in its environment
    // while holding several locks. Keep the evidence separate. An ordinary
    // caller still takes the fast path and never gets a second argv grant.
    let caller = homes
        .is_none()
        .then(|| caller_session(table, uid, pid, process.start, threads))
        .flatten();
    let authorized = caller.is_some();
    if let Some(session) = caller {
        found.push(session);
    }
    let Some(executable) = table.executable(pid) else {
        return;
    };
    if !trust.trusted(table, &executable)
        || (authorized && openidea::server(table, uid, pid).is_none())
    {
        return;
    }
    let Ok(files) = table.scan_open_files(pid) else {
        return;
    };
    let (locked, outside) = partition_locks(&files, homes);
    for thread in locked.intersection(threads) {
        if !outside.contains(thread) {
            found.push(CodexProcessSession {
                thread: thread.to_string(),
                pid,
                start: process.start,
                authorizes_callers: false,
            });
        }
    }
    // Never let an argv match override a writer in another home.
    if authorized || (homes.is_some() && !locked.is_empty()) {
        return;
    }
    if let Some(session) = resumed_session(table, pid, process.start, threads, homes, &locked) {
        found.push(session);
    }
}

fn caller_session(
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    start: u64,
    threads: &BTreeSet<String>,
) -> Option<CodexProcessSession> {
    let thread = table
        .environment_var(pid, "CODEX_THREAD_ID")?
        .to_lowercase();
    if !threads.contains(&thread) {
        return None;
    }
    (codex_caller_thread(table, pid, uid).as_deref() == Some(thread.as_str())).then_some(
        CodexProcessSession {
            thread,
            pid,
            start,
            authorizes_callers: true,
        },
    )
}

fn partition_locks(
    files: &[PathBuf],
    homes: Option<&HashMap<String, super::CodexConfig>>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut locked = BTreeSet::new();
    let mut outside = BTreeSet::new();
    for file in files {
        let Some(thread) = crate::relay::process::codex_thread_of_lock(file) else {
            continue;
        };
        if let Some(config) = homes.and_then(|h| h.get(&thread)) {
            if !config
                .home
                .canonicalize()
                .is_ok_and(|home| crate::relay::process::lock_in_home(file, &home))
            {
                outside.insert(thread.clone());
            }
        }
        locked.insert(thread);
    }
    (locked, outside)
}

fn resumed_session(
    table: &dyn ProcessTable,
    pid: i32,
    start: u64,
    threads: &BTreeSet<String>,
    homes: Option<&HashMap<String, super::CodexConfig>>,
    locked: &BTreeSet<String>,
) -> Option<CodexProcessSession> {
    // A completed empty scan allows the legacy argv route. With locks,
    // the resumed thread must be one the process actually vouches for.
    let arguments = table.arguments(pid);
    let thread = resume_argument(&arguments)?.to_lowercase();
    if !threads.contains(&thread) {
        return None;
    }
    let home_ok = homes.is_none_or(|homes| {
        homes[&thread].home.canonicalize().is_ok_and(|home| {
            super::stop_hook::trust::live::terminal_home_matches(table, pid, &home, None)
        })
    });
    let lock_ok = locked.is_empty()
        || (locked.contains(&thread) && codex_process_vouches_for_thread(table, pid, &thread));
    (home_ok && lock_ok).then_some(CodexProcessSession {
        thread,
        pid,
        start,
        authorizes_callers: true,
    })
}

/// Whether a trusted live Codex of this user runs `resume <thread>` and a
/// completed scan finds no writer locks (a Codex too old to hold one).
pub fn resumed_without_lock(table: &dyn ProcessTable, uid: u32, thread: &str) -> bool {
    let thread = thread.to_lowercase();
    if !crate::relay::store::is_uuid(&thread) {
        return false;
    }
    let mut trust = Trust::default();
    table.all_pids().into_iter().any(|pid| {
        table.process(pid).is_some_and(|process| process.uid == uid)
            && resume_argument(&table.arguments(pid)).map(str::to_lowercase) == Some(thread.clone())
            && table
                .executable(pid)
                .is_some_and(|exe| trust.trusted(table, &exe))
            && scan_codex_locked_threads(table, pid).is_ok_and(|locked| locked.is_empty())
    })
}

/// Whether an owned, trusted Codex has positive proof for a read command
/// from this thread. Queue eligibility can also come from legacy argv or
/// a shared host that cannot yet vouch for the reader.
pub(crate) fn has_pointer_reader(table: &Arc<dyn ProcessTable>, uid: u32, thread: &str) -> bool {
    #[cfg(windows)]
    {
        let deadline = Instant::now() + POINTER_READER_BUDGET;
        let table = Arc::clone(table);
        let thread = thread.to_owned();
        return pointer_reader_before(&POINTER_READER_ACTIVE, deadline, move |deadline| {
            find_pointer_reader(table.as_ref(), uid, &thread, Some(deadline))
        });
    }
    #[cfg(not(windows))]
    find_pointer_reader(table.as_ref(), uid, thread, None)
}

fn find_pointer_reader(
    table: &dyn ProcessTable,
    uid: u32,
    thread: &str,
    deadline: Option<Instant>,
) -> bool {
    let thread = thread.to_lowercase();
    if !crate::relay::store::is_uuid(&thread) {
        return false;
    }
    let mut trust = Trust::default();
    for pid in table.all_pids() {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        let Some(process) = table.process(pid).filter(|process| process.uid == uid) else {
            continue;
        };
        if table
            .executable(pid)
            .is_some_and(|exe| trust.trusted(table, &exe))
            && !table.zombie(pid)
            && codex_process_vouches_for_reader(table, pid, &thread, deadline)
            && table.process(pid) == Some(process)
        {
            return deadline.is_none_or(|deadline| Instant::now() < deadline);
        }
    }
    false
}

/// The proof can touch the filesystem as well as waiting for native handle
/// scans. Let the handoff stop waiting even if one query is stuck. Allow
/// only one such lookup at a time so a stuck query cannot pile up workers.
#[cfg(any(windows, test))]
fn pointer_reader_before(
    active: &'static AtomicBool,
    deadline: Instant,
    lookup: impl FnOnce(Instant) -> bool + Send + 'static,
) -> bool {
    struct LookupSlot(&'static AtomicBool);
    impl Drop for LookupSlot {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Relaxed);
        }
    }

    if Instant::now() >= deadline || active.swap(true, Ordering::Relaxed) {
        return false;
    }
    let slot = LookupSlot(active);
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("codex-pointer-reader".into())
        .spawn(move || {
            let found = Instant::now() < deadline && lookup(deadline);
            drop(slot);
            let _ = send.send(found);
        });
    if worker.is_err() {
        return false;
    }
    receive
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or(false)
        && Instant::now() < deadline
}

/// Whether a Codex that drains `codex queue` runs `thread` now: the
/// interactive TUI, or an app-server that runs its threads' queued messages
/// (`drains_queue`). A shared app-server's writer lock is not enough.
pub fn terminal_thread_is_live(table: &dyn ProcessTable, uid: u32, thread: &str) -> bool {
    terminal_live(table, uid, thread, None)
}

pub(super) fn terminal_live(
    table: &dyn ProcessTable,
    uid: u32,
    thread: &str,
    config: Option<&super::CodexConfig>,
) -> bool {
    let thread = thread.to_lowercase();
    if !crate::relay::store::is_uuid(&thread) {
        return false;
    }
    hosts::codex_sessions(table, uid, &BTreeSet::from([thread]))
        .iter()
        .any(|session| session_drains_queue(table, uid, session, config))
}

/// The threads (lowercased) whose writer lock under `home`'s
/// `thread-writer-locks/` a trusted live Codex of this user holds while it
/// runs queued messages (`drains_queue`): liveness the kernel proves in that
/// home alone. A lock in another home, a copied profile's or a link out of
/// the folder never counts, nor does a process's `CODEX_HOME`.
pub fn queue_drained_in_home(table: &dyn ProcessTable, uid: u32, home: &Path) -> BTreeSet<String> {
    queue_drained_in_profile(table, uid, home, home)
}

/// Like `queue_drained_in_home`, with the selected SQLite store.
pub(crate) fn queue_drained_in_profile(
    table: &dyn ProcessTable,
    uid: u32,
    home: &Path,
    sqlite_home: &Path,
) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let Ok(home) = home.canonicalize() else {
        return found;
    };
    let mut trust = Trust::default();
    for pid in table.all_pids() {
        if table.process(pid).is_none_or(|p| p.uid != uid) || table.zombie(pid) {
            continue;
        }
        let Some(executable) = table.executable(pid) else {
            continue;
        };
        if !trust.trusted(table, &executable) {
            continue;
        }
        if !drains_queue(table, uid, pid) {
            if let Some(server) = openidea::server(table, uid, pid) {
                found.extend(server.threads_in_home(table, &home, sqlite_home));
            }
            continue;
        }
        found.extend(
            table
                .open_files(pid)
                .iter()
                .filter(|path| crate::relay::process::lock_in_home(path, &home))
                .filter_map(|path| crate::relay::process::codex_thread_of_lock(path)),
        );
    }
    found
}

/// Whether a trusted live Codex of this user backs `thread` now, of any
/// kind: the one that runs its turns and their hooks. A turn a killed
/// Codex left open in the rollout has none.
pub fn thread_is_live(table: &dyn ProcessTable, uid: u32, thread: &str) -> bool {
    let thread = thread.to_lowercase();
    crate::relay::store::is_uuid(&thread)
        && !process_sessions(table, uid, &BTreeSet::from([thread])).is_empty()
}

/// Whether a command run in `thread` now could be identified on the
/// relay-send socket (`process::codex_caller_thread`): the same voucher as
/// that socket, including a root CLI that also holds proven subagent locks,
/// or (older Codex, no locks) `resume <thread>`. It is also liveness, so it
/// stays broader than the socket itself, which also requires the writer lock
/// for a `resume` and names nobody under an app-server holding several chats
/// (`process::codex_selection_is_ambiguous`).
pub fn reply_capable(table: &dyn ProcessTable, uid: u32, thread: &str) -> bool {
    !reply_capable_threads(table, uid, [thread]).is_empty()
}

/// The `threads` (lowercased) that are `reply_capable`, from one pass over
/// the process table.
pub fn reply_capable_threads<'a>(
    table: &dyn ProcessTable,
    uid: u32,
    threads: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<String> {
    let mut pending: BTreeSet<String> = threads
        .into_iter()
        .map(str::to_lowercase)
        .filter(|thread| crate::relay::store::is_uuid(thread))
        .collect();
    let mut capable = BTreeSet::new();
    if pending.is_empty() {
        return capable;
    }
    let mut trust = Trust::default();
    for pid in table.all_pids() {
        if table.process(pid).filter(|p| p.uid == uid).is_none() {
            continue;
        }
        if !table
            .executable(pid)
            .is_some_and(|exe| trust.trusted(table, &exe))
        {
            continue;
        }
        let Ok(locked) = scan_codex_locked_threads(table, pid) else {
            continue;
        };
        let found: Vec<String> = if locked.is_empty() {
            resume_argument(&table.arguments(pid))
                .map(str::to_lowercase)
                .filter(|thread| pending.contains(thread))
                .into_iter()
                .collect()
        } else {
            pending
                .intersection(&locked)
                .filter(|thread| codex_process_vouches_for_thread(table, pid, thread))
                .cloned()
                .collect()
        };
        for thread in found {
            pending.remove(&thread);
            capable.insert(thread);
        }
        if pending.is_empty() {
            break;
        }
    }
    capable
}

/// macOS system curl hides CODEX_THREAD_ID. A trusted `resume <thread>`
/// ancestor can still identify its child from argv; a lock-backed Codex
/// without that argv needs the probe client to preserve the environment.
pub fn needs_probe_reply_client(table: &dyn ProcessTable, uid: u32, thread: &str) -> bool {
    // Windows always uses the probe for named pipes. Do not scan processes
    // just to choose the reply command that Windows would use anyway.
    if cfg!(windows) {
        return true;
    }
    let thread = thread.to_lowercase();
    if !crate::relay::store::is_uuid(&thread) {
        return false;
    }
    let mut trust = Trust::default();
    table.all_pids().into_iter().any(|pid| {
        if !table.process(pid).is_some_and(|process| process.uid == uid) {
            return false;
        }
        // The kernel's lock evidence is cheap; verifying an executable is
        // not, so only a process that holds the thread is verified.
        let locked = codex_locked_threads(table, pid);
        locked.contains(&thread)
            && resume_argument(&table.arguments(pid)).map(str::to_lowercase) != Some(thread.clone())
            && table
                .executable(pid)
                .is_some_and(|exe| trust.trusted(table, &exe))
    })
}

/// Every thread a trusted live Codex of this user has open: the writer
/// locks it holds and the thread it resumed.
pub fn open_threads(table: &dyn ProcessTable, uid: u32) -> BTreeSet<String> {
    let mut trust = Trust::default();
    let mut open = BTreeSet::new();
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
        let Ok(locked) = scan_codex_locked_threads(table, pid) else {
            continue;
        };
        if locked.is_empty() {
            open.extend(
                resume_argument(&table.arguments(pid))
                    .map(str::to_lowercase)
                    .filter(|id| crate::relay::store::is_uuid(id)),
            );
        }
        open.extend(locked);
    }
    open
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::relay::process::{CommandLine, FakeProcess, FakeProcesses, ProcessInfo, StartClock};
    use std::sync::Mutex;

    pub const UID: u32 = 501;
    pub const SESSION: &str = "11111111-2222-3333-4444-555555555555";
    pub const OTHER: &str = "66666666-7777-8888-9999-000000000000";

    pub fn codex() -> PathBuf {
        PathBuf::from("/opt/codex/bin/codex")
    }

    pub fn writer(home: &Path, thread: &str) -> PathBuf {
        let dir = home.join("thread-writer-locks");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{thread}.lock"));
        std::fs::write(&path, b"").unwrap();
        path
    }

    pub fn lock(thread: &str) -> PathBuf {
        PathBuf::from(format!(
            "/Users/test/.codex/thread-writer-locks/{thread}.lock"
        ))
    }

    pub fn process(parent: i32, start: u64) -> FakeProcess {
        FakeProcess {
            parent,
            uid: UID,
            start,
            ..FakeProcess::default()
        }
    }

    pub fn codex_process(start: u64, arguments: &[&str]) -> FakeProcess {
        FakeProcess {
            executable: Some(codex()),
            arguments: arguments.iter().map(|a| a.to_string()).collect(),
            ..process(1, start)
        }
    }

    pub fn trusted_table() -> FakeProcesses {
        let table = FakeProcesses::default();
        table.trust(codex());
        table
    }

    fn threads(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn session(
        thread: &str,
        pid: i32,
        start: u64,
        authorizes_callers: bool,
    ) -> CodexProcessSession {
        CodexProcessSession {
            thread: thread.into(),
            pid,
            start,
            authorizes_callers,
        }
    }

    // OutboundTests.testCodexDiscoveryRequiresRealExecutableAndResumeShape and
    // test_discovers_same_user_codex_resumes_in_tmux_or_ssh_process_trees.
    #[test]
    fn discovery_requires_a_real_executable_and_the_resume_shape() {
        let table = trusted_table();
        table.insert(
            600,
            codex_process(123, &["codex", "--flag", "resume", SESSION]),
        );
        assert_eq!(
            process_sessions(&table, UID, &threads(&[SESSION])),
            [session(SESSION, 600, 123, true)]
        );
        // Another user's Codex.
        assert!(process_sessions(&table, UID + 1, &threads(&[SESSION])).is_empty());
        table.insert(
            600,
            FakeProcess {
                executable: Some("/bin/sh".into()),
                ..codex_process(123, &["codex", "resume", SESSION])
            },
        );
        assert!(process_sessions(&table, UID, &threads(&[SESSION])).is_empty());
        table.insert(600, codex_process(123, &["codex", SESSION]));
        assert!(process_sessions(&table, UID, &threads(&[SESSION])).is_empty());
    }

    // OutboundTests.testPlainCodexProcessDiscoversItsOpenThreadWriterLock and
    // test_plain_codex_session_is_eligible_for_reply_hint.
    #[test]
    fn a_plain_codex_process_is_live_for_its_writer_locks() {
        let table = trusted_table();
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION), lock(OTHER)],
                ..codex_process(123, &["codex"])
            },
        );
        let sessions = process_sessions(&table, UID, &threads(&[SESSION, OTHER]));
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&session(SESSION, 600, 123, false)));
        assert!(sessions.contains(&session(OTHER, 600, 123, false)));
        // Two locks: the process cannot identify a caller.
        assert_eq!(codex_caller_thread(&table, 600, UID), None);
    }

    // OutboundTests.testWriterLockDoesNotHideLegacyResumeAuthorization.
    #[test]
    fn a_writer_lock_does_not_hide_legacy_resume_authorization() {
        let table = trusted_table();
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(123, &["codex", "resume", SESSION])
            },
        );
        table.insert(700, process(600, 124));
        let sessions = process_sessions(&table, UID, &threads(&[SESSION]));
        assert!(sessions.contains(&session(SESSION, 600, 123, false)));
        assert!(sessions.contains(&session(SESSION, 600, 123, true)));
        assert_eq!(
            codex_caller_thread(&table, 700, UID).as_deref(),
            Some(SESSION)
        );
    }

    // OutboundTests.testCodexDiscoveryAcceptsThreadEnvironmentOnlyBelowTrustedAncestor.
    #[test]
    fn a_thread_environment_counts_only_below_a_trusted_ancestor() {
        // codex 600 -> shell 700 -> curl 800
        let table = trusted_table();
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(10, &["codex"])
            },
        );
        table.insert(700, process(600, 11));
        table.insert(
            800,
            FakeProcess {
                environment: [("CODEX_THREAD_ID".to_string(), SESSION.to_string())].into(),
                ..process(700, 12)
            },
        );
        let sessions = process_sessions(&table, UID, &threads(&[SESSION]));
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&session(SESSION, 600, 10, false)));
        assert!(sessions.contains(&session(SESSION, 800, 12, true)));
        table.trusted_codex.lock().unwrap().clear();
        assert!(process_sessions(&table, UID, &threads(&[SESSION])).is_empty());
    }

    // OutboundTests.testCodexDiscoveryRefusesUnknownOrMismatchedThreadEnvironment.
    #[test]
    fn an_unknown_or_mismatched_thread_environment_is_refused() {
        let table = trusted_table();
        table.insert(600, codex_process(10, &["codex", "resume", SESSION]));
        table.insert(
            800,
            FakeProcess {
                environment: [("CODEX_THREAD_ID".to_string(), OTHER.to_string())].into(),
                ..process(600, 12)
            },
        );
        assert_eq!(
            process_sessions(&table, UID, &threads(&[SESSION, OTHER])),
            [session(SESSION, 600, 10, true)],
            "resume remains discoverable"
        );
    }

    /// A table that counts trust checks and open-file reads.
    struct Counting {
        inner: FakeProcesses,
        checks: Mutex<Vec<PathBuf>>,
        file_reads: Mutex<Vec<i32>>,
        deadlines: Mutex<Vec<(i32, Instant)>>,
    }

    impl ProcessTable for Counting {
        fn process(&self, pid: i32) -> Option<ProcessInfo> {
            self.inner.process(pid)
        }
        fn all_pids(&self) -> Vec<i32> {
            self.inner.all_pids()
        }
        fn executable(&self, pid: i32) -> Option<PathBuf> {
            self.inner.executable(pid)
        }
        fn is_trusted_codex(&self, executable: &Path) -> bool {
            self.checks.lock().unwrap().push(executable.to_path_buf());
            self.inner.is_trusted_codex(executable)
        }
        fn command_line(&self, pid: i32) -> CommandLine {
            self.inner.command_line(pid)
        }
        fn open_files(&self, pid: i32) -> Vec<PathBuf> {
            self.file_reads.lock().unwrap().push(pid);
            self.inner.open_files(pid)
        }
        fn scan_opened_files_before(
            &self,
            pid: i32,
            deadline: Instant,
        ) -> Result<Vec<crate::relay::process::OpenedFile>, crate::relay::process::OpenFilesError>
        {
            self.deadlines.lock().unwrap().push((pid, deadline));
            self.inner.scan_opened_files_before(pid, deadline)
        }
        fn cwd(&self, pid: i32) -> Option<PathBuf> {
            self.inner.cwd(pid)
        }
        fn start_clock(&self) -> StartClock {
            self.inner.start_clock()
        }
    }

    /// A table that records whose argv and environment were read.
    struct CommandLines {
        walks: std::sync::atomic::AtomicUsize,
        files: Mutex<Vec<i32>>,
        inner: FakeProcesses,
        read: Mutex<BTreeSet<i32>>,
    }

    impl ProcessTable for CommandLines {
        fn process(&self, pid: i32) -> Option<ProcessInfo> {
            self.inner.process(pid)
        }
        fn all_pids(&self) -> Vec<i32> {
            self.walks.fetch_add(1, Ordering::Relaxed);
            self.inner.all_pids()
        }
        fn executable(&self, pid: i32) -> Option<PathBuf> {
            self.inner.executable(pid)
        }
        fn is_trusted_codex(&self, executable: &Path) -> bool {
            self.inner.is_trusted_codex(executable)
        }
        fn command_line(&self, pid: i32) -> CommandLine {
            self.read.lock().unwrap().insert(pid);
            self.inner.command_line(pid)
        }
        fn open_files(&self, pid: i32) -> Vec<PathBuf> {
            self.files.lock().unwrap().push(pid);
            self.inner.open_files(pid)
        }
        fn cwd(&self, pid: i32) -> Option<PathBuf> {
            self.inner.cwd(pid)
        }
        fn start_clock(&self) -> StartClock {
            self.inner.start_clock()
        }
    }

    #[test]
    fn host_checks_read_the_command_line_of_codex_processes_alone() {
        let table = CommandLines {
            walks: 0.into(),
            files: Mutex::default(),
            inner: trusted_table(),
            read: Mutex::default(),
        };
        table
            .inner
            .insert(600, codex_process(10, &["codex", "app-server"]));
        table.inner.insert(
            601,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                has_terminal: true,
                ..codex_process(11, &["codex"])
            },
        );
        // A tool command below the TUI names the thread, as does a stranger.
        for pid in 700..1978 {
            table.inner.insert(
                pid,
                FakeProcess {
                    executable: Some("/bin/zsh".into()),
                    arguments: vec!["zsh".into()],
                    environment: [("CODEX_THREAD_ID".to_string(), SESSION.to_string())].into(),
                    ..process(if pid == 700 { 601 } else { 1 }, 20)
                },
            );
        }
        // Compare the two independent host lookups with queue_send's
        // combined lookup on the same 1,280-process table.
        assert_eq!(conductor_executable(&table, UID, SESSION), None);
        assert_eq!(codex_app_executable(&table, UID, SESSION), None);
        assert_eq!(table.walks.swap(0, Ordering::Relaxed), 2);
        assert_eq!(table.files.lock().unwrap().len(), 4);
        table.files.lock().unwrap().clear();
        assert!(table.read.lock().unwrap().iter().all(|pid| *pid < 700));
        table.read.lock().unwrap().clear();
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        assert!(queue_host(&table, UID, SESSION, &config).is_none());
        assert_eq!(table.walks.load(Ordering::Relaxed), 1);
        assert_eq!(table.files.lock().unwrap().as_slice(), &[600, 601]);
        assert!(terminal_thread_is_live(&table, UID, SESSION));
        let read = table.read.lock().unwrap().clone();
        assert!(read.contains(&601), "{read:?}");
        assert!(read.iter().all(|pid| *pid < 700), "{read:?}");
        // The whole scan still finds the tool command.
        assert!(process_sessions(&table, UID, &threads(&[SESSION]))
            .iter()
            .any(|found| found.pid == 700));
    }

    // OutboundTests.testCodexDiscoveryVerifiesEachExecutablePathOnce.
    #[test]
    fn each_executable_path_is_verified_once_per_pass() {
        let second = "11111111-2222-3333-4444-555555555556";
        let table = Counting {
            inner: trusted_table(),
            checks: Mutex::default(),
            file_reads: Mutex::default(),
            deadlines: Mutex::default(),
        };
        table
            .inner
            .insert(600, codex_process(123, &["codex", "resume", SESSION]));
        table
            .inner
            .insert(601, codex_process(124, &["codex", "resume", second]));
        assert_eq!(
            process_sessions(&table, UID, &threads(&[SESSION, second])).len(),
            2
        );
        assert_eq!(*table.checks.lock().unwrap(), [codex()]);
    }

    // CodexIncomingRoutes.terminalLive (OutboundProcessDiscovery.terminalCodexThreadIsLive)
    // and _codex_tui_process.
    #[test]
    fn only_an_interactive_codex_drains_the_queue() {
        let table = trusted_table();
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(10, &["codex", "app-server"])
            },
        );
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
        table.insert(
            601,
            codex_process(11, &["codex", "exec", "resume", SESSION]),
        );
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
        table.insert(602, codex_process(12, &["codex", "resume", SESSION]));
        assert!(terminal_thread_is_live(&table, UID, SESSION));
        assert!(terminal_thread_is_live(
            &table,
            UID,
            &SESSION.to_uppercase()
        ));
        assert!(!terminal_thread_is_live(&table, UID, OTHER));
        assert!(!terminal_thread_is_live(&table, UID, "not-a-thread"));
        // A command below the TUI is live for its thread, but only the TUI
        // itself drains the queue.
        table.remove(602);
        table.insert(
            603,
            FakeProcess {
                open_files: vec![lock(OTHER)],
                ..codex_process(13, &["codex"])
            },
        );
        table.insert(
            604,
            FakeProcess {
                environment: [("CODEX_THREAD_ID".to_string(), OTHER.to_string())].into(),
                ..process(603, 14)
            },
        );
        assert!(terminal_thread_is_live(&table, UID, OTHER));
    }

    // Any trusted Codex holding the thread runs its turns and their hooks:
    // an app-server and `exec` count, as the TUI does.
    #[test]
    fn any_codex_holding_a_thread_makes_it_live() {
        let table = trusted_table();
        assert!(
            !thread_is_live(&table, UID, SESSION),
            "a killed Codex's turn"
        );
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(10, &["codex", "app-server"])
            },
        );
        assert!(thread_is_live(&table, UID, SESSION));
        assert!(thread_is_live(&table, UID, &SESSION.to_uppercase()));
        assert!(!thread_is_live(&table, UID, OTHER));
        assert!(!thread_is_live(&table, UID, "not-a-thread"));
        table.insert(601, codex_process(11, &["codex", "exec", "resume", OTHER]));
        assert!(thread_is_live(&table, UID, OTHER));
    }

    #[test]
    fn a_conductor_sessions_app_server_drains_the_queue() {
        let runtime = PathBuf::from(
            "/Users/test/Library/Application Support/com.conductor.app/bin/.internal/conductor-runtime",
        );
        let table = trusted_table();
        table.insert(
            500,
            FakeProcess {
                executable: Some(runtime.clone()),
                arguments: vec![runtime.display().to_string(), "logger".into()],
                ..process(1, 5)
            },
        );
        let server = |parent| FakeProcess {
            open_files: vec![lock(SESSION)],
            ..FakeProcess {
                parent,
                ..codex_process(
                    10,
                    &[
                        "codex",
                        "--config",
                        "x=1",
                        "app-server",
                        "--listen",
                        "stdio://",
                    ],
                )
            }
        };
        // Below a runtime that is not the sidecar, an app-server is shared.
        table.insert(600, server(500));
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
        let sidecar = |uid| FakeProcess {
            executable: Some(runtime.clone()),
            arguments: vec![runtime.display().to_string(), "sidecar".into()],
            uid,
            ..process(1, 6)
        };
        table.insert(501, sidecar(UID));
        table.insert(600, server(501));
        assert!(is_conductor_codex(&table, UID, 600));
        assert!(terminal_thread_is_live(&table, UID, SESSION));
        assert!(!terminal_thread_is_live(&table, UID, OTHER));
        assert_eq!(conductor_executable(&table, UID, SESSION), Some(codex()));
        assert_eq!(conductor_executable(&table, UID, OTHER), None);
        // Only a trusted Codex, of this user's, below this user's sidecar.
        table.insert(501, sidecar(UID + 1));
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
        table.insert(501, sidecar(UID));
        table.insert(
            600,
            FakeProcess {
                executable: Some(PathBuf::from("/tmp/codex")),
                ..server(501)
            },
        );
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
        // Conductor's `exec` runs are never live hosts.
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..FakeProcess {
                    parent: 501,
                    ..codex_process(10, &["codex", "exec", "resume", SESSION])
                }
            },
        );
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
    }

    #[test]
    fn an_orca_native_chats_own_stdio_server_drains_the_queue_on_macos() {
        let table = trusted_table();
        let parent = |path: &str, uid| {
            table.insert(
                500,
                FakeProcess {
                    uid,
                    executable: Some(PathBuf::from(path)),
                    ..process(1, 5)
                },
            );
        };
        let server = |args: &[&str]| {
            table.insert(
                600,
                FakeProcess {
                    open_files: vec![lock(SESSION)],
                    parent: 500,
                    ..codex_process(10, args)
                },
            );
        };
        parent(ORCA_PROVIDER_EXEC, UID);
        server(&["codex", "-c", "x=y", "app-server"]);
        assert!(is_orca_codex(&table, UID, 600));
        // Only macOS runs Orca's native Chat; elsewhere the path is unused.
        let macos = cfg!(target_os = "macos");
        assert_eq!(terminal_thread_is_live(&table, UID, SESSION), macos);
        assert!(!terminal_thread_is_live(&table, UID, OTHER));
        server(&["codex", "app-server", "--listen", "stdio://"]);
        assert!(is_orca_codex(&table, UID, 600));
        // Another user's helper, or a helper outside /Applications/Orca.app.
        parent(ORCA_PROVIDER_EXEC, UID + 1);
        assert!(!is_orca_codex(&table, UID, 600));
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
        parent("/tmp/Orca.app/Contents/MacOS/orca-provider-exec", UID);
        assert!(!is_orca_codex(&table, UID, 600));
        parent(
            "/Applications/Orca Beta.app/Contents/MacOS/orca-provider-exec",
            UID,
        );
        assert!(!is_orca_codex(&table, UID, 600));
        // A shared listener, the proxy or the daemon is not the chat's own.
        parent(ORCA_PROVIDER_EXEC, UID);
        server(&["codex", "app-server", "--listen", "unix://"]);
        assert!(!is_orca_codex(&table, UID, 600));
        server(&["codex", "app-server", "proxy"]);
        assert!(!is_orca_codex(&table, UID, 600));
        server(&["codex", "app-server", "daemon"]);
        assert!(!is_orca_codex(&table, UID, 600));
        server(&["codex", "exec", "resume", SESSION]);
        assert!(!is_orca_codex(&table, UID, 600));
        // An untrusted executable, or another user's server.
        table.insert(
            600,
            FakeProcess {
                executable: Some(PathBuf::from("/tmp/codex")),
                open_files: vec![lock(SESSION)],
                parent: 500,
                ..codex_process(10, &["codex", "app-server"])
            },
        );
        assert!(!is_orca_codex(&table, UID, 600));
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
        table.insert(
            600,
            FakeProcess {
                uid: UID + 1,
                open_files: vec![lock(SESSION)],
                parent: 500,
                ..codex_process(10, &["codex", "app-server"])
            },
        );
        assert!(!is_orca_codex(&table, UID, 600));
    }

    /// Orca's daemon host on Windows under `local`, as Orca 1.4.310 lays it out.
    /// Built as text so a Windows root joins the same way on every platform.
    fn orca_daemon_host(local: &Path) -> PathBuf {
        let local = local.to_string_lossy();
        let separator = if local.is_empty() || local.ends_with('\\') {
            ""
        } else {
            r"\"
        };
        PathBuf::from(format!(
            r"{local}{separator}Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe"
        ))
    }

    #[test]
    fn only_orcas_own_daemon_host_is_trusted_on_windows() {
        let local = Path::new(r"C:\Users\me\AppData\Local");
        let host = |path: &str| is_windows_orca_daemon_host(Path::new(path), local);
        assert!(is_windows_orca_daemon_host(&orca_daemon_host(local), local));
        // Windows compares paths without case, with either separator, and
        // `QueryFullProcessImageNameW` can report a verbatim path.
        assert!(host(
            r"c:\users\ME\appdata\local\ORCA\Daemon-Host-Profiles\C8F6B2CDC7D509B5\1.4.310\BUILD-7B3347AB7FA3\orca.EXE"
        ));
        assert!(host(
            "C:/Users/me/AppData/Local/Orca/daemon-host-profiles/c8f6b2cdc7d509b5/1.4.310/build-7b3347ab7fa3/Orca.exe"
        ));
        assert!(host(
            r"\\?\C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe"
        ));
        assert!(host(
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.5.0-beta.2\build-7b3347ab7fa3\Orca.exe"
        ));
        for wrong in [
            // The installed app, its other programs and Orca's other folders.
            r"C:\Users\me\AppData\Local\Programs\orca\Orca.exe",
            r"C:\Users\me\AppData\Local\Programs\orca\resources\bin\orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\resources\bin\orca-terminal-host.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\codex.exe",
            r"C:\Users\me\AppData\Roaming\orca\daemon-host\1.4.310\build-7b3347ab7fa3\Orca.exe",
            // The temp folder, another user's profile or another drive.
            r"C:\Users\me\AppData\Local\Temp\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"C:\Windows\Temp\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\other\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"D:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\LocalLow\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe",
            // Steps out of or around the layout.
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\..\..\Temp\x\1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\..\1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\x\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\build-7b3347ab7fa3\Orca.exe",
            // Names of another shape.
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b\1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509bz\1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310-\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\v1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\Local\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe.exe",
            r"Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe",
        ] {
            assert!(!host(wrong), "{wrong}");
        }
        // A relative or empty `%LOCALAPPDATA%` trusts nothing.
        for root in [
            "",
            r"AppData\Local",
            r"C:AppData\Local",
            r"\AppData\Local",
            r"\\",
        ] {
            let root = Path::new(root);
            assert!(
                !is_windows_orca_daemon_host(&orca_daemon_host(root), root),
                "{root:?}"
            );
        }
        // Every absolute Windows root form counts: a drive root, a UNC share
        // and a verbatim path.
        for root in [
            r"D:\",
            r"\\server\share\me\Local",
            r"\\?\C:\Users\me\AppData\Local",
        ] {
            let root = Path::new(root);
            assert!(
                is_windows_orca_daemon_host(&orca_daemon_host(root), root),
                "{root:?}"
            );
        }
    }

    #[test]
    fn an_orca_native_chats_own_stdio_server_drains_the_queue_on_windows() {
        let local = PathBuf::from(r"C:\Users\me\AppData\Local");
        let table = trusted_table();
        let parent = |path: &Path, uid| {
            table.insert(
                500,
                FakeProcess {
                    uid,
                    executable: Some(path.to_path_buf()),
                    ..process(1, 5)
                },
            );
        };
        let server = |args: &[&str]| {
            table.insert(
                600,
                FakeProcess {
                    open_files: vec![lock(SESSION)],
                    parent: 500,
                    ..codex_process(10, args)
                },
            );
        };
        let host = orca_daemon_host(&local);
        parent(&host, UID);
        // What Orca 1.4.310 runs: hook overrides, then a stdio app-server.
        server(&["codex.exe", "-c", "hooks.state={}", "app-server"]);
        assert!(is_windows_orca_codex(&table, UID, 600, &local));
        // The macOS helper check does not accept the Windows daemon host.
        assert!(!is_orca_codex(&table, UID, 600));
        // `drains_queue` consults this user's real `%LOCALAPPDATA%`, and only
        // on Windows.
        let live = windows_local_app_data().filter(|_| cfg!(windows));
        if let Some(real) = &live {
            parent(&orca_daemon_host(real), UID);
        }
        assert_eq!(
            terminal_thread_is_live(&table, UID, SESSION),
            live.is_some()
        );
        assert!(!terminal_thread_is_live(&table, UID, OTHER));
        parent(&host, UID);
        server(&["codex.exe", "app-server", "--listen", "stdio://"]);
        assert!(is_windows_orca_codex(&table, UID, 600, &local));

        // Another user's daemon host, or one in an untrusted folder.
        parent(&host, UID + 1);
        assert!(!is_windows_orca_codex(&table, UID, 600, &local));
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
        for untrusted in [
            r"C:\Users\me\AppData\Local\Temp\Orca\daemon-host-profiles\c8f6b2cdc7d509b5\1.4.310\build-7b3347ab7fa3\Orca.exe",
            r"C:\Users\me\AppData\Local\Programs\orca\Orca.exe",
            r"C:\Users\me\Downloads\Orca.exe",
        ] {
            parent(Path::new(untrusted), UID);
            assert!(
                !is_windows_orca_codex(&table, UID, 600, &local),
                "{untrusted}"
            );
        }
        // A daemon host whose executable cannot be read.
        table.insert(500, process(1, 5));
        assert!(!is_windows_orca_codex(&table, UID, 600, &local));

        // A shared listener, the proxy, the daemon or `exec` is not the
        // chat's own server.
        parent(&host, UID);
        for args in [
            &["codex.exe", "app-server", "--listen", "ws://127.0.0.1:4500"][..],
            &["codex.exe", "app-server", "--listen=unix://"],
            &["codex.exe", "app-server", "proxy"],
            &["codex.exe", "app-server", "daemon"],
            &["codex.exe", "exec", "resume", SESSION],
        ] {
            server(args);
            assert!(!is_windows_orca_codex(&table, UID, 600, &local), "{args:?}");
        }

        // An untrusted executable, another user's server, or a server that
        // is not the daemon host's direct child.
        table.insert(
            600,
            FakeProcess {
                executable: Some(PathBuf::from(r"C:\Users\me\AppData\Local\Temp\codex.exe")),
                open_files: vec![lock(SESSION)],
                parent: 500,
                ..codex_process(10, &["codex.exe", "app-server"])
            },
        );
        assert!(!is_windows_orca_codex(&table, UID, 600, &local));
        table.insert(
            600,
            FakeProcess {
                uid: UID + 1,
                open_files: vec![lock(SESSION)],
                parent: 500,
                ..codex_process(10, &["codex.exe", "app-server"])
            },
        );
        assert!(!is_windows_orca_codex(&table, UID, 600, &local));
        table.insert(
            550,
            FakeProcess {
                executable: Some(PathBuf::from(r"C:\Windows\System32\cmd.exe")),
                ..process(500, 7)
            },
        );
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                parent: 550,
                ..codex_process(10, &["codex.exe", "app-server"])
            },
        );
        assert!(!is_windows_orca_codex(&table, UID, 600, &local));
        // The daemon host's liveness never vouches for a caller.
        server(&["codex.exe", "app-server"]);
        assert!(is_windows_orca_codex(&table, UID, 600, &local));
        assert_eq!(codex_caller_thread(&table, 600, UID), None);
    }

    /// A table that replaces a process while Codex trust is checked.
    struct Replacing {
        inner: FakeProcesses,
        replace: (i32, FakeProcess),
    }

    impl ProcessTable for Replacing {
        fn process(&self, pid: i32) -> Option<ProcessInfo> {
            self.inner.process(pid)
        }
        fn all_pids(&self) -> Vec<i32> {
            self.inner.all_pids()
        }
        fn executable(&self, pid: i32) -> Option<PathBuf> {
            self.inner.executable(pid)
        }
        fn is_trusted_codex(&self, executable: &Path) -> bool {
            let (pid, process) = &self.replace;
            self.inner.insert(*pid, process.clone());
            self.inner.is_trusted_codex(executable)
        }
        fn command_line(&self, pid: i32) -> CommandLine {
            self.inner.command_line(pid)
        }
        fn open_files(&self, pid: i32) -> Vec<PathBuf> {
            self.inner.open_files(pid)
        }
        fn cwd(&self, pid: i32) -> Option<PathBuf> {
            self.inner.cwd(pid)
        }
        fn start_clock(&self) -> StartClock {
            self.inner.start_clock()
        }
    }

    #[test]
    fn an_orca_chat_replaced_during_its_checks_is_not_trusted_on_windows() {
        let local = PathBuf::from(r"C:\Users\me\AppData\Local");
        let host = || FakeProcess {
            executable: Some(orca_daemon_host(&local)),
            ..process(1, 5)
        };
        let server = || FakeProcess {
            open_files: vec![lock(SESSION)],
            parent: 500,
            ..codex_process(10, &["codex.exe", "app-server"])
        };
        let table = |replace| {
            let table = Replacing {
                inner: trusted_table(),
                replace,
            };
            table.inner.insert(500, host());
            table.inner.insert(600, server());
            table
        };
        // Unchanged: the same processes are trusted.
        assert!(is_windows_orca_codex(
            &table((500, host())),
            UID,
            600,
            &local
        ));
        // The daemon host's pid reused by a later process.
        let reused = table((500, FakeProcess { start: 6, ..host() }));
        assert!(!is_windows_orca_codex(&reused, UID, 600, &local));
        // The server's pid reused by a later process.
        let reused = table((
            600,
            FakeProcess {
                start: 11,
                ..server()
            },
        ));
        assert!(!is_windows_orca_codex(&reused, UID, 600, &local));

        // Through a discovery snapshot, the recheck still reads the live
        // table, not the facts the snapshot cached before the replacement.
        let snapshot = |replace| {
            crate::relay::process::ProcessSnapshot::with_window(
                std::sync::Arc::new(table(replace)),
                std::time::Duration::from_secs(60),
            )
        };
        assert!(is_windows_orca_codex(
            &snapshot((500, host())),
            UID,
            600,
            &local
        ));
        let reused = snapshot((500, FakeProcess { start: 6, ..host() }));
        assert!(!is_windows_orca_codex(&reused, UID, 600, &local));
        let reused = snapshot((
            600,
            FakeProcess {
                start: 11,
                ..server()
            },
        ));
        assert!(!is_windows_orca_codex(&reused, UID, 600, &local));
    }

    #[test]
    fn a_paseo_sessions_app_server_drains_the_queue_and_names_its_host() {
        let helper = PathBuf::from(
            "/Applications/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper",
        );
        let table = trusted_table();
        table.insert(
            500,
            FakeProcess {
                executable: Some(helper),
                ..process(1, 5)
            },
        );
        table.insert(
            550,
            FakeProcess {
                executable: Some(PathBuf::from("/opt/homebrew/bin/node")),
                ..process(500, 6)
            },
        );
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                parent: 550,
                ..codex_process(10, &["codex", "app-server", "--enable", "goals"])
            },
        );
        assert!(is_paseo_codex(&table, UID, 600));
        assert!(terminal_thread_is_live(&table, UID, SESSION));
        let sessions = process_sessions(&table, UID, &threads(&[SESSION, OTHER]));
        assert_eq!(paseo_threads(&table, UID, &sessions), threads(&[SESSION]));

        table.insert(
            500,
            FakeProcess {
                executable: Some(PathBuf::from(
                    "/tmp/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper",
                )),
                ..process(1, 5)
            },
        );
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
    }

    // Unix paths: macOS app bundles are recognised only there.
    #[cfg(unix)]
    #[test]
    fn the_codex_apps_own_app_server_drains_the_queue_of_its_chats() {
        let bundled = PathBuf::from(
            "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
        );
        let node_service = PathBuf::from(
            "/Applications/ChatGPT.app/Contents/Frameworks/Codex Framework.framework/Versions/158.0.8127.89/Helpers/Codex (Aperitif).app/Contents/MacOS/Codex (Aperitif)",
        );
        let table = FakeProcesses::default();
        table.trust(bundled.clone());
        table.insert(
            500,
            FakeProcess {
                executable: Some(node_service),
                ..process(1, 5)
            },
        );
        let server = |parent, arguments: &[&str]| FakeProcess {
            executable: Some(bundled.clone()),
            open_files: vec![lock(SESSION), lock(OTHER)],
            parent,
            ..codex_process(10, arguments)
        };
        let app = [
            "codex",
            "-c",
            "features.code_mode_host=true",
            "app-server",
            "--analytics-default-enabled",
        ];
        table.insert(600, server(500, &app));
        assert!(is_codex_app_codex(&table, UID, 600));
        assert!(drains_queue(&table, UID, 600));
        assert!(terminal_thread_is_live(&table, UID, SESSION));
        assert!(terminal_thread_is_live(&table, UID, OTHER));
        assert_eq!(
            codex_app_executable(&table, UID, SESSION),
            Some(bundled.clone())
        );
        assert_eq!(conductor_executable(&table, UID, SESSION), None);
        // Holding a chat's lock never lets a command under it name the chat.
        assert_eq!(codex_caller_thread(&table, 600, UID), None);

        // The shared daemon and its proxy, and an app-server on a socket of
        // its own, are not the app's.
        for arguments in [
            &["codex", "app-server", "--listen", "unix://"][..],
            &["codex", "app-server", "--listen=ws://127.0.0.1:1"],
            &["codex", "app-server", "proxy"],
            &["codex", "app-server", "daemon", "pid-update-loop"],
            &["codex", "exec", "resume", SESSION],
        ] {
            table.insert(600, server(500, arguments));
            assert!(!is_codex_app_codex(&table, UID, 600), "{arguments:?}");
        }
        table.insert(
            600,
            server(500, &["codex", "app-server", "--listen", "stdio://"]),
        );
        assert!(is_codex_app_codex(&table, UID, 600));

        // Started by anything outside the app's bundle: a terminal, another
        // app, or a process of another user's.
        table.insert(600, server(500, &app));
        for (executable, uid) in [
            ("/bin/zsh", UID),
            (
                "/Applications/Other.app/Contents/MacOS/Other",
                UID,
            ),
            (
                "/Applications/ChatGPT.app/Contents/Frameworks/Codex Framework.framework/Helpers/Codex (Aperitif).app/Contents/MacOS/Codex (Aperitif)",
                UID + 1,
            ),
        ] {
            table.insert(
                500,
                FakeProcess {
                    executable: Some(PathBuf::from(executable)),
                    uid,
                    ..process(1, 5)
                },
            );
            assert!(!is_codex_app_codex(&table, UID, 600), "{executable}");
            assert!(!terminal_thread_is_live(&table, UID, SESSION));
        }

        // Only a trusted Codex, of this user's.
        let main = || FakeProcess {
            executable: Some(PathBuf::from(
                "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT",
            )),
            ..process(1, 5)
        };
        table.insert(500, main());
        assert!(is_codex_app_codex(&table, UID, 600));
        assert!(!is_codex_app_codex(&table, UID + 1, 600));
        let untrusted = FakeProcesses::default();
        untrusted.insert(500, main());
        untrusted.insert(600, server(500, &app));
        assert!(!is_codex_app_codex(&untrusted, UID, 600));
        // A Codex outside any app bundle is never the app's.
        table.trust(codex());
        table.insert(
            600,
            FakeProcess {
                executable: Some(codex()),
                ..server(500, &app)
            },
        );
        assert!(!is_codex_app_codex(&table, UID, 600));
    }

    #[test]
    fn the_windows_codex_apps_own_app_server_drains_its_chats_queue() {
        // Forward slashes let the cross-platform fake inspect the basename;
        // production Windows paths with backslashes use the same classifier.
        let package = "C:/Program Files/WindowsApps/OpenAI.Codex_26.1212.2500.0_x64__2p2nqsd0c76g0";
        let bundled = PathBuf::from(format!("{package}/app/resources/codex.exe"));
        let parent = PathBuf::from(format!("{package}/app/ChatGPT.exe"));
        let table = FakeProcesses::default();
        table.trust(bundled.clone());
        table.insert(
            500,
            FakeProcess {
                executable: Some(parent.clone()),
                ..process(1, 5)
            },
        );
        let server = || FakeProcess {
            executable: Some(bundled.clone()),
            open_files: vec![lock(SESSION)],
            parent: 500,
            ..codex_process(
                10,
                &[
                    "codex.exe",
                    "-c",
                    "features.code_mode_host=true",
                    "app-server",
                ],
            )
        };
        table.insert(600, server());
        assert!(windows_codex_app_package(&bundled).is_some());
        assert!(is_stdio_app_server(&table.arguments(600)));
        assert!(table.is_trusted_codex(&bundled));
        assert_eq!(table.executable(500), Some(parent.clone()));
        assert!(is_codex_app_codex(&table, UID, 600));
        assert!(terminal_thread_is_live(&table, UID, SESSION));
        assert_eq!(
            codex_app_executable(&table, UID, SESSION),
            Some(bundled.clone())
        );
        assert_eq!(codex_caller_thread(&table, 600, UID), None);

        for wrong_parent in [
            r"C:\Users\me\ChatGPT.exe".to_string(),
            format!("{package}/app/Other.exe"),
            r"C:\Program Files\WindowsApps\OpenAI.Codex_25.1_x64__2p2nqsd0c76g0\app\ChatGPT.exe"
                .to_string(),
        ] {
            table.insert(
                500,
                FakeProcess {
                    executable: Some(PathBuf::from(&wrong_parent)),
                    ..process(1, 5)
                },
            );
            assert!(!is_codex_app_codex(&table, UID, 600), "{wrong_parent}");
        }
        table.insert(
            500,
            FakeProcess {
                executable: Some(parent),
                uid: UID + 1,
                ..process(1, 5)
            },
        );
        assert!(!is_codex_app_codex(&table, UID, 600));

        for wrong_server in [
            r"C:\Users\me\codex.exe".to_string(),
            format!("{package}/app/codex.exe"),
            r"C:\Program Files\WindowsApps\Other_26.1212_x64__2p2nqsd0c76g0\app\resources\codex.exe".to_string(),
            r"D:\Program Files\WindowsApps\OpenAI.Codex_26.1212.2500.0_x64__2p2nqsd0c76g0\app\resources\codex.exe".to_string(),
            r"D:\WindowsApps\OpenAI.Codex_26.1212.2500.0_x64__2p2nqsd0c76g0\app\resources\codex.exe".to_string(),
        ] {
            assert_eq!(windows_codex_app_package(Path::new(&wrong_server)), None);
        }
        assert!(windows_codex_app_package(Path::new(
            r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1212.2500.0_x64__2p2nqsd0c76g0\app\resources\codex.exe"
        ))
        .is_some());
    }

    // Unix paths: macOS app bundles are recognised only there.
    #[cfg(unix)]
    #[test]
    fn an_app_bundle_is_the_outermost_one() {
        assert_eq!(
            outer_app_bundle(Path::new(
                "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex"
            )),
            Some(PathBuf::from("/Applications/ChatGPT.app"))
        );
        assert_eq!(
            outer_app_bundle(Path::new(
                "/Users/me/Applications/ChatGPT.app/Contents/MacOS/ChatGPT"
            )),
            Some(PathBuf::from("/Users/me/Applications/ChatGPT.app"))
        );
        assert_eq!(outer_app_bundle(Path::new("/opt/codex/bin/codex")), None);
        assert_eq!(
            outer_app_bundle(Path::new("/Applications/ChatGPT.app")),
            None
        );
        assert_eq!(
            outer_app_bundle(Path::new("ChatGPT.app/Contents/MacOS/ChatGPT")),
            None
        );
    }

    fn openidea_executable(
        table: &dyn ProcessTable,
        uid: u32,
        thread: &str,
        config: &super::super::CodexConfig,
    ) -> Option<PathBuf> {
        hosts::codex_sessions(table, uid, &threads(&[thread]))
            .iter()
            .find_map(|s| openidea::writer(table, uid, s, config))
            .map(|server| server.executable)
    }

    #[test]
    fn an_environment_authorized_openidea_server_keeps_all_its_writer_locks() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let table = trusted_table();
        table.insert(
            500,
            FakeProcess {
                executable: Some(openidea::tests::app()),
                ..process(1, 5)
            },
        );
        table.insert(
            600,
            FakeProcess {
                parent: 500,
                environment: [("CODEX_THREAD_ID".into(), SESSION.into())].into(),
                open_files: vec![writer(home.path(), SESSION), writer(home.path(), OTHER)],
                ..codex_process(10, &["codex", "app-server"])
            },
        );
        let sessions = process_sessions(&table, UID, &threads(&[SESSION, OTHER]));
        assert_eq!(sessions.len(), 3);
        assert!(sessions.contains(&session(SESSION, 600, 10, true)));
        assert!(sessions.contains(&session(SESSION, 600, 10, false)));
        assert!(sessions.contains(&session(OTHER, 600, 10, false)));
        assert_eq!(
            openidea_executable(&table, UID, SESSION, &config),
            Some(codex())
        );
        assert_eq!(
            openidea_executable(&table, UID, OTHER, &config),
            Some(codex())
        );
    }

    #[test]
    fn an_openidea_app_server_drains_only_its_locked_threads() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let table = trusted_table();
        table.insert(
            500,
            FakeProcess {
                executable: Some(openidea::tests::app()),
                ..process(1, 5)
            },
        );
        let server = |parent| FakeProcess {
            parent,
            open_files: vec![writer(home.path(), SESSION)],
            ..codex_process(10, &["codex", "app-server"])
        };
        table.insert(600, server(500));
        assert!(openidea::server(&table, UID, 600).is_some());
        assert!(
            !drains_queue(&table, UID, 600),
            "a PID alone is insufficient"
        );
        assert!(
            !terminal_thread_is_live(&table, UID, SESSION),
            "no profile selected"
        );
        assert!(terminal_live(&table, UID, SESSION, Some(&config)));
        assert!(!terminal_live(&table, UID, OTHER, Some(&config)));
        assert_eq!(
            openidea_executable(&table, UID, SESSION, &config),
            Some(codex())
        );
        assert_eq!(openidea_executable(&table, UID, OTHER, &config), None);
        assert_eq!(openidea_executable(&table, UID + 1, SESSION, &config), None);
        assert_eq!(
            openidea_executable(&table, UID, "not-a-thread", &config),
            None
        );
        // A launcher between the host and its app-server also counts.
        table.insert(
            550,
            FakeProcess {
                executable: Some("/bin/sh".into()),
                ..process(500, 6)
            },
        );
        table.insert(600, server(550));
        assert!(terminal_live(&table, UID, SESSION, Some(&config)));
        table.insert(
            600,
            FakeProcess {
                open_files: vec![],
                ..server(550)
            },
        );
        assert!(!terminal_live(&table, UID, SESSION, Some(&config)));
        assert_eq!(openidea_executable(&table, UID, SESSION, &config), None);
        table.insert(600, server(550));
        table.trusted_codex.lock().unwrap().clear();
        assert!(
            openidea::server(&table, UID, 600).is_none(),
            "an untrusted binary"
        );
        assert!(!terminal_live(&table, UID, SESSION, Some(&config)));
        assert_eq!(openidea_executable(&table, UID, SESSION, &config), None);
        table.trust(codex());
        table.insert(
            500,
            FakeProcess {
                arguments: vec!["openidea".into()],
                executable: Some("/bin/sh".into()),
                ..process(1, 5)
            },
        );
        assert!(
            openidea::server(&table, UID, 600).is_none(),
            "argv is not host proof"
        );
        table.insert(
            500,
            FakeProcess {
                executable: Some(openidea::tests::app()),
                ..process(1, 5)
            },
        );
        table.insert(
            600,
            FakeProcess {
                parent: 500,
                open_files: vec![writer(home.path(), SESSION)],
                ..codex_process(10, &["codex", "exec", "resume", SESSION])
            },
        );
        assert!(
            openidea::server(&table, UID, 600).is_none(),
            "exec is not a chat"
        );
        table.remove(600);
        assert!(!terminal_live(&table, UID, SESSION, Some(&config)));
    }

    #[test]
    fn an_integrated_terminals_app_server_needs_a_loaded_thread() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let table = trusted_table();
        table.insert(
            500,
            FakeProcess {
                executable: Some(openidea::tests::app()),
                ..process(1, 5)
            },
        );
        table.insert(
            550,
            FakeProcess {
                executable: Some("/bin/sh".into()),
                arguments: vec!["sh".into(), "-l".into()],
                has_terminal: true,
                ..process(500, 6)
            },
        );
        let server = FakeProcess {
            parent: 550,
            has_terminal: true,
            ..codex_process(10, &["codex", "app-server"])
        };
        table.insert(600, server.clone());
        assert!(!terminal_live(&table, UID, SESSION, Some(&config)));
        assert_eq!(openidea_executable(&table, UID, SESSION, &config), None);
        // Ancestry identifies the host, not whether its task UI or a
        // terminal client loaded the thread. Either needs the same lock.
        table.insert(
            600,
            FakeProcess {
                open_files: vec![writer(home.path(), SESSION)],
                ..server
            },
        );
        assert!(terminal_live(&table, UID, SESSION, Some(&config)));
        assert!(!terminal_live(&table, UID, OTHER, Some(&config)));
        assert_eq!(
            openidea_executable(&table, UID, SESSION, &config),
            Some(codex())
        );
    }

    // CodexBridge.openThreadIDs (the process half).
    #[test]
    fn open_threads_are_the_locks_and_resumes_of_trusted_codex() {
        let table = trusted_table();
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(10, &["codex", "app-server"])
            },
        );
        table.insert(
            601,
            codex_process(11, &["codex", "resume", &OTHER.to_uppercase()]),
        );
        table.insert(
            602,
            FakeProcess {
                executable: Some("/tmp/codex".into()),
                open_files: vec![lock("22222222-2222-3333-4444-555555555555")],
                ..process(1, 12)
            },
        );
        assert_eq!(open_threads(&table, UID), threads(&[SESSION, OTHER]));
        assert!(open_threads(&table, UID + 1).is_empty());
    }

    // test_app_server_uses_live_binary_when_path_cli_is_missing and
    // _running_codex_binary.
    #[test]
    fn the_proxy_runs_the_live_daemons_executable() {
        let table = trusted_table();
        assert_eq!(running_executable(&table, UID), None);
        table.insert(600, codex_process(10, &["codex", "resume", SESSION]));
        assert_eq!(running_executable(&table, UID), Some(codex()));
        // A stdio app-server (the Codex app's, Conductor's) is not the
        // daemon `app-server proxy` reaches.
        table.trust("/stdio/codex");
        table.insert(
            602,
            FakeProcess {
                executable: Some("/stdio/codex".into()),
                ..codex_process(12, &["codex", "app-server"])
            },
        );
        assert_eq!(running_app_server_executable(&table, UID), None);
        table.remove(602);
        table.trust("/daemon/codex");
        table.insert(
            601,
            FakeProcess {
                executable: Some("/daemon/codex".into()),
                ..codex_process(11, &["codex", "app-server", "--listen", "unix://"])
            },
        );
        assert_eq!(
            running_executable(&table, UID),
            Some(PathBuf::from("/daemon/codex"))
        );
        assert_eq!(
            running_app_server_executable(&table, UID),
            Some(PathBuf::from("/daemon/codex"))
        );
        assert_eq!(running_executable(&table, UID + 1), None);
        assert_eq!(running_app_server_executable(&table, UID + 1), None);
        table.remove(601);
        assert_eq!(running_app_server_executable(&table, UID), None);
        assert_eq!(running_executable(&table, UID), Some(codex()));
    }

    #[test]
    fn a_resume_without_its_writer_lock_is_told_apart() {
        let table = trusted_table();
        assert!(!resumed_without_lock(&table, UID, SESSION));
        table.insert(600, codex_process(10, &["codex", "resume", SESSION]));
        assert!(resumed_without_lock(&table, UID, SESSION));
        assert!(resumed_without_lock(&table, UID, &SESSION.to_uppercase()));
        assert!(!resumed_without_lock(&table, UID + 1, SESSION));
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(10, &["codex", "resume", SESSION])
            },
        );
        assert!(!resumed_without_lock(&table, UID, SESSION));
        assert!(!resumed_without_lock(&table, UID, "not-a-thread"));
    }

    #[test]
    fn pointer_reader_scans_share_one_deadline() {
        use std::time::Duration;

        let table = Counting {
            inner: trusted_table(),
            checks: Mutex::default(),
            file_reads: Mutex::default(),
            deadlines: Mutex::default(),
        };
        table
            .inner
            .insert(600, codex_process(10, &["codex", "resume", OTHER]));
        table.inner.insert(
            601,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(11, &["codex"])
            },
        );
        assert!(!find_pointer_reader(
            &table,
            UID,
            SESSION,
            Some(Instant::now())
        ));
        assert!(table.deadlines.lock().unwrap().is_empty());

        let deadline = Instant::now() + Duration::from_secs(5);
        assert!(find_pointer_reader(&table, UID, SESSION, Some(deadline)));
        assert_eq!(
            *table.deadlines.lock().unwrap(),
            [(600, deadline), (601, deadline)]
        );
    }

    #[test]
    fn a_stuck_pointer_reader_does_not_hold_up_delivery() {
        use std::sync::mpsc;
        use std::time::Duration;

        static ACTIVE: AtomicBool = AtomicBool::new(false);
        let (release, wait) = mpsc::channel();
        let (started, worker_started) = mpsc::channel();
        let deadline = Instant::now() + Duration::from_millis(250);
        assert!(!pointer_reader_before(&ACTIVE, deadline, move |_| {
            let _ = started.send(());
            let _ = wait.recv_timeout(Duration::from_secs(5));
            true
        }));
        worker_started.recv_timeout(Duration::from_secs(1)).unwrap();
        // The stalled lookup still holds its slot. Another delivery can
        // fall back to full text without starting a second lookup.
        let next_deadline = Instant::now() + Duration::from_secs(5);
        assert!(!pointer_reader_before(&ACTIVE, next_deadline, |_| true));
        release.send(()).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_probe_reply_client_requires_no_handle_scan() {
        let table = Counting {
            inner: trusted_table(),
            checks: Mutex::default(),
            file_reads: Mutex::default(),
            deadlines: Mutex::default(),
        };
        table.inner.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(11, &["codex", "resume", SESSION])
            },
        );
        assert!(needs_probe_reply_client(&table, UID, SESSION));
        assert!(table.file_reads.lock().unwrap().is_empty());
        assert!(table.checks.lock().unwrap().is_empty());
    }

    // Review (local.rs reply hint): only a Codex that can vouch for its
    // commands makes a reply command possible.
    #[test]
    fn a_trusted_writer_or_legacy_resume_can_reply() {
        let table = trusted_table();
        // A shared app-server with two threads loaded.
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION), lock(OTHER)],
                ..codex_process(10, &["codex", "app-server"])
            },
        );
        assert!(reply_capable(&table, UID, SESSION));
        assert!(reply_capable(&table, UID, OTHER));
        assert!(needs_probe_reply_client(&table, UID, SESSION));
        assert_eq!(
            needs_probe_reply_client(&table, UID, "33333333-3333-4333-8333-333333333333"),
            cfg!(windows)
        );
        table.insert(600, codex_process(10, &["codex", "app-server"]));
        // A TUI holding just this thread's lock.
        table.insert(
            601,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(11, &["codex"])
            },
        );
        assert!(reply_capable(&table, UID, &SESSION.to_uppercase()));
        assert!(needs_probe_reply_client(&table, UID, SESSION));
        table.insert(
            601,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(11, &["codex", "resume", SESSION])
            },
        );
        assert_eq!(
            needs_probe_reply_client(&table, UID, SESSION),
            cfg!(windows)
        );
        assert!(!reply_capable(&table, UID + 1, SESSION));
        assert!(!reply_capable(&table, UID, OTHER));
        // An older Codex without locks, resumed on the thread.
        table.insert(602, codex_process(12, &["codex", "resume", OTHER]));
        assert!(reply_capable(&table, UID, OTHER));
        assert_eq!(needs_probe_reply_client(&table, UID, OTHER), cfg!(windows));
        // A resume whose process holds another thread's lock cannot vouch.
        table.insert(
            602,
            FakeProcess {
                open_files: vec![lock("22222222-2222-3333-4444-555555555555")],
                ..codex_process(12, &["codex", "resume", OTHER])
            },
        );
        assert!(!reply_capable(&table, UID, OTHER));
        assert!(!reply_capable(&table, UID, "not-a-thread"));
    }

    #[test]
    fn legacy_resume_requires_a_completed_scan_without_writer_locks() {
        use crate::relay::process::{OpenFilesError, ProcessSnapshot};
        use std::sync::Arc;

        let cases = [
            ("timeout", Some(OpenFilesError::TimedOut), vec![], false),
            ("saturation", Some(OpenFilesError::Saturated), vec![], false),
            (
                "unavailable",
                Some(OpenFilesError::Unavailable),
                vec![],
                false,
            ),
            ("wrong lock", None, vec![lock(OTHER)], false),
            ("completed empty scan", None, vec![], true),
        ];
        for (case, error, open_files, expected) in cases {
            let table = Arc::new(trusted_table());
            table.insert(
                600,
                FakeProcess {
                    open_files,
                    ..codex_process(10, &["codex", "resume", SESSION])
                },
            );
            if let Some(error) = error {
                table.open_files_errors.lock().unwrap().insert(600, error);
            }
            let paths_first = ProcessSnapshot::new(table.clone());
            let inodes_first = ProcessSnapshot::new(table);
            assert_eq!(inodes_first.scan_opened_files(600).err(), error, "{case}");
            for snapshot in [paths_first, inodes_first] {
                assert_eq!(
                    scan_codex_locked_threads(&snapshot, 600).err(),
                    error,
                    "{case}"
                );
                assert_eq!(reply_capable(&snapshot, UID, SESSION), expected, "{case}");
                assert_eq!(
                    resumed_without_lock(&snapshot, UID, SESSION),
                    expected,
                    "{case}"
                );
                assert_eq!(thread_is_live(&snapshot, UID, SESSION), expected, "{case}");
                assert_eq!(
                    open_threads(&snapshot, UID).contains(SESSION),
                    expected,
                    "{case}"
                );
            }
        }
    }

    // Review (process.rs:208): a command below an `exec` Codex is not an
    // interactive session.
    #[test]
    fn a_command_below_codex_is_not_itself_a_terminal_codex() {
        let table = trusted_table();
        table.insert(
            600,
            FakeProcess {
                open_files: vec![lock(SESSION)],
                ..codex_process(10, &["codex", "exec"])
            },
        );
        table.insert(
            601,
            FakeProcess {
                arguments: vec!["zsh".into()],
                environment: [("CODEX_THREAD_ID".to_string(), SESSION.to_string())].into(),
                ..process(600, 11)
            },
        );
        let sessions = process_sessions(&table, UID, &threads(&[SESSION]));
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().all(|s| !is_terminal_codex(&table, s.pid)));
        assert!(!terminal_thread_is_live(&table, UID, SESSION));
    }
}
