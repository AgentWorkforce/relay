//! A non-consuming view of offers this Core actually staged. The legacy inbox
//! is global to a native session; its filenames alone cannot prove which
//! installation/workspace delivered a message. This in-memory view never
//! adopts files from another Core or survives a restart.
use super::{inbox, DevinConfig};
use crate::relay::{
    daemon::Core,
    delivery::policy::Delivery,
    inject::InjectOutcome,
    store::{Registration, SessionKind},
};
use serde::Serialize;
use std::{
    collections::{HashSet, VecDeque},
    sync::PoisonError,
};

const PER_REGISTRATION: usize = 8;
const PER_REGISTRATION_BYTES: usize = 2 * 1024 * 1024;
const MAX_OFFERS: usize = 256;
const MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PendingMessage {
    pub delivery_id: String,
    pub message_id: String,
    pub text: String,
}
#[derive(Clone)]
struct Offer {
    revision: u64,
    registration: Registration,
    message: PendingMessage,
}
#[derive(Default)]
pub(crate) struct Offers {
    entries: VecDeque<Offer>,
    revision: u64,
}

impl Offers {
    fn publish(&mut self, registration: &Registration, message: PendingMessage) -> bool {
        self.entries.retain(|o| {
            o.registration == *registration
                || (o.registration.target != registration.target
                    && o.registration.agent_id != registration.agent_id)
        });
        if self.entries.iter().any(|o| {
            o.registration == *registration && o.message.delivery_id == message.delivery_id
        }) {
            return true;
        }
        let bytes = |m: &PendingMessage| m.text.len() + m.message_id.len() + m.delivery_id.len();
        let own: Vec<_> = self
            .entries
            .iter()
            .filter(|o| o.registration == *registration)
            .collect();
        if own.len() >= PER_REGISTRATION
            || own.iter().map(|o| bytes(&o.message)).sum::<usize>() + bytes(&message)
                > PER_REGISTRATION_BYTES
            || self.entries.len() >= MAX_OFFERS
            || self
                .entries
                .iter()
                .map(|o| bytes(&o.message))
                .sum::<usize>()
                + bytes(&message)
                > MAX_BYTES
        {
            return false;
        }
        let Some(revision) = self.revision.checked_add(1) else {
            return false;
        };
        self.revision = revision;
        self.entries.push_back(Offer {
            revision,
            registration: registration.clone(),
            message,
        });
        true
    }
    fn read(&self, registration: &Registration) -> Vec<PendingMessage> {
        self.entries
            .iter()
            .filter(|o| o.registration == *registration)
            .map(|o| o.message.clone())
            .collect()
    }
    pub(crate) fn settled(&mut self, delivery: &str) {
        self.entries.retain(|o| o.message.delivery_id != delivery);
    }
    pub(crate) fn forget_agent(&mut self, name: &str) {
        self.entries.retain(|o| o.registration.name != name);
    }
    pub(crate) fn keep_queued(&mut self, name: &str, ids: &HashSet<&str>) {
        self.entries.retain(|o| {
            o.registration.name != name || ids.contains(o.message.delivery_id.as_str())
        });
    }
}
impl Core {
    fn prune_devin_with(&self, mut valid: impl FnMut(&Offer) -> bool) {
        let snapshot = self
            .delivery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .devin_offers
            .entries
            .clone();
        // No filesystem work while Core's global delivery mutex is held.
        // Revisions fence a newer offer published while this snapshot checks.
        let stale: HashSet<_> = snapshot
            .iter()
            .filter(|o| !valid(o))
            .map(|o| o.revision)
            .collect();
        self.delivery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .devin_offers
            .entries
            .retain(|o| !stale.contains(&o.revision));
    }
    fn prune_devin_offers(&self, config: &DevinConfig) {
        self.prune_devin_with(|o| {
            inbox::staged_exact(
                config,
                &o.registration.target.id,
                &o.message.message_id,
                &o.message.text,
            )
        });
    }
    fn devin_inbox_config(&self) -> DevinConfig {
        DevinConfig::from_env(&|key| self.config.env.get(key).cloned(), &self.config.home)
    }
    /// Read only the exact offers made by this Core for this full current
    /// registration. The private caller must authenticate its helper and
    /// current account/session binding before using this internal build seam.
    /// It grants no authority, consumes nothing and does not reorder delivery.
    /// A restart shows nothing until the normal authenticated delivery path
    /// stages another offer; claimed/settled files cannot repopulate it.
    pub fn pending_devin_for(&self, registration: &Registration) -> Vec<PendingMessage> {
        if registration.target.kind != SessionKind::Devin {
            return vec![];
        }
        self.prune_devin_offers(&self.devin_inbox_config());
        // Store -> delivery is Core's existing lock order. No filesystem I/O
        // runs here, and a stale store snapshot cannot erase a newer offer.
        self.store.read(|store| {
            let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .devin_offers
                .entries
                .retain(|o| store.registrations.contains(&o.registration));
            if !store.registrations.contains(registration) {
                return vec![];
            }
            state.devin_offers.read(registration)
        })
    }
    pub(crate) fn record_devin_offer(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        outcome: &InjectOutcome,
    ) {
        if registration.target.kind != SessionKind::Devin {
            return;
        }
        let config = self.devin_inbox_config();
        let is_staged = matches!(outcome, InjectOutcome::Accepted(_))
            && inbox::staged_exact(&config, &registration.target.id, &delivery.message_id, text);
        self.prune_devin_offers(&config);
        let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        if !is_staged {
            return;
        }
        if !state.devin_offers.publish(
            registration,
            PendingMessage {
                delivery_id: delivery.id.clone(),
                message_id: delivery.message_id.clone(),
                text: text.into(),
            },
        ) {
            crate::relay::diagnostics::write(format_args!(
                "[devin] pending offer view is full; delivery remains queued"
            ));
        }
    }
}

#[cfg(test)]
mod tests;
