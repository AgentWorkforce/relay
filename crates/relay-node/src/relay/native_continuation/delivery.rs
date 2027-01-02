//! Delivering native owner input and managed-spawn hand-overs, including
//! optional voice fast-path lookup and durable Codex turn settlement.

use super::active_managed_spawn;
use crate::relay::cloud_session::CloudAccount;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::inject::{
    CheckedAdmission, DeliveryRoute, InjectOutcome, Injector, NativeAdmission,
};
use crate::relay::store::{PendingNativeSettlement, Registration, SessionKind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn native_submission_allowed(
    core: &Core,
    account: &CloudAccount,
    canonical: &Registration,
) -> bool {
    core.native_account_current(account)
        && core.native_continuation_registration(canonical).as_ref() == Some(canonical)
        && core.native_managed_binding_current(canonical)
}

fn check_pinned_settlement(
    pinned: Option<&PendingNativeSettlement>,
    canonical: &Registration,
    delivery: &Delivery,
    injector: &Arc<dyn Injector>,
) -> Result<(), InjectOutcome> {
    let Some(saved) = pinned else {
        return Ok(());
    };
    if !saved.ready_to_submit
        || saved.session_id != canonical.target.id
        || saved.message_id != delivery.message_id
        || !injector.native_turn_receipts(canonical)
    {
        return Err(InjectOutcome::Waiting(
            "The pinned native settlement is unresolved.".into(),
        ));
    }
    Ok(())
}

fn mark_reservation_ready(core: &Core, reservation: &PendingNativeSettlement) -> bool {
    core.store
        .remember(|store| {
            if let Some(pending) = store.pending_native_settlements.as_mut() {
                if let Some(attempt) = pending.iter_mut().find(|attempt| **attempt == *reservation)
                {
                    attempt.ready_to_submit = true;
                }
            }
        })
        .is_ok()
}

fn record_turn_acceptance(
    core: &Core,
    account: &CloudAccount,
    canonical: &Registration,
    reservation: &PendingNativeSettlement,
    read_ref: Option<&str>,
    text: &str,
    receipt: crate::relay::codex::TurnReceipt,
) -> bool {
    if receipt.thread_id != canonical.target.id
        || receipt.client_message_id != reservation.message_id
        || receipt.turn_id.is_empty()
    {
        return false;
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
        observed_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    });
    let binding = read_ref.and_then(|message_ref| {
        crate::relay::native_consumption::ReadBinding::from_acceptance(
            &attempt,
            account,
            message_ref.to_string(),
            text,
        )
    });
    matches!(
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
    )
}

fn finalize_settled_outcome(
    core: &Core,
    reservation: &PendingNativeSettlement,
    saved: bool,
    outcome: InjectOutcome,
) -> InjectOutcome {
    if !saved
        && matches!(
            &outcome,
            InjectOutcome::Retry(_) | InjectOutcome::Waiting(_)
        )
        && !mark_reservation_ready(core, reservation)
    {
        return InjectOutcome::Waiting(
            "Waiting to save the unsubmitted native reservation.".into(),
        );
    }
    if matches!(&outcome, InjectOutcome::Refused(_))
        && !saved
        && !core.remove_unsubmitted_native_reservation(reservation)
    {
        let _ = mark_reservation_ready(core, reservation);
        return InjectOutcome::Waiting("Waiting to save the native refusal.".into());
    }
    if outcome == InjectOutcome::Delivered && !saved {
        return InjectOutcome::InDoubt(
            "Codex did not provide a durable exact-turn receipt.".into(),
        );
    }
    outcome
}

struct SettledSubmission<'a> {
    core: &'a Core,
    injector: &'a Arc<dyn Injector>,
    account: &'a CloudAccount,
    canonical: &'a Registration,
    delivery: &'a Delivery,
    recipient_id: String,
    base_url: String,
    route: &'a DeliveryRoute<'a>,
    text: &'a str,
}

fn submit_settled_native(
    submission: SettledSubmission<'_>,
    admit: &(dyn NativeAdmission + Send + Sync),
) -> InjectOutcome {
    let SettledSubmission {
        core,
        injector,
        account,
        canonical,
        delivery,
        recipient_id,
        base_url,
        route,
        text,
    } = submission;
    let reservation = PendingNativeSettlement {
        delivery_id: delivery.id.clone(),
        recipient_id,
        base_url,
        session_id: canonical.target.id.clone(),
        message_id: delivery.message_id.clone(),
        confirmed: false,
        rejected: false,
        ready_to_submit: false,
        acceptance: None,
    };
    if !matches!(
        core.store
            .update(|store| store.record_native_settlement(reservation.clone())),
        Ok(true)
    ) {
        return InjectOutcome::Waiting("Waiting to save the native settlement mode.".into());
    }
    let saved = AtomicBool::new(false);
    // Exact native input for an optional later helper read. Keeping
    // text is not consumption; a cache failure leaves Read unknown.
    let read_ref = crate::relay::message_pointer::DeliveredTexts::under(&core.config.app_data_dir)
        .keep(
            &canonical.target.key(),
            &delivery.message_id,
            text,
            crate::relay::state::now_ms(),
        )
        .ok();
    let accepted = |receipt: crate::relay::codex::TurnReceipt| {
        if record_turn_acceptance(
            core,
            account,
            canonical,
            &reservation,
            read_ref.as_deref(),
            text,
            receipt,
        ) {
            saved.store(true, Ordering::Relaxed);
        }
    };
    let outcome = injector.inject_native_with_receipt(canonical, route, text, admit, &accepted);
    finalize_settled_outcome(core, &reservation, saved.load(Ordering::Relaxed), outcome)
}

impl Core {
    async fn voice_fast_deadline(
        &self,
        account: &CloudAccount,
        registration: &Registration,
        canonical: &Registration,
        delivery: &Delivery,
    ) -> Option<Instant> {
        if canonical.target.kind != SessionKind::Codex {
            return None;
        }
        let (Some(request_id), Some(sender_agent_id)) = (
            delivery.cloud_voice_request_id.as_deref(),
            delivery.sender_id.as_deref(),
        ) else {
            return None;
        };
        let voice_started_at = Instant::now();
        let (registered, recipient_token) = self
            .store
            .read(|store| store.credential_for_agent_id(&registration.agent_id))?;
        if registered.agent_id != registration.agent_id
            || registered.base_url != registration.base_url
            || registered.target != canonical.target
        {
            return None;
        }
        let cloud_deadline = crate::relay::codex::voice::lookup(
            account,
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
        .await?;
        Some(cloud_deadline.min(voice_started_at + Duration::from_secs(5)))
    }

    async fn resolve_native_settlement(
        &self,
        registration: &Registration,
        canonical: &Registration,
        delivery: &Delivery,
        injector: &Arc<dyn Injector>,
    ) -> Result<bool, InjectOutcome> {
        let pinned = self.native_settlement_reservation(registration, &delivery.id);
        check_pinned_settlement(pinned.as_ref(), canonical, delivery, injector)?;
        if !injector.native_turn_receipts(canonical) {
            return Ok(false);
        }
        let credential = self
            .store
            .read(|store| store.credential_for_agent_id(&registration.agent_id));
        let Some((registered, token)) = credential else {
            return Err(InjectOutcome::Waiting(
                "Waiting for the recipient credential.".into(),
            ));
        };
        if registered.base_url != registration.base_url || registered.target != canonical.target {
            return Err(InjectOutcome::Waiting(
                "The recipient binding changed.".into(),
            ));
        }
        let discovery = async {
            let http = crate::relay::sdk_gaps::http(&registered.base_url, &token)?;
            crate::relay::sdk_gaps::supports_delivery_settlement(&http).await
        }
        .await;
        let scope = self.relaycast_registration_scope(&registered, &token);
        self.observe_relaycast_result(&scope, &discovery);
        match discovery {
            Ok(false) if pinned.is_some() => Err(InjectOutcome::Waiting(
                "Waiting for the pinned native settlement capability.".into(),
            )),
            Ok(supported) => Ok(supported),
            Err(_) => Err(InjectOutcome::Waiting(
                "Waiting to discover native settlement support.".into(),
            )),
        }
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
            let admit = CheckedAdmission(|| {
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
            if let Err(outcome) = NativeAdmission::check(&admit) {
                return outcome;
            }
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
        let voice_fast_until = self
            .voice_fast_deadline(&account, registration, &canonical, delivery)
            .await;
        let injector = self.plugins.injector.clone();
        let settlement = match self
            .resolve_native_settlement(registration, &canonical, delivery, &injector)
            .await
        {
            Ok(settlement) => settlement,
            Err(outcome) => return outcome,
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
            if !native_submission_allowed(&core, &account, &canonical) {
                return InjectOutcome::Refused(
                    "Native continuation authority changed before submission.".into(),
                );
            }
            // The organization's hand-over gate, right before submission.
            if let Some(waiting) = core.hand_over_held(&canonical, &delivery) {
                return waiting;
            }
            // Adapter revalidates its pinned runtime and durable receipt. It
            // must never fall back to a different route or peer submission.
            let route = DeliveryRoute::of(&delivery)
                .require_native()
                .voice_fast_until(voice_fast_until);
            let admit = CheckedAdmission(|| {
                authority
                    .check(&core, &authority.recipient)
                    .map_err(|failure| failure.outcome())?;
                if !native_submission_allowed(&core, &account, &canonical) {
                    return Err(InjectOutcome::Refused(
                        "Native continuation authority changed.".into(),
                    ));
                }
                Ok(())
            });
            if !settlement {
                return injector.inject_native(&canonical, &route, &text, &admit);
            }
            submit_settled_native(
                SettledSubmission {
                    core: &core,
                    injector: &injector,
                    account: &account,
                    canonical: &canonical,
                    delivery: &delivery,
                    recipient_id,
                    base_url,
                    route: &route,
                    text: &text,
                },
                &admit,
            )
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
}
