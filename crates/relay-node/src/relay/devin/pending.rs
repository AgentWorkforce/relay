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
const MAX_POLICY_BYTES: usize = 2048;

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
    // Only fields used by the shared delivery policy. Never a second copy of
    // a message body, attachment payload or provider credential.
    policy: Delivery,
}
#[derive(Default)]
pub(crate) struct Offers {
    entries: VecDeque<Offer>,
    revision: u64,
}

impl Offers {
    #[cfg(test)]
    fn publish(&mut self, registration: &Registration, message: PendingMessage) -> bool {
        let policy = Delivery {
            id: message.delivery_id.clone(),
            message_id: message.message_id.clone(),
            ..Default::default()
        };
        self.publish_with_policy(registration, message, &policy)
    }
    fn publish_with_policy(
        &mut self,
        registration: &Registration,
        message: PendingMessage,
        delivery: &Delivery,
    ) -> bool {
        // Bound the additional policy metadata independently of rendered text.
        if delivery.sender.as_ref().map_or(0, String::len)
            + delivery.sender_address.as_ref().map_or(0, String::len)
            > MAX_POLICY_BYTES
        {
            return false;
        }
        self.entries.retain(|o| {
            o.registration == *registration
                || (o.registration.target != registration.target
                    && o.registration.agent_id != registration.agent_id)
        });
        let policy = Delivery {
            id: delivery.id.clone(),
            message_id: delivery.message_id.clone(),
            sender: delivery.sender.clone(),
            sender_address: delivery.sender_address.clone(),
            ..Default::default()
        };
        if let Some(index) = self.entries.iter().position(|o| {
            o.registration == *registration && o.message.delivery_id == message.delivery_id
        }) {
            if self.entries[index].message.message_id != message.message_id {
                return false;
            }
            // A canonical queue read may supply a sender address omitted by a
            // push frame. Keep the original text, but judge the current policy
            // evidence. Revision-fence snapshots taken before this refresh.
            if self.entries[index].policy != policy {
                let Some(revision) = self.revision.checked_add(1) else {
                    return false;
                };
                self.revision = revision;
                self.entries[index].revision = revision;
                self.entries[index].policy = policy;
            }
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
            policy,
        });
        true
    }
    #[cfg(test)]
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
        let offers = self.store.read(|store| {
            let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .devin_offers
                .entries
                .retain(|o| store.registrations.contains(&o.registration));
            if !store.registrations.contains(registration) {
                return vec![];
            }
            state
                .devin_offers
                .entries
                .iter()
                .filter(|o| o.registration == *registration)
                .cloned()
                .collect::<Vec<_>>()
        });
        // Do not take the policy lock under the store or delivery locks. This
        // runs again at the managed handoff, after its process/signature work.
        offers
            .into_iter()
            .filter(|o| {
                matches!(
                    self.claude_delivery.decide(&o.registration, &o.policy),
                    crate::relay::claude_delivery_policy::Decision::Deliver
                )
            })
            .map(|o| o.message)
            .collect()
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
        if !state.devin_offers.publish_with_policy(
            registration,
            PendingMessage {
                delivery_id: delivery.id.clone(),
                message_id: delivery.message_id.clone(),
                text: text.into(),
            },
            delivery,
        ) {
            crate::relay::diagnostics::write(format_args!(
                "[devin] pending offer view is full; delivery remains queued"
            ));
        }
    }
}

#[cfg(test)]
mod tests;
