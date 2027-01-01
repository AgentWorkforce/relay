//! Applying delivery injection outcomes: durable settlement records,
//! retry backoff, waiting queues, and delivery activity history.

use super::policy::Delivery;
use super::{
    preview, provider_orders, turn_wait_taken, DeliveryActivity, DeliveryOutcome,
    DeliverySettlement, Retry, ACTIVITY_KEPT,
};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::claude_delivery_policy::PriorOutcome;
use crate::relay::cloud_session::CloudAccount;
use crate::relay::daemon::Core;
use crate::relay::inject::InjectOutcome;
use crate::relay::state::{now_ms, Level, Listing};
use crate::relay::store::{Registration, SessionKind, Store};
use crate::relay::workspace::Secret;
use std::sync::Arc;
use std::time::Instant;

pub(super) type TerminalIntegration = (String, String, String);

pub(super) struct HandleOutcomeCtx<'a> {
    pub(super) registration: &'a Registration,
    pub(super) delivery: &'a Delivery,
    pub(super) workspace: &'a WorkspaceScope,
    pub(super) base: &'a str,
    pub(super) token: &'a Secret,
    pub(super) manual: bool,
    pub(super) journal: bool,
    pub(super) terminal: Option<TerminalIntegration>,
    pub(super) input_text: Option<(CloudAccount, String)>,
}

/// Records that a provider resource ended. This is part of settling the
/// terminal event, not a consequence of successful session injection: an
/// in-doubt or permanently refused injection must still retire the binding.
fn mark_terminal(
    store: &mut Store,
    registration: &Registration,
    terminal: Option<&TerminalIntegration>,
) {
    let Some((entry_id, _, _)) = terminal else {
        return;
    };
    if let Some(mut current) = store
        .registrations
        .iter()
        .find(|current| current.agent_id == registration.agent_id)
        .cloned()
    {
        if let Some(entry) = current
            .integrations
            .iter_mut()
            .flatten()
            .find(|entry| &entry.id == entry_id)
        {
            entry.terminal = Some(true);
            store.update(current);
        }
    }
}

fn clean_terminal(
    core: &Arc<Core>,
    registration: &Registration,
    terminal: Option<TerminalIntegration>,
) {
    if let Some((_, provider, resource)) = terminal {
        let core = core.clone();
        let name = registration.name.clone();
        tokio::spawn(async move {
            if let Err(error) = core
                .unsubscribe_integration(&name, &provider, &resource)
                .await
            {
                core.hub.activity(
                    Level::Warning,
                    format!(
                        "Will retry cleanup of @{name}'s closed {provider} subscription: {}",
                        error.message
                    ),
                );
            }
        });
    }
}

/// Records the reply paths a delivery opened, owned by the registration its
/// session has now: a renamed agent's remaining deliveries are answered as
/// the new name. Read in the same store change as the write, so a rename
/// cannot slip between them.
fn record_reply(
    store: &mut Store,
    delivery: &Delivery,
    registration: &Registration,
    manual: bool,
    prefix: &str,
) {
    let owner = store.reply_owner(registration).clone();
    store.record_reply_opportunity(delivery, &owner, manual, prefix);
}

impl Core {
    pub(super) async fn apply_handle_outcome(
        self: &Arc<Core>,
        outcome: InjectOutcome,
        ctx: HandleOutcomeCtx<'_>,
    ) {
        match outcome {
            InjectOutcome::Delivered => self.finish_delivered(ctx).await,
            InjectOutcome::InDoubt(reason) => self.finish_in_doubt(ctx, reason).await,
            InjectOutcome::Retry(reason) => self.finish_retry(ctx, reason),
            InjectOutcome::Refused(reason) => self.finish_refused(ctx, reason).await,
            InjectOutcome::Waiting(_)
            | InjectOutcome::Accepted(_)
            | InjectOutcome::WaitingForTurn(_) => {
                // Waiting never handed the prompt over. Accepted and
                // waiting-for-turn did: the command becomes visible before
                // this delivery is confirmed, so the parent stays allowed.
                if matches!(outcome, InjectOutcome::Waiting(_)) {
                    self.revoke_reply_parent(ctx.registration, &ctx.delivery.message_id);
                }
                self.keep_waiting(ctx.registration, ctx.delivery, &outcome);
            }
        }
    }

    fn admit_delivered_observation(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        input_text: Option<&(CloudAccount, String)>,
    ) -> bool {
        if self.has_pending_native_settlement(registration, &delivery.id) {
            return true;
        }
        let Some((account, text)) = input_text else {
            return true;
        };
        let admitted = self.record_input_observation(registration, delivery, text, account);
        #[cfg(test)]
        if std::env::var("RECEIPTS_OWNED_NATIVE_QA").as_deref() == Ok("yes") {
            eprintln!(
                "native QA: receipt observation admitted={}",
                matches!(admitted, Ok(true))
            );
        }
        if admitted.is_err() || !self.has_pending_native_settlement(registration, &delivery.id) {
            self.keep_waiting(
                registration,
                delivery,
                &InjectOutcome::Accepted("Waiting to save delivery confirmation.".into()),
            );
            return false;
        }
        true
    }

    async fn finish_delivered(self: &Arc<Core>, ctx: HandleOutcomeCtx<'_>) {
        if !self.admit_delivered_observation(
            ctx.registration,
            ctx.delivery,
            ctx.input_text.as_ref(),
        ) {
            return;
        }
        self.settled(&ctx.delivery.id);
        if ctx.journal {
            let _ = self.claude_delivery.consume(
                &ctx.delivery.id,
                &ctx.registration.name,
                PriorOutcome::Delivered,
            );
            // Delivered stays delivered; this only watches whether
            // the session reads it.
            self.watch_inbox(ctx.registration, &ctx.delivery.message_id);
        }
        let prefix = self.machine_prefix.clone();
        let recorded = self.store.remember(|store| {
            store.record_injected(&ctx.delivery.id);
            record_reply(store, ctx.delivery, ctx.registration, ctx.manual, &prefix);
            mark_terminal(store, ctx.registration, ctx.terminal.as_ref());
        });
        // Acknowledged only once the record that prevents a second
        // injection is on disk; otherwise the next pass retries the
        // save and the acknowledgement, never the injection.
        if recorded.is_ok() {
            if !self.has_pending_native_settlement(ctx.registration, &ctx.delivery.id) {
                let _ = self
                    .relaycast_ack(ctx.workspace, ctx.base, ctx.token, &ctx.delivery.id)
                    .await;
            }
            clean_terminal(self, ctx.registration, ctx.terminal);
            self.claude_delivery.finish(&ctx.delivery.id);
        }
        self.record_handed_over(ctx.registration, ctx.delivery)
            .await;
    }

    async fn finish_in_doubt(self: &Arc<Core>, ctx: HandleOutcomeCtx<'_>, reason: String) {
        self.settled(&ctx.delivery.id);
        // The prompt, and its reply command, may already be in the
        // session: keep the reply paths as for a confirmed injection.
        // Reported only once the in-doubt record is on disk; until
        // then the next pass saves it and reports it.
        if ctx.journal {
            let _ = self.claude_delivery.consume(
                &ctx.delivery.id,
                &ctx.registration.name,
                PriorOutcome::InDoubt,
            );
        }
        let prefix = self.machine_prefix.clone();
        let recorded = self.store.remember(|store| {
            store.record_in_doubt(&ctx.delivery.id);
            record_reply(store, ctx.delivery, ctx.registration, ctx.manual, &prefix);
            mark_terminal(store, ctx.registration, ctx.terminal.as_ref());
        });
        if recorded.is_ok()
            && !self.has_pending_native_settlement(ctx.registration, &ctx.delivery.id)
        {
            let _ = self
                .relaycast_fail(
                    ctx.workspace,
                    ctx.base,
                    ctx.token,
                    &ctx.delivery.id,
                    &format!("in doubt, not resent: {reason}"),
                    false,
                )
                .await;
            clean_terminal(self, ctx.registration, ctx.terminal);
            self.claude_delivery.finish(&ctx.delivery.id);
        }
        self.record(
            ctx.registration,
            ctx.delivery,
            DeliveryOutcome::InDoubt,
            Some(format!("May have arrived; not resent — {reason}")),
        );
    }

    fn finish_retry(self: &Arc<Core>, ctx: HandleOutcomeCtx<'_>, reason: String) {
        // Nothing reached the session, so the command was not shown.
        self.revoke_reply_parent(ctx.registration, &ctx.delivery.message_id);
        // It stays in Relaycast's queue:
        // tried again shortly (a briefly locked queue or a restarting
        // session usually clears in seconds), and it expires there if
        // the session never comes back.
        let (units, read_now) = {
            let mut state = self
                .delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let failures = state
                .retries
                .get(&ctx.delivery.id)
                .map_or(0, |retry| retry.failures)
                + 1;
            let units = 30f64.min(3.0 * 2f64.powi(failures as i32 - 1));
            let delay = self.config.delivery_timing.retry_unit.mul_f64(units);
            let mut retry = Retry::new(
                &ctx.registration.name,
                Instant::now() + delay,
                failures,
                ctx.delivery,
            );
            // It did not arrive here: later ones wait behind it,
            // unless its session already took it from its own queue.
            retry.holds_later = true;
            (units, state.save_retry(&ctx.delivery.id, retry))
        };
        if read_now {
            self.request_drain(&ctx.registration.name);
        }
        self.drain_later(ctx.registration, units + 0.2);
        self.record(
            ctx.registration,
            ctx.delivery,
            DeliveryOutcome::Failed,
            Some(reason),
        );
    }

    async fn finish_refused(self: &Arc<Core>, ctx: HandleOutcomeCtx<'_>, reason: String) {
        if self.native_settlement_reserved(ctx.registration, &ctx.delivery.id) {
            return;
        }
        self.revoke_reply_parent(ctx.registration, &ctx.delivery.message_id);
        self.settled(&ctx.delivery.id);
        // A terminal event is not disposable even when its text cannot
        // enter the session. Save the retirement marker before making
        // Relaycast's non-retryable settlement durable.
        if ctx.journal {
            let _ = self.claude_delivery.consume(
                &ctx.delivery.id,
                &ctx.registration.name,
                PriorOutcome::Refused(reason.clone()),
            );
        }
        let recorded = self
            .store
            .remember(|store| {
                store.queue_refusal_with_reason(
                    &ctx.delivery.id,
                    &ctx.registration.agent_id,
                    Some(&reason),
                );
                mark_terminal(store, ctx.registration, ctx.terminal.as_ref());
            })
            .is_ok();
        // Hide an archived session immediately, but keep its
        // registration until the independent settlement journal drains.
        if ctx.registration.target.kind == SessionKind::ClaudeCloud
            && crate::relay::claude::is_archived_refusal(&reason)
        {
            // Through an alias, the session is archived under its name.
            let name = self
                .store
                .read(|s| s.reply_owner(ctx.registration).name.clone());
            self.mark_sessions_archived(std::slice::from_ref(&name));
        }
        if recorded {
            self.settle_refused_delivery(ctx.registration, ctx.token, &ctx.delivery.id)
                .await;
            clean_terminal(self, ctx.registration, ctx.terminal);
            self.claude_delivery.finish(&ctx.delivery.id);
        }
        self.record(
            ctx.registration,
            ctx.delivery,
            DeliveryOutcome::Failed,
            Some(format!("Refused; not retried — {reason}")),
        );
    }

    /// Leaves a delivery the session has not taken (`Waiting`) or not yet
    /// confirmed (`Accepted`, `WaitingForTurn`) in the queue, and looks
    /// again after five retry units.
    pub(super) fn keep_waiting(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        outcome: &InjectOutcome,
    ) {
        let (InjectOutcome::Waiting(reason)
        | InjectOutcome::Accepted(reason)
        | InjectOutcome::WaitingForTurn(reason)) = outcome
        else {
            return;
        };
        self.note_waiting(registration, delivery, outcome);
        let read_now = {
            let mut state = self
                .delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let delay = self.config.delivery_timing.retry_unit.mul_f64(5.0);
            let mut retry = Retry::new(&registration.name, Instant::now() + delay, 0, delivery);
            match outcome {
                InjectOutcome::Waiting(reason) => match provider_orders(reason) {
                    Some(held) => retry.handed_over = held,
                    None => retry.holds_later = true,
                },
                InjectOutcome::WaitingForTurn(reason) if !turn_wait_taken(reason) => {
                    retry.holds_later = true;
                }
                _ => retry.handed_over = true,
            }
            state.save_retry(&delivery.id, retry)
        };
        if read_now {
            self.request_drain(&registration.name);
        }
        self.drain_later(registration, 5.2);
        self.record_settled(
            registration,
            delivery,
            DeliveryOutcome::Waiting,
            Some(reason.clone()),
            DeliverySettlement::of(outcome),
        );
    }

    /// Whether `delivery`, a direct message, must wait behind an earlier
    /// direct message to the same agent that is still out of the session
    /// (its last pass `Waiting` or `Retry`). One already handed over is the
    /// provider's to order and is never held. Messages are compared in send
    /// order, so the earliest waiting one is never held itself.
    pub(super) fn behind_earlier_message(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        let Some(order) = super::SendOrder::of(delivery) else {
            return false;
        };
        let state = self
            .delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state
            .retries
            .get(&delivery.id)
            .is_some_and(|retry| retry.handed_over)
        {
            return false;
        }
        state.retries.iter().any(|(id, retry)| {
            *id != delivery.id
                && retry.agent == registration.name
                && retry.holds_later
                && retry
                    .send_order
                    .is_some_and(|earlier| earlier.before(&order))
        })
    }

    pub(super) fn record(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        outcome: DeliveryOutcome,
        detail: Option<String>,
    ) {
        self.record_settled(registration, delivery, outcome, detail, None);
    }

    pub(super) fn record_settled(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        outcome: DeliveryOutcome,
        detail: Option<String>,
        settlement: Option<DeliverySettlement>,
    ) {
        self.record_activity(DeliveryActivity {
            at_ms: now_ms(),
            agent: registration.name.clone(),
            sender: delivery.sender.clone(),
            preview: preview(delivery),
            outcome,
            detail,
            settlement,
        });
    }

    pub(crate) fn record_activity(&self, entry: DeliveryActivity) {
        {
            let mut state = self
                .delivery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.activity.push_front(entry);
            state.activity.truncate(ACTIVITY_KEPT);
        }
        self.hub.invalidated(Listing::Activity);
    }

    /// Recent delivery outcomes, newest first.
    pub fn activity_list(&self, limit: Option<usize>) -> Vec<DeliveryActivity> {
        let state = self
            .delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .activity
            .iter()
            .take(limit.unwrap_or(ACTIVITY_KEPT))
            .cloned()
            .collect()
    }
}
