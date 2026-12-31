//! Handoff bookkeeping, observation, Stop-hook routing, and cancellation.

use super::*;
use crate::relay::codex::compact;
use crate::relay::codex::turn_hook::{Claimed, WAITING};

impl CodexRouter {
    /// The Stop-hook route into a Conductor chat, or `None` to go on to the
    /// queue. A chat that is working gets the message as its turn ends,
    /// inside a turn Conductor shows; an idle one is not held, as no turn
    /// may come. A message still held when its turn ended without the hook
    /// taking it (the hook did not run) goes back to the queue, unless the
    /// hook took it meanwhile.
    pub(super) fn stop_hook_route(
        &self,
        thread: &str,
        message_id: &str,
        text: &str,
        hold: bool,
    ) -> Option<InjectOutcome> {
        let inbox = self.stop_hook.as_ref()?;
        if let Some(at) = inbox.taken_at(message_id) {
            if at.elapsed() < HANDOFF_GRACE {
                return Some(InjectOutcome::Accepted(RECORDING.into()));
            }
            inbox.forget(message_id);
            return Some(InjectOutcome::InDoubt(
                "Agent Relay's Codex hook handed this over, but Codex did not record it".into(),
            ));
        }
        // Never ahead of a relay message already in the thread's queue:
        // Codex runs those first, after this turn.
        let holds = hold
            && self.hook_ready()
            && self.routes.conductor_owned(thread)
            && !self.routes.idle(thread)
            && self.routes.relay_waiting(thread) == Some(false);
        if !holds {
            if inbox.is_held(message_id) && !inbox.withdraw(message_id) {
                return Some(InjectOutcome::Accepted(RECORDING.into()));
            }
            return None;
        }
        inbox.hold(thread, message_id, text);
        Some(InjectOutcome::Accepted(stop_hook::HELD.into()))
    }

    /// Notes that the message was in Codex's hands just now: the grace
    /// runs from the last time it was seen queued or handed over, since it
    /// can only be consumed after that.
    fn remember(&self, message_id: &str) {
        let now = (self.now)();
        let mut handed_off = self.handed_off.lock().unwrap_or_else(|e| e.into_inner());
        handed_off.insert(message_id.to_string(), now);
        handed_off.retain(|_, at| now.saturating_duration_since(*at) < HANDOFF_MEMORY);
    }

    pub(super) fn remember_once(&self, message_id: &str) {
        let now = (self.now)();
        let mut handed_off = self.handed_off.lock().unwrap_or_else(|e| e.into_inner());
        handed_off.entry(message_id.to_string()).or_insert(now);
        handed_off.retain(|_, at| now.saturating_duration_since(*at) < HANDOFF_MEMORY);
    }

    pub(super) fn recently_handed_off(&self, message_id: &str) -> bool {
        let now = (self.now)();
        self.handed_off
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(message_id)
            .is_some_and(|at| now.saturating_duration_since(*at) < HANDOFF_GRACE)
    }

    pub(super) fn missing_handoff_outcome(&self, message_id: &str) -> InjectOutcome {
        let now = (self.now)();
        let mut handed_off = self.handed_off.lock().unwrap_or_else(|e| e.into_inner());
        match handed_off.get(message_id).copied() {
            Some(at) if now.saturating_duration_since(at) >= HANDOFF_GRACE => {
                handed_off.remove(message_id);
                InjectOutcome::InDoubt(
                    "Codex accepted this handoff, but it is no longer queued and was not recorded"
                        .into(),
                )
            }
            Some(_) => InjectOutcome::Accepted(RECORDING.into()),
            None => {
                handed_off.insert(message_id.to_string(), now);
                handed_off.retain(|_, at| now.saturating_duration_since(*at) < HANDOFF_MEMORY);
                InjectOutcome::Accepted(RECORDING.into())
            }
        }
    }

    pub(super) fn forget(&self, message_id: &str) {
        self.handed_off
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(message_id);
    }

    pub(super) fn delivered(
        &self,
        thread: &str,
        message_id: &str,
        message_ref: &str,
    ) -> InjectOutcome {
        self.forget_waiting(thread, message_id);
        self.forget(message_id);
        self.settle_turn_hook(message_id);
        self.hidden.delivered(thread, message_id);
        self.routes.cleanup(thread, message_ref);
        InjectOutcome::Delivered
    }

    /// A handoff in the thread's queue: waiting for the running turn of a
    /// live terminal to end, or for a terminal to take it. A rollout whose
    /// last turn never ended, with no terminal running the thread, is a
    /// stopped session, not a busy one.
    pub(super) fn handed(&self, thread: &str, message_id: &str) -> InjectOutcome {
        self.remember(message_id);
        if !self.routes.terminal_live(thread) {
            InjectOutcome::Accepted(HANDED_NOT_RUNNING.into())
        } else if self.routes.idle(thread) {
            InjectOutcome::Accepted(NOT_CONSUMED.into())
        } else {
            InjectOutcome::WaitingForTurn(BEHIND_TURN.into())
        }
    }

    /// Observes an exact queue handoff that a prior attempt already proved
    /// accepted. This path never writes another queue item: after a restart
    /// the queue can be consumed before the rollout becomes readable, and a
    /// resend in that gap would duplicate the user's message.
    pub fn observe(&self, thread: &str, message_id: &str) -> InjectOutcome {
        if !queue::is_thread_id(thread) {
            return InjectOutcome::Refused("not a Codex thread id".into());
        }
        if let Some(outcome) = self.previous_native(thread, message_id) {
            return outcome;
        }
        let message_ref = MessageRef::of(message_id);
        if self.routes.recorded(thread, &message_ref) {
            return self.delivered(thread, message_id, &message_ref);
        }
        match self.routes.queue_waiting(thread, &message_ref) {
            Some(true) => return self.handed(thread, message_id),
            Some(false) => return self.missing_handoff_outcome(message_id),
            None => {}
        }
        // An unreadable queue cannot prove the accepted handoff vanished.
        // Retain its original observation time so a later readable absence
        // can cross the bounded recording grace without ever resending.
        self.remember_once(message_id);
        InjectOutcome::Accepted(QUEUE_UNREADABLE.into())
    }

    /// Observe the original delivery independently of full model-input Read
    /// evidence. Only an existing, untaken hook offer may finish routing; an
    /// absent, taken or unreadable claim never authorizes another submission.
    pub(crate) fn continue_input_handoff(
        &self,
        thread: &str,
        message_id: &str,
        text: &str,
        pointer: &dyn Fn() -> Option<String>,
        resume_untaken_offer: bool,
    ) -> InjectOutcome {
        let offered = self
            .turns()
            .is_some_and(|turns| turns.claimed(message_id) == Claimed::Offered)
            || self
                .stop_hook
                .as_ref()
                .is_some_and(|inbox| inbox.is_held(message_id));
        if offered {
            if resume_untaken_offer {
                // inject_with atomically claims/withdraws the offer before
                // another route can take it; a racing hook stays observable.
                self.inject_with(thread, message_id, text, pointer)
            } else {
                let reference = MessageRef::of(message_id);
                if self.routes.recorded(thread, &reference) {
                    self.delivered(thread, message_id, &reference)
                } else {
                    // This is positively untaken, not an accepted handover
                    // missing its recording. Do not start a recording grace.
                    InjectOutcome::WaitingForTurn(WAITING.into())
                }
            }
        } else {
            self.observe(thread, message_id)
        }
    }

    /// Removes this relay-owned terminal-queue handoff, if it is still
    /// waiting. App-server and app-window routes deliver synchronously and
    /// therefore leave no cancellable copy.
    pub fn cancel(&self, thread: &str, message_id: &str) {
        if !queue::is_thread_id(thread) {
            return;
        }
        self.forget(message_id);
        self.forget_waiting(thread, message_id);
        // Only a message whose whole text may be in the history leaves a
        // copy there to give up on.
        if compact::held(thread, message_id).is_some() {
            self.hidden.abandon(thread, message_id);
        } else {
            self.hidden.release(thread, message_id);
        }
        if let Some(inbox) = &self.stop_hook {
            inbox.cancel(message_id);
        }
        self.settle_turn_hook(message_id);
        self.routes.cleanup(thread, &MessageRef::of(message_id));
    }
}
