//! Codex caller attribution and ancestry checks for relay-send requests.

use super::{
    codex_process_vouches_for_thread, codex_writer_locks, resume_argument, vouches_from,
    ProcessInfo, ProcessTable, MAX_ANCESTRY,
};

/// What a caller's `CODEX_THREAD_ID` names on the relay-send socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexTag {
    /// The nearest trusted Codex vouches for the thread.
    Named(String),
    /// The nearest trusted Codex is an app-server holding several chats'
    /// locks, the tagged thread's among them: the kernel cannot tell which
    /// chat ran the caller, so the app-server's own record of the command
    /// must (`codex::app_server::watch`).
    Shared {
        thread: String,
        /// The trusted app-server's executable, to ask it through.
        executable: std::path::PathBuf,
        /// The app-server, as read when its locks were.
        app_server: ProcessInfo,
        /// The caller, as read before the app-server was.
        caller: ProcessInfo,
    },
    /// The nearest trusted Codex is an app-server holding several chats'
    /// locks, but not the tagged thread's.
    Ambiguous,
    /// No thread: a missing or invalid tag, no trusted Codex above the
    /// caller, or one that does not vouch for the tag.
    Nobody,
}

/// [`codex_caller_thread`] for a caller carrying `CODEX_THREAD_ID`, with the
/// ambiguity of [`codex_selection_is_ambiguous`] decided from the same single
/// read of the nearest trusted Codex's open files as the thread's voucher,
/// so a chat opened between two reads can neither pass the gate nor be
/// picked.
pub fn codex_tagged_caller(table: &dyn ProcessTable, pid: i32, uid: u32) -> CodexTag {
    let (tag, reason) = codex_tagged_caller_diagnostic(table, pid, uid);
    if let Some(reason) = reason {
        crate::relay::diagnostics::attribution_refused(pid, reason);
    }
    tag
}

fn codex_tag_caller_identity(
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> Result<(ProcessInfo, String), (CodexTag, Option<&'static str>)> {
    let Some(caller) = table.process(pid) else {
        return Err((CodexTag::Nobody, Some("codex_tag_caller_unreadable")));
    };
    if caller.uid != uid {
        return Err((CodexTag::Nobody, Some("codex_tag_caller_wrong_user")));
    }
    let Some(thread) = table.environment_var(pid, "CODEX_THREAD_ID") else {
        return Err((CodexTag::Nobody, Some("codex_tag_thread_id_unreadable")));
    };
    let thread = thread.to_lowercase();
    if !crate::relay::store::is_uuid(&thread) {
        return Err((CodexTag::Nobody, Some("codex_tag_thread_id_invalid")));
    }
    Ok((caller, thread))
}

fn evaluate_trusted_codex_tag(
    table: &dyn ProcessTable,
    pid: i32,
    current: i32,
    process: ProcessInfo,
    caller: ProcessInfo,
    thread: String,
) -> (CodexTag, Option<&'static str>) {
    let files = table.opened_files(current);
    let app_server = table
        .arguments(current)
        .iter()
        .any(|arg| arg == "app-server");
    let locks = codex_writer_locks(&files);
    if table.process(current) != Some(process) || table.process(pid) != Some(caller) {
        return (CodexTag::Nobody, Some("codex_tag_process_changed"));
    }
    if app_server && locks.len() > 1 {
        return match table.executable(current) {
            Some(executable) if locks.contains(&thread) => (
                CodexTag::Shared {
                    thread,
                    executable,
                    app_server: process,
                    caller,
                },
                None,
            ),
            Some(_) => (CodexTag::Ambiguous, Some("codex_tag_thread_lock_missing")),
            None => (
                CodexTag::Ambiguous,
                Some("codex_tag_executable_unreadable"),
            ),
        };
    }
    if vouches_from(&files, &locks, app_server, &thread) {
        (CodexTag::Named(thread), None)
    } else {
        (CodexTag::Nobody, Some("codex_tag_thread_not_vouched"))
    }
}

/// Same decision and process reads as `codex_tagged_caller`, with the exact
/// refusal check retained for diagnostics. No tag or command text escapes.
pub(super) fn codex_tagged_caller_diagnostic(
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> (CodexTag, Option<&'static str>) {
    let (caller, thread) = match codex_tag_caller_identity(table, pid, uid) {
        Ok(identity) => identity,
        Err(refusal) => return refusal,
    };
    let mut current = pid;
    let mut untrusted_codex = false;
    for _ in 0..MAX_ANCESTRY {
        if current <= 1 {
            let reason = if untrusted_codex {
                "codex_tag_executable_untrusted"
            } else {
                "codex_tag_no_trusted_ancestor"
            };
            return (CodexTag::Nobody, Some(reason));
        }
        let Some(process) = table.process(current) else {
            return (CodexTag::Nobody, Some("codex_tag_ancestor_unreadable"));
        };
        if process.uid != uid {
            return (CodexTag::Nobody, Some("codex_tag_ancestor_wrong_user"));
        }
        let executable = table.executable(current);
        let named_codex = executable
            .as_ref()
            .is_some_and(|exe| exe.file_stem().is_some_and(|n| n == "codex"));
        if executable.is_some_and(|exe| table.is_trusted_codex(&exe)) {
            return evaluate_trusted_codex_tag(table, pid, current, process, caller, thread);
        }
        untrusted_codex |= named_codex;
        current = process.parent;
    }
    (CodexTag::Nobody, Some("codex_tag_ancestry_limit"))
}

/// Whether the nearest trusted Codex ancestor of `pid` holds the claimed
/// thread's writer lock. An ordinary Codex must hold that lock alone, or
/// hold it as the root session while every other lock is a team/subagent
/// rollout that names it as parent. A signed app-server can hold several,
/// so its `app-server` argv shape and the particular lock must both match.
/// `CODEX_THREAD_ID` alone proves nothing about an arbitrary process outside
/// that ancestry, and it cannot select a sibling lock of a multi-lock CLI.
pub fn has_codex_writer_for_caller(
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
    thread: &str,
) -> bool {
    let thread = thread.to_lowercase();
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY {
        if current <= 1 {
            return false;
        }
        let Some(process) = table.process(current).filter(|p| p.uid == uid) else {
            return false;
        };
        if table
            .executable(current)
            .is_some_and(|exe| table.is_trusted_codex(&exe))
        {
            let vouched = codex_process_vouches_for_thread(table, current, &thread);
            // File reads happen only for the multi-lock case. The process
            // must still be the one that held the locks.
            return vouched && table.process(current) == Some(process);
        }
        current = process.parent;
    }
    false
}

/// Whether `pid` (itself included) descends from a trusted Codex owned by
/// `uid`.
pub fn has_trusted_codex_ancestor(table: &dyn ProcessTable, pid: i32, uid: u32) -> bool {
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY {
        if current <= 1 {
            return false;
        }
        let Some(process) = table.process(current).filter(|p| p.uid == uid) else {
            return false;
        };
        if table
            .executable(current)
            .is_some_and(|exe| table.is_trusted_codex(&exe))
        {
            return true;
        }
        current = process.parent;
    }
    false
}

/// The Codex thread a caller runs in, from the kernel's view alone.
///
/// A present `CODEX_THREAD_ID` is authoritative: it must be a thread id
/// whose writer lock the nearest trusted Codex ancestor holds (alone for a
/// CLI session, as that CLI's root when its other locks are proven
/// subagents, or among a signed app-server's locks), and the
/// caller must be the same process before and after the check; it never
/// falls through to an ancestor's arguments. Without it, the nearest trusted
/// Codex ancestor's `resume <thread>` names the thread, once that Codex also
/// vouches for it by the writer lock it holds
/// (`codex_process_vouches_for_thread`); a Codex too old to hold writer
/// locks names none.
pub fn codex_caller_thread(table: &dyn ProcessTable, pid: i32, uid: u32) -> Option<String> {
    let caller = table.process(pid).filter(|p| p.uid == uid)?;
    if let Some(thread) = table.environment_var(pid, "CODEX_THREAD_ID") {
        let thread = thread.to_lowercase();
        let valid = crate::relay::store::is_uuid(&thread)
            && has_codex_writer_for_caller(table, pid, uid, &thread)
            && table.process(pid) == Some(caller);
        return valid.then_some(thread);
    }
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY {
        if current <= 1 {
            return None;
        }
        let process = table.process(current).filter(|p| p.uid == uid)?;
        if let Some(exe) = table.executable(current) {
            if table.is_trusted_codex(&exe) {
                let arguments = table.arguments(current);
                // argv is the process's own say; the writer lock it holds is
                // the kernel's. Both must name the thread.
                let thread = resume_argument(&arguments)
                    .map(str::to_lowercase)
                    .filter(|id| crate::relay::store::is_uuid(id))
                    .filter(|id| codex_process_vouches_for_thread(table, current, id));
                // The walk ends at the first Codex: a nested session never
                // takes an outer one's thread.
                return thread.filter(|_| table.process(current) == Some(process));
            }
        }
        current = process.parent;
    }
    None
}

/// Whether `pid` runs an interactive Codex (the TUI that drains `codex
/// queue`), not its app-server, `exec` or `queue` commands.
pub fn is_codex_tui(table: &dyn ProcessTable, pid: i32) -> bool {
    let arguments = table.arguments(pid);
    !arguments
        .iter()
        .any(|a| a == "app-server" || a == "exec" || a == "queue")
}
