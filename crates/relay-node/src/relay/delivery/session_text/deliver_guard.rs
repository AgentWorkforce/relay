//! Pre-send blocks, reserved native continuations, and prior-delivery observations.

use super::super::policy::Delivery;
use super::{InputSource, HELD_SINCE};
use crate::relay::daemon::Core;
use crate::relay::inject::InjectOutcome;
use crate::relay::store::{PendingNativeSettlement, Registration, SessionKind};

impl Core {
    pub(super) fn delivery_block_reason(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        source: InputSource,
    ) -> Option<InjectOutcome> {
        if let Some(reason) =
            super::super::policy::sent_before_clear(registration.cleared, delivery)
        {
            return Some(InjectOutcome::Refused(reason));
        }
        if self.organization_now_holds(registration, delivery) {
            return Some(InjectOutcome::Waiting(HELD_SINCE.into()));
        }
        match source {
            InputSource::OwnerWaiting => Some(InjectOutcome::Waiting(
                "Waiting to verify native input authority.".into(),
            )),
            InputSource::OwnerRefused(reason) => Some(InjectOutcome::Refused(reason.into())),
            _ => None,
        }
    }

    pub(super) async fn deliver_reserved_native(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
        source: InputSource,
        blocked: Option<InjectOutcome>,
        reservation: PendingNativeSettlement,
    ) -> InjectOutcome {
        if !reservation.ready_to_submit {
            return InjectOutcome::Waiting("Waiting for the native turn receipt.".into());
        }
        let opted_out = !self
            .store
            .read(|store| store.mobile_native_continuation_on());
        if opted_out || matches!(blocked, Some(InjectOutcome::Refused(_))) {
            return self.cancel_reserved_native(&reservation, blocked);
        }
        if let Some(outcome) = blocked {
            return outcome;
        }
        if source != InputSource::Owner {
            return InjectOutcome::Waiting("Waiting for the pinned native owner route.".into());
        }
        self.deliver_native_continuation(registration, delivery, text)
            .await
    }

    fn cancel_reserved_native(
        &self,
        reservation: &PendingNativeSettlement,
        blocked: Option<InjectOutcome>,
    ) -> InjectOutcome {
        if !self.remove_unsubmitted_native_reservation(reservation) {
            return InjectOutcome::Waiting("Waiting to save the native cancellation.".into());
        }
        match blocked {
            Some(outcome @ InjectOutcome::Refused(_)) => outcome,
            _ => InjectOutcome::Refused(
                "Native continuation was turned off before submission.".into(),
            ),
        }
    }

    pub(super) async fn observe_devin_native_receipt(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        source: InputSource,
        is_blocked: bool,
    ) -> Option<InjectOutcome> {
        let active_spawn = registration
            .spawn
            .as_ref()
            .is_some_and(|spawn| spawn.taken_over_at.is_none());
        if registration.target.kind != SessionKind::Devin
            || !active_spawn
            || (source != InputSource::Owner && !is_blocked)
        {
            return None;
        }
        let spawner = self.plugins.spawner.clone();
        let (target, message_id) = (registration.target.clone(), delivery.message_id.clone());
        tokio::task::spawn_blocking(move || spawner.observe_native_receipt(&target, &message_id))
            .await
            .ok()
            .flatten()
    }

    #[cfg(unix)]
    async fn observe_managed_claim(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        source: InputSource,
    ) -> Result<bool, InjectOutcome> {
        let peer_like = !matches!(
            source,
            InputSource::Owner | InputSource::OwnerWaiting | InputSource::OwnerRefused(_)
        );
        match self
            .observe_managed_headless(registration, delivery, text, peer_like)
            .await
        {
            crate::relay::managed_native::Observation::Outcome(outcome) => Err(outcome),
            crate::relay::managed_native::Observation::MobileClaimed => Ok(true),
            crate::relay::managed_native::Observation::Absent => Ok(false),
        }
    }

    #[cfg(not(unix))]
    async fn observe_managed_claim(
        &self,
        _registration: &Registration,
        _delivery: &Delivery,
        _text: &str,
        _source: InputSource,
    ) -> Result<bool, InjectOutcome> {
        Ok(false)
    }

    pub(super) async fn observe_prior_delivery(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        source: InputSource,
        blocked: Option<InjectOutcome>,
    ) -> Result<bool, InjectOutcome> {
        let mobile_claimed = self
            .observe_managed_claim(registration, delivery, text, source)
            .await?;
        if let Some(reason) = blocked {
            let revoke = matches!(reason, InjectOutcome::Refused(_));
            return Err(self
                .observe_mobile_delivery(registration, delivery, revoke)
                .unwrap_or(reason));
        }
        if let Some(outcome) = self
            .previous_mobile_delivery(registration, delivery, source.mobile_turn())
            .await
        {
            // Its pointer is already queued; keeping the text again on each
            // retry keeps `read` working however long the turn waits.
            if source == InputSource::Teammate && matches!(outcome, InjectOutcome::Waiting(_)) {
                let _ = self
                    .native_turn_text(registration, delivery, text.to_string())
                    .await;
            }
            return Err(outcome);
        }
        Ok(mobile_claimed)
    }

    pub(super) fn mobile_claim_waiting(
        &self,
        registration: &Registration,
        source: InputSource,
        mobile_claimed: bool,
    ) -> Option<InjectOutcome> {
        (mobile_claimed
            && (source != InputSource::Owner || !self.mobile_handoff_enabled(registration)))
        .then(|| InjectOutcome::Waiting("Waiting for the pinned Claude mobile route.".into()))
    }

    #[cfg(unix)]
    pub(super) async fn try_managed_headless_owner(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        source: InputSource,
    ) -> Option<InjectOutcome> {
        if source != InputSource::Owner {
            return None;
        }
        self.deliver_managed_headless(registration, delivery, text)
            .await
    }

    #[cfg(not(unix))]
    pub(super) async fn try_managed_headless_owner(
        &self,
        _registration: &Registration,
        _delivery: &Delivery,
        _text: &str,
        _source: InputSource,
    ) -> Option<InjectOutcome> {
        None
    }
}
