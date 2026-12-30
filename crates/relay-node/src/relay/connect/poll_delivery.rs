use super::ledger::{
    connect_handoff_ttl_ms, FailedOutcome, HandledOutcome, PendingAction, PendingDeliveryKind,
    SettledOutcome, CONNECT_HANDOFF_TTL_ENV,
};
use super::reply_hint::connect_reply_hint;
use super::session::ConnectSession;
use crate::relay::backoff::WorkspaceScope;
use crate::relay::codex::processes::needs_probe_reply_client;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::{self, Decision, Delivery, MessageRef};
use crate::relay::delivery::{DeliveryOutcome, DeliverySettlement};
use crate::relay::inject::InjectOutcome;
use crate::relay::peer::current_uid;
use crate::relay::store::SessionKind;
use chrono::Utc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PollStep {
    Continue,
    Break,
}

struct DeliveryContext<'a> {
    session: &'a ConnectSession,
    workspace: &'a WorkspaceScope,
    delivery: &'a Delivery,
    ledger: String,
    message_id: String,
    final_attempt: bool,
}

impl Core {
    pub(super) async fn process_connect_delivery(
        &self,
        session: &ConnectSession,
        workspace: &WorkspaceScope,
        acks: &mut Vec<String>,
        needs_probe: &mut Option<bool>,
        delivery: Delivery,
    ) -> PollStep {
        if self
            .connect_for(&session.target)
            .is_none_or(|s| s.agent_id != session.agent_id)
        {
            return PollStep::Break;
        }
        let ledger = format!("{}:{}", session.agent_id, delivery.id);
        if self
            .handle_settled_delivery(session, workspace, acks, &ledger, &delivery.id)
            .await
        {
            return PollStep::Continue;
        }
        let sender = delivery.sender.as_deref();
        if sender == Some(session.agent_name.as_str()) {
            self.settle_connect_delivery(session, workspace, acks, &delivery.id, None)
                .await;
            return PollStep::Continue;
        }
        // A self-hosted room's status lists its roster; its senders include
        // Control's own `system` notices.
        if let Some(sender) = sender.filter(|_| !session.is_control_room()) {
            self.connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .observe_participant(session, sender);
        }
        if let Decision::Skip(_) = policy::decide(&delivery, None, None) {
            self.settle_connect_delivery(session, workspace, acks, &delivery.id, None)
                .await;
            return PollStep::Continue;
        }
        if self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remember_pending(ledger.clone(), delivery.message_id.clone())
            .is_err()
        {
            return PollStep::Break;
        }
        let (pending_action, already_accepted) = self.pending_delivery_state(&ledger);
        let final_attempt = match pending_action {
            // One target is an ordered stream. A backing-off head keeps every
            // later item behind it, unless the provider's first-in, first-out
            // queue already holds it: later items then join that queue behind
            // it at once.
            PendingAction::Wait if already_accepted => return PollStep::Continue,
            PendingAction::Wait => return PollStep::Break,
            PendingAction::Attempt { final_attempt } => final_attempt,
        };
        let hint = self
            .resolve_connect_reply_hint(session, sender, already_accepted, needs_probe)
            .await;
        let text = self
            .format_connect_delivery_text(session, &delivery, sender, &hint)
            .await;
        let outcome = self
            .run_connect_handoff(session, &delivery.message_id, text, already_accepted)
            .await;
        let ctx = DeliveryContext {
            session,
            workspace,
            delivery: &delivery,
            ledger,
            message_id: delivery.message_id.clone(),
            final_attempt,
        };
        self.handle_connect_inject_outcome(&ctx, acks, outcome).await
    }

    fn pending_delivery_state(&self, ledger: &str) -> (PendingAction, bool) {
        let state = self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ttl_ms = connect_handoff_ttl_ms(
            self.config
                .env
                .get(CONNECT_HANDOFF_TTL_ENV)
                .map(String::as_str),
        );
        (
            state.pending_action(ledger, Utc::now().timestamp_millis(), ttl_ms),
            state.pending_was_accepted(ledger),
        )
    }

    /// Returns `true` if `ledger` was already settled (whether durably or not)
    /// and the caller should skip to the next delivery.
    async fn handle_settled_delivery(
        &self,
        session: &ConnectSession,
        workspace: &WorkspaceScope,
        acks: &mut Vec<String>,
        ledger: &str,
        delivery_id: &str,
    ) -> bool {
        let settled = {
            let state = &mut *self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.settled(ledger).map(|outcome| {
                let detail = state.handled_detail(ledger).unwrap_or_default().to_string();
                (outcome, detail, state.persist().is_ok())
            })
        };
        let Some((outcome, detail, durable)) = settled else {
            return false;
        };
        if durable {
            let failure = match outcome {
                SettledOutcome::Handled(HandledOutcome::Delivered) => None,
                SettledOutcome::Handled(HandledOutcome::InDoubt) => Some(if detail.is_empty() {
                    "in doubt, not resent"
                } else {
                    &detail
                }),
                SettledOutcome::Failed(_) => Some(if detail.is_empty() {
                    "refused by the session"
                } else {
                    &detail
                }),
            };
            self.settle_connect_delivery(session, workspace, acks, delivery_id, failure)
                .await;
        }
        true
    }

    async fn resolve_connect_reply_hint(
        &self,
        session: &ConnectSession,
        sender: Option<&str>,
        already_accepted: bool,
        needs_probe: &mut Option<bool>,
    ) -> String {
        // Observing an accepted handoff sends no text, so it needs no reply hint.
        let serving = self
            .plugins
            .relay_send
            .as_ref()
            .filter(|_| !already_accepted)
            .and_then(|relay| relay.serving.get());
        let (Some(socket), Some(sender)) = (serving, sender) else {
            return String::new();
        };
        let probe = match *needs_probe {
            Some(known) => known,
            None => {
                let known = self.resolve_needs_probe(session).await;
                *needs_probe.insert(known)
            }
        };
        connect_reply_hint(&socket, sender, session.target.kind, probe).unwrap_or_default()
    }

    async fn resolve_needs_probe(&self, session: &ConnectSession) -> bool {
        match session.target.kind {
            // The Windows client always uses the named pipe.
            SessionKind::Codex if cfg!(windows) => true,
            SessionKind::Codex => {
                let thread = session.target.id.clone();
                let processes = self.plugins.processes.clone();
                tokio::task::spawn_blocking(move || {
                    needs_probe_reply_client(processes.as_ref(), current_uid(), &thread)
                })
                .await
                .unwrap_or(false)
            }
            // A Cursor editor conversation, as its other reply commands do.
            SessionKind::CursorCli => {
                let target = session.target.clone();
                let injector = self.plugins.injector.clone();
                tokio::task::spawn_blocking(move || {
                    injector
                        .relay_socket(&target)
                        .is_some_and(|(_, probe)| probe)
                })
                .await
                .unwrap_or(false)
            }
            _ => false,
        }
    }

    async fn format_connect_delivery_text(
        &self,
        session: &ConnectSession,
        delivery: &Delivery,
        sender: Option<&str>,
        hint: &str,
    ) -> String {
        let sender = policy::one_line(sender.unwrap_or("participant"));
        let message_ref = MessageRef::of(&delivery.message_id);
        let mut saved = self
            .with_saved_attachments(delivery, &session.base_url, &session.token)
            .await;
        if let Some(saved) = saved.as_mut() {
            self.add_fetch_hints(&session.target, &mut saved.attachments)
                .await;
        }
        policy::frame::closed(
            &format!("[Relay Connect — from {sender} · ref {message_ref}]\n{hint}"),
            delivery.text.as_deref().unwrap_or_default(),
            &message_ref,
            &saved.as_ref().unwrap_or(delivery).attachments,
        )
    }

    async fn run_connect_handoff(
        &self,
        session: &ConnectSession,
        message_id: &str,
        text: String,
        already_accepted: bool,
    ) -> Result<InjectOutcome, tokio::task::JoinError> {
        let injector = self.plugins.injector.clone();
        let target = session.target.clone();
        let message_id = message_id.to_owned();
        tokio::task::spawn_blocking(move || {
            if already_accepted {
                injector.observe_connect(&target, &message_id, &text)
            } else {
                injector.inject_connect(&target, &message_id, &text)
            }
        })
        .await
    }

    async fn handle_connect_inject_outcome(
        &self,
        ctx: &DeliveryContext<'_>,
        acks: &mut Vec<String>,
        outcome: Result<InjectOutcome, tokio::task::JoinError>,
    ) -> PollStep {
        match outcome {
            Ok(InjectOutcome::Delivered) => {
                self.record_and_settle_handled(
                    ctx,
                    acks,
                    HandledOutcome::Delivered,
                    "Injected into the session.".into(),
                )
                .await;
                PollStep::Continue
            }
            Ok(InjectOutcome::InDoubt(reason)) => {
                let detail = format!("In doubt; not resent — {reason}");
                self.record_and_settle_handled(ctx, acks, HandledOutcome::InDoubt, detail)
                    .await;
                PollStep::Continue
            }
            Ok(InjectOutcome::Refused(reason)) => {
                self.handle_refused_outcome(ctx, acks, &reason).await;
                PollStep::Continue
            }
            Ok(InjectOutcome::Retry(reason)) => {
                self.handle_unaccepted_outcome(ctx, acks, PendingDeliveryKind::Retry, &reason)
                    .await
            }
            Ok(InjectOutcome::Waiting(reason)) => {
                self.handle_unaccepted_outcome(ctx, acks, PendingDeliveryKind::Waiting, &reason)
                    .await
            }
            Ok(InjectOutcome::Accepted(ref reason))
            | Ok(InjectOutcome::WaitingForTurn(ref reason)) => {
                let behind_turn = matches!(outcome, Ok(InjectOutcome::WaitingForTurn(_)));
                let settlement = outcome.as_ref().ok().and_then(DeliverySettlement::of);
                self.handle_accepted_outcome(ctx, behind_turn, reason, settlement)
            }
            Err(_) => {
                let detail = "In doubt; the local session handoff stopped unexpectedly and was not resent.".to_string();
                self.record_and_settle_handled(ctx, acks, HandledOutcome::InDoubt, detail)
                    .await;
                PollStep::Continue
            }
        }
    }

    async fn record_and_settle_handled(
        &self,
        ctx: &DeliveryContext<'_>,
        acks: &mut Vec<String>,
        handled: HandledOutcome,
        detail: String,
    ) {
        let saved = self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remember_handled(
                ctx.ledger.clone(),
                ctx.message_id.clone(),
                handled,
                detail.clone(),
            )
            .is_ok();
        if !saved {
            return;
        }
        if handled == HandledOutcome::Delivered {
            self.record_connect_activity(
                ctx.session,
                ctx.delivery,
                DeliveryOutcome::Injected,
                None,
                Some(DeliverySettlement::Visible),
            );
            self.settle_connect_delivery(
                ctx.session,
                ctx.workspace,
                acks,
                &ctx.delivery.id,
                None,
            )
            .await;
        } else {
            self.settle_connect_delivery(
                ctx.session,
                ctx.workspace,
                acks,
                &ctx.delivery.id,
                Some(&detail),
            )
            .await;
        }
    }

    async fn handle_refused_outcome(
        &self,
        ctx: &DeliveryContext<'_>,
        acks: &mut Vec<String>,
        reason: &str,
    ) {
        let detail = format!("Refused by the session — {reason}");
        let injector = self.plugins.injector.clone();
        let target = ctx.session.target.clone();
        let cancel_id = ctx.message_id.clone();
        let _ =
            tokio::task::spawn_blocking(move || injector.cancel_connect(&target, &cancel_id)).await;
        if self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remember_failed(
                ctx.ledger.clone(),
                ctx.message_id.clone(),
                FailedOutcome::Refused,
                detail.clone(),
            )
            .is_ok()
        {
            self.settle_connect_delivery(
                ctx.session,
                ctx.workspace,
                acks,
                &ctx.delivery.id,
                Some(&detail),
            )
            .await;
        }
    }

    async fn handle_unaccepted_outcome(
        &self,
        ctx: &DeliveryContext<'_>,
        acks: &mut Vec<String>,
        kind: PendingDeliveryKind,
        reason: &str,
    ) -> PollStep {
        let remembered = self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remember_unaccepted_attempt(
                &ctx.ledger,
                ctx.message_id.clone(),
                kind,
                reason,
                ctx.final_attempt,
            );
        match remembered {
            Ok(Some(detail)) => {
                self.settle_connect_delivery(
                    ctx.session,
                    ctx.workspace,
                    acks,
                    &ctx.delivery.id,
                    Some(&detail),
                )
                .await;
                PollStep::Continue
            }
            Ok(None) | Err(_) => PollStep::Break,
        }
    }

    fn handle_accepted_outcome(
        &self,
        ctx: &DeliveryContext<'_>,
        behind_turn: bool,
        reason: &str,
        settlement: Option<DeliverySettlement>,
    ) -> PollStep {
        let changed = self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remember_accepted(&ctx.ledger, behind_turn, reason);
        match changed {
            Ok(changed) => {
                if changed {
                    self.record_connect_activity(
                        ctx.session,
                        ctx.delivery,
                        DeliveryOutcome::Waiting,
                        Some(reason.to_owned()),
                        settlement,
                    );
                }
                PollStep::Continue
            }
            // Unrecorded, the next pass observes this head again before
            // anything behind it.
            Err(_) => PollStep::Break,
        }
    }
}
