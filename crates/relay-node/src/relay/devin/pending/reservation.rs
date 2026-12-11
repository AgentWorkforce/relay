//! A reservation belongs to the Core that offered it, never to shared bytes.
use super::*;
use std::io;
#[derive(Clone)]
pub(super) enum Origin {
    Staged(inbox::StagedOrigin),
    Reserving,
    Claimed(inbox::Receipt),
    UnverifiedClaim(inbox::Receipt),
    Deferring,
    Committing,
}
impl Origin {
    pub(super) fn retained(&self, config: &DevinConfig, offer: &Offer) -> io::Result<bool> {
        let (stage, receipt) = match self {
            Self::Staged(stage) => (Some(stage), None),
            Self::Claimed(receipt) | Self::UnverifiedClaim(receipt) => (None, Some(receipt)),
            // Completion changes revision, so an older prune snapshot cannot
            // discard a reservation while its journal I/O is in progress.
            Self::Reserving | Self::Deferring | Self::Committing => return Ok(true),
        };
        inbox::retained_exact(
            config,
            &offer.registration.target.id,
            &offer.message.message_id,
            &offer.message.text,
            stage,
            receipt,
        )
    }
    pub(super) fn pending(&self, config: &DevinConfig, offer: &Offer) -> bool {
        matches!(self, Self::Staged(_)) && matches!(self.retained(config, offer), Ok(true))
    }
}
fn matches(
    offer: &Offer,
    registration: &Registration,
    delivery: &str,
    message: &str,
    text: &str,
) -> bool {
    offer.registration == *registration
        && offer.message.delivery_id == delivery
        && offer.message.message_id == message
        && offer.message.text == text
}
fn unavailable() -> io::Error {
    io::Error::other("Devin offer reservation changed")
}
impl Core {
    fn reserve_origin(
        &self,
        registration: &Registration,
        delivery: &str,
        message: &str,
        text: &str,
    ) -> Option<(u64, inbox::StagedOrigin)> {
        let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        let offers = &mut state.devin_offers;
        let index = offers
            .entries
            .iter()
            .position(|o| matches(o, registration, delivery, message, text))?;
        let Some(Origin::Staged(stage)) = offers.entries[index].origin.as_ref() else {
            return None;
        };
        let stage = stage.clone();
        let revision = offers.revision.checked_add(1)?;
        offers.revision = revision;
        offers.entries[index].revision = revision;
        offers.entries[index].origin = Some(Origin::Reserving);
        offers.entries[index].operation = Some(revision);
        Some((revision, stage))
    }
    pub(super) fn defer_origin(
        &self,
        registration: &Registration,
        delivery: &str,
        message: &str,
        text: &str,
        receipt: &inbox::Receipt,
    ) -> Option<u64> {
        let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        let offers = &mut state.devin_offers;
        let index = offers
            .entries
            .iter()
            .position(|o| matches(o, registration, delivery, message, text))?;
        if !matches!(offers.entries[index].origin.as_ref(), Some(Origin::Claimed(own)) if own == receipt)
        {
            return None;
        }
        let revision = offers.revision.checked_add(1)?;
        offers.revision = revision;
        offers.entries[index].revision = revision;
        offers.entries[index].origin = Some(Origin::Deferring);
        offers.entries[index].operation = Some(revision);
        Some(revision)
    }
    pub(super) fn finish_origin(&self, operation: u64, origin: Option<Origin>) -> bool {
        let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        let offers = &mut state.devin_offers;
        // Policy refreshes change the prune revision, not the identity of
        // the in-flight filesystem operation. Removed/replaced offers cannot
        // inherit this token, even when their text and delivery IDs match.
        let Some(index) = offers
            .entries
            .iter()
            .position(|o| o.operation == Some(operation))
        else {
            return false;
        };
        let Some(origin) = origin else {
            offers.entries.remove(index);
            return true;
        };
        let Some(revision) = offers.revision.checked_add(1) else {
            offers.entries.remove(index);
            return false;
        };
        offers.revision = revision;
        offers.entries[index].revision = revision;
        offers.entries[index].origin = Some(origin);
        true
    }
    /// Reserve only this Core's original source-known file object. The current
    /// full registration, both IDs and policy are checked after the journal wait.
    pub fn claim_devin_offer_if(
        &self,
        registration: &Registration,
        delivery: &str,
        message: &str,
        text: &str,
        consumer: &inbox::Consumer,
        mut admit: impl FnMut() -> bool,
    ) -> io::Result<Option<inbox::Claim>> {
        let Some((operation, stage)) = self.reserve_origin(registration, delivery, message, text)
        else {
            return Ok(None);
        };
        let config = self.devin_inbox_config();
        let result = inbox::claim_origin_if(
            &config,
            &registration.target.id,
            message,
            text,
            consumer,
            &stage,
            || self.devin_offer_allowed(registration, delivery, message, text) && admit(),
        );
        let origin = match &result {
            Ok(Some(claim)) => Some(Origin::Claimed(claim.receipt.clone())),
            Ok(None) => Some(Origin::Staged(stage)),
            Err(_) => match inbox::retained_exact(
                &config,
                &registration.target.id,
                message,
                text,
                Some(&stage),
                None,
            ) {
                // Keep provenance on operational uncertainty, but pending
                // reads and future claims require a fresh positive proof.
                Ok(true) | Err(_) => Some(Origin::Staged(stage)),
                Ok(false) => None,
            },
        };
        if !self.finish_origin(operation, origin) {
            return match result {
                Err(error) => Err(error),
                Ok(Some(claim)) => {
                    // No body/grant escaped. Never restage removed authority.
                    inbox::undelivered(&config, &claim.receipt)?;
                    Ok(None)
                }
                Ok(None) => Ok(None),
            };
        }
        result
    }
    fn revalidate_defer_origin(
        &self,
        registration: &Registration,
        delivery: &str,
        message: &str,
        text: &str,
        receipt: &inbox::Receipt,
    ) -> io::Result<()> {
        let suspended = self.delivery.lock().unwrap_or_else(PoisonError::into_inner).devin_offers.entries.iter()
            .find(|o| matches(o, registration, delivery, message, text)
                && matches!(o.origin.as_ref(), Some(Origin::UnverifiedClaim(own)) if own == receipt))
            .and_then(|o| o.operation);
        if let Some(operation) = suspended {
            if !inbox::confirm_unwritten_claim(&self.devin_inbox_config(), receipt, text)?
                || !self.finish_origin(operation, Some(Origin::Claimed(receipt.clone())))
            {
                return Err(unavailable());
            }
        }
        Ok(())
    }
    fn failed_defer_origin(
        &self,
        registration: &Registration,
        message: &str,
        text: &str,
        receipt: &inbox::Receipt,
        failure: &inbox::DeferralFailure,
    ) -> Option<Origin> {
        let config = self.devin_inbox_config();
        match &failure.phase {
            inbox::DeferralPhase::BeforeUnlink | inbox::DeferralPhase::FenceRestored => {
                match inbox::retained_exact(
                    &config,
                    &registration.target.id,
                    message,
                    text,
                    None,
                    Some(receipt),
                ) {
                    Ok(true) => Some(Origin::Claimed(receipt.clone())),
                    Err(_) => Some(Origin::UnverifiedClaim(receipt.clone())),
                    Ok(false) => None,
                }
            }
            inbox::DeferralPhase::FenceAwaitingSync => {
                Some(Origin::UnverifiedClaim(receipt.clone()))
            }
            inbox::DeferralPhase::VisibleUnknown(stage) => match inbox::retained_exact(
                &config,
                &registration.target.id,
                message,
                text,
                Some(stage),
                None,
            ) {
                // This is source identity, not a successful deferral result.
                // Every pending read/claim still needs a fresh positive proof.
                Ok(true) | Err(_) => Some(Origin::Staged(stage.clone())),
                Ok(false) => None,
            },
            inbox::DeferralPhase::Removed => None,
        }
    }
    /// Only this Core's exact reservation can renew its staged file identity.
    /// The authenticated caller must positively establish zero provider writes.
    pub fn defer_devin_offer(
        &self,
        registration: &Registration,
        delivery: &str,
        message: &str,
        text: &str,
        receipt: &inbox::Receipt,
    ) -> io::Result<()> {
        self.revalidate_defer_origin(registration, delivery, message, text, receipt)?;
        let operation = self
            .defer_origin(registration, delivery, message, text, receipt)
            .ok_or_else(unavailable)?;
        let result = inbox::defer_origin_if(&self.devin_inbox_config(), receipt, |_| {
            // The removal veto is the zero-write linearization point, but
            // origin stays hidden and non-prunable through commit/recovery.
            self.finish_origin(operation, Some(Origin::Committing))
        });
        #[cfg(test)]
        let _ = inbox::test_sync::io_event("defer-result");
        match &result {
            Ok(stage) => {
                self.finish_origin(operation, Some(Origin::Staged(stage.clone())));
            }
            Err(error) => {
                let origin = self.failed_defer_origin(registration, message, text, receipt, error);
                self.finish_origin(operation, origin);
                crate::relay::diagnostics::write(format_args!("[devin] {error}"));
            }
        }
        result.map(|_| ()).map_err(inbox::DeferralFailure::into_io)
    }
}
