//! Showing that no process holds a Codex thread, which not finding one is not.

use super::{process_sessions, Trust};
use crate::relay::process::{scan_codex_locked_threads, ProcessTable};
use std::collections::BTreeSet;
use std::path::Path;

/// Those of `threads` (lowercase ids) that no process holds, or none when
/// this pass cannot show it: some Codex of this user could not be read, or
/// may hold a thread it does not name. Not finding a thread is no proof.
pub(crate) fn unheld_threads(
    table: &dyn ProcessTable,
    uid: u32,
    threads: &BTreeSet<String>,
) -> BTreeSet<String> {
    if threads.is_empty() {
        return BTreeSet::new();
    }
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
    let named_codex = |path: &Path| {
        path.file_stem()
            .is_some_and(|name| name.eq_ignore_ascii_case("codex"))
    };
    let Some(process) = table.process(pid) else {
        // Not even its user can be read, as for many of the system's own.
        return table.executable(pid).is_some_and(|exe| named_codex(&exe))
            && !table.process_gone(pid);
    };
    if process.uid != uid || table.zombie(pid) {
        return false;
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{CommandLine, ProcessInfo, StartClock};
    use std::path::PathBuf;

    /// A process listed by the kernel that tells nothing but its program.
    struct Unreadable {
        program: &'static str,
        gone: bool,
    }

    impl ProcessTable for Unreadable {
        fn process(&self, _: i32) -> Option<ProcessInfo> {
            None
        }
        fn process_gone(&self, _: i32) -> bool {
            self.gone
        }
        fn all_pids(&self) -> Vec<i32> {
            vec![7]
        }
        fn executable(&self, _: i32) -> Option<PathBuf> {
            Some(self.program.into())
        }
        fn is_trusted_codex(&self, _: &Path) -> bool {
            true
        }
        fn command_line(&self, _: i32) -> CommandLine {
            CommandLine::default()
        }
        fn open_files(&self, _: i32) -> Vec<PathBuf> {
            Vec::new()
        }
        fn cwd(&self, _: i32) -> Option<PathBuf> {
            None
        }
        fn start_clock(&self) -> StartClock {
            StartClock::Ticks
        }
    }

    #[test]
    fn only_a_codex_still_there_leaves_threads_unproven_when_unreadable() {
        let threads = BTreeSet::from(["11111111-2222-3333-4444-555555555555".to_string()]);
        let unheld = |program, gone| unheld_threads(&Unreadable { program, gone }, 501, &threads);
        assert!(unheld("/opt/bin/codex", false).is_empty());
        assert_eq!(unheld("/opt/bin/codex", true), threads);
        assert_eq!(unheld("/usr/libexec/other", false), threads);
    }
}
