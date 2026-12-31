//! Courier adapter trait, target binding, and journaled delivery entry point.

use super::super::{
    Binding, Coordinator, Failure, Gate, Journal, Outcome, Provider, Request, Transport,
};
use super::courier::COURIER_LINGER;
use crate::relay::muse::MuseConfig;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The non-secret credential reference a muse-open binding carries.
pub fn courier_reference(session_id: &str) -> String {
    format!("muse-open:{session_id}")
}

/// Whether a reference is a muse-open one.
pub fn is_courier_reference(reference: &str) -> bool {
    reference.starts_with("muse-open:")
}

/// What the probe proved about a target session at delivery time, enough to
/// build a [`Binding`] for the courier route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub session_id: String,
    /// The target session's canonical workspace root, proven from the kernel.
    /// The courier launches here so Muse admits `exact_profile_match`.
    pub workspace_root: PathBuf,
    pub workspace_id: String,
    pub owner_id: String,
    pub owner_uid: u32,
}

impl Target {
    fn binding(&self) -> Binding {
        Binding {
            provider: Provider::Muse,
            transport: Transport::Courier,
            workspace_id: self.workspace_id.clone(),
            session_id: self.session_id.clone(),
            endpoint_id: String::new(),
            owner_id: self.owner_id.clone(),
            credential_reference: courier_reference(&self.session_id),
            owner_uid: self.owner_uid,
            auth_id: String::new(),
            protocol_id: String::new(),
            cwd: self.workspace_root.clone(),
            model_id: String::new(),
            agent_version: String::new(),
            executable: PathBuf::new(),
            leader_pid: 0,
            leader_start: 0,
            socket_path: PathBuf::new(),
            socket_device: 0,
            socket_inode: 0,
        }
    }
}

/// The result of asking a courier to forward one message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Forwarded {
    /// The forwarding prompt was written to a warm courier in the workspace;
    /// `courier_session` is the courier's own Muse session id, used to match
    /// the sender when reading the target's receipt.
    Sent { courier_session: String },
    /// No courier could be made ready; nothing was written.
    Unavailable,
    /// The target is in a turn that a send now would stop; nothing was
    /// written. A later attempt sends once the turn has ended.
    Busy,
    /// The route refused for a reason no retry changes; nothing was written.
    Refused(Failure),
}

/// A warm courier pool. `forward` ensures one courier for the workspace and
/// writes the strict one-shot forwarding prompt to its PTY. Implementations
/// own the courier processes; the probe never drives the person's session.
pub trait Courier: Send + Sync {
    fn forward(&self, workspace: &Path, target_session: &str, text: &str) -> Forwarded;
    /// Ends the courier once its delivery has settled either way. A Muse TUI
    /// stays open after its turn, so without this every message would leave
    /// one running.
    fn release(&self, _courier_session: &str) {}
}

/// Reads the target session's own log for a durable admission receipt.
pub trait Receipts: Send + Sync {
    /// Whether the turn that took the delivery `receipt_id` in has ended,
    /// so its courier, which the session answers, can be closed.
    fn turn_ended(&self, _target_session: &str, _receipt_id: &str) -> bool {
        true
    }

    /// The Muse message id of an `accepted` admission in `target_session`'s
    /// log, from `courier_session`, whose body equals `text` exactly, settled
    /// at or after `since`. `None` until such a record exists.
    fn admitted(
        &self,
        target_session: &str,
        courier_session: &str,
        text: &str,
        since: Instant,
    ) -> Option<String>;
}

/// The courier adapter: forwards through the courier, then confirms from the
/// target log. Not model-idempotent, so `replay` reconciles by log only.
pub struct MuseCourierAdapter {
    courier: Arc<dyn Courier>,
    receipts: Arc<dyn Receipts>,
    /// How often to re-read the target log while waiting for admission.
    poll: Duration,
}

impl MuseCourierAdapter {
    pub(crate) fn new(courier: Arc<dyn Courier>, receipts: Arc<dyn Receipts>) -> Self {
        Self {
            courier,
            receipts,
            poll: Duration::from_millis(500),
        }
    }

    /// Closes the courier once the session's turn on the delivered message
    /// has ended, as the session answers by messaging the courier back. A
    /// delivery that did not land releases it at once; a turn that never ends
    /// releases it after `COURIER_LINGER`.
    fn release_after_turn(&self, target: &str, courier_session: String, outcome: &Outcome) {
        let receipt = match outcome {
            Outcome::Delivered { receipt_id } => receipt_id.clone(),
            _ => {
                self.courier.release(&courier_session);
                return;
            }
        };
        if self.receipts.turn_ended(target, &receipt) {
            self.courier.release(&courier_session);
            return;
        }
        let courier = self.courier.clone();
        let receipts = self.receipts.clone();
        let target = target.to_string();
        std::thread::spawn(move || {
            let until = Instant::now() + COURIER_LINGER;
            while Instant::now() < until && !receipts.turn_ended(&target, &receipt) {
                std::thread::sleep(Duration::from_secs(2));
            }
            courier.release(&courier_session);
        });
    }

    fn confirm(
        &self,
        target_session: &str,
        courier_session: &str,
        text: &str,
        since: Instant,
        deadline: Instant,
    ) -> Outcome {
        loop {
            if let Some(receipt) =
                self.receipts
                    .admitted(target_session, courier_session, text, since)
            {
                return Outcome::Delivered {
                    receipt_id: receipt,
                };
            }
            if Instant::now() >= deadline {
                // The message may have been admitted after we stopped
                // looking; a later attempt reconciles by log and never
                // forwards again.
                return Outcome::InDoubt(Failure::PriorAttemptUncertain);
            }
            std::thread::sleep(
                self.poll.min(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .max(Duration::from_millis(1)),
                ),
            );
        }
    }
}

impl super::super::Adapter for MuseCourierAdapter {
    fn provider(&self) -> Provider {
        Provider::Muse
    }

    fn inject(&self, request: &Request<'_>, _command_id: &str) -> Outcome {
        let start = Instant::now();
        let deadline = start + request.timeout;
        match self.courier.forward(
            &request.binding.cwd,
            &request.binding.session_id,
            request.text,
        ) {
            Forwarded::Sent { courier_session } => {
                let outcome = self.confirm(
                    &request.binding.session_id,
                    &courier_session,
                    request.text,
                    start,
                    deadline,
                );
                self.release_after_turn(&request.binding.session_id, courier_session, &outcome);
                outcome
            }
            // Nothing was written, so this is safe to retry later.
            Forwarded::Unavailable => Outcome::Retry(Failure::EndpointUnavailable),
            // Nothing was written; the journal deletes the claim and the
            // message waits for the target's turn to end.
            Forwarded::Busy => Outcome::Waiting(Failure::EndpointUnavailable),
            Forwarded::Refused(failure) => Outcome::Refused(failure),
        }
    }

    fn replay(&self, request: &Request<'_>, _command_id: &str) -> Outcome {
        // Reconcile only: never forward a second time. A courier send that
        // reached Muse would show in the target log for any courier of ours;
        // without the courier session we cannot attribute it, so this stays
        // in doubt unless a live courier of ours already recorded it.
        let _ = request;
        Outcome::InDoubt(Failure::PriorAttemptUncertain)
    }
}

/// Inputs for one courier-backed delivery into an open Muse session.
pub struct Delivery<'a> {
    pub journal_dir: &'a Path,
    pub courier: Arc<dyn Courier>,
    pub receipts: Arc<dyn Receipts>,
    pub target: &'a Target,
    pub delivery_id: &'a str,
    pub message_id: &'a str,
    pub text: &'a str,
    pub timeout: Duration,
}

/// One delivery into an open Muse session through a courier, with the shared
/// journal's dedupe and never-resend guarantees. `delivery_id` is the relay
/// message id, so a double send is never a second turn and an in-doubt send is
/// never resent.
pub fn deliver(delivery: Delivery<'_>) -> Outcome {
    let Delivery {
        journal_dir,
        courier,
        receipts,
        target,
        delivery_id,
        message_id,
        text,
        timeout,
    } = delivery;
    // The courier is a Unix PTY process; nothing is journaled or sent on
    // Windows, where Muse is reported unavailable.
    if !super::super::platform::SUPPORTED {
        return Outcome::Refused(Failure::UnsupportedRoute);
    }
    if let Some(parent) = journal_dir.parent() {
        // The private journal leaf is created 0700 by `Journal::new`, which is
        // not recursive; its parent tree is this route's app-data subtree.
        let _ = std::fs::create_dir_all(parent);
    }
    let journal = match Journal::new(journal_dir) {
        Ok(journal) => journal,
        // Nothing was sent yet.
        Err(_) => return Outcome::Retry(Failure::JournalUnavailable),
    };
    let adapter = Arc::new(MuseCourierAdapter::new(courier, receipts));
    let Some(coordinator) =
        Coordinator::new(Gate::enabled([Provider::Muse]), journal, vec![adapter])
    else {
        return Outcome::Refused(Failure::UnsupportedRoute);
    };
    coordinator.inject(&Request {
        binding: &target.binding(),
        delivery_id,
        message_id,
        text,
        timeout,
    })
}

/// The `MuseConfig` default journal directory under the app data home.
pub fn default_journal_dir(config: &MuseConfig, app_data: &Path) -> PathBuf {
    let _ = config;
    app_data.join("existing-muse-sessions").join("journal")
}
