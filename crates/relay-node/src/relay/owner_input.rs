//! Durable native-mode selection. A pin grants no authority: every new
//! hand-over still verifies the sender. Revocation, an expired proof or a
//! missing adapter must never turn a previously trusted message into a peer.

use crate::relay::{
    daemon::Core,
    delivery::policy::Delivery,
    store::{Registration, Store, Target},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
mod fence;
mod store_ops;
pub(crate) use store_ops::preserve_legacy_alias_retirements;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NativeTerminal {
    Injected,
    InDoubt,
    Refused,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<NativeTerminal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_input_generation: Option<String>,
    pub delivery_id: String,
    pub recipient_id: String,
    pub base_url: String,
    pub target: Target,
    pub message_id: String,
    pub sender_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeSelection {
    Peer,
    Required,
    Verified,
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
    /// No owner route was selected and this sender may retain peer handling.
    NotOwner(&'static str),
    Waiting(&'static str),
    Refused(&'static str),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::NotOwner(reason) | Self::Waiting(reason) | Self::Refused(reason)) = self;
        f.write_str(reason)
    }
}

impl std::error::Error for Failure {}

impl Failure {
    pub(crate) fn outcome(self) -> crate::relay::inject::InjectOutcome {
        use crate::relay::inject::InjectOutcome;
        match self {
            Self::Waiting(reason) => InjectOutcome::Waiting(reason.into()),
            Self::Refused(reason) | Self::NotOwner(reason) => InjectOutcome::Refused(reason.into()),
        }
    }
}

impl Authority {
    #[cfg(test)]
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
            && registration.owner_input_generation == self.recipient.owner_input_generation;
        if !binding_current {
            return Err(Failure::Refused(
                "Native input account, owner or recipient binding changed.",
            ));
        }
        core.store
            .read(|store| self.check_persisted(store, core.owner_input_now_ms()))
    }

    /// Checks the recipient and proof against a store snapshot held at commit.
    /// This can run inside the store lock without re-entering Core's store.
    pub(crate) fn check_persisted(&self, store: &Store, now_ms: i64) -> Result<(), Failure> {
        let recipient_current = store
            .credential_for_agent_id(&self.recipient.agent_id)
            .is_some_and(|(current, _)| {
                current.target == self.recipient.target
                    && current.owner_input_generation == self.recipient.owner_input_generation
                    && current.base_url == self.recipient.base_url
                    && current.workspace_key == self.recipient.workspace_key
            });
        if !recipient_current {
            return Err(Failure::Refused(
                "Native input account, owner or recipient binding changed.",
            ));
        }
        if self.expires_at_ms.is_some_and(|expiry| expiry <= now_ms) {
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
            terminal: None,
            owner_input_generation: registration.owner_input_generation.clone(),
            delivery_id: delivery.id.clone(),
            recipient_id: registration.agent_id.clone(),
            base_url: registration.base_url.clone(),
            target: registration.target.clone(),
            message_id: delivery.message_id.clone(),
            sender_id: delivery.sender_id.clone(),
        }
    }

    pub(crate) fn same_selection(&self, other: &Self) -> bool {
        let mut a = self.clone();
        let mut b = other.clone();
        a.terminal = None;
        b.terminal = None;
        a == b
    }

    pub(crate) fn key(&self) -> (&str, &str, &str) {
        (&self.base_url, &self.recipient_id, &self.delivery_id)
    }

    fn selection_retirement_key(&self) -> String {
        format!("selection-{}", self.retirement_key())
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

    pub(crate) fn recipient_key(
        base_url: &str,
        recipient: &str,
        generation: Option<&str>,
    ) -> String {
        match generation {
            Some(generation) => format!(
                "recipient-v2:{:x}",
                Sha256::digest(format!("{base_url}\0{recipient}\0{generation}"))
            ),
            None => format!(
                "recipient:{:x}",
                Sha256::digest(format!("{base_url}\0{recipient}"))
            ),
        }
    }

    pub(crate) fn settled(&self, keys: Option<&BTreeSet<String>>) -> bool {
        keys.is_some_and(|keys| keys.contains(&self.retirement_key()))
    }

    fn scope_key(&self) -> String {
        Self::recipient_key(
            &self.base_url,
            &self.recipient_id,
            self.owner_input_generation.as_deref(),
        )
    }

    fn removed_scope_key(scope_key: &str) -> String {
        format!("removed-{scope_key}")
    }

    pub(crate) fn retired(&self, keys: Option<&BTreeSet<String>>) -> bool {
        keys.is_some_and(|keys| {
            keys.contains(&self.retirement_key())
                || keys.contains(&self.selection_retirement_key())
                || keys.contains(&self.scope_key())
        })
    }
}

impl Core {
    pub(crate) fn owner_input_now_ms(&self) -> i64 {
        #[cfg(test)]
        {
            let fixed = self
                .owner_input_clock
                .load(std::sync::atomic::Ordering::SeqCst);
            if fixed != 0 {
                return fixed;
            }
        }
        crate::relay::state::now_ms()
    }

    pub(crate) fn native_fence_snapshot(
        &self,
        registration: &Registration,
    ) -> Vec<std::path::PathBuf> {
        fence::snapshot(
            &self.config.app_data_dir,
            &registration.base_url,
            &registration.agent_id,
        )
        .unwrap_or_default()
    }

    pub(crate) fn reconcile_native_fences(
        &self,
        before: &[std::path::PathBuf],
        queued: &std::collections::HashSet<&str>,
    ) {
        fence::reconcile(before, queued);
    }

    pub(crate) fn begin_native_verification(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Result<std::path::PathBuf, Failure> {
        fence::begin(
            &self.config.app_data_dir,
            &Intent::new(registration, delivery),
            false,
        )
        .map_err(|_| {
            Failure::Waiting("Waiting to persist native classification before verification.")
        })
    }

    pub(crate) fn abandon_native_verification(
        &self,
        path: &std::path::Path,
    ) -> Result<(), Failure> {
        fence::remove(path)
            .map_err(|_| Failure::Waiting("Waiting to finish native classification."))
    }

    pub(crate) fn native_fence_outcome(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<crate::relay::inject::InjectOutcome> {
        let intent = Intent::new(registration, delivery);
        match fence::load(&self.config.app_data_dir, &intent) {
            Err(reason) => Some(crate::relay::inject::InjectOutcome::Waiting(reason)),
            Ok(pins) if pins.iter().any(|(pin, _)| !pin.same_selection(&intent)) => {
                Some(crate::relay::inject::InjectOutcome::Refused(
                    "The native selection belongs to another session, message or sender.".into(),
                ))
            }
            _ => None,
        }
    }

    pub(crate) fn native_input_selected(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        self.native_input_pinned(registration, delivery)
            || fence::load(
                &self.config.app_data_dir,
                &Intent::new(registration, delivery),
            )
            .map_or(true, |pins| !pins.is_empty())
            || self
                .owner_input_unsaved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&(
                    registration.base_url.clone(),
                    registration.agent_id.clone(),
                    delivery.id.clone(),
                ))
    }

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

    pub(crate) fn native_input_confirmed(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        self.native_input_pinned(registration, delivery)
            || fence::load(
                &self.config.app_data_dir,
                &Intent::new(registration, delivery),
            )
            .map_or(true, |pins| pins.iter().any(|(_, verified)| *verified))
    }

    pub(crate) fn pin_native_input(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        let intent = Intent::new(registration, delivery);
        match fence::load(&self.config.app_data_dir, &intent) {
            Ok(pins) if pins.iter().all(|(pin, _)| pin.same_selection(&intent)) => {
                if !pins.iter().any(|(_, verified)| *verified)
                    && fence::begin(&self.config.app_data_dir, &intent, true).is_err()
                {
                    return false;
                }
            }
            _ => return false,
        }
        let key = (
            registration.base_url.clone(),
            registration.agent_id.clone(),
            delivery.id.clone(),
        );
        // Selection is conservative, not authority. Preserve it across a failed
        // save without leaving the rejected pin in the transactional store.
        self.owner_input_unsaved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key.clone());
        let saved = matches!(
            self.store.update_latest(|store| {
                if store.was_handled(&intent.delivery_id)
                    || intent.retired(store.retired_owner_inputs.as_ref())
                {
                    return false;
                }
                let pending: Vec<_> = store
                    .owner_input_intents
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .cloned()
                    .collect();
                let pending = store.owner_input_intents.insert(pending);
                if pending.iter().any(|old| old.key() == intent.key()) {
                    return pending
                        .iter()
                        .filter(|old| old.key() == intent.key())
                        .all(|old| old.same_selection(&intent));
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
        // `update_latest` merges even when an exact pin needs no local edit. A
        // conflicting native pin from that merge must also fail closed.
        let pinned = saved
            && self.store.read(|store| {
                let matching: Vec<_> = store
                    .owner_input_intents
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .filter(|old| old.key() == intent.key())
                    .collect();
                !matching.is_empty() && matching.into_iter().all(|old| old.same_selection(&intent))
            });
        if pinned {
            let _ = fence::clear(&self.config.app_data_dir, &intent);
            self.owner_input_unsaved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
        }
        pinned
    }

    pub(crate) fn native_input_retired(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        self.store
            .read(|store| store.native_input_retired(registration, delivery))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::{SessionKind, Store};

    #[test]
    fn native_selection_survives_legacy_and_concurrent_store_writers() {
        let intent = Intent {
            terminal: None,
            delivery_id: "d".into(),
            recipient_id: "recipient".into(),
            base_url: "https://relay.example".into(),
            target: Target::new(SessionKind::Codex, "session"),
            message_id: "m".into(),
            sender_id: Some("bot-id".into()),
            owner_input_generation: None,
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
        let merged = Store::merged(&base, &legacy, &settled);
        assert_eq!(
            merged.owner_input_intents.as_ref().unwrap()[0].terminal,
            Some(NativeTerminal::Injected)
        );
        let mut acknowledged = merged;
        acknowledged.acknowledge_owner_input(
            &intent.base_url,
            &intent.recipient_id,
            &intent.delivery_id,
        );
        assert_eq!(acknowledged.owner_input_intents, Some(vec![]));
    }

    fn intent(id: usize) -> Intent {
        Intent {
            terminal: None,
            delivery_id: format!("d-{id}"),
            recipient_id: "recipient".into(),
            base_url: "https://relay.example".into(),
            target: Target::new(SessionKind::Codex, "session"),
            message_id: format!("m-{id}"),
            sender_id: Some("owner".into()),
            owner_input_generation: None,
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
    #[test]
    fn reenrollment_and_replacement_retire_only_the_old_registration_instance() {
        use crate::relay::workspace::Secret;
        let registration: Registration = serde_json::from_value(serde_json::json!({
            "name":"worker", "agentID":"recipient", "target":{"kind":"codex", "id":"session"},
            "title":"worker", "baseURL":"https://relay.example", "registeredAt":"2026-12-06T00:00:00Z"
        })).unwrap();
        let mut store = Store::default();
        assert!(store.add(registration.clone(), Secret::new("first")));
        let pin = intent(1);
        store.owner_input_intents = Some(vec![pin.clone()]);
        let stale = store.clone();
        let mut no_credential = stale.clone();
        no_credential.tokens.clear();
        for (ours, theirs) in [(&stale, &no_credential), (&no_credential, &stale)] {
            assert_eq!(
                Store::merged(&stale, ours, theirs)
                    .owner_input_intents
                    .as_ref()
                    .unwrap()
                    .len(),
                1
            );
        }
        store.remove("worker");
        assert!(store.add(registration.clone(), Secret::new("second")));
        let current = store.registration_named("worker").unwrap();
        assert!(current.owner_input_generation.is_some());
        let mut new_pin = intent(2);
        new_pin.owner_input_generation = current.owner_input_generation.clone();
        assert!(!new_pin.retired(store.retired_owner_inputs.as_ref()));
        for (ours, theirs) in [(&store, &stale), (&stale, &store)] {
            let merged = Store::merged(&stale, ours, theirs);
            assert!(merged.owner_input_intents.as_ref().unwrap().is_empty());
            assert!(!new_pin.retired(merged.retired_owner_inputs.as_ref()));
        }
        let mut replaced = stale.clone();
        let mut next = registration;
        next.agent_id = "replacement".into();
        assert!(replaced.add(next, Secret::new("third")));
        for (ours, theirs) in [(&replaced, &stale), (&stale, &replaced)] {
            assert!(Store::merged(&stale, ours, theirs)
                .owner_input_intents
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn unsatisfied_owner_acknowledgement_survives_bounded_history_eviction() {
        for terminal in [
            NativeTerminal::Injected,
            NativeTerminal::InDoubt,
            NativeTerminal::Refused,
        ] {
            let pin = intent(1);
            let mut store = Store {
                owner_input_intents: Some(vec![pin.clone()]),
                ..Default::default()
            };
            let stale = store.clone();
            match terminal {
                NativeTerminal::Injected => store.record_injected(&pin.delivery_id),
                NativeTerminal::InDoubt => store.record_in_doubt(&pin.delivery_id),
                NativeTerminal::Refused => store.record_refused(&pin.delivery_id),
            }
            for i in 0..crate::relay::store::REMEMBERED_DELIVERIES + 1 {
                store.record_injected(&format!("later-{i}"));
            }
            assert!(store.was_handled(&pin.delivery_id));
            for (ours, theirs) in [(&store, &stale), (&stale, &store)] {
                let merged = Store::merged(&stale, ours, theirs);
                assert!(merged.was_handled(&pin.delivery_id));
                assert_eq!(
                    merged.native_input_terminal(&pin.delivery_id),
                    Some(terminal)
                );
            }
            let mut restarted: Store =
                serde_json::from_slice(&serde_json::to_vec(&store).unwrap()).unwrap();
            assert!(restarted.was_handled(&pin.delivery_id));
            restarted.acknowledge_owner_input(
                &pin.base_url,
                "a-different-recipient",
                &pin.delivery_id,
            );
            assert_eq!(restarted.owner_input_intents.as_ref().unwrap().len(), 1);
            restarted.acknowledge_owner_input(&pin.base_url, &pin.recipient_id, &pin.delivery_id);
            assert!(restarted.owner_input_intents.as_ref().unwrap().is_empty());
            assert!(pin.retired(restarted.retired_owner_inputs.as_ref()));
        }
    }

    #[test]
    fn locked_adoption_cannot_write_an_over_capacity_union_but_can_repair_it() {
        use crate::relay::store::StoreHandle;
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("store.json");
        let first = StoreHandle::open(path.clone(), "desk");
        let stale = StoreHandle::open(path.clone(), "desk");
        first
            .update(|s| s.owner_input_intents = Some((0..800).map(intent).collect()))
            .unwrap();
        // Model a legacy dirty writer; current pin admission uses rollback.
        assert!(stale
            .remember(|s| s.owner_input_intents = Some((800..1600).map(intent).collect()))
            .is_err());
        assert!(stale.reload().is_err());
        assert!(stale
            .update_latest(|s| s.pending_name_markers = Some(vec!["unrelated".into()]))
            .is_err());
        assert_eq!(
            StoreHandle::open(path, "desk").read(|s| s.owner_input_intents.as_ref().unwrap().len()),
            800
        );
        stale
            .update_latest(|s| {
                s.owner_input_intents
                    .as_mut()
                    .unwrap()
                    .retain(|p| p.delivery_id[2..].parse::<usize>().unwrap() < 800)
            })
            .unwrap();
        assert_eq!(
            stale.read(|s| s.owner_input_intents.as_ref().unwrap().len()),
            800
        );
    }
    fn registration() -> Registration {
        serde_json::from_value(serde_json::json!({
            "name":"worker", "agentID":"recipient", "target":{"kind":"codex", "id":"session"},
            "title":"worker", "baseURL":"https://relay.example", "registeredAt":"2026-12-06T00:00:00Z",
            "owner_input_generation":"generation-two",
            "alias":{"name":"alias", "agentID":"alias-recipient", "token":"alias-token", "registeredAt":"2026-12-06T00:00:00Z", "owner_input_generation":"alias-generation"}
        })).unwrap()
    }

    #[test]
    fn legacy_same_instance_writers_preserve_primary_and_alias_generations_on_all_merge_paths() {
        let mut base = Store::default();
        base.add(
            registration(),
            crate::relay::workspace::Secret::new("token"),
        );
        let mut pin = intent(4);
        pin.owner_input_generation = base.registrations[0].owner_input_generation.clone();
        base.owner_input_intents = Some(vec![pin.clone()]);
        let mut legacy = base.clone();
        legacy.registrations[0].owner_input_generation = None;
        legacy.registrations[0]
            .alias
            .as_mut()
            .unwrap()
            .owner_input_generation = None;
        for full_merge in [false, true] {
            let mut modern = base.clone();
            if full_merge {
                modern.pending_name_markers = Some(vec!["other-change".into()]);
            }
            for (ours, theirs) in [(&legacy, &modern), (&modern, &legacy)] {
                let merged = Store::merged(&base, ours, theirs);
                assert_eq!(
                    merged.registrations[0].owner_input_generation,
                    base.registrations[0].owner_input_generation
                );
                assert_eq!(
                    merged.registrations[0]
                        .alias
                        .as_ref()
                        .unwrap()
                        .owner_input_generation,
                    base.registrations[0]
                        .alias
                        .as_ref()
                        .unwrap()
                        .owner_input_generation
                );
                assert!(!pin.retired(merged.retired_owner_inputs.as_ref()));
                assert_eq!(merged.owner_input_intents.as_ref().unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn versioned_only_retirement_gives_reenrollment_a_fresh_scope() {
        let mut store = Store::default();
        let r = registration();
        store.retired_owner_inputs = Some(
            [Intent::recipient_key(
                &r.base_url,
                &r.agent_id,
                r.owner_input_generation.as_deref(),
            )]
            .into_iter()
            .collect(),
        );
        let mut next = r;
        next.owner_input_generation = None;
        store.add(next, crate::relay::workspace::Secret::new("new-token"));
        let current = &store.registrations[0];
        assert!(current.owner_input_generation.is_some());
        assert_ne!(
            current.owner_input_generation.as_deref(),
            Some("generation-two")
        );
    }

    #[test]
    fn stale_edits_keep_the_live_enrollment_and_cannot_restore_removed_receipts() {
        use crate::relay::workspace::Secret;
        let mut base = Store::default();
        let registration = registration();
        let name = &registration.name;
        assert!(base.add(registration.clone(), Secret::new("old")));
        let mut stale = base.clone();
        stale.registrations[0].title = "Stale title".into();
        let mut pending = intent(20);
        pending.owner_input_generation = base.registrations[0].owner_input_generation.clone();
        pending.terminal = Some(NativeTerminal::Injected);
        stale.owner_input_intents = Some(vec![pending.clone()]);

        let mut live = base.clone();
        live.remove(name);
        assert!(live.add(registration, Secret::new("current")));
        let generation = &live.registrations[0].owner_input_generation;
        assert_ne!(generation, &pending.owner_input_generation);
        let mut legacy = stale.clone();
        legacy.registrations[0].owner_input_generation = None;
        for stale in [&stale, &legacy] {
            for (ours, theirs) in [(stale, &live), (&live, stale)] {
                let merged = Store::merged(&base, ours, theirs);
                assert_eq!(&merged.registrations[0].owner_input_generation, generation);
                assert_eq!(
                    merged.tokens[&live.registrations[0].name].expose(),
                    "current"
                );
                assert!(merged.owner_input_intents.as_ref().unwrap().is_empty());
                assert!(pending.retired(merged.retired_owner_inputs.as_ref()));
            }
        }
    }

    #[test]
    fn concurrent_alias_releases_do_not_restore_either_recipient() {
        use crate::relay::store::RetiredAlias;
        use crate::relay::workspace::Secret;
        let mut row = registration();
        let active = row.alias.clone().unwrap();
        let mut forwarding = active.clone();
        forwarding.agent_id = "old-alias".into();
        forwarding.name = "old-alias".into();
        row.retired_aliases = Some(vec![RetiredAlias {
            alias: forwarding.clone(),
            retired_at: row.registered_at.clone(),
        }]);
        let mut base = Store::default();
        assert!(base.add(row.clone(), Secret::new("token")));
        let mut ours = base.clone();
        ours.retire_owner_input_recipient(&row.base_url, &active.agent_id);
        ours.registrations[0].alias = None;
        let mut theirs = base.clone();
        theirs.retire_owner_input_recipient(&row.base_url, &forwarding.agent_id);
        theirs.registrations[0].retired_aliases = None;
        for (ours, theirs) in [(&ours, &theirs), (&theirs, &ours)] {
            let merged = Store::merged(&base, ours, theirs);
            assert!(merged.registrations[0].alias.is_none());
            assert!(merged.registrations[0].retired_aliases.is_none());
            assert_eq!(merged.registrations[0].agent_id, row.agent_id);
        }
    }

    #[test]
    fn legacy_alias_release_retires_the_previous_instance_but_allows_reenrollment() {
        use crate::relay::workspace::Secret;
        for versioned_base in [false, true] {
            let mut row = registration();
            let alias = row.alias.clone().unwrap();
            if !versioned_base {
                row.alias.as_mut().unwrap().owner_input_generation = None;
            }
            let mut base = Store::default();
            assert!(base.add(row, Secret::new("token")));
            let mut stale = base.clone();
            stale.registrations[0].title = "Metadata from an earlier read".into();
            stale.registrations[0].alias = Some(alias.clone());
            let mut released = base.clone();
            released.registrations[0]
                .alias
                .as_mut()
                .unwrap()
                .owner_input_generation = None;
            released
                .retire_owner_input_recipient(&stale.registrations[0].base_url, &alias.agent_id);
            released.registrations[0].alias = None;
            let merged = Store::merged(&base, &stale, &released);
            assert!(merged.registrations[0].alias.is_none());
            let mut reenrolled = alias.clone();
            reenrolled.owner_input_generation = Some("replacement-alias".into());
            released.registrations[0].alias = Some(reenrolled.clone());
            let merged = Store::merged(&base, &stale, &released);
            assert_eq!(merged.registrations[0].alias.as_ref(), Some(&reenrolled));
        }
    }

    #[test]
    fn updating_target_retires_both_scopes_but_keeps_unacknowledged_terminal_outcomes() {
        for terminal in [
            NativeTerminal::Injected,
            NativeTerminal::InDoubt,
            NativeTerminal::Refused,
        ] {
            let mut store = Store::default();
            store.add(
                registration(),
                crate::relay::workspace::Secret::new("token"),
            );
            let old = store.registrations[0].clone();
            let mut pin = intent(5);
            pin.owner_input_generation = old.owner_input_generation.clone();
            pin.terminal = Some(terminal);
            let (old_alias, _) = old.alias_credential().unwrap();
            let mut alias_pin = pin.clone();
            alias_pin.recipient_id = old_alias.agent_id.clone();
            alias_pin.delivery_id = "alias-delivery".into();
            alias_pin.owner_input_generation = old_alias.owner_input_generation.clone();
            store.owner_input_intents = Some(vec![pin.clone(), alias_pin.clone()]);
            let mut next = old.clone();
            next.target.id = "new-session".into();
            store.update(next);
            let current = &store.registrations[0];
            assert_ne!(current.owner_input_generation, old.owner_input_generation);
            assert_ne!(
                current.alias.as_ref().unwrap().owner_input_generation,
                old.alias.as_ref().unwrap().owner_input_generation
            );
            assert!(pin.retired(store.retired_owner_inputs.as_ref()));
            assert!(alias_pin.retired(store.retired_owner_inputs.as_ref()));
            for i in 0..crate::relay::store::REMEMBERED_DELIVERIES + 1 {
                store.record_injected(&format!("later-{i}"));
            }
            assert!(store.was_handled(&pin.delivery_id));
            assert!(store.was_handled(&alias_pin.delivery_id));
            assert_eq!(
                store.native_input_terminal(&pin.delivery_id),
                Some(terminal)
            );
            store.acknowledge_owner_input(&pin.base_url, &pin.recipient_id, &pin.delivery_id);
            assert!(!store
                .owner_input_intents
                .as_ref()
                .unwrap()
                .iter()
                .any(|p| p.delivery_id == pin.delivery_id));
        }
    }
    #[test]
    fn renaming_an_alias_preserves_its_scope_while_retargeting_changes_it() {
        let mut store = Store::default();
        store.add(
            registration(),
            crate::relay::workspace::Secret::new("token"),
        );
        let mut renamed = store.registrations[0].clone();
        let generation = renamed
            .alias
            .as_ref()
            .unwrap()
            .owner_input_generation
            .clone();
        renamed.alias.as_mut().unwrap().name = "renamed-only".into();
        store.update(renamed);
        assert_eq!(
            store.registrations[0]
                .alias
                .as_ref()
                .unwrap()
                .owner_input_generation,
            generation
        );
    }
}
