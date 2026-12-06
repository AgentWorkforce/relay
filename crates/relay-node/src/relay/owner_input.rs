//! Durable native-mode selection. A pin grants no authority: every new
//! hand-over still verifies the sender. Revocation, an expired proof or a
//! missing adapter must never turn a previously trusted message into a peer.

use crate::relay::{
    daemon::Core,
    delivery::policy::Delivery,
    store::{Registration, Target},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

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
    pub owner_agent_id: String,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Failure {
    Waiting(&'static str),
    Refused(&'static str),
}

impl Failure {
    pub(crate) fn outcome(self) -> crate::relay::inject::InjectOutcome {
        use crate::relay::inject::InjectOutcome;
        match self {
            Self::Waiting(reason) => InjectOutcome::Waiting(reason.into()),
            Self::Refused(reason) => InjectOutcome::Refused(reason.into()),
        }
    }
}

impl Authority {
    pub(crate) fn current(&self, core: &Core, registration: &Registration) -> bool {
        self.check(core, registration).is_ok()
    }

    pub(crate) fn check(&self, core: &Core, registration: &Registration) -> Result<(), Failure> {
        let binding_current = core.plugins.cloud.account().as_ref() == Some(&self.account)
            && core.plugins.cloud.identity_sync_generation() == self.generation
            && core.owned_here(registration)
            && registration.agent_id == self.recipient.agent_id
            && registration.base_url == self.recipient.base_url
            && registration.workspace_key == self.recipient.workspace_key
            && registration.target == self.recipient.target
            && core.store.read(|store| {
                store
                    .credential_for_agent_id(&self.recipient.agent_id)
                    .is_some_and(|(current, _)| {
                        current.target == self.recipient.target
                            && current.base_url == self.recipient.base_url
                            && current.workspace_key == self.recipient.workspace_key
                    })
            });
        if !binding_current {
            return Err(Failure::Refused(
                "Native input account, owner or recipient binding changed.",
            ));
        }
        if self
            .expires_at_ms
            .is_some_and(|expiry| expiry <= crate::relay::state::now_ms())
        {
            return Err(Failure::Waiting(
                "Native input proof expired; waiting to reverify.",
            ));
        }
        Ok(())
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

    fn retirement_key(&self) -> String {
        format!(
            "message:{:x}",
            Sha256::digest(format!(
                "{}\0{}\0{}",
                self.base_url, self.recipient_id, self.delivery_id
            ))
        )
    }

    pub(crate) fn recipient_key(base_url: &str, recipient: &str) -> String {
        format!(
            "recipient:{:x}",
            Sha256::digest(format!("{base_url}\0{recipient}"))
        )
    }

    pub(crate) fn retired(&self, keys: Option<&BTreeSet<String>>) -> bool {
        keys.is_some_and(|keys| {
            keys.contains(&self.retirement_key())
                || keys.contains(&Self::recipient_key(&self.base_url, &self.recipient_id))
        })
    }
}

impl crate::relay::store::Store {
    pub(crate) fn retire_owner_inputs(&mut self, intents: &[Intent]) {
        if intents.is_empty() {
            return;
        }
        let keys = self.retired_owner_inputs.get_or_insert_with(BTreeSet::new);
        keys.extend(intents.iter().map(Intent::retirement_key));
        if let Some(pins) = self.owner_input_intents.as_mut() {
            pins.retain(|pin| !pin.retired(Some(keys)));
        }
    }

    pub(crate) fn retire_owner_input_recipient(&mut self, base_url: &str, recipient: &str) {
        self.retired_owner_inputs
            .get_or_insert_with(BTreeSet::new)
            .insert(Intent::recipient_key(base_url, recipient));
        let keys = self.retired_owner_inputs.as_ref();
        if let Some(pins) = self.owner_input_intents.as_mut() {
            pins.retain(|pin| !pin.retired(keys));
        }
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
            intent.retired(store.retired_owner_inputs.as_ref())
                || store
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
                if intent.retired(store.retired_owner_inputs.as_ref()) {
                    return false;
                }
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

    pub(crate) fn native_input_retired(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        self.store.read(|store| {
            Intent::new(registration, delivery).retired(store.retired_owner_inputs.as_ref())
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

    fn intent(id: usize) -> Intent {
        Intent {
            delivery_id: format!("d-{id}"),
            recipient_id: "recipient".into(),
            base_url: "https://relay.example".into(),
            target: Target::new(SessionKind::Codex, "session"),
            message_id: format!("m-{id}"),
            sender_id: Some("owner".into()),
        }
    }

    #[test]
    fn retired_pins_and_removed_recipients_cannot_be_resurrected_by_stale_writers() {
        let pin = intent(1);
        let base = Store {
            owner_input_intents: Some(vec![pin.clone()]),
            ..Default::default()
        };
        for recipient in [false, true] {
            let mut retired = base.clone();
            if recipient {
                retired.retire_owner_input_recipient(&pin.base_url, &pin.recipient_id);
            } else {
                retired.retire_owner_inputs(&[pin.clone()]);
            }
            for (ours, theirs) in [(&base, &retired), (&retired, &base)] {
                let merged = Store::merged(&base, ours, theirs);
                assert!(merged.owner_input_intents.unwrap().is_empty());
                assert!(pin.retired(merged.retired_owner_inputs.as_ref()));
            }
        }
    }

    #[test]
    fn store_save_rejects_a_concurrent_over_cap_union_without_evicting_any_pin() {
        use crate::relay::store::{StoreFile, REMEMBERED_DELIVERIES};
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("store.json");
        let mut first = StoreFile::new(path.clone(), "desk");
        let mut stale = StoreFile::new(path.clone(), "desk");
        first.load();
        stale.load();
        let full = Store {
            owner_input_intents: Some((0..REMEMBERED_DELIVERIES).map(intent).collect()),
            ..Default::default()
        };
        first.save(&full).unwrap();
        let extra = Store {
            owner_input_intents: Some(vec![intent(REMEMBERED_DELIVERIES)]),
            ..Default::default()
        };
        assert!(stale.save(&extra).is_err());
        let saved = StoreFile::new(path, "desk").load().0;
        assert_eq!(saved.owner_input_intents, full.owner_input_intents);
    }
}
