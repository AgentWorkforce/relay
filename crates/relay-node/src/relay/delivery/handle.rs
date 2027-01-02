//! Handling one delivery from credential check through session injection,
//! settlement, retry scheduling, and activity recording.

use super::outcome::{HandleOutcomeCtx, TerminalIntegration};
use super::policy::{Attachment, Delivery};
use super::{session_text, DeliveryOutcome, BEHIND_EARLIER};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::cloud_session::CloudAccount;
use crate::relay::daemon::Core;
use crate::relay::files;
use crate::relay::inject::InjectOutcome;
use crate::relay::store::{Registration, Target};
use crate::relay::workspace::Secret;
use std::sync::Arc;
use std::time::Instant;

struct PreparedDelivery {
    text: String,
    manual: bool,
    source: session_text::InputSource,
    terminal: Option<TerminalIntegration>,
}

impl Core {
    /// `delivery` with each attachment saved where the session can open it,
    /// read with the credential the delivery was read with; the delivery
    /// itself when it carries none. Bounded; never fails.
    pub(crate) async fn with_saved_attachments(
        &self,
        delivery: &Delivery,
        base_url: &str,
        token: &Secret,
    ) -> Option<Delivery> {
        if delivery.attachments.is_empty() {
            return None;
        }
        let mut saved = delivery.clone();
        let source = files::RelaycastFiles::new(base_url, token);
        files::save_delivery_attachments(
            &source,
            &self.config.app_data_dir.join(files::ATTACHMENTS_DIR),
            &mut saved,
            files::DOWNLOAD_TIMEOUT,
        )
        .await;
        Some(saved)
    }

    /// Gives every attachment that could not be saved the socket command
    /// that fetches it later, when this session can use the socket.
    pub(crate) async fn add_fetch_hints(&self, target: &Target, attachments: &mut [Attachment]) {
        let missing: Vec<String> = attachments
            .iter()
            .filter(|a| !matches!(a.local, Some(Ok(_))))
            .map(|a| a.file_id.clone())
            .collect();
        if missing.is_empty() {
            return;
        }
        let injector = self.plugins.injector.clone();
        let target = target.clone();
        let hints = tokio::task::spawn_blocking(move || {
            missing
                .into_iter()
                .map(|id| {
                    let hint = injector.fetch_hint(&target, &id);
                    (id, hint)
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (id, hint) in hints {
            if let Some(attachment) = attachments.iter_mut().find(|a| a.file_id == id) {
                attachment.fetch_hint = hint;
            }
        }
    }

    /// One delivery, under its agent's lock: never handled twice at once,
    /// and never injected once the agent was removed or replaced since
    /// `read` was read.
    pub(super) async fn handle(
        self: &Arc<Core>,
        delivery: &Delivery,
        read: &Registration,
        from_push: bool,
    ) {
        let lock = self.agent_locks.get(&read.name);
        let _delivering = lock.lock().await;
        let Some((registration, token)) = self.current_ready_registration(read) else {
            return;
        };
        let (registration, token) = (&registration, &token);
        let base = &registration.base_url;
        let workspace = self.relaycast_registration_scope(registration, token);
        if self
            .delivery_settled_or_gated(registration, delivery, &workspace, base, token)
            .await
        {
            return;
        }
        let Some(current) = self
            .admit_delivery(registration, delivery, &workspace, token)
            .await
        else {
            return;
        };
        let registration = &current;
        if !self
            .delivery_cleared_for_session(
                registration,
                delivery,
                from_push,
                (&workspace, base, token),
            )
            .await
        {
            return;
        }
        let prepared = self
            .build_delivery_text(registration, delivery, base, token)
            .await;
        let commanded = prepared.manual || prepared.source == session_text::InputSource::Owner;
        self.authorize_replies(registration, delivery, commanded);
        // Whether this injection's outcome is journalled is decided before it
        // starts, so a hold lifted meanwhile cannot drop the marker of a
        // message injected under it.
        let journal = self
            .claude_delivery
            .records_outcome(registration, &delivery.id);
        let Ok(input_text) = self
            .prepare_handle_input_text(registration, delivery, &prepared.text)
            .await
        else {
            return;
        };
        #[cfg(test)]
        if std::env::var("RECEIPTS_OWNED_NATIVE_QA").as_deref() == Ok("yes") {
            eprintln!(
                "native QA: receipt capability selected={}",
                input_text.is_some()
            );
        }
        let outcome = self
            .deliver_session_text(registration, delivery, prepared.text, prepared.source)
            .await;
        if self.defer_uncertain_native_attempt(
            registration,
            delivery,
            &outcome,
            input_text.is_some(),
        ) {
            return;
        }
        self.apply_handle_outcome(
            outcome,
            HandleOutcomeCtx {
                registration,
                delivery,
                workspace: &workspace,
                base,
                token,
                manual: prepared.manual,
                journal,
                terminal: prepared.terminal,
                input_text,
            },
        )
        .await;
    }

    fn current_ready_registration(&self, read: &Registration) -> Option<(Registration, Secret)> {
        if self.stopping() {
            return None;
        }
        // The registration as it is now, not as the queue read began: a
        // webhook or integration channel added meanwhile already routes.
        let (registration, token) = self
            .agent_credential(&read.name)
            .filter(|(active, _)| active.agent_id == read.agent_id)?;
        // A pushed delivery for a session that has since ended waits too.
        if registration.missing_since.is_some() {
            return None;
        }
        Some((registration, token))
    }

    async fn delivery_settled_or_gated(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        workspace: &WorkspaceScope,
        base: &str,
        token: &Secret,
    ) -> bool {
        if self.recover_input_handoff(registration, delivery).await {
            return true;
        }
        if self.retry_is_waiting(&delivery.id) {
            return true;
        }
        // Consent belongs to the active desktop workspace, not to whichever
        // registration credential happened to read this delivery.
        let _ = self.scope_claude_delivery();
        if self.native_settlement_reserved(registration, &delivery.id) {
            return true;
        }
        if self
            .settle_already_handled(registration, delivery, workspace, base, token)
            .await
        {
            return true;
        }
        if self.sent_by_itself(delivery, registration) {
            let _ = self
                .relaycast_ack(workspace, base, token, &delivery.id)
                .await;
            return true;
        }
        false
    }

    fn retry_is_waiting(&self, delivery_id: &str) -> bool {
        let mut state = self
            .delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match state.retries.get_mut(delivery_id) {
            Some(retry) if retry.after > Instant::now() => true,
            // This pass decides again whether it holds later messages
            // back: only a new `Waiting` or `Retry` keeps it doing so, so
            // a message held for approval, skipped or settled never
            // blocks the session.
            Some(retry) => {
                retry.holds_later = false;
                false
            }
            None => false,
        }
    }

    pub(super) fn native_settlement_reserved(
        &self,
        registration: &Registration,
        delivery_id: &str,
    ) -> bool {
        // The independent settlement lane owns this attempt even if
        // Relaycast still offers the row in its active queue.
        self.native_settlement_reservation(registration, delivery_id)
            .is_some_and(|attempt| !attempt.ready_to_submit)
    }

    async fn settle_already_handled(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        workspace: &WorkspaceScope,
        base: &str,
        token: &Secret,
    ) -> bool {
        let (handled, in_doubt, refused) = self.store.read(|s| {
            (
                s.was_handled(&delivery.id),
                s.was_in_doubt(&delivery.id),
                s.was_refused(&delivery.id),
            )
        });
        if !handled {
            return false;
        }
        // Put into the session on an earlier pass whose settlement was
        // lost: make the record durable, then settle again. An ack would
        // record an in-doubt delivery as arrived, so it is failed again.
        if self.store.flush().is_ok() {
            let _ = if refused {
                self.settle_refused_delivery(registration, token, &delivery.id)
                    .await
            } else if in_doubt {
                self.relaycast_fail(
                    workspace,
                    base,
                    token,
                    &delivery.id,
                    "in doubt, not resent",
                    false,
                )
                .await
            } else {
                self.relaycast_ack(workspace, base, token, &delivery.id)
                    .await
            };
            self.claude_delivery.finish(&delivery.id);
        }
        true
    }

    async fn delivery_cleared_for_session(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        from_push: bool,
        (workspace, base, token): (&WorkspaceScope, &str, &Secret),
    ) -> bool {
        // The owner's reply to a live app-server request is a protocol
        // answer, not a new user turn (`spawn::drive`).
        if self
            .took_owner_reply(registration, delivery, (workspace, base, token))
            .await
        {
            return false;
        }
        let decision = self.claude_delivery.decide(registration, delivery);
        if !self
            .apply_consent(
                registration,
                delivery,
                decision,
                from_push,
                (workspace, base, token),
            )
            .await
        {
            return false;
        }
        if self
            .take_connect_notice_or_reconsent(
                registration,
                delivery,
                from_push,
                (workspace, base, token),
            )
            .await
        {
            return false;
        }
        // Direct messages go in in the order they were sent: one sent after
        // a message still waiting for its retry would otherwise take the
        // session's next turn first (#2288). It waits, as any `Waiting`
        // message does, and goes once the earlier one settles or leaves the
        // queue; the earliest is never held, so the session is never wedged.
        if self.behind_earlier_message(registration, delivery) {
            self.keep_waiting(
                registration,
                delivery,
                &InjectOutcome::Waiting(BEHIND_EARLIER.into()),
            );
            return false;
        }
        true
    }

    async fn take_connect_notice_or_reconsent(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        from_push: bool,
        (workspace, base, token): (&WorkspaceScope, &str, &Secret),
    ) -> bool {
        // A Relay Connect notice for a room this chat holds through the MCP
        // tools: its seat is adopted, and the room's messages follow. Only a
        // notice the chat's delivery consent lets through (above) can adopt
        // or wake a room; a held or dismissed one never does.
        match self
            .took_connect_notice(registration, delivery, (workspace, base, token))
            .await
        {
            session_text::NoticeTaken::Not => false,
            session_text::NoticeTaken::Taken => true,
            // Consent changed while the notice's seat was claimed: the
            // notice takes the new decision's path, and nothing was adopted.
            session_text::NoticeTaken::Reconsent(decision) => {
                self.apply_consent(
                    registration,
                    delivery,
                    decision,
                    from_push,
                    (workspace, base, token),
                )
                .await;
                true
            }
        }
    }

    async fn build_delivery_text(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        base: &str,
        token: &Secret,
    ) -> PreparedDelivery {
        let from =
            |channel: Option<&str>| channel.is_some() && delivery.channel_id.as_deref() == channel;
        let via_webhook = from(registration.webhook.as_ref().map(|w| w.channel_id.as_str()));
        let via_integration = from(registration.integration_channel_id.as_deref());
        let mut saved = self.with_saved_attachments(delivery, base, token).await;
        if let Some(saved) = saved.as_mut() {
            self.add_fetch_hints(&registration.target, &mut saved.attachments)
                .await;
        }
        let (text, hint, source) = self
            .session_text(
                registration,
                (delivery, saved.as_ref()),
                via_webhook,
                via_integration,
            )
            .await;
        let text = self
            .apply_delegation_notice(
                registration,
                delivery,
                token,
                text,
                source,
                (via_webhook, via_integration),
            )
            .await;
        let terminal = via_integration
            .then(|| {
                delivery.text.as_deref().and_then(|text| {
                    crate::relay::integrations::terminal_integration(
                        registration,
                        text,
                        delivery.relayfile_path.as_deref(),
                    )
                })
            })
            .flatten();
        // Record the reply parent before the session can answer. Native
        // owner DMs may have no command hint, but can still use reply_to.
        // The command, when present, is already in `text`. A Muse courier
        // can sit inside this call for the whole receipt window after the prompt is visible.
        PreparedDelivery {
            text,
            manual: hint.is_some(),
            source,
            terminal,
        }
    }

    async fn apply_delegation_notice(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        token: &Secret,
        text: String,
        source: session_text::InputSource,
        (via_webhook, via_integration): (bool, bool),
    ) -> String {
        // A delegate's owner approval, attested by Cloud and verified here,
        // puts the delegate line under a peer's attribution
        // (`relay::delegation`), before the hand-over and so before the
        // acknowledgement. In public staging an unverified approval gets a notice.
        match source {
            // Every relayed source, including an owner carrying an approval: the
            // spawning agent's or a leader's frame keeps its line, and the
            // delegate line goes under it.
            session_text::InputSource::Peer
            | session_text::InputSource::Teammate
            | session_text::InputSource::Requester
            | session_text::InputSource::Leader
                if !via_webhook && !via_integration =>
            {
                self.with_delegation(registration, delivery, token, text)
                    .await
            }
            session_text::InputSource::Owner
                if delivery.has_owner_approval && !via_webhook && !via_integration =>
            {
                self.with_delegation(registration, delivery, token, text)
                    .await
            }
            _ if delivery.has_owner_approval => crate::relay::delegation::approval_failure_notice(
                text,
                crate::relay::delegation::VerificationFailure::UnsupportedSource,
            ),
            _ => text,
        }
    }

    async fn prepare_handle_input_text(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
    ) -> Result<Option<(CloudAccount, String)>, ()> {
        // All confirmed routes converge below, including routes observed before
        // deliver_session_text reaches its ordinary injection continuation.
        let Some(account) = self.input_observation_account(registration).await else {
            return Ok(None);
        };
        if self.has_pending_native_settlement(registration, &delivery.id) {
            return Ok(Some((account, text.to_string())));
        }
        match self
            .prepare_input_observation(registration, delivery, text, &account)
            .await
        {
            Ok(true) => Ok(Some((account, text.to_string()))),
            Ok(false) => Ok(None),
            Err(_) => {
                self.keep_waiting(
                    registration,
                    delivery,
                    &InjectOutcome::Waiting("Waiting to save delivery confirmation.".into()),
                );
                Err(())
            }
        }
    }

    fn defer_uncertain_native_attempt(
        self: &Arc<Core>,
        registration: &Registration,
        delivery: &Delivery,
        outcome: &InjectOutcome,
        has_input_text: bool,
    ) -> bool {
        if !has_input_text {
            return false;
        }
        self.finish_input_attempt(registration, delivery, outcome);
        if matches!(outcome, InjectOutcome::InDoubt(_)) {
            // A terminal legacy failure would prevent native settlement
            // if the provider later confirms this uncertain handover.
            self.record(
                registration,
                delivery,
                DeliveryOutcome::InDoubt,
                Some("Waiting for the session to confirm delivery.".into()),
            );
            self.drain_later(registration, 5.2);
            return true;
        }
        false
    }
}
