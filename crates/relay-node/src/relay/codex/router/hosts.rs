//! App-server and window hosts used after the router checks turn ordering.

use super::*;

pub(super) fn window_owner(socket: &Path, thread: &str) -> Option<String> {
    let mut session = ipc::Session::connect(socket).ok()?;
    session.owners(&[thread.to_string()]).ok()?.remove(thread)
}

/// The existing window starts the normal user turn and retains its approval
/// connection. A loaded app-server alone can have no subscribers: never use
/// it as fallback or attach a new approval driver here.
pub(super) fn window_native_turn(
    socket: &Path,
    thread: &str,
    text: &str,
    message_id: &str,
    expected_owner: &str,
    admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
) -> Result<bool, TurnError> {
    window_native_turn_with_speed(
        socket,
        thread,
        text,
        message_id,
        expected_owner,
        admit,
        false,
        None,
        None,
    )
}

pub(super) fn window_native_turn_with_receipt(
    socket: &Path,
    thread: &str,
    text: &str,
    message_id: &str,
    expected_owner: &str,
    admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
) -> Result<bool, TurnError> {
    window_native_turn_with_speed(
        socket,
        thread,
        text,
        message_id,
        expected_owner,
        admit,
        false,
        None,
        Some(accepted),
    )
}

/// Staged fast-tier form of the exact native window turn. Callers must verify
/// the Cloud-issued binding before selecting it.
#[allow(dead_code)]
pub(super) fn window_native_turn_fast(
    socket: &Path,
    thread: &str,
    text: &str,
    message_id: &str,
    expected_owner: &str,
    admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
) -> Result<bool, TurnError> {
    window_native_turn_with_speed(
        socket,
        thread,
        text,
        message_id,
        expected_owner,
        admit,
        true,
        None,
        None,
    )
}

/// The host verifies expiry after discovering its exact owner and immediately
/// before start-turn. Expiry changes only the service tier, never delivery.
pub(super) fn window_native_turn_fast_until(
    socket: &Path,
    thread: &str,
    text: &str,
    message_id: &str,
    expected_owner: &str,
    admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    deadline: std::time::Instant,
) -> Result<bool, TurnError> {
    window_native_turn_with_speed(
        socket,
        thread,
        text,
        message_id,
        expected_owner,
        admit,
        true,
        Some(deadline),
        None,
    )
}

pub(super) fn window_native_turn_fast_until_with_receipt(
    socket: &Path,
    thread: &str,
    text: &str,
    message_id: &str,
    expected_owner: &str,
    admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    deadline: std::time::Instant,
    accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
) -> Result<bool, TurnError> {
    window_native_turn_with_speed(
        socket,
        thread,
        text,
        message_id,
        expected_owner,
        admit,
        true,
        Some(deadline),
        Some(accepted),
    )
}

#[allow(dead_code)]
pub(super) fn window_native_turn_fast_with_receipt(
    socket: &Path,
    thread: &str,
    text: &str,
    message_id: &str,
    expected_owner: &str,
    admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
) -> Result<bool, TurnError> {
    window_native_turn_with_speed(
        socket,
        thread,
        text,
        message_id,
        expected_owner,
        admit,
        true,
        None,
        Some(accepted),
    )
}

fn window_native_turn_with_speed(
    socket: &Path,
    thread: &str,
    text: &str,
    message_id: &str,
    expected_owner: &str,
    admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    fast: bool,
    deadline: Option<std::time::Instant>,
    accepted: Option<&(dyn Fn(super::super::TurnReceipt) + Send + Sync)>,
) -> Result<bool, TurnError> {
    let mut session = match ipc::Session::connect(socket) {
        Ok(session) => session,
        Err(_) => return Ok(false),
    };
    let owners = match session.owners(&[thread.to_string()]) {
        Ok(owners) => owners,
        Err(_) => return Ok(false),
    };
    if owners.get(thread).map(String::as_str) != Some(expected_owner) || !admit.check().is_ok() {
        return Ok(false);
    }
    let started = if fast && deadline.is_none_or(|until| std::time::Instant::now() < until) {
        session.start_turn_fast(thread, text, message_id, expected_owner)
    } else {
        session.start_turn(thread, text, message_id, expected_owner, None)
    };
    match started {
        Ok(turn) => {
            if let (Some(observer), Some(turn)) = (accepted, turn.as_deref()) {
                if let Some(receipt) = super::super::TurnReceipt::new(thread, turn, message_id) {
                    observer(receipt);
                }
            }
            Ok(true)
        }
        Err(ipc::IpcError::Rejected(reason)) => Err(TurnError::Refused(reason)),
        Err(error) => Err(TurnError::InDoubt(error.to_string())),
    }
}

impl SystemCodexRoutes {
    pub(super) fn recover_turn(
        &self,
        thread: &str,
        turn: &str,
        steer: Option<&str>,
        message_id: &str,
        interrupt: bool,
        admit: &dyn Fn() -> bool,
    ) -> Result<app_server::recovery::Recovery, TurnError> {
        // Never steal a terminal's queue or interrupt a pending approval.
        if self.terminal_live(thread) || app_server::drive::awaiting_input(thread) {
            return Ok(app_server::recovery::Recovery::Unavailable);
        }
        let Some(executable) = processes::running_executable(self.table.as_ref(), self.uid) else {
            return Ok(app_server::recovery::Recovery::Unavailable);
        };
        let Ok(mut stream) =
            self.runner
                .proxy_in_home(&executable, &self.config.home, &self.config.sqlite_home)
        else {
            return Ok(app_server::recovery::Recovery::Unavailable);
        };
        app_server::recovery::recover_checked(
            stream.as_mut(),
            app_server::recovery::SilentTurn {
                thread,
                turn,
                steer,
                message_id,
                interrupt,
            },
            app_server::SEND_TIMEOUT,
            admit,
        )
    }

    pub(super) fn turn_progress(
        &self,
        thread: &str,
    ) -> Option<crate::relay::codex::stall::Progress> {
        let path = rollout::rollout_path(&self.config, thread)?;
        let summary = rollout::RolloutSummary::read(&path)?;
        let turn = summary.active_turn?;
        let modified = std::fs::metadata(path).ok()?.modified().ok()?;
        let at_ms = modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_millis() as i64;
        Some(crate::relay::codex::stall::Progress {
            turn,
            at_ms: at_ms.max(app_server::drive::last_progress(thread).unwrap_or(0)),
        })
    }

    /// A turn through the shared app-server, as `hide` says: `Ok(false)`
    /// when none is running, it cannot be reached, or it does not host
    /// the thread.
    pub(super) fn app_server_turn(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        hide: app_server::Hide,
        resume: bool,
    ) -> Result<bool, TurnError> {
        if resume
            && crate::relay::codex::threads::contains_unarchived(&self.config, thread) != Some(true)
        {
            return Ok(false);
        }
        let Some(executable) = processes::running_executable(self.table.as_ref(), self.uid) else {
            return Ok(false);
        };
        let home = (&self.config.home, &self.config.sqlite_home);
        let Ok(mut stream) = self.runner.proxy_in_home(&executable, home.0, home.1) else {
            return Ok(false);
        };
        let timeout = app_server::SEND_TIMEOUT;
        let send = if resume {
            app_server::send_to_spawned
        } else {
            app_server::send_if_loaded
        };
        send(stream.as_mut(), thread, text, message_id, hide, timeout)
    }
}

/// A turn through the Codex app window that owns `thread`. Not running, or
/// no window owning it, is `Ok(false)`; a refusal is `Refused`; any other
/// failure after the turn was asked for is in doubt.
pub fn window_turn(
    socket: &Path,
    thread: &str,
    text: &str,
    message_id: &str,
) -> Result<bool, TurnError> {
    let mut attempted = false;
    let result = (|| {
        let mut session = ipc::Session::connect(socket)?;
        let owners = session.owners(&[thread.to_string()])?;
        let Some(owner) = owners.get(thread) else {
            return Ok(false);
        };
        attempted = true;
        session.start_relay_turn(thread, text, message_id, owner)?;
        Ok(true)
    })();
    match result {
        Ok(sent) => Ok(sent),
        Err(ipc::IpcError::Rejected(reason)) => Err(TurnError::Refused(reason)),
        Err(error) if attempted => Err(TurnError::InDoubt(error.to_string())),
        Err(_) => Ok(false),
    }
}
