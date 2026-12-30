//! Witness verification for shared Codex app-servers: managed command
//! watcher vouching and transcript-rollout vouching when an app-server
//! cannot accept a second watcher client.

use super::*;

fn held_rollouts_miss(refusal: codex::app_server::transcript::HeldRolloutsRefusal) -> CallerMiss {
    use crate::relay::sessions::CodexWitnessRefusal as Witness;
    use codex::app_server::transcript::HeldRolloutsRefusal as Held;
    match refusal {
        Held::AbsentWithoutShutdownProof => CallerMiss::CodexHistoryUnavailable,
        Held::ConflictingRollouts => CallerMiss::CodexWitness(Witness::ConflictingRollouts),
        Held::RecordedWithoutRollout => CallerMiss::CodexWitness(Witness::RecordedWithoutRollout),
        Held::UninspectableStore => CallerMiss::CodexWitness(Witness::UninspectableStore),
    }
}

fn held_rollouts_detail(
    refusal: codex::app_server::transcript::HeldRolloutsRefusal,
) -> &'static str {
    use codex::app_server::transcript::HeldRolloutsRefusal as Held;
    match refusal {
        Held::ConflictingRollouts => "the open rollouts disagree",
        Held::AbsentWithoutShutdownProof => {
            "a held chat has no rollout and store absence cannot prove shutdown"
        }
        Held::RecordedWithoutRollout => "a recorded held chat has no open rollout",
        Held::UninspectableStore => {
            "a held chat has no rollout and its Codex stores cannot prove it empty"
        }
    }
}

fn transcript_refusal_miss(refusal: codex::app_server::transcript::Refusal) -> CallerMiss {
    use crate::relay::sessions::CodexWitnessRefusal as Witness;
    use codex::app_server::transcript::Refusal;
    CallerMiss::CodexWitness(match refusal {
        Refusal::NoOpenRollout => Witness::NoOpenRollout,
        Refusal::Unknown(_) => Witness::UnreadableTranscript,
        Refusal::NotSeen => Witness::CommandNotSeen,
        Refusal::OtherChats(_) => Witness::OtherChats,
        Refusal::AlreadyBound => Witness::AlreadyBound,
    })
}

fn locked_codex_threads(open: &[crate::relay::process::OpenedFile]) -> BTreeSet<String> {
    open.iter()
        .filter_map(|file| crate::relay::process::codex_thread_of_lock(&file.path))
        .collect()
}

fn spawned_under_app_server(
    table: &dyn ProcessTable,
    caller: &ProcessInfo,
    app_server: &ProcessInfo,
) -> Option<ProcessInfo> {
    let mut spawned = *caller;
    let mut steps = 0;
    while spawned.parent != app_server.pid {
        steps += 1;
        match table.process(spawned.parent) {
            Some(parent) if steps < MAX_ANCESTRY && parent.pid > 1 => spawned = parent,
            _ => return None,
        }
    }
    Some(spawned)
}

fn witness_unchanged(
    table: &dyn ProcessTable,
    caller: &ProcessInfo,
    spawned: &ProcessInfo,
    app_server: &ProcessInfo,
) -> Option<&'static str> {
    if table.process(caller.pid) != Some(*caller) {
        Some("codex_shared_caller_changed_after_witness")
    } else if table.process(spawned.pid) != Some(*spawned) {
        Some("codex_shared_child_changed_after_witness")
    } else if table.process(app_server.pid) != Some(*app_server) {
        Some("codex_shared_host_changed_after_witness")
    } else {
        None
    }
}

fn start_clock_slack_ms(clock: crate::relay::process::StartClock) -> u64 {
    match clock {
        crate::relay::process::StartClock::Ticks => 1_100,
        crate::relay::process::StartClock::Micros | crate::relay::process::StartClock::Windows => {
            50
        }
    }
}

fn durable_history_for_app_server(
    table: &dyn ProcessTable,
    app_server_pid: i32,
    base: &CodexConfig,
    threads: &BTreeSet<String>,
) -> codex::rollout::DurableHistory {
    // The app-server may use a different CODEX_HOME or
    // CODEX_SQLITE_HOME from the relay. Only its own inspectable
    // stores can prove that these locked chats have no durable
    // history requiring another pending-call check.
    let Ok(home) = codex::stop_hook::trust::live::process_home(table, app_server_pid, None) else {
        return codex::rollout::DurableHistory::Uninspectable;
    };
    let Ok(sqlite_home) =
        codex::stop_hook::trust::live::sqlite_home(table, app_server_pid, &home)
    else {
        return codex::rollout::DurableHistory::Uninspectable;
    };
    let config = CodexConfig {
        home,
        sqlite_home,
        ..base.clone()
    };
    codex::rollout::durable_history(&config, threads)
}

fn refuse_shared(pid: i32, code: &'static str) -> Result<bool, CallerMiss> {
    crate::relay::diagnostics::attribution_refused(pid, code);
    Ok(false)
}

impl LocalSessions {
    /// Whether the shared Codex app-server's chat `thread` started the
    /// command `caller` belongs to, and the caller's ancestor directly under
    /// `app_server` is the process started for it. The managed daemon
    /// (`--listen unix://`) is asked (`codex::app_server::watch::vouch`): the
    /// caller's `CODEX_TOOL_CALL_ID` must name a command it announced for that
    /// chat. Any other app-server (one the ChatGPT desktop app runs over
    /// stdio, say) accepts no second client, so the transcripts of the chats
    /// it holds decide instead (`codex::app_server::transcript::vouch`).
    /// Every process read is the same one after the wait.
    pub(super) fn shared_codex_caller(
        &self,
        caller: &crate::relay::process::ProcessInfo,
        app_server: &crate::relay::process::ProcessInfo,
        thread: &str,
        executable: &Path,
    ) -> Result<bool, CallerMiss> {
        let table = &*self.table;
        let pid = caller.pid;
        if table.process(pid) != Some(*caller) {
            return refuse_shared(pid, "codex_shared_caller_changed");
        }
        // The caller's ancestor whose parent is the app-server: the process
        // the app-server started for a command.
        let Some(spawned) = spawned_under_app_server(table, caller, app_server) else {
            return refuse_shared(pid, "codex_shared_ancestry_unproven");
        };
        let Some(start_ms) =
            crate::relay::claude::clear::start_epoch_ms(table.start_clock(), &spawned)
        else {
            return refuse_shared(pid, "codex_shared_start_time_unavailable");
        };
        let witness = codex::app_server::watch::Spawned {
            pid: spawned.pid,
            start: spawned.start,
            start_ms,
            argv: table.arguments(spawned.pid),
        };
        let vouched = if codex::processes::is_proxied_app_server(table, app_server.pid) {
            self.vouch_proxied_app_server(pid, thread, executable, &witness)
        } else {
            self.transcript_vouches(app_server, thread, &witness)
        };
        // The recovery reason, like a positive identity, must describe the
        // same native caller and host inspected above.
        if let Some(code) = witness_unchanged(table, caller, &spawned, app_server) {
            return refuse_shared(pid, code);
        }
        vouched
    }

    fn vouch_proxied_app_server(
        &self,
        pid: i32,
        thread: &str,
        executable: &Path,
        witness: &codex::app_server::watch::Spawned,
    ) -> Result<bool, CallerMiss> {
        let Some(call) = self
            .table
            .environment_var(pid, "CODEX_TOOL_CALL_ID")
            .map(|call| call.trim().to_string())
        else {
            return refuse_shared(pid, "codex_shared_tool_call_id_unreadable");
        };
        // The one command watcher follows the default home's app-server
        // (`watch::ensure` reconnects on another target), so a chat
        // proven in another Codex home, or not proven in one, is not
        // vouched for here.
        if !self.codex_in_default_home(thread) {
            return refuse_shared(pid, "codex_shared_non_default_home");
        }
        codex::app_server::watch::ensure(
            executable,
            &self.config.codex.home,
            &self.config.codex.sqlite_home,
        );
        match codex::app_server::watch::vouch_diagnostic(
            thread,
            &call,
            witness,
            codex::app_server::watch::ANNOUNCE_WAIT,
        ) {
            Ok(()) => Ok(true),
            Err(reason) => refuse_shared(pid, reason),
        }
    }

    /// Whether the transcripts of the chats an app-server that cannot be
    /// watched holds name `thread` as the chat that started `spawned`
    /// (`codex::app_server::transcript`). The rollouts read are the ones the
    /// app-server itself has open, one for each writer lock it holds.
    pub(super) fn transcript_vouches(
        &self,
        app_server: &crate::relay::process::ProcessInfo,
        thread: &str,
        spawned: &codex::app_server::watch::Spawned,
    ) -> Result<bool, CallerMiss> {
        use codex::app_server::transcript;
        let table = &*self.table;
        let open = table.opened_files(app_server.pid);
        let locks = locked_codex_threads(&open);
        if !locks.contains(thread) {
            return refuse_shared(spawned.pid, "codex_transcript_thread_lock_missing");
        }
        let history = |threads: &BTreeSet<String>| {
            durable_history_for_app_server(table, app_server.pid, &self.config.codex, threads)
        };
        let held = match transcript::held_rollouts(&locks, &open, history) {
            Ok(held) => held,
            Err(refusal) => {
                crate::relay::diagnostics::write(format_args!(
                    "codex transcript witness: refused {thread}: {refusal:?}: {}",
                    held_rollouts_detail(refusal)
                ));
                return Err(held_rollouts_miss(refusal));
            }
        };
        // Linux reads its boot time in whole seconds, so a process's start
        // there can show up to a second early or late.
        let slack_ms = i64::try_from(start_clock_slack_ms(table.start_clock())).unwrap_or(i64::MAX);
        match transcript::vouch(
            held.rollouts(),
            thread,
            spawned,
            slack_ms,
            codex::app_server::watch::ANNOUNCE_WAIT,
        ) {
            // The chats the app-server holds must be the ones read: a chat
            // that opened meanwhile was never checked.
            Ok(()) => self.verify_transcript_reread(app_server.pid, thread, &held, &history),
            Err(refusal) => {
                crate::relay::diagnostics::write(format_args!(
                    "codex transcript witness: refused {thread} for pid {}: {refusal:?}",
                    spawned.pid
                ));
                Err(transcript_refusal_miss(refusal))
            }
        }
    }

    fn verify_transcript_reread(
        &self,
        app_server_pid: i32,
        thread: &str,
        held: &codex::app_server::transcript::HeldRollouts,
        history: &impl Fn(&BTreeSet<String>) -> codex::rollout::DurableHistory,
    ) -> Result<bool, CallerMiss> {
        let open = self.table.opened_files(app_server_pid);
        let locks = locked_codex_threads(&open);
        match codex::app_server::transcript::held_rollouts(&locks, &open, history) {
            Ok(current) if current == *held => Ok(true),
            Err(refusal) => {
                crate::relay::diagnostics::write(format_args!(
                    "codex transcript witness: refused {thread} on reread: {refusal:?}"
                ));
                Err(held_rollouts_miss(refusal))
            }
            _ => {
                crate::relay::diagnostics::write(format_args!(
                    "codex transcript witness: refused {thread}: the held chats changed while reading"
                ));
                Err(CallerMiss::CodexWitness(
                    crate::relay::sessions::CodexWitnessRefusal::HeldChatsChanged,
                ))
            }
        }
    }
}
