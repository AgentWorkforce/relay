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
    if pids.is_empty() {
        return BTreeSet::new();
    }
    let mut trust = Trust::default();
    let mut held = BTreeSet::new();
    for pid in pids {
        match threads_shown(table, uid, pid, &mut trust) {
            Some(shown) => held.extend(shown),
            None => return BTreeSet::new(),
        }
    }
    // It reads the locks again, but only to add to those: one this second
    // look fails to read was held a moment ago.
    held.extend(
        process_sessions(table, uid, threads)
            .into_iter()
            .map(|session| session.thread),
    );
    threads.difference(&held).cloned().collect()
}

/// The threads whose locks `pid` holds, or `None` when it may be a Codex with
/// a thread open that they do not show. A server without locks has no thread
/// loaded, and the Codex app keeps some open all day. Any other Codex without
/// one may be too old to hold locks, or have no thread yet; the two look the
/// same.
fn threads_shown(
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    trust: &mut Trust,
) -> Option<BTreeSet<String>> {
    let nothing = |may_hide: bool| (!may_hide).then(BTreeSet::new);
    let named_codex = |path: &Path| {
        path.file_stem()
            .is_some_and(|name| name.eq_ignore_ascii_case("codex"))
    };
    let Some(process) = table.process(pid) else {
        // Not even its user can be read, as for many of the system's own.
        return nothing(
            table.executable(pid).is_some_and(|exe| named_codex(&exe)) && !table.process_gone(pid),
        );
    };
    if process.uid != uid || table.zombie(pid) {
        return nothing(false);
    }
    let Some(executable) = table.executable(pid) else {
        // With neither to go by, it could be anything.
        let arguments = table.arguments(pid);
        return nothing(
            arguments
                .first()
                .is_none_or(|program| named_codex(Path::new(program))),
        );
    };
    if !trust.trusted(table, &executable) {
        return nothing(named_codex(&executable));
    }
    let locked = scan_codex_locked_threads(table, pid).ok()?;
    (!locked.is_empty() || is_server(&table.arguments(pid))).then_some(locked)
}

/// Codex's options that take the argument after them.
const WITH_VALUE: [&str; 17] = [
    "-c",
    "--config",
    "--enable",
    "--disable",
    "--remote",
    "--remote-auth-token-env",
    "-m",
    "--model",
    "--local-provider",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-C",
    "--cd",
    "-a",
    "--ask-for-approval",
];
/// Those that take none.
const ALONE: [&str; 3] = ["--strict-config", "--oss", "--search"];

/// Whether a Codex command line runs one of its servers: its first argument
/// that is no option, or an option's value, says so. Any other may be a
/// prompt, so after an option not known here it is not taken for one.
fn is_server(arguments: &[String]) -> bool {
    let mut rest = arguments.iter().skip(1).map(String::as_str);
    while let Some(argument) = rest.next() {
        if WITH_VALUE.contains(&argument) {
            rest.next();
        } else if !ALONE.contains(&argument)
            && !(argument.starts_with("--") && argument.contains('='))
        {
            return matches!(argument, "app-server" | "exec-server" | "mcp-server");
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{CommandLine, OpenFilesError, ProcessInfo, StartClock};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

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

    #[test]
    fn only_a_server_subcommand_is_a_server() {
        let server =
            |line: &str| is_server(&line.split(' ').map(str::to_string).collect::<Vec<_>>());
        assert!(server("codex app-server"));
        assert!(server("codex -c features.a=b app-server --flag -c c=d"));
        assert!(server("codex -c a=b --enable proxy -c c=d exec-server"));
        assert!(server("codex --config=a=b mcp-server"));
        assert!(!server("codex"));
        assert!(!server("codex explain app-server"));
        assert!(!server("codex resume app-server"));
        assert!(!server("codex --model app-server"));
        assert!(!server("codex -p app-server fix it"));
        assert!(!server("codex --added-later app-server"));
    }

    /// A running Codex whose locks can be read only so many times.
    struct Flaky(AtomicUsize);

    const THREAD: &str = "11111111-2222-3333-4444-555555555555";

    impl ProcessTable for Flaky {
        fn process(&self, pid: i32) -> Option<ProcessInfo> {
            Some(ProcessInfo {
                pid,
                parent: 1,
                uid: 501,
                start: 1,
            })
        }
        fn all_pids(&self) -> Vec<i32> {
            vec![7]
        }
        fn executable(&self, _: i32) -> Option<PathBuf> {
            Some("/opt/bin/codex".into())
        }
        fn is_trusted_codex(&self, _: &Path) -> bool {
            true
        }
        fn command_line(&self, _: i32) -> CommandLine {
            CommandLine::default()
        }
        fn open_files(&self, _: i32) -> Vec<PathBuf> {
            vec![format!("/h/thread-writer-locks/{THREAD}.lock").into()]
        }
        fn scan_open_files(&self, pid: i32) -> Result<Vec<PathBuf>, OpenFilesError> {
            self.0
                .fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1))
                .map_err(|_| OpenFilesError::TimedOut)?;
            Ok(self.open_files(pid))
        }
        fn cwd(&self, _: i32) -> Option<PathBuf> {
            None
        }
        fn start_clock(&self) -> StartClock {
            StartClock::Ticks
        }
    }

    #[test]
    fn a_lock_read_once_is_held_though_the_next_read_fails() {
        let threads = BTreeSet::from([THREAD.to_string()]);
        for reads in 0..3 {
            let table = Flaky(reads.into());
            assert!(unheld_threads(&table, 501, &threads).is_empty(), "{reads}");
        }
    }
}
