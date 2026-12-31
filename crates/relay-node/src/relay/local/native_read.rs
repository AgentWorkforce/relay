//! A read's provider turn is independent of ordinary caller attribution.
use super::*;
use crate::relay::native_consumption::ReadTurn;

struct ReadCaller {
    process: ProcessInfo,
    argv: Vec<String>,
    helper_executable: PathBuf,
    thread: String,
    call: String,
}

impl LocalSessions {
    pub(super) fn native_read_command(
        &self,
        pid: i32,
        target: &Target,
        message_ref: &str,
        helper: &Path,
    ) -> Option<ReadTurn> {
        let table = &*self.table;
        let read_caller = self.verify_read_caller(table, pid, target, message_ref, helper)?;
        let (spawned, server, executable) = self.find_proxied_server(table, read_caller.process)?;
        let witness = codex::app_server::watch::Spawned {
            pid: spawned.pid,
            start: spawned.start,
            start_ms: claude::clear::start_epoch_ms(table.start_clock(), &spawned)?,
            argv: table.arguments(spawned.pid),
        };
        // The one command watcher follows the default home's app-server, so
        // a read in a chat proven in another Codex home has no proof here.
        if !self.codex_in_default_home(&read_caller.thread) {
            return None;
        }
        codex::app_server::watch::ensure(
            &executable,
            &self.config.codex.home,
            &self.config.codex.sqlite_home,
        );
        if !codex::app_server::watch::vouch(
            &read_caller.thread,
            &read_caller.call,
            &witness,
            codex::app_server::watch::ANNOUNCE_WAIT,
        ) {
            return None;
        }
        let turn_id = codex::app_server::watch::consuming_turn(
            &read_caller.thread,
            &read_caller.call,
            &witness,
        )?;
        // Preserve all original kernel identities and the helper's actual
        // executable/argv across the watcher wait. Stdio and unknown turns
        // intentionally have no consumption proof.
        caller_still_unchanged(table, &read_caller, spawned, server, &executable, helper).then_some(
            ReadTurn {
                session_id: read_caller.thread,
                turn_id,
                call_id: read_caller.call,
                pid,
                start: read_caller.process.start,
            },
        )
    }

    fn verify_read_caller(
        &self,
        table: &dyn ProcessTable,
        pid: i32,
        target: &Target,
        message_ref: &str,
        helper: &Path,
    ) -> Option<ReadCaller> {
        if target.kind != SessionKind::Codex || self.openclaw_caller(pid).is_some() {
            return None;
        }
        let caller = table.process(pid)?;
        let argv = table.arguments(pid);
        let helper_executable = table.executable(pid)?;
        if !same_helper_executable(&helper_executable, helper) {
            return None;
        }
        // Only the built-in read command can attest successful output. A
        // generic socket client, even in the same session, cannot do so.
        if caller.uid != self.config.uid
            || !table.is_trusted_native_read_helper(pid, helper)
            || !read_arguments(&argv, message_ref)
        {
            return None;
        }
        let thread = table
            .environment_var(pid, "CODEX_THREAD_ID")?
            .trim()
            .to_lowercase();
        if thread != target.id || !is_uuid(&thread) {
            return None;
        }
        let call = table
            .environment_var(pid, "CODEX_TOOL_CALL_ID")?
            .trim()
            .to_string();
        Some(ReadCaller {
            process: caller,
            argv,
            helper_executable,
            thread,
            call,
        })
    }

    fn find_proxied_server(
        &self,
        table: &dyn ProcessTable,
        caller: ProcessInfo,
    ) -> Option<(ProcessInfo, ProcessInfo, PathBuf)> {
        let mut spawned = caller;
        for _ in 0..MAX_ANCESTRY {
            let parent = table.process(spawned.parent)?;
            if parent.uid != self.config.uid || parent.pid <= 1 {
                return None;
            }
            if codex::processes::is_proxied_app_server(table, parent.pid) {
                let executable = table.executable(parent.pid)?;
                return table
                    .is_trusted_codex(&executable)
                    .then_some((spawned, parent, executable));
            }
            spawned = parent;
        }
        None
    }
}

fn same_helper_executable(helper_executable: &Path, helper: &Path) -> bool {
    helper_executable == helper
        || same_file::is_same_file(helper_executable, helper).unwrap_or(false)
}

fn caller_still_unchanged(
    table: &dyn ProcessTable,
    caller: &ReadCaller,
    spawned: ProcessInfo,
    server: ProcessInfo,
    executable: &Path,
    helper: &Path,
) -> bool {
    let pid = caller.process.pid;
    let processes_match = table.process(pid) == Some(caller.process)
        && table.process(spawned.pid) == Some(spawned)
        && table.process(server.pid) == Some(server);
    let server_matches = table.executable(server.pid).as_deref() == Some(executable)
        && table.is_trusted_codex(executable);
    let helper_matches = table.arguments(pid) == caller.argv
        && table.executable(pid).as_deref() == Some(caller.helper_executable.as_path())
        && table.is_trusted_native_read_helper(pid, helper);
    processes_match && server_matches && helper_matches
}

fn read_arguments(argv: &[String], message_ref: &str) -> bool {
    // Both documented placements of --socket are accepted. No other
    // subcommand/options, inline scripts, or caller-supplied turn fields.
    let mut words = argv.iter().skip(1);
    let mut positional = Vec::new();
    while let Some(word) = words.next() {
        if word == "--socket" {
            if words.next().is_none() {
                return false;
            }
        } else {
            positional.push(word.as_str());
        }
    }
    positional == ["read", message_ref]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_read_requires_the_actual_helper_read_invocation() {
        let args = |words: &[&str]| words.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(read_arguments(
            &args(&["probe", "read", "0123456789ab", "--socket", "/socket"]),
            "0123456789ab"
        ));
        assert!(read_arguments(
            &args(&["probe", "--socket", "/socket", "read", "0123456789ab"]),
            "0123456789ab"
        ));
        for words in [
            vec!["probe", "read", "aaaaaaaaaaaa"],
            vec!["probe", "relay", "socket-request"],
            vec!["probe", "read", "0123456789ab", "--turn", "claimed"],
            vec!["probe", "read", "0123456789ab", "--socket"],
        ] {
            assert!(!read_arguments(&args(&words), "0123456789ab"));
        }
    }
}
