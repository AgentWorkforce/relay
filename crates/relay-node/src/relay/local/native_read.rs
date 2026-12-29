//! A read's provider turn is independent of ordinary caller attribution.
use super::*;
use crate::relay::native_consumption::ReadTurn;

impl LocalSessions {
    pub(super) fn native_read_command(
        &self,
        pid: i32,
        target: &Target,
        message_ref: &str,
        helper: &Path,
    ) -> Option<ReadTurn> {
        let table = &*self.table;
        if target.kind != SessionKind::Codex || self.openclaw_caller(pid).is_some() {
            return None;
        }
        let caller = table.process(pid)?;
        let argv = table.arguments(pid);
        let helper_executable = table.executable(pid)?;
        if helper_executable != helper
            && !same_file::is_same_file(&helper_executable, helper).unwrap_or(false)
        {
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
        let mut spawned = caller;
        let mut server = None;
        for _ in 0..MAX_ANCESTRY {
            let parent = table.process(spawned.parent)?;
            if parent.uid != self.config.uid || parent.pid <= 1 {
                return None;
            }
            if codex::processes::is_proxied_app_server(table, parent.pid) {
                server = Some(parent);
                break;
            }
            spawned = parent;
        }
        let server = server?;
        let executable = table.executable(server.pid)?;
        if !table.is_trusted_codex(&executable) {
            return None;
        }
        let witness = codex::app_server::watch::Spawned {
            pid: spawned.pid,
            start: spawned.start,
            start_ms: claude::clear::start_epoch_ms(table.start_clock(), &spawned)?,
            argv: table.arguments(spawned.pid),
        };
        // The one command watcher follows the default home's app-server, so
        // a read in a chat proven in another Codex home has no proof here.
        if !self.codex_in_default_home(&thread) {
            return None;
        }
        codex::app_server::watch::ensure(
            &executable,
            &self.config.codex.home,
            &self.config.codex.sqlite_home,
        );
        if !codex::app_server::watch::vouch(
            &thread,
            &call,
            &witness,
            codex::app_server::watch::ANNOUNCE_WAIT,
        ) {
            return None;
        }
        let turn_id = codex::app_server::watch::consuming_turn(&thread, &call, &witness)?;
        // Preserve all original kernel identities and the helper's actual
        // executable/argv across the watcher wait. Stdio and unknown turns
        // intentionally have no consumption proof.
        (table.process(pid) == Some(caller)
            && table.process(spawned.pid) == Some(spawned)
            && table.process(server.pid) == Some(server)
            && table.executable(server.pid).as_ref() == Some(&executable)
            && table.is_trusted_codex(&executable)
            && table.arguments(pid) == argv
            && table.executable(pid).as_ref() == Some(&helper_executable)
            && table.is_trusted_native_read_helper(pid, helper))
        .then_some(ReadTurn {
            session_id: thread,
            turn_id,
            call_id: call,
            pid,
            start: caller.start,
        })
    }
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
