//! Traits and data types describing the routes into a Codex thread.

use super::app_server::{self, TurnError};
use std::path::PathBuf;

/// Why `codex queue` did not take a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueError {
    /// No `codex` with the `queue` command here.
    NotInstalled,
    /// Codex ran and refused; nothing was queued.
    Failed(String),
    /// It did not finish in time; whether it queued is unknown until the
    /// queue or the rollout is checked.
    TimedOut,
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueueError::NotInstalled => f.write_str("the codex command line is not installed"),
            QueueError::Failed(reason) => f.write_str(reason),
            QueueError::TimedOut => f.write_str("codex did not answer in time"),
        }
    }
}

/// Exact IDs returned by T3 after it persists a message and its run.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct T3Handoff {
    pub thread: String,
    pub message: String,
    pub run: String,
}

/// The routes into a thread and what the router reads about it.
pub trait CodexRoutes: Send + Sync {
    fn input_store(&self) -> Option<crate::relay::inject::InputStore> {
        None
    }
    /// An exact live desktop-window client, never merely a loaded thread.
    fn native_window_owner(&self, _thread: &str) -> Option<String> {
        None
    }
    /// Exact native client message ID in the existing thread's rollout.
    fn native_recorded(&self, _thread: &str, _message_id: &str) -> bool {
        false
    }
    /// Private native delivery receipts scoped to this Codex installation.
    fn native_receipts(&self) -> Option<PathBuf> {
        None
    }
    fn native_window(
        &self,
        _thread: &str,
        _text: &str,
        _message_id: &str,
        _owner: &str,
        _admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Result<bool, TurnError> {
        Ok(false)
    }
    fn native_window_with_receipt(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        _accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
    ) -> Result<bool, TurnError> {
        self.native_window(thread, text, message_id, owner, admit)
    }
    /// Reserved for an exact Cloud-attested owner voice delivery. Implementers
    /// must not infer authorization from the message text or Relaycast data.
    fn native_window_fast(
        &self,
        _thread: &str,
        _text: &str,
        _message_id: &str,
        _owner: &str,
        _admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Result<bool, TurnError> {
        Ok(false)
    }
    /// A verified voice turn with a monotonic approval deadline. The default
    /// is ordinary service: only a host that checks the deadline immediately
    /// before start-turn may opt into Fast.
    fn native_window_fast_until(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        _deadline: std::time::Instant,
    ) -> Result<bool, TurnError> {
        self.native_window(thread, text, message_id, owner, admit)
    }
    /// Cloud-attested Fast turn with an exact native acceptance receipt.
    /// The default retains the ordinary tier and receipt semantics.
    fn native_window_fast_until_with_receipt(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        _deadline: std::time::Instant,
        accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
    ) -> Result<bool, TurnError> {
        self.native_window_with_receipt(thread, text, message_id, owner, admit, accepted)
    }
    /// Emits a receipt only when the exact window confirms a turn ID. The
    /// default can still deliver, but cannot authorize delta publication.
    fn native_window_fast_with_receipt(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
        owner: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        _accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
    ) -> Result<bool, TurnError> {
        self.native_window_fast(thread, text, message_id, owner, admit)
    }
    /// Whether the rollout records a turn for the message carrying
    /// `message_ref`.
    fn recorded(&self, thread: &str, message_ref: &str) -> bool;
    /// Whether a hidden delivery of it is in the thread's history, waiting
    /// for its turn (`rollout::hidden_waiting`).
    fn hidden_waiting(&self, _thread: &str, _message_ref: &str) -> bool {
        false
    }
    /// The references of every hidden delivery in the thread's history
    /// still waiting for its turn (`RolloutSummary::hidden_refs`).
    fn hidden_refs(&self, _thread: &str) -> Vec<String> {
        Vec::new()
    }
    /// Whether the relay's queue item for it is still waiting; `None` when
    /// the queue cannot be read.
    fn queue_waiting(&self, thread: &str, message_ref: &str) -> Option<bool>;
    /// Whether any relay message is still waiting in the thread's queue;
    /// `None` when the queue cannot be read.
    fn relay_waiting(&self, thread: &str) -> Option<bool>;
    /// Whether no turn is running.
    fn idle(&self, thread: &str) -> bool;
    /// Positive evidence of an active turn and its latest progress. Missing
    /// evidence cannot authorize recovery.
    fn progress(&self, _thread: &str) -> Option<crate::relay::codex::stall::Progress> {
        None
    }
    /// `steer` is `None` when steering would show a hidden relay message.
    fn recover_stalled(
        &self,
        _thread: &str,
        _turn: &str,
        _steer: Option<&str>,
        _message_id: &str,
        _interrupt: bool,
    ) -> Result<app_server::recovery::Recovery, TurnError> {
        Ok(app_server::recovery::Recovery::Unavailable)
    }
    fn recover_stalled_checked(
        &self,
        _thread: &str,
        _turn: &str,
        _steer: Option<&str>,
        _message_id: &str,
        _interrupt: bool,
        _admit: &dyn Fn() -> bool,
    ) -> Result<app_server::recovery::Recovery, TurnError> {
        Ok(app_server::recovery::Recovery::Unavailable)
    }
    /// A turn through the shared app-server: `Ok(false)` when it does not
    /// have the thread loaded.
    fn app_server(&self, thread: &str, text: &str, message_id: &str) -> Result<bool, TurnError>;
    /// A registered native spawn may resume its unloaded thread.
    fn app_server_spawned(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
    ) -> Result<bool, TurnError> {
        self.app_server(thread, text, message_id)
    }
    /// `app_server` as a hidden turn only: `Ok(false)`, with no turn
    /// started, when the message would go whole.
    fn app_server_hidden(
        &self,
        thread: &str,
        text: &str,
        message_id: &str,
    ) -> Result<bool, TurnError> {
        self.app_server(thread, text, message_id)
    }
    /// A turn through the Codex app window that owns the thread:
    /// `Ok(false)` when none does.
    fn window(&self, thread: &str, text: &str, message_id: &str) -> Result<bool, TurnError>;
    /// The T3 desktop owns the native thread lifecycle and queues turns itself.
    fn t3_supported(&self) -> bool {
        false
    }
    /// Whether `thread` is owned by a verified T3 Code backend.
    fn t3_owns(&self, _thread: &str) -> bool {
        false
    }
    fn t3_turn(
        &self,
        _thread: &str,
        _text: &str,
        _admit: &mut dyn FnMut() -> bool,
    ) -> Result<Option<T3Handoff>, TurnError> {
        Ok(None)
    }
    /// Whether this exact T3 run ended without a confirmed Codex receipt.
    fn t3_run_ended(&self, _thread: &str, _handoff: &T3Handoff) -> bool {
        false
    }
    /// Whether a terminal Codex that drains the queue runs the thread.
    fn terminal_live(&self, thread: &str) -> bool;
    /// Whether any live Codex runs the thread, and so its turns' hooks
    /// (`processes::thread_is_live`).
    fn thread_live(&self, _thread: &str) -> bool {
        false
    }
    /// Hands the message to Codex's queue.
    fn queue_send(&self, thread: &str, text: &str) -> Result<(), QueueError>;
    /// Removes the relay's queue copy of a message that arrived otherwise.
    fn cleanup(&self, thread: &str, message_ref: &str);
    /// Whether Conductor's app-server for one of its chats holds the thread
    /// (`processes::is_conductor_codex`): Conductor shows only the turns it
    /// starts there, so a relayed message should arrive inside one.
    fn conductor_owned(&self, _thread: &str) -> bool {
        false
    }
}
