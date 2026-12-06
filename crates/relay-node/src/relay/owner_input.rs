//! Durable native-mode selection. A pin grants no authority: every new
//! hand-over still verifies the sender. Revocation, an expired proof or a
//! missing adapter must never turn a previously trusted message into a peer.

use crate::relay::{
    daemon::Core,
    delivery::policy::Delivery,
    store::{Registration, Target},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    pub delivery_id: String,
    pub recipient_id: String,
    pub base_url: String,
    pub target: Target,
    pub message_id: String,
    pub sender_id: Option<String>,
}

pub(crate) struct Authority {
    pub account: crate::relay::cloud_session::CloudAccount,
    pub generation: u64,
    pub expires_at_ms: Option<i64>,
    pub recipient: Registration,
}

impl Authority {
    pub(crate) fn current(&self, core: &Core, registration: &Registration) -> bool {
        core.plugins.cloud.account().as_ref() == Some(&self.account)
            && core.plugins.cloud.identity_sync_generation() == self.generation
            && self
                .expires_at_ms
                .is_none_or(|expiry| expiry > crate::relay::state::now_ms())
            && core.owned_here(registration)
            && registration.target == self.recipient.target
            && core.store.read(|store| {
                store
                    .credential_for_agent_id(&self.recipient.agent_id)
                    .is_some_and(|(current, _)| {
                        current.target == self.recipient.target
                            && current.base_url == self.recipient.base_url
                            && current.workspace_key == self.recipient.workspace_key
                    })
            })
    }
}

impl Intent {
    fn new(registration: &Registration, delivery: &Delivery) -> Self {
        Self {
            delivery_id: delivery.id.clone(),
            recipient_id: registration.agent_id.clone(),
            base_url: registration.base_url.clone(),
            target: registration.target.clone(),
            message_id: delivery.message_id.clone(),
            sender_id: delivery.sender_id.clone(),
        }
    }

    pub(crate) fn key(&self) -> (&str, &str, &str) {
        (&self.base_url, &self.recipient_id, &self.delivery_id)
    }
}

impl Core {
    pub(crate) fn native_input_pinned(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        let intent = Intent::new(registration, delivery);
        self.store.read(|store| {
            store
                .owner_input_intents
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|old| old.key() == intent.key())
        })
    }

    pub(crate) fn pin_native_input(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        let intent = Intent::new(registration, delivery);
        let saved = matches!(
            self.store.remember(|store| {
                let pending: Vec<_> = store
                    .owner_input_intents
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .filter(|old| !store.was_handled(&old.delivery_id))
                    .cloned()
                    .collect();
                store.owner_input_intents = Some(pending);
                let pending = store.owner_input_intents.as_mut().unwrap();
                if pending.iter().any(|old| old.key() == intent.key()) {
                    return pending
                        .iter()
                        .filter(|old| old.key() == intent.key())
                        .all(|old| *old == intent);
                }
                // Never evict an unresolved pin into peer fallback.
                if pending.len() >= crate::relay::store::REMEMBERED_DELIVERIES {
                    return false;
                }
                pending.push(intent.clone());
                true
            }),
            Ok(true)
        );
        // `remember` merges with other writers before it returns. A
        // conflicting native pin from that merge must also fail closed.
        saved
            && self.store.read(|store| {
                let matching: Vec<_> = store
                    .owner_input_intents
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .filter(|old| old.key() == intent.key())
                    .collect();
                !matching.is_empty() && matching.into_iter().all(|old| *old == intent)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::{SessionKind, Store};

    #[test]
    fn native_selection_survives_legacy_and_concurrent_store_writers() {
        let intent = Intent {
            delivery_id: "d".into(),
            recipient_id: "recipient".into(),
            base_url: "https://relay.example".into(),
            target: Target::new(SessionKind::Codex, "session"),
            message_id: "m".into(),
            sender_id: Some("bot-id".into()),
        };
        let base = Store {
            owner_input_intents: Some(vec![intent.clone()]),
            ..Default::default()
        };
        let legacy = Store::default();
        for (ours, theirs) in [(&base, &legacy), (&legacy, &base)] {
            assert_eq!(
                Store::merged(&base, ours, theirs).owner_input_intents,
                Some(vec![intent.clone()])
            );
        }
        let mut settled = base.clone();
        settled.record_injected("d");
        assert_eq!(
            Store::merged(&base, &legacy, &settled).owner_input_intents,
            Some(vec![])
        );
    }
}
