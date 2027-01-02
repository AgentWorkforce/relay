//! Handing formatted delivery text over to a session route.

use super::super::policy::{without_leader_line, Delivery, MessageRef};
use super::InputSource;
use crate::relay::daemon::Core;
use crate::relay::inject::{CheckedAdmission, DeliveryRoute, InjectOutcome};
use crate::relay::owner_input::Authority;
use crate::relay::store::{Registration, SessionKind};
use std::sync::Arc;

/// What a hand-over refused for a lapsed owner delegate verdict reports:
/// handed over when the session already holds the message from an earlier
/// pass, so nothing new goes in and the provider keeps it; else waiting.
fn owner_delegate_lapsed_outcome(already_held: bool) -> InjectOutcome {
    match already_held {
        true => InjectOutcome::Accepted(
            "The session already holds this message; the owner delegate verdict lapsed, \
             so nothing new goes in."
                .into(),
        ),
        false => {
            InjectOutcome::Waiting("The owner delegate verdict lapsed; verifying it again.".into())
        }
    }
}

fn owner_spawn_fallback_outcome(supported: bool, active_spawn: bool) -> InjectOutcome {
    if supported && active_spawn {
        InjectOutcome::Waiting("Waiting for the spawned session's native owner route.".into())
    } else {
        InjectOutcome::Refused("Native owner input is unsupported for this session.".into())
    }
}

fn execute_registered_delivery(
    core: Arc<Core>,
    registered: Registration,
    held: Registration,
    routed: Delivery,
    text: String,
    source: InputSource,
    authority: Option<Authority>,
) -> InjectOutcome {
    let injector = core.plugins.injector.clone();
    let spawner = core.plugins.spawner.clone();
    if let Some(authority) = &authority {
        if let Err(failure) = authority.check(&core, &held) {
            return failure.outcome();
        }
    }
    // The hand-over gate, on the thread that hands it over: a hold
    // that began while this waited for a blocking thread holds it.
    if let Some(waiting) = core.hand_over_held(&held, &routed) {
        return waiting;
    }
    // A teammate's turn that lost its plugin between classification
    // and delivery goes the peer way, as its text already says.
    let native = matches!(
        source,
        InputSource::Owner | InputSource::Requester | InputSource::Leader
    );
    let route = if source == InputSource::Owner {
        DeliveryRoute::of(&routed).require_native()
    } else {
        DeliveryRoute::of(&routed).native(native)
    };
    let admit = CheckedAdmission(|| {
        if let Some(waiting) = core.hand_over_held(&held, &routed) {
            return Err(waiting);
        }
        // MCP preflight can outlive a delegate verdict as well as a hold.
        if source == InputSource::Peer && core.owner_delegate_lapsed(&routed.id, &text) {
            return Err(owner_delegate_lapsed_outcome(
                core.peer_handoff_selected(&routed)
                    || injector.codex_recorded(&held.target, &MessageRef::of(&routed.message_id)),
            ));
        }
        if let Some(authority) = &authority {
            authority
                .check(&core, &held)
                .map_err(|failure| failure.outcome())?;
        }
        Ok(())
    });
    let outcome = if authority.is_some() || registered.target.kind == SessionKind::T3 {
        spawner.deliver_registered_checked(&*injector, &registered, &route, &text, &admit)
    } else {
        // Existing peer spawn routes need no native-owner capability. T3
        // carries the guard through its slow MCP preflight; owner routes
        // retain the guarded native path they already required.
        if let Err(outcome) = crate::relay::inject::NativeAdmission::check(&admit) {
            return outcome;
        }
        spawner.deliver_registered(&*injector, &registered, &route, &text)
    };
    core.record_devin_offer(&held, &routed, &text, &outcome);
    outcome
}

impl Core {
    pub(crate) async fn deliver_session_text(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
        source: InputSource,
    ) -> InjectOutcome {
        let blocked = self.delivery_block_reason(registration, delivery, source);
        if let Some(reservation) = self.native_settlement_reservation(registration, &delivery.id) {
            return self
                .deliver_reserved_native(registration, delivery, text, source, blocked, reservation)
                .await;
        }
        if let Some(outcome) = self
            .observe_devin_native_receipt(registration, delivery, source, blocked.is_some())
            .await
        {
            return outcome;
        }
        let mobile_claimed = match self
            .observe_prior_delivery(registration, delivery, &text, source, blocked)
            .await
        {
            Ok(claimed) => claimed,
            Err(outcome) => return outcome,
        };
        if let Some(outcome) = self.mobile_claim_waiting(registration, source, mobile_claimed) {
            return outcome;
        }
        if let Some(outcome) = self
            .try_managed_headless_owner(registration, delivery, &text, source)
            .await
        {
            return outcome;
        }
        // Existing receipts above are observations, not new submissions.
        // Only a fresh hand-over needs a current sender verdict.
        let authority = match self
            .prepare_delivery_authority(registration, delivery, source)
            .await
        {
            Ok(authority) => authority,
            Err(outcome) => return outcome,
        };
        if let Some(outcome) = self
            .try_special_delivery_route(registration, delivery, &text, source)
            .await
        {
            return outcome;
        }
        self.deliver_via_registered_route(registration, delivery, text, source, authority)
            .await
    }

    async fn prepare_delivery_authority(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        source: InputSource,
    ) -> Result<Option<Authority>, InjectOutcome> {
        if self.native_input_retired(registration, delivery) {
            return Err(InjectOutcome::Refused(
                "This native delivery or recipient has been retired.".into(),
            ));
        }
        if source != InputSource::Owner {
            return Ok(None);
        }
        if let Some(outcome) = self.native_fence_outcome(registration, delivery) {
            return Err(outcome);
        }
        let authority = self
            .native_input_authority_checked(registration, delivery)
            .await
            .map_err(|failure| failure.outcome())?;
        if !self.pin_native_input(registration, delivery) {
            return Err(self.native_pin_failed_outcome());
        }
        Ok(Some(authority))
    }

    fn native_pin_failed_outcome(&self) -> InjectOutcome {
        let full = self.store.read(|store| {
            store
                .owner_input_intents
                .as_ref()
                .is_some_and(|pins| pins.len() >= crate::relay::store::REMEMBERED_DELIVERIES)
        });
        if full {
            InjectOutcome::Refused(
                "The unresolved native input journal is full; no peer fallback is permitted."
                    .into(),
            )
        } else {
            InjectOutcome::Waiting("Waiting to save the exact native input binding.".into())
        }
    }

    async fn try_special_delivery_route(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        source: InputSource,
    ) -> Option<InjectOutcome> {
        if source.mobile_turn() && self.mobile_handoff_enabled(registration) {
            // A teammate's turn shows the same pointer a peer message does;
            // the person's own message is theirs, and shows whole.
            let text = if source == InputSource::Owner {
                text.to_string()
            } else {
                self.native_turn_text(registration, delivery, text.to_string())
                    .await
            };
            return Some(
                self.deliver_mobile_turn(
                    registration,
                    delivery,
                    &text,
                    source == InputSource::Owner,
                )
                .await,
            );
        }
        if source != InputSource::Owner {
            return None;
        }
        if crate::relay::native_continuation::active_managed_spawn(registration) {
            return Some(
                self.deliver_managed_spawn_owner(registration, delivery, text.to_string())
                    .await,
            );
        }
        if crate::relay::native_continuation::eligible(registration) {
            return Some(
                self.deliver_native_continuation(registration, delivery, text.to_string())
                    .await,
            );
        }
        let active_spawn = registration
            .spawn
            .as_ref()
            .is_some_and(|spawn| spawn.taken_over_at.is_none());
        if active_spawn && self.plugins.spawner.native_input(&registration.target) {
            return None;
        }
        Some(owner_spawn_fallback_outcome(
            self.plugins
                .spawner
                .owner_native_supported(&registration.target),
            active_spawn,
        ))
    }

    async fn deliver_via_registered_route(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
        source: InputSource,
        authority: Option<Authority>,
    ) -> InjectOutcome {
        // The provider already owns an accepted peer inbox handoff. A later
        // native route cannot reclassify it or block its completion check.
        let accepted_peer_handoff = registration.target.kind == SessionKind::Codex
            && registration.spawn.is_none()
            && self.peer_handoff_selected(delivery);
        if matches!(source, InputSource::Peer | InputSource::Leader) && !accepted_peer_handoff {
            if let Some(outcome) = self
                .native_continuation_peer_guard(registration, delivery)
                .await
            {
                return outcome;
            }
        }
        let Some(registered) = self.store.read(|store| {
            crate::relay::copilot::delivery_registration(store, registration)
                .and_then(|r| crate::relay::antigravity::delivery_registration(store, &r))
        }) else {
            return InjectOutcome::InDoubt(
                "The Copilot registration changed before delivery.".into(),
            );
        };
        let Some(core) = self.arc() else {
            return InjectOutcome::Waiting("Agent Relay is stopping.".into());
        };
        let routed = delivery.clone();
        let held = registration.clone();
        // A leader's turn that lost its plugin goes the peer way, so its
        // text drops the leader framing that only a native turn carries.
        let text = match source {
            InputSource::Teammate => without_leader_line(&text),
            _ => text,
        };
        let text = if held.target.kind == SessionKind::T3 {
            match self.t3_ui_delivery_text(&held, &routed, text).await {
                Ok(text) => text,
                Err(outcome) => return outcome,
            }
        } else {
            text
        };
        tokio::task::spawn_blocking(move || {
            execute_registered_delivery(core, registered, held, routed, text, source, authority)
        })
        .await
        .unwrap_or_else(|_| InjectOutcome::InDoubt("the injection stopped unexpectedly".into()))
    }

    /// The pointer a native turn shows for relayed `text`, with the text
    /// kept for `read` (`Injector::native_pointer`), else `text`.
    pub(super) async fn native_turn_text(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
    ) -> String {
        let injector = self.plugins.injector.clone();
        let (target, id) = (registration.target.clone(), delivery.message_id.clone());
        let whole = text.clone();
        tokio::task::spawn_blocking(move || injector.native_pointer(&target, &id, &whole))
            .await
            .ok()
            .flatten()
            .unwrap_or(text)
    }
}
