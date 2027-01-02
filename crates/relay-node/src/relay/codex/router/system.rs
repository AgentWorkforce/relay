//! Production routes share the same configured Codex home and exact thread spelling.
use super::*;

impl CodexRoutes for SystemCodexRoutes {
    fn input_store(&self) -> Option<crate::relay::inject::InputStore> {
        Some(crate::relay::inject::InputStore::Codex {
            home: self.config.home.clone(),
            sqlite_home: self.config.sqlite_home.clone(),
        })
    }
    fn progress(&self, thread: &str) -> Option<super::super::stall::Progress> {
        self.turn_progress(thread)
    }

    fn recover_stalled(
        &self,
        thread: &str,
        turn: &str,
        steer: Option<&str>,
        message_id: &str,
        interrupt: bool,
    ) -> Result<app_server::recovery::Recovery, TurnError> {
        self.recover_turn(thread, turn, steer, message_id, interrupt, &|| true)
    }

    fn recover_stalled_checked(
        &self,
        thread: &str,
        turn: &str,
        steer: Option<&str>,
        message_id: &str,
        interrupt: bool,
        admit: &dyn Fn() -> bool,
    ) -> Result<app_server::recovery::Recovery, TurnError> {
        self.recover_turn(thread, turn, steer, message_id, interrupt, admit)
    }

    fn native_window_owner(&self, thread: &str) -> Option<String> {
        hosts::window_owner(&self.config.ipc_socket, &self.spelled(thread))
    }

    fn native_recorded(&self, thread: &str, message_id: &str) -> bool {
        native::recorded(&self.config, thread, message_id)
    }

    fn native_receipts(&self) -> Option<PathBuf> {
        Some(native::receipts(&self.config))
    }

    fn native_window(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Result<bool, TurnError> {
        hosts::window_native_turn(
            &self.config.ipc_socket,
            &self.spelled(thread),
            text,
            message_id,
            owner,
            admit,
        )
    }
    fn native_window_with_receipt(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
    ) -> Result<bool, TurnError> {
        let spelled = self.spelled(thread);
        hosts::window_native_turn_with_receipt(
            &self.config.ipc_socket,
            &spelled,
            text,
            message_id,
            owner,
            admit,
            &|receipt| {
                if let Some(receipt) = canonical_native_receipt(receipt, &spelled, thread) {
                    accepted(receipt);
                }
            },
        )
    }

    fn native_window_fast(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Result<bool, TurnError> {
        hosts::window_native_turn_fast(
            &self.config.ipc_socket,
            &self.spelled(thread),
            text,
            message_id,
            owner,
            admit,
        )
    }
    fn native_window_fast_until(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        deadline: std::time::Instant,
    ) -> Result<bool, TurnError> {
        hosts::window_native_turn_fast_until(
            &self.config.ipc_socket,
            &self.spelled(thread),
            text,
            message_id,
            owner,
            admit,
            deadline,
        )
    }
    fn native_window_fast_until_with_receipt(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        deadline: std::time::Instant,
        accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
    ) -> Result<bool, TurnError> {
        let spelled = self.spelled(thread);
        hosts::window_native_turn_fast_until_with_receipt(
            &self.config.ipc_socket,
            &spelled,
            text,
            message_id,
            owner,
            admit,
            deadline,
            &|receipt| {
                if let Some(receipt) = canonical_native_receipt(receipt, &spelled, thread) {
                    accepted(receipt);
                }
            },
        )
    }
    fn native_window_fast_with_receipt(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
    ) -> Result<bool, TurnError> {
        let spelled = self.spelled(thread);
        hosts::window_native_turn_fast_with_receipt(
            &self.config.ipc_socket,
            &spelled,
            text,
            message_id,
            owner,
            admit,
            &|receipt| {
                if let Some(receipt) = canonical_native_receipt(receipt, &spelled, thread) {
                    accepted(receipt);
                }
            },
        )
    }

    fn recorded(&self, thread: &str, message_ref: &str) -> bool {
        rollout::recorded(&self.config, thread, message_ref)
    }

    fn hidden_waiting(&self, thread: &str, message_ref: &str) -> bool {
        rollout::hidden_waiting(&self.config, thread, message_ref)
    }

    fn hidden_refs(&self, thread: &str) -> Vec<String> {
        rollout::hidden_refs(&self.config, thread)
    }

    fn queue_waiting(&self, thread: &str, message_ref: &str) -> Option<bool> {
        queue::is_waiting(&self.config, thread, message_ref)
    }

    fn relay_waiting(&self, thread: &str) -> Option<bool> {
        queue::relay_waiting(&self.config, thread)
    }

    fn idle(&self, thread: &str) -> bool {
        rollout::idle(&self.config, thread)
    }

    fn app_server(&self, thread: &str, text: &str, message_id: &str) -> Result<bool, TurnError> {
        let hide = match crate::relay::codex::compact::enabled() {
            true => app_server::Hide::IfAble,
            false => app_server::Hide::Never,
        };
        self.app_server_turn(thread, text, message_id, hide, false)
    }

    fn app_server_spawned(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
    ) -> Result<bool, TurnError> {
        let hide = if crate::relay::codex::compact::enabled() {
            app_server::Hide::IfAble
        } else {
            app_server::Hide::Never
        };
        self.app_server_turn(thread, text, message_id, hide, true)
    }

    fn app_server_hidden(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
    ) -> Result<bool, TurnError> {
        self.app_server_turn(thread, text, message_id, app_server::Hide::Only, false)
    }

    fn window(&self, thread: &str, text: &str, message_id: &str) -> Result<bool, TurnError> {
        window_turn(
            &self.config.ipc_socket,
            &self.spelled(thread),
            text,
            message_id,
        )
    }

    fn t3_supported(&self) -> bool {
        self.table.start_clock() == crate::relay::process::StartClock::Windows
    }

    fn t3_owns(&self, thread: &str) -> bool {
        self.t3_supported()
            && super::super::t3::verified_thread(
                &self.config,
                self.table.as_ref(),
                self.uid,
                thread,
            )
            .is_some()
    }

    fn t3_turn(
        &self,
        thread: &str,
        text: &str,
        admit: &mut dyn FnMut() -> bool,
    ) -> Result<Option<T3Handoff>, TurnError> {
        let table = self.table.as_ref();
        let Some(target) = super::super::t3::verified_thread(&self.config, table, self.uid, thread)
        else {
            return Ok(None);
        };
        target.send(table, text, admit)
    }

    fn t3_run_ended(&self, thread: &str, handoff: &T3Handoff) -> bool {
        let table = self.table.as_ref();
        super::super::t3::verified_thread(&self.config, table, self.uid, thread)
            .is_some_and(|target| target.run_ended(table, handoff))
    }

    fn terminal_live(&self, thread: &str) -> bool {
        processes::terminal_live(self.table.as_ref(), self.uid, thread, Some(&self.config))
    }

    fn thread_live(&self, thread: &str) -> bool {
        processes::thread_is_live(self.table.as_ref(), self.uid, thread)
    }

    fn conductor_owned(&self, thread: &str) -> bool {
        processes::conductor_executable(self.table.as_ref(), self.uid, thread).is_some()
    }

    fn queue_send(&self, thread: &str, text: &str) -> Result<(), QueueError> {
        if !queue::is_thread_id(thread) {
            return Err(QueueError::Failed("not a Codex thread id".into()));
        }
        let arguments = queue::arguments(&self.spelled(thread), text);
        let executable = self.queue_executable(thread)?;
        match self.runner.run_in_home(
            &executable,
            &arguments,
            QUEUE_TIMEOUT,
            &self.config.home,
            &self.config.sqlite_home,
        ) {
            RunOutcome::Exited {
                code,
                stdout,
                stderr,
            } => match queue::outcome(code, &stdout, &stderr) {
                queue::Outcome::Queued { .. } => Ok(()),
                queue::Outcome::Failed(reason) => Err(QueueError::Failed(reason)),
            },
            RunOutcome::TimedOut | RunOutcome::InputIncomplete => Err(QueueError::TimedOut),
            RunOutcome::NotStarted(_) => Err(QueueError::NotInstalled),
        }
    }

    fn cleanup(&self, thread: &str, message_ref: &str) {
        queue::remove_owned(&self.config, thread, message_ref);
    }
}

impl SystemCodexRoutes {
    fn queue_executable(&self, thread: &str) -> Result<PathBuf, QueueError> {
        use processes::QueueHost;
        let table = self.table.as_ref();
        let host = processes::queue_host(table, self.uid, thread, &self.config);
        let hosted = host.as_ref().map(|host| match host {
            QueueHost::Bundled(path) => path,
            QueueHost::OpenIdea(server) => &server.executable,
        });
        let executable = hosted
            .map(PathBuf::as_path)
            .into_iter()
            .chain(self.config.executable())
            .find(|path| self.supports_queue(path))
            .map(Path::to_path_buf)
            .or_else(|| self.terminal_queue_executable(thread))
            .ok_or(QueueError::NotInstalled)?;
        // Both the host and the fallback CLI may need a slow support probe.
        if let Some(QueueHost::OpenIdea(server)) = host {
            if !server.current(table, &self.config, thread) {
                return Err(QueueError::Failed("OpenIDEA's Codex writer changed".into()));
            }
        }
        Ok(executable)
    }

    /// Orca can launch a Codex that the background core cannot find on PATH.
    /// Borrow only the verified terminal's binary, never its environment or
    /// its launch flags. In particular, `codex queue` rejects `--no-daemon`.
    fn terminal_queue_executable(&self, thread: &str) -> Option<PathBuf> {
        use super::super::stop_hook::trust::live;
        use crate::relay::process::codex_runtime_proofs;

        let table = self.table.as_ref();
        let home = self.config.home.canonicalize().ok()?;
        let proof = codex_runtime_proofs(table, self.uid, &home)
            .into_iter()
            .find(|proof| proof.thread().eq_ignore_ascii_case(thread))?;
        let pid = proof.process_id();
        if !live::terminal_home_matches(table, pid, &home, std::env::home_dir().as_deref())
            || live::sqlite_home(table, pid, &home).ok()?
                != self.config.sqlite_home.canonicalize().ok()?
        {
            return None;
        }
        let executable = proof.terminal_executable(table, self.uid, &home)?;
        if self.config.executable() == Some(executable) || !self.supports_queue(executable) {
            return None;
        }
        // The support probe may have taken seconds.
        proof
            .terminal_executable(table, self.uid, &home)
            .map(Path::to_owned)
    }
}

fn canonical_native_receipt(
    mut receipt: super::super::TurnReceipt,
    submitted: &str,
    canonical: &str,
) -> Option<super::super::TurnReceipt> {
    if receipt.thread_id != submitted {
        return None;
    }
    receipt.thread_id = canonical.to_owned();
    Some(receipt)
}

#[cfg(test)]
#[test]
fn native_receipt_uses_canonical_thread_after_exact_ipc_match() {
    let submitted = "AAAAAAAA-BBBB-4CCC-8DDD-EEEEEEEEEEEE";
    let canonical = submitted.to_ascii_lowercase();
    let receipt = super::super::TurnReceipt::new(submitted, "turn", "message").unwrap();
    assert!(canonical_native_receipt(receipt.clone(), "foreign", &canonical).is_none());
    let result = canonical_native_receipt(receipt, submitted, &canonical).unwrap();
    assert_eq!(result.thread_id, canonical);
    assert_eq!(result.turn_id, "turn");
    assert_eq!(result.client_message_id, "message");
}
