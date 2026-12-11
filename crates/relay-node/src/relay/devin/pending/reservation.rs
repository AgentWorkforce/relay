//! A reservation belongs to the Core that offered it, never to shared bytes.
use super::*;
use std::io;
#[derive(Clone)]
pub(super) enum Origin {
    Staged(inbox::StagedOrigin),
    Reserving,
    Claimed(inbox::Receipt),
    Deferring,
}
impl Origin {
    pub(super) fn retained(&self, config: &DevinConfig, offer: &Offer) -> bool {
        let (stage, receipt) = match self {
            Self::Staged(stage) => (Some(stage), None),
            Self::Claimed(receipt) => (None, Some(receipt)),
            // Completion changes revision, so an older prune snapshot cannot
            // discard a reservation while its journal I/O is in progress.
            Self::Reserving | Self::Deferring => return true,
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
        matches!(self, Self::Staged(_)) && self.retained(config, offer)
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
        Some((revision, stage))
    }
    fn defer_origin(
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
        Some(revision)
    }
    fn finish_origin(&self, operation: u64, origin: Origin) -> bool {
        let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        let offers = &mut state.devin_offers;
        let Some(index) = offers.entries.iter().position(|o| o.revision == operation) else {
            return false;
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
            Ok(Some(claim)) => Origin::Claimed(claim.receipt.clone()),
            _ => Origin::Staged(stage),
        };
        if !self.finish_origin(operation, origin) {
            if let Ok(Some(claim)) = result {
                // The caller has received no grant or body: zero-write is
                // known here, so return bytes without reviving the old offer.
                inbox::defer_unsubmitted(&config, &claim.receipt)?;
            }
            return Ok(None);
        }
        result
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
        let operation = self
            .defer_origin(registration, delivery, message, text, receipt)
            .ok_or_else(unavailable)?;
        let result = inbox::defer_origin(&self.devin_inbox_config(), receipt);
        let origin = match &result {
            Ok(stage) => Origin::Staged(stage.clone()),
            Err(_) => Origin::Claimed(receipt.clone()),
        };
        if !self.finish_origin(operation, origin) {
            return Err(unavailable());
        }
        result.map(|_| ())
    }
}
