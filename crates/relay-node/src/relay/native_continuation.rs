//! Native owner input for provider adapters with explicit runtime support.
//! Capability is independent of remote approvals: existing provider policy
//! and approval ownership remain unchanged. Never upgrade peer attribution.

use crate::relay::cloud_session::CloudAccount;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::inject::{DeliveryRoute, InjectOutcome};
use crate::relay::spawn::drive::direct_from;
use crate::relay::store::{Registration, SessionKind};

mod capabilities;
pub(crate) use capabilities::Capabilities;

pub(crate) fn supported() -> bool {
    cfg!(unix)
}

pub(crate) fn eligible(registration: &Registration) -> bool {
    registration.target.kind == SessionKind::OpenCode
        || (matches!(
            registration.target.kind,
            SessionKind::Pi | SessionKind::OpenCodeOpen | SessionKind::Codex
        ) && registration
            .spawn
            .as_ref()
            .is_none_or(|spawn| spawn.taken_over_at.is_some()))
}

pub(crate) fn active_managed_spawn(registration: &Registration) -> bool {
    registration.target.kind == SessionKind::OpenCode
        && registration
            .spawn
            .as_ref()
            .is_some_and(|spawn| spawn.taken_over_at.is_none())
}

impl Core {
    pub(crate) fn native_continuation_account(&self) -> Option<CloudAccount> {
        self.plugins
            .cloud
            .account()
            .filter(|account| account.user_id.as_ref().is_some_and(|id| !id.is_empty()))
    }

    pub(crate) fn native_account_current(&self, expected: &CloudAccount) -> bool {
        self.native_continuation_account().as_ref() == Some(expected)
    }

    // Only called on a blocking thread: the provider directory can read
    // kernel/process evidence. A managed route belongs to its original owner.
    fn native_managed_binding_current(&self, registration: &Registration) -> bool {
        if registration.target.kind != SessionKind::OpenCode {
            return true;
        }
        let Some(workspace_id) = self.verified_workspace_id() else {
            return false;
        };
        let Some(owner) = self.agent_owner() else {
            return false;
        };
        self.plugins
            .sessions
            .managed_authority(&registration.target)
            .as_ref()
            == Some(&crate::relay::managed_sessions::ManagedAuthority {
                workspace_id,
                owner_id: owner.user_id,
                owner_uid: crate::relay::peer::current_uid(),
            })
    }
    pub(crate) fn require_native_continuation_claim(&self) -> Result<(), String> {
        if !supported() {
            return Err("Native mobile continuation is not available on this platform yet.".into());
        }
        self.require_mobile_claude_owner_claim()
    }

    pub(crate) fn native_continuation_registration(
        &self,
        registration: &Registration,
    ) -> Option<Registration> {
        if self.require_native_continuation_claim().is_err()
            || !eligible(registration)
            || !self
                .store
                .read(|store| store.mobile_native_continuation_on())
        {
            return None;
        }
        let workspace = self.workspace()?;
        let canonical = self.mobile_handoff_registration(registration)?;
        (eligible(&canonical)
            && workspace.base_url == canonical.base_url
            && canonical.workspace_key.as_ref() == Some(&workspace.key))
        .then_some(canonical)
    }

    pub(crate) async fn native_continuation_capable(&self, registration: &Registration) -> bool {
        let Some(account) = self.native_continuation_account() else {
            return false;
        };
        let Some(registration) = self.native_continuation_registration(registration) else {
            return false;
        };
        if self.owner_route_absent(&registration).await {
            return false;
        }
        let injector = self.plugins.injector.clone();
        let Some(core) = self.arc() else {
            return false;
        };
        let expected = registration.clone();
        let capable = tokio::task::spawn_blocking(move || {
            core.native_managed_binding_current(&registration)
                && injector.native_continuation(&registration)
        })
        .await
        .unwrap_or(false);
        capable
            && self.native_account_current(&account)
            && self.native_continuation_registration(&expected).as_ref() == Some(&expected)
    }

    async fn native_continuation_route(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        let Some(canonical) = self.native_continuation_registration(registration) else {
            return false;
        };
        let injector = self.plugins.injector.clone();
        let delivery = delivery.clone();
        let reserved = tokio::task::spawn_blocking(move || {
            injector.native_continuation_reserved(&canonical, &DeliveryRoute::of(&delivery))
        })
        .await
        .unwrap_or(false);
        reserved || self.native_continuation_capable(registration).await
    }

    pub(crate) async fn native_continuation_owner_turn(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        let Some(account) = self.native_continuation_account() else {
            return false;
        };
        if !direct_from(delivery, delivery.sender_id.as_deref())
            || !self.native_continuation_route(registration, delivery).await
        {
            return false;
        }
        let Some(canonical) = self.native_continuation_registration(registration) else {
            return false;
        };
        let Some((_, owner)) = self.verified_owner(&canonical).await else {
            return false;
        };
        direct_from(delivery, Some(&owner))
            && self.native_account_current(&account)
            && self.native_continuation_registration(registration).as_ref() == Some(&canonical)
    }

    /// An incumbent managed spawn owns a native route independently of
    /// the person's mobile-continuation and new-spawn settings.
    pub(crate) async fn deliver_managed_spawn_owner(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
    ) -> InjectOutcome {
        let authority = match self
            .native_input_authority_checked(registration, delivery)
            .await
        {
            Ok(authority) => authority,
            Err(failure) => return failure.outcome(),
        };
        let Some(core) = self.arc() else {
            return InjectOutcome::Waiting("Agent Relay is stopping.".into());
        };
        let registration = registration.clone();
        let delivery = delivery.clone();
        let injector = self.plugins.injector.clone();
        tokio::task::spawn_blocking(move || {
            let admit = crate::relay::inject::CheckedAdmission(|| {
                authority
                    .check(&core, &registration)
                    .map_err(|failure| failure.outcome())?;
                if !core.native_managed_binding_current(&registration)
                    || !core.store.read(|store| {
                        store
                            .credential_for_agent_id(&registration.agent_id)
                            .is_some_and(|(current, _)| active_managed_spawn(&current))
                    })
                {
                    return Err(InjectOutcome::Refused(
                        "The managed spawn's native binding changed.".into(),
                    ));
                }
                Ok(())
            });
            if let Err(outcome) = crate::relay::inject::NativeAdmission::check(&admit) {
                return outcome;
            }
            let Ok(_permit) = core.incumbent_admission(&registration) else {
                return InjectOutcome::Waiting("Registration held for handoff.".into());
            };
            if let Some(held) = core.hand_over_held(&registration, &delivery) {
                return held;
            }
            injector.inject_native(
                &registration,
                &DeliveryRoute::of(&delivery).require_native(),
                &text,
                &admit,
            )
        })
        .await
        .unwrap_or_else(|_| {
            InjectOutcome::InDoubt(
                "Native spawn hand-over stopped unexpectedly; it will not be replayed.".into(),
            )
        })
    }

    pub(crate) async fn deliver_native_continuation(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
    ) -> InjectOutcome {
        let Some(account) = self.native_continuation_account() else {
            return InjectOutcome::Refused("Sign in to continue this session from mobile.".into());
        };
        let Some(canonical) = self.native_continuation_registration(registration) else {
            return InjectOutcome::Refused(
                "Native mobile continuation was disabled or its session changed.".into(),
            );
        };
        let Some((_, owner)) = self.verified_owner(&canonical).await else {
            return InjectOutcome::Waiting("Waiting to verify the signed-in machine owner.".into());
        };
        let authority = match self
            .native_input_authority_checked(registration, delivery)
            .await
        {
            Ok(authority) => authority,
            Err(failure) => return failure.outcome(),
        };
        if !self.native_account_current(&account)
            || self.native_continuation_registration(registration).as_ref() != Some(&canonical)
        {
            return InjectOutcome::Refused(
                "The native message no longer belongs to the verified owner and session.".into(),
            );
        }
        // The delivered marker is only a lookup hint. Cloud must attest the
        // exact stored message, recipient agent, session and current person.
        // A failed or slow lookup uses the ordinary native turn.
        let voice_started_at = std::time::Instant::now();
        let voice_fast_until = if canonical.target.kind == SessionKind::Codex {
            match (
                delivery.cloud_voice_request_id.as_deref(),
                delivery.sender_id.as_deref(),
            ) {
                (Some(request_id), Some(sender_agent_id)) => {
                    let credential = self
                        .store
                        .read(|store| store.credential_for_agent_id(&registration.agent_id));
                    match credential {
                        Some((registered, recipient_token))
                            if registered.agent_id == registration.agent_id
                                && registered.base_url == registration.base_url
                                && registered.target == canonical.target =>
                        {
                            crate::relay::codex::voice::lookup(
                                &account,
                                &recipient_token,
                                &crate::relay::codex::voice::Binding {
                                    workspace_id: &account.workspace_id,
                                    sender_agent_id,
                                    recipient_agent_id: &registered.agent_id,
                                    recipient_session_id: &canonical.target.id,
                                    message_id: &delivery.message_id,
                                    request_id,
                                },
                            )
                            .await
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        let voice_fast_until = voice_fast_until.map(|cloud_deadline| {
            cloud_deadline.min(voice_started_at + std::time::Duration::from_secs(5))
        });
        let injector = self.plugins.injector.clone();
        let pinned = self.native_settlement_reservation(registration, &delivery.id);
        if let Some(saved) = &pinned {
            if !saved.ready_to_submit
                || saved.session_id != canonical.target.id
                || saved.message_id != delivery.message_id
                || !injector.native_turn_receipts(&canonical)
            {
                return InjectOutcome::Waiting(
                    "The pinned native settlement is unresolved.".into(),
                );
            }
        }
        let settlement = if injector.native_turn_receipts(&canonical) {
            let credential = self
                .store
                .read(|store| store.credential_for_agent_id(&registration.agent_id));
            let Some((registered, token)) = credential else {
                return InjectOutcome::Waiting("Waiting for the recipient credential.".into());
            };
            if registered.base_url != registration.base_url || registered.target != canonical.target
            {
                return InjectOutcome::Waiting("The recipient binding changed.".into());
            }
            let discovery = async {
                let http = crate::relay::sdk_gaps::http(&registered.base_url, &token)?;
                crate::relay::sdk_gaps::supports_delivery_settlement(&http).await
            }
            .await;
            let scope = self.relaycast_registration_scope(&registered, &token);
            self.observe_relaycast_result(&scope, &discovery);
            match discovery {
                Ok(false) if pinned.is_some() => {
                    return InjectOutcome::Waiting(
                        "Waiting for the pinned native settlement capability.".into(),
                    )
                }
                Ok(supported) => supported,
                Err(_) => {
                    return InjectOutcome::Waiting(
                        "Waiting to discover native settlement support.".into(),
                    )
                }
            }
        } else {
            false
        };
        let recipient_id = registration.agent_id.clone();
        let base_url = registration.base_url.clone();
        let delivery = delivery.clone();
        let Some(core) = self.arc() else {
            return InjectOutcome::Refused("Native continuation is stopping.".into());
        };
        let engagement = (
            account.clone(),
            canonical.clone(),
            owner,
            delivery.message_id.clone(),
        );
        let outcome = tokio::task::spawn_blocking(move || {
            if let Err(failure) = authority.check(&core, &authority.recipient) {
                return failure.outcome();
            }
            if !core.native_account_current(&account)
                || core.native_continuation_registration(&canonical).as_ref() != Some(&canonical)
                || !core.native_managed_binding_current(&canonical)
            {
                return InjectOutcome::Refused(
                    "Native continuation authority changed before submission.".into(),
                );
            }
            // The organization's hand-over gate, right before submission.
            let Ok(_permit) = core.incumbent_admission(&canonical) else {
                return InjectOutcome::Waiting("Registration held for handoff.".into());
            };
            if let Some(waiting) = core.hand_over_held(&canonical, &delivery) {
                return waiting;
            }
            // Adapter revalidates its pinned runtime and durable receipt. It
            // must never fall back to a different route or peer submission.
            let route = DeliveryRoute::of(&delivery)
                .require_native()
                .voice_fast_until(voice_fast_until);
            let admit = crate::relay::inject::CheckedAdmission(|| {
                authority
                    .check(&core, &authority.recipient)
                    .map_err(|failure| failure.outcome())?;
                if !core.native_managed_binding_current(&canonical)
                    || !core.native_account_current(&account)
                    || core.native_continuation_registration(&canonical).as_ref()
                        != Some(&canonical)
                {
                    return Err(InjectOutcome::Refused(
                        "Native continuation authority changed.".into(),
                    ));
                }
                Ok(())
            });
            if !settlement {
                return injector.inject_native(&canonical, &route, &text, &admit);
            }
            let reservation = crate::relay::store::PendingNativeSettlement {
                delivery_id: delivery.id.clone(),
                recipient_id,
                base_url,
                session_id: canonical.target.id.clone(),
                message_id: delivery.message_id.clone(),
                confirmed: false,
                ready_to_submit: false,
                acceptance: None,
            };
            if !matches!(
                core.store
                    .update(|store| store.record_native_settlement(reservation.clone())),
                Ok(true)
            ) {
                return InjectOutcome::Waiting(
                    "Waiting to save the native settlement mode.".into(),
                );
            }
            let saved = std::sync::atomic::AtomicBool::new(false);
            // Exact native input for an optional later helper read. Keeping
            // text is not consumption; a cache failure leaves Read unknown.
            let read_ref =
                crate::relay::message_pointer::DeliveredTexts::under(&core.config.app_data_dir)
                    .keep(
                        &canonical.target.key(),
                        &delivery.message_id,
                        &text,
                        crate::relay::state::now_ms(),
                    )
                    .ok();
            let accepted = |receipt: crate::relay::codex::TurnReceipt| {
                if receipt.thread_id != canonical.target.id
                    || receipt.client_message_id != delivery.message_id
                    || receipt.turn_id.is_empty()
                {
                    return;
                }
                let mut attempt = reservation.clone();
                attempt.acceptance = Some(crate::relay::sdk_gaps::NativeDeliveryAcceptance {
                    message_id: receipt.client_message_id,
                    evidence_id: crate::relay::store::random_uuid(),
                    adapter: "codex".into(),
                    session_id: receipt.thread_id,
                    turn_id: Some(receipt.turn_id),
                    source_at: None,
                    source_authority: None,
                    observed_at: chrono::Utc::now()
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                });
                let binding = read_ref.clone().and_then(|message_ref| {
                    crate::relay::native_consumption::ReadBinding::from_acceptance(
                        &attempt,
                        &account,
                        message_ref,
                        &text,
                    )
                });
                if matches!(
                    core.store.remember(|store| {
                        if !store.record_native_settlement(attempt) {
                            return false;
                        }
                        if let Some(binding) = binding {
                            store.bind_native_read(binding);
                        }
                        true
                    }),
                    Ok(true)
                ) {
                    saved.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            };
            let outcome =
                injector.inject_native_with_receipt(&canonical, &route, &text, &admit, &accepted);
            if !saved.load(std::sync::atomic::Ordering::Relaxed)
                && matches!(
                    &outcome,
                    InjectOutcome::Retry(_) | InjectOutcome::Waiting(_)
                )
                && core
                    .store
                    .remember(|store| {
                        if let Some(pending) = store.pending_native_settlements.as_mut() {
                            if let Some(attempt) =
                                pending.iter_mut().find(|attempt| **attempt == reservation)
                            {
                                attempt.ready_to_submit = true;
                            }
                        }
                    })
                    .is_err()
            {
                return InjectOutcome::Waiting(
                    "Waiting to save the unsubmitted native reservation.".into(),
                );
            }
            if matches!(&outcome, InjectOutcome::Refused(_))
                && !saved.load(std::sync::atomic::Ordering::Relaxed)
                && !core.remove_unsubmitted_native_reservation(&reservation)
            {
                let _ = core.store.remember(|store| {
                    if let Some(pending) = store.pending_native_settlements.as_mut() {
                        if let Some(attempt) =
                            pending.iter_mut().find(|attempt| **attempt == reservation)
                        {
                            attempt.ready_to_submit = true;
                        }
                    }
                });
                return InjectOutcome::Waiting("Waiting to save the native refusal.".into());
            }
            if outcome == InjectOutcome::Delivered
                && !saved.load(std::sync::atomic::Ordering::Relaxed)
            {
                return InjectOutcome::InDoubt(
                    "Codex did not provide a durable exact-turn receipt.".into(),
                );
            }
            outcome
        })
        .await
        .unwrap_or_else(|_| {
            InjectOutcome::InDoubt(
                "Native delivery stopped unexpectedly; it will not be replayed.".into(),
            )
        });
        if outcome == InjectOutcome::Delivered {
            self.engage_codex_mobile(engagement.0, engagement.1, engagement.2, engagement.3);
        }
        outcome
    }

    /// A transient owner lookup must not silently downgrade an opted-in
    /// owner's message to peer text. A proven different sender stays a peer.
    pub(crate) async fn native_continuation_peer_guard(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<InjectOutcome> {
        if !direct_from(delivery, delivery.sender_id.as_deref())
            || !self.native_continuation_route(registration, delivery).await
        {
            return None;
        }
        let canonical = self.native_continuation_registration(registration)?;
        match self.verified_owner(&canonical).await {
            None => Some(InjectOutcome::Waiting(
                "Waiting to verify the signed-in machine owner.".into(),
            )),
            Some((_, owner)) if direct_from(delivery, Some(&owner)) => {
                Some(InjectOutcome::Waiting(
                    "Native session verification changed; waiting to retry the original message."
                        .into(),
                ))
            }
            Some(_) => None,
        }
    }

    pub(crate) fn native_continuation_setting_changed(&self) {
        self.withdraw_codex_mobile();
        self.delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .native_continuation_capabilities
            .invalidate();
        let registrations = self.store.read(|store| store.registrations.clone());
        for registration in registrations.iter().filter(|r| eligible(r)) {
            self.mobile_handoff_changed(registration);
        }
    }
}

#[cfg(test)]
mod tests;
