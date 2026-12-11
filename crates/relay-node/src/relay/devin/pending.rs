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

mod reservation;
use reservation::Origin;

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
    // Last I/O operation identity, independent of policy/prune revisions.
    // Retained through completion to fence rollback of a late commit error.
    operation: Option<u64>,
    registration: Registration,
    message: PendingMessage,
    // Only fields used by the shared delivery policy. Never a second copy of
    // a message body, attachment payload or provider credential.
    policy: Delivery,
    // Sanitized source evidence waiting for this exact operation's own proof.
    deferred_policy: Option<(u64, Delivery)>,
    origin: Option<Origin>,
}
#[derive(Default)]
pub(crate) struct Offers {
    entries: VecDeque<Offer>,
    revision: u64,
}

fn policy_metadata(delivery: &Delivery) -> Option<Delivery> {
    if delivery.sender.as_ref().map_or(0, String::len)
        + delivery.sender_address.as_ref().map_or(0, String::len)
        > MAX_POLICY_BYTES
    {
        return None;
    }
    Some(Delivery {
        id: delivery.id.clone(),
        message_id: delivery.message_id.clone(),
        sender: delivery.sender.clone(),
        sender_address: delivery.sender_address.clone(),
        ..Default::default()
    })
}
fn preserve_address(policy: &mut Delivery, previous: &Delivery) {
    if policy.sender_address.is_none() && previous.sender_address.is_some() {
        policy.sender_address = previous.sender_address.clone();
        policy.sender = previous.sender.clone();
    }
}
impl Offers {
    #[cfg(test)]
    fn publish(&mut self, registration: &Registration, message: PendingMessage) -> bool {
        let policy = Delivery {
            id: message.delivery_id.clone(),
            message_id: message.message_id.clone(),
            ..Default::default()
        };
        self.publish_with_policy(registration, message, &policy, None)
    }
    fn publish_with_policy(
        &mut self,
        registration: &Registration,
        message: PendingMessage,
        delivery: &Delivery,
        origin: Option<Origin>,
    ) -> bool {
        let Some(mut policy) = policy_metadata(delivery) else {
            return false;
        };
        self.entries.retain(|o| {
            o.registration == *registration
                || (o.registration.target != registration.target
                    && o.registration.agent_id != registration.agent_id)
        });
        if let Some(index) = self.entries.iter().position(|o| {
            o.registration == *registration && o.message.delivery_id == message.delivery_id
        }) {
            if self.entries[index].message.message_id != message.message_id {
                return false;
            }
            // A delayed push can omit the address a canonical queue read has
            // already established. It cannot erase that verified attribution.
            if let Some((_, previous)) = &self.entries[index].deferred_policy {
                preserve_address(&mut policy, previous);
            }
            preserve_address(&mut policy, &self.entries[index].policy);
            self.entries[index].deferred_policy = None;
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
            operation: None,
            registration: registration.clone(),
            message,
            policy,
            deferred_policy: None,
            origin,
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
    fn prune_devin_offers(&self, config: &DevinConfig) -> HashSet<u64> {
        let mut hidden = HashSet::new();
        self.prune_devin_with(|o| {
            let Some(origin) = o.origin.as_ref() else {
                return false;
            };
            match origin.retained(config, o) {
                Ok(retained) => retained,
                Err(_) => {
                    // Retain the identity for later validation, but exclude
                    // this revision for the entire current pending read.
                    hidden.insert(o.revision);
                    true
                }
            }
        });
        hidden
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
        let hidden = self.prune_devin_offers(&self.devin_inbox_config());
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
        #[cfg(test)]
        let _ = inbox::test_sync::io_event("pending-snapshot");
        // Do not take the policy lock under the store or delivery locks. This
        // runs again at the managed handoff, after its process/signature work.
        offers
            .into_iter()
            .filter(|o| !hidden.contains(&o.revision) && o.deferred_policy.is_none())
            .filter(|o| {
                o.origin
                    .as_ref()
                    .is_some_and(|origin| origin.pending(&self.devin_inbox_config(), o))
            })
            .filter(|o| {
                matches!(
                    self.claude_delivery.decide(&o.registration, &o.policy),
                    crate::relay::claude_delivery_policy::Decision::Deliver
                )
            })
            .filter(|o| self.live_devin_offer(o, |origin| matches!(origin, Origin::Staged(_))))
            .map(|o| o.message)
            .collect()
    }
    /// Memory-only current registration/policy check for a controller already
    /// holding the exact journal lock. Never scans or discovers inbox files.
    pub fn devin_offer_allowed(
        &self,
        registration: &Registration,
        delivery_id: &str,
        message_id: &str,
        text: &str,
    ) -> bool {
        let offer = self.store.read(|store| {
            if !store.registrations.contains(registration) {
                return None;
            }
            self.delivery
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .devin_offers
                .entries
                .iter()
                .find(|o| {
                    o.registration == *registration
                        && o.message.delivery_id == delivery_id
                        && o.message.message_id == message_id
                        && o.message.text == text
                        && o.deferred_policy.is_none()
                        && o.origin.as_ref().is_some_and(Origin::allows_policy)
                })
                .cloned()
        });
        #[cfg(test)]
        let _ = inbox::test_sync::io_event("allowed-snapshot");
        offer.is_some_and(|o| {
            matches!(
                self.claude_delivery.decide(registration, &o.policy),
                crate::relay::claude_delivery_policy::Decision::Deliver
            ) && self.live_devin_offer(&o, Origin::allows_policy)
        })
    }
    // Final memory-only linearization after filesystem and policy decisions.
    // No policy mutex or filesystem operation runs under store -> delivery.
    fn live_devin_offer(&self, snapshot: &Offer, eligible: impl Fn(&Origin) -> bool) -> bool {
        self.store.read(|store| {
            store.registrations.contains(&snapshot.registration)
                && self
                    .delivery
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .devin_offers
                    .entries
                    .iter()
                    .any(|live| {
                        live.revision == snapshot.revision
                            && live.registration == snapshot.registration
                            && live.message == snapshot.message
                            && live.origin.as_ref().is_some_and(&eligible)
                    })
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
        self.prune_devin_offers(&config);
        if !matches!(outcome, InjectOutcome::Accepted(_)) {
            return;
        }
        let previous = self
            .delivery
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .devin_offers
            .entries
            .iter()
            .find(|o| {
                o.registration == *registration
                    && o.message.delivery_id == delivery.id
                    && o.message.message_id == delivery.message_id
            })
            .cloned();
        // Source delivery can accept the same body with a newly rendered
        // attribution/reply header. Only a prior offer from this exact Core
        // registration may preserve its original bytes and refresh policy.
        // Never adopt a file or replace text by looking up an inbox name alone.
        let message = if let Some(old) = &previous {
            if inbox::body_digest(&old.message.text) != inbox::body_digest(text) {
                return;
            }
            old.message.clone()
        } else {
            PendingMessage {
                delivery_id: delivery.id.clone(),
                message_id: delivery.message_id.clone(),
                text: text.into(),
            }
        };
        // Journal/filesystem checks stay outside Core's global delivery lock.
        let Some(origin) = refresh_origin(&config, registration, &message, previous.as_ref())
        else {
            if let Some(old) = previous.as_ref() {
                self.defer_devin_policy(old, delivery);
            }
            return;
        };
        let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        // Settlement, queue removal or a newer refresh wins over this snapshot.
        if previous.as_ref().is_some_and(|old| {
            !state.devin_offers.entries.iter().any(|o| {
                o.revision == old.revision
                    && o.registration == old.registration
                    && o.message.delivery_id == old.message.delivery_id
            })
        }) {
            return;
        }
        if !state
            .devin_offers
            .publish_with_policy(registration, message, delivery, Some(origin))
        {
            crate::relay::diagnostics::write(format_args!(
                "[devin] pending offer view is full; delivery remains queued"
            ));
        }
    }
    fn defer_devin_policy(&self, old: &Offer, delivery: &Delivery) {
        let Some(operation) = old.operation else {
            return;
        };
        if !matches!(
            old.origin,
            Some(Origin::Reserving | Origin::Deferring | Origin::Committing)
        ) {
            return;
        }
        let Some(mut policy) = policy_metadata(delivery) else {
            return;
        };
        let mut state = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        let offers = &mut state.devin_offers;
        let Some(index) = offers.entries.iter().position(|o| {
            o.revision == old.revision
                && o.operation == Some(operation)
                && o.registration == old.registration
                && o.message == old.message
        }) else {
            return;
        };
        let Some(revision) = offers.revision.checked_add(1) else {
            return;
        };
        let offer = &mut offers.entries[index];
        if let Some((_, previous)) = &offer.deferred_policy {
            preserve_address(&mut policy, previous);
        }
        preserve_address(&mut policy, &offer.policy);
        // A candidate never changes active policy, origin or rendered bytes.
        // Its operation and revision cannot survive removal/replacement.
        offer.deferred_policy = Some((operation, policy));
        offer.revision = revision;
        offers.revision = revision;
    }
}

fn refresh_origin(
    config: &DevinConfig,
    registration: &Registration,
    message: &PendingMessage,
    previous: Option<&Offer>,
) -> Option<Origin> {
    if let Some(old) = previous {
        let origin = old.origin.as_ref()?;
        // A canonical source retry may refine policy for an exact own claim
        // whose stage was removed. An in-progress operation may still refresh
        // from its source-known stage; this changes policy, never its origin
        // or operation token, and does not manufacture a new reservation.
        let verified = match origin {
            Origin::Staged(_) | Origin::Claimed(_) => {
                matches!(origin.retained(config, old), Ok(true))
            }
            Origin::UnverifiedClaim(_) => false,
            Origin::Reserving | Origin::Deferring | Origin::Committing => inbox::staged_origin(
                config,
                &registration.target.id,
                &message.message_id,
                &message.text,
            )
            .is_some(),
        };
        if !verified {
            return None;
        }
        return Some(origin.clone());
    }
    // Creating a new offer still requires the exact source-known stage.
    inbox::staged_origin(
        config,
        &registration.target.id,
        &message.message_id,
        &message.text,
    )
    .map(Origin::Staged)
}

#[cfg(test)]
mod tests;
