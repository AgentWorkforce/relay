//! Delivering direct-message question replies, expiring unanswered questions,
//! and checking whether an answer can reach a session.

use super::opencode::{close_in_session, closed_in_session};
use super::records::{
    check, expire, known, records, reopen, settle, Checked, State, Unchecked, Via, NOTICE_FOR,
    NOTICE_RETRY,
};
use super::{codex_answer, settings, text};
use crate::relay::client;
use crate::relay::codex::app_server::drive::{self, ReplyResult};
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::delivery::session_text::InputSource;
use crate::relay::inject::InjectOutcome;
use crate::relay::links::Endpoint;
use crate::relay::sdk_gaps;
use crate::relay::spawn::drive::{direct_from, OwnerReply};
use crate::relay::store::{Registration, Target};
use crate::relay::workspace::Secret;
use serde_json::{json, Value};
use std::time::Instant;

/// Verified reply context passed to each harness-specific reply handler.
struct ReplyCtx<'a> {
    reference: &'a str,
    registration: &'a Registration,
    delivery: &'a Delivery,
    token: (&'a str, &'a Secret),
    checked: &'a Checked,
    delivered: String,
}

impl Core {
    /// A direct message `answer <ref> ...` to `registration`, the agent that
    /// asked: delivered as the answer when the inbox sent it, and refused
    /// with a short reply otherwise. `base` and `token` are what the asking
    /// agent acts with.
    pub(crate) async fn question_reply(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        (base, token): (&str, &Secret),
    ) -> OwnerReply {
        let token = (base, token);
        if !direct_from(delivery, delivery.sender_id.as_deref()) {
            return OwnerReply::NotOne;
        }
        let Some((reference, rest)) =
            text::parse_answer(delivery.text.as_deref().unwrap_or_default())
        else {
            return OwnerReply::NotOne;
        };
        // Only a reply to a question this session asked is an answer; any
        // other `answer q…` is an ordinary message.
        if !self.store.read(settings::on) || !known(&reference, registration) {
            return OwnerReply::NotOne;
        }
        if self.store.read(|store| store.was_injected(&delivery.id)) {
            return OwnerReply::Settled(format!("question {reference} reply already handled"));
        }
        let checked = match check(
            &reference,
            registration,
            delivery.sender_id.as_deref(),
            &rest,
        ) {
            Ok(checked) => checked,
            Err(Unchecked::Unknown) => return OwnerReply::NotOne,
            Err(Unchecked::Delivering) => return OwnerReply::Unsaved,
            Err(Unchecked::Refused(refusal)) => {
                let refused = self.refuse_reply(delivery, token, &refusal).await;
                // A late reply may be what closed it: the session hears too.
                self.expire_question(&reference).await;
                return refused;
            }
        };
        let delivered = format!(
            "Answer to question {reference} delivered to @{}.",
            checked.agent
        );
        let ctx = ReplyCtx {
            reference: &reference,
            registration,
            delivery,
            token,
            checked: &checked,
            delivered,
        };
        match &checked.via {
            Via::Session => self.reply_session_question(&ctx).await,
            Via::OpenCode { request } => self.reply_opencode_question(&ctx, request).await,
            Via::Codex { request } => self.reply_codex_question(&ctx, request).await,
        }
    }

    async fn reply_session_question(&self, ctx: &ReplyCtx<'_>) -> OwnerReply {
        let ReplyCtx {
            reference,
            registration,
            delivery,
            token,
            checked,
            delivered,
        } = ctx;
        // A spawned agent whose process ended cannot take it: the
        // question closes, and the inbox is told.
        if self.spawned_process_alive(registration).await == Some(false) {
            if let Some(record) = records().get_mut(*reference) {
                record.state = State::Expired;
                record.notified = true;
            }
            let refusal = format!(
                "Question {reference} is closed: @{} has ended.",
                checked.agent
            );
            return self.refuse_reply(delivery, *token, &refusal).await;
        }
        let line = text::answer_line(reference, &checked.questions, &checked.answers);
        match self
            .deliver_session_text(registration, delivery, line, InputSource::Requester)
            .await
        {
            // Not taken: a spawned Claude in its turn or waiting on a
            // request writes nothing (`WaitingForTurn`). Not
            // acknowledged, so the same reply is read again.
            InjectOutcome::Retry(_)
            | InjectOutcome::Waiting(_)
            | InjectOutcome::WaitingForTurn(_) => {
                self.reopen_question(reference).await;
                OwnerReply::Unsaved
            }
            InjectOutcome::Refused(why) => {
                self.reopen_question(reference).await;
                let refusal =
                    format!("The answer to question {reference} was not delivered: {why}");
                self.refuse_reply(delivery, *token, &refusal).await
            }
            // It may have arrived: never typed again, and the inbox
            // is told it may not have.
            InjectOutcome::InDoubt(why) => {
                let unsure = format!(
                    "The answer to question {reference} may not have reached @{}: {why}. \
It is not sent again.",
                    checked.agent
                );
                self.answered(reference, delivery, *token, &unsure).await
            }
            InjectOutcome::Delivered => self.answered(reference, delivery, *token, delivered).await,
            // Queued in the session (a Devin session's hooks drain
            // it at its next turn): it is kept, never typed again,
            // and the inbox is not told it arrived.
            InjectOutcome::Accepted(_) => {
                let queued = format!(
                    "Answer to question {reference} is queued for @{}: it reaches the \
session at its next turn.",
                    checked.agent
                );
                self.answered(reference, delivery, *token, &queued).await
            }
        }
    }

    async fn reply_opencode_question(&self, ctx: &ReplyCtx<'_>, request: &str) -> OwnerReply {
        let ReplyCtx {
            reference,
            registration,
            delivery,
            token,
            checked,
            delivered,
        } = ctx;
        // The organization's hold on the inbox's messages holds its
        // answer too, as it holds one typed into a session: read
        // again once it is let through.
        if self.organization_now_holds(registration, delivery) {
            self.reopen_question(reference).await;
            return OwnerReply::Unsaved;
        }
        // A structured answer takes the sender's text as written:
        // only escapes and control characters come out.
        let structured =
            text::parse_structured_answer(delivery.text.as_deref().unwrap_or_default())
                .and_then(|(_, rest)| text::resolve_structured(&checked.questions, &rest).ok())
                .unwrap_or_else(|| checked.answers.clone());
        // One attempt: OpenCode takes it, or the question stays open
        // in its own dialog and the inbox is told.
        let answers: Value = structured
            .iter()
            .map(|answer| json!(answer.values))
            .collect();
        let (injector, held, request) = (
            self.plugins.injector.clone(),
            (*registration).clone(),
            request.to_string(),
        );
        use crate::relay::opencode_existing::ReplyOutcome;
        let epoch = self.claude_delivery.hold_epoch();
        let replied = tokio::task::spawn_blocking(move || {
            injector.opencode_reply(&held, &request, &answers, &|| epoch.unchanged())
        })
        .await
        .unwrap_or(ReplyOutcome::Unknown);
        let agent = &checked.agent;
        match replied {
            ReplyOutcome::Taken => self.answered(reference, delivery, *token, delivered).await,
            // It may have landed: kept answered, never sent again.
            ReplyOutcome::Unknown => {
                let unsure = format!(
                    "The answer to question {reference} may have reached @{agent}'s \
session: OpenCode did not confirm it. It is not sent again."
                );
                self.answered(reference, delivery, *token, &unsure).await
            }
            // The policy changed while the reply was checked: read
            // again, and held if a hold began.
            ReplyOutcome::Held => {
                self.reopen_question(reference).await;
                OwnerReply::Unsaved
            }
            ReplyOutcome::NoLongerPending => {
                close_in_session(reference);
                self.refuse_reply(delivery, *token, &closed_in_session(reference))
                    .await
            }
            ReplyOutcome::Refused | ReplyOutcome::Unavailable => {
                if let Some(record) = records().get_mut(*reference) {
                    record.state = State::Expired;
                    record.notified = true;
                }
                let why = if replied == ReplyOutcome::Refused {
                    "OpenCode did not take it"
                } else {
                    "its OpenCode server could not be reached"
                };
                let refusal = format!(
                    "The answer to question {reference} was not delivered to @{agent}: \
{why}. It is still open in the session: answer it there."
                );
                self.refuse_reply(delivery, *token, &refusal).await
            }
        }
    }

    async fn reply_codex_question(&self, ctx: &ReplyCtx<'_>, request: &str) -> OwnerReply {
        let ReplyCtx {
            reference,
            registration,
            delivery,
            token,
            checked,
            delivered,
        } = ctx;
        // The answer is the request's result first, and the reply
        // recorded handled only after: a record that could not be
        // saved never leaves a reply handled that Codex never had.
        let value = codex_answer(&checked.questions, &checked.answers);
        match drive::answer_question(&registration.target.id, request, value) {
            ReplyResult::Answered => self.answered(reference, delivery, *token, delivered).await,
            _ => {
                if let Some(record) = records().get_mut(*reference) {
                    record.state = State::Expired;
                    record.notified = true;
                }
                let refusal = format!(
                    "Question {reference} expired; @{} continued without it.",
                    checked.agent
                );
                self.refuse_reply(delivery, *token, &refusal).await
            }
        }
    }

    /// Settles `reference`, whose answer reached the session (or may have),
    /// records the reply handled, and tells the inbox `told`. When the
    /// record cannot be saved the reply is left unacknowledged: its
    /// redelivery finds it handled in memory and is acknowledged then. The
    /// inbox is told either way; its reply is sent once by its key.
    async fn answered(
        &self,
        reference: &str,
        delivery: &Delivery,
        token: (&str, &Secret),
        told: &str,
    ) -> OwnerReply {
        settle(reference);
        let saved = self
            .store
            .remember(|store| store.record_injected(&delivery.id))
            .is_ok();
        self.reply_to_sender(delivery, token, told).await;
        if !saved {
            return OwnerReply::Unsaved;
        }
        OwnerReply::Settled(format!("question {reference} answered"))
    }

    async fn refuse_reply(
        &self,
        delivery: &Delivery,
        token: (&str, &Secret),
        refusal: &str,
    ) -> OwnerReply {
        if self
            .store
            .remember(|store| store.record_injected(&delivery.id))
            .is_err()
        {
            return OwnerReply::Unsaved;
        }
        self.reply_to_sender(delivery, token, refusal).await;
        OwnerReply::Settled(format!("question reply refused: {refusal}"))
    }

    /// Opens `reference` again after an answer that was not delivered,
    /// expiring it when the timer passed while it was being delivered.
    async fn reopen_question(&self, reference: &str) {
        if reopen(reference) {
            self.expire_question(reference).await;
        }
    }

    /// Tells a reply's sender what became of it, once: by its exact address,
    /// or by name only while that name is still the sender's agent id, so a
    /// renamed or reused name never receives it.
    async fn reply_to_sender(
        &self,
        delivery: &Delivery,
        (base, token): (&str, &Secret),
        text: &str,
    ) {
        let Some(endpoint) = sender_endpoint(delivery, (base, token)).await else {
            return;
        };
        let _ = client::send_dm(
            base,
            token,
            &endpoint,
            text,
            Some(format!("question-reply-{}", delivery.id)),
        )
        .await;
    }

    /// Closes `reference` when it is still open past its expiry; a session
    /// still running whose question a hook refused (`Via::Session`) is told
    /// to continue without it. A spawned Codex's request expires in the
    /// drive, to no answers.
    pub(crate) async fn expire_question(&self, reference: &str) {
        let Some((target, via)) = expire(reference) else {
            return;
        };
        crate::relay::diagnostics::write(format_args!("question {reference} expired"));
        if via != Via::Session {
            return;
        }
        match self.arc() {
            // A session that cannot take it yet (a spawned agent in its
            // turn) is told once it can, for as long as it is remembered.
            Some(core) => {
                let reference = reference.to_string();
                tokio::spawn(async move {
                    let until = Instant::now() + NOTICE_FOR;
                    while !core.tell_expired(&target, &reference).await && Instant::now() < until {
                        tokio::time::sleep(NOTICE_RETRY).await;
                    }
                });
            }
            None => {
                self.tell_expired(&target, reference).await;
            }
        }
    }

    /// Tells `target`'s session that `reference` expired: false only when
    /// the session is running and could not take it yet. A session that has
    /// ended (a spawned agent's process gone, or one the directory no longer
    /// finds) is not told.
    pub(super) async fn tell_expired(&self, target: &Target, reference: &str) -> bool {
        let Some(registration) = self
            .store
            .read(|store| store.registration_for(target).cloned())
        else {
            return true;
        };
        if !self.question_session_running(&registration).await {
            return true;
        }
        let id = format!("question-expired-{reference}");
        let delivery = Delivery {
            id: id.clone(),
            message_id: id,
            reason: Some("dm".into()),
            ..Delivery::default()
        };
        !matches!(
            self.deliver_session_text(
                &registration,
                &delivery,
                text::expired_line(reference),
                InputSource::Requester,
            )
            .await,
            InjectOutcome::Retry(_) | InjectOutcome::Waiting(_) | InjectOutcome::WaitingForTurn(_)
        )
    }

    /// Whether `registration`'s session is still running: a spawned
    /// agent's own process, whatever its harness, or else a session the
    /// directory still finds.
    async fn question_session_running(&self, registration: &Registration) -> bool {
        if let Some(alive) = self.spawned_process_alive(registration).await {
            return alive;
        }
        let (sessions, target) = (self.plugins.sessions.clone(), registration.target.clone());
        tokio::task::spawn_blocking(move || sessions.find_session(&target).is_some())
            .await
            .unwrap_or(false)
    }

    /// Whether an answer typed into `registration`'s session can reach it:
    /// a Devin session while Agent Relay's Devin delivery hooks are on (they
    /// carry it in) or while the ACP host this computer spawned it under
    /// still runs (it types the answer in), an already-open Grok session
    /// only while Grok lists it.
    /// Every other session takes its answer as it takes any message.
    pub(in crate::relay::question) async fn answer_reaches(
        &self,
        registration: &Registration,
    ) -> bool {
        match registration.target.kind {
            // Devin's delivery hooks drain the answer; a Devin this
            // computer spawned is answered through its ACP host instead,
            // only while the spawner still finds that host running.
            crate::relay::store::SessionKind::Devin => {
                self.settings().get(crate::relay::devin::SETTING) != Some(&Value::Bool(false))
                    || self.spawned_process_alive(registration).await == Some(true)
            }
            // Pi and omp take an answer through the extension's live
            // binding, which the directory finds only while it holds.
            crate::relay::store::SessionKind::Pi
            | crate::relay::store::SessionKind::Omp
            | crate::relay::store::SessionKind::GrokOpen => {
                let (sessions, target) =
                    (self.plugins.sessions.clone(), registration.target.clone());
                tokio::task::spawn_blocking(move || sessions.find_session(&target).is_some())
                    .await
                    .unwrap_or(false)
            }
            _ => true,
        }
    }

    /// Whether a spawned agent's own process still runs, by the spawner
    /// that started it; `None` for a session with no process of its own (a
    /// person's session, or a spawned Codex thread in Codex's daemon).
    pub(in crate::relay::question) async fn spawned_process_alive(
        &self,
        registration: &Registration,
    ) -> Option<bool> {
        let process = registration
            .spawn
            .as_ref()
            .and_then(|spawn| spawn.process)?;
        let (spawner, target) = (self.plugins.spawner.clone(), registration.target.clone());
        Some(
            tokio::task::spawn_blocking(move || spawner.alive(&target, Some(&process)))
                .await
                .unwrap_or(true),
        )
    }
}

/// Where a reply to `delivery`'s sender goes: its exact `agent@machine`
/// address, or its name when looking the name up still finds the sender's
/// immutable agent id.
async fn sender_endpoint(delivery: &Delivery, (base, token): (&str, &Secret)) -> Option<Endpoint> {
    if let Some(address) = delivery
        .sender_address
        .as_deref()
        .filter(|address| !address.is_empty())
    {
        return Some(Endpoint::Address(address.to_string()));
    }
    let (name, id) = (delivery.sender.as_deref()?, delivery.sender_id.as_deref()?);
    let http = sdk_gaps::http(base, token).ok()?;
    let agent = sdk_gaps::get_agent(&http, name).await.ok()??;
    (agent["id"].as_str() == Some(id)).then(|| Endpoint::Name(name.to_string()))
}
