//! Records for native registration incarnations and authenticated pre-wait intake.
//! Callers must establish authority and persist changes before relying on them.
use super::{StoreError, StoreHandle};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, hash::Hash};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RuntimeScope {
    pub workspace_id: String,
    pub producer_id: String,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Incarnation {
    pub scope: RuntimeScope,
    pub epoch: String,
    pub issued_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Retirement {
    pub scope: RuntimeScope,
    pub epoch: String,
    pub retired_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Acceptance {
    pub scope: RuntimeScope,
    pub epoch: String,
    pub event_id: String,
    pub message_id: String,
    pub delivery_id: String,
    pub sender_id: String,
    pub recipient_id: String,
    pub owner_id: String,
    /// Immutable reference to independently authenticated reply-required intent.
    pub intent_id: String,
    pub received_at: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordResult {
    Appended,
    Recorded,
    Conflict,
    Unavailable,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngressRecords {
    incarnations: Vec<Incarnation>,
    retirements: Vec<Retirement>,
    acceptances: Vec<Acceptance>,
}

impl IngressRecords {
    /// Keep immutable history even when an older writer omits this field.
    /// Retain conflicting records so a concurrent writer cannot overwrite them.
    pub(super) fn merged(records: [Option<&Self>; 3]) -> Option<Self> {
        let first = records.into_iter().flatten().next()?;
        if records
            .into_iter()
            .flatten()
            .all(|records| records == first)
        {
            return Some(first.clone());
        }
        Some(Self {
            incarnations: distinct(records.into_iter().flatten().flat_map(|r| &r.incarnations)),
            retirements: distinct(records.into_iter().flatten().flat_map(|r| &r.retirements)),
            acceptances: distinct(records.into_iter().flatten().flat_map(|r| &r.acceptances)),
        })
    }

    fn scope_state(&self, scope: &RuntimeScope) -> Result<Option<&str>, ()> {
        let mut issued = HashSet::new();
        for row in self.incarnations.iter().filter(|row| &row.scope == scope) {
            if !issued.insert(row.epoch.as_str()) {
                return Err(());
            }
        }
        for row in self.retirements.iter().filter(|row| &row.scope == scope) {
            if !issued.remove(row.epoch.as_str()) {
                return Err(());
            }
        }
        if issued.len() > 1 {
            return Err(());
        }

        let mut events = HashSet::new();
        let mut deliveries = HashSet::new();
        for row in self.acceptances.iter().filter(|row| &row.scope == scope) {
            if !events.insert(row.event_id.as_str()) || !deliveries.insert(row.delivery_id.as_str())
            {
                return Err(());
            }
        }
        if self.acceptances.iter().any(|row| {
            &row.scope != scope
                && row.scope.workspace_id == scope.workspace_id
                && deliveries.contains(row.delivery_id.as_str())
        }) {
            return Err(());
        }
        Ok(issued.into_iter().next())
    }

    pub fn issue(&mut self, record: Incarnation) -> RecordResult {
        let Ok(active) = self.scope_state(&record.scope) else {
            return RecordResult::Conflict;
        };
        if let Some(existing) = self
            .incarnations
            .iter()
            .find(|row| row.scope == record.scope && row.epoch == record.epoch)
        {
            return if existing == &record {
                RecordResult::Recorded
            } else {
                RecordResult::Conflict
            };
        }
        if active.is_some() {
            return RecordResult::Conflict;
        }
        self.incarnations.push(record);
        RecordResult::Appended
    }

    pub fn retire(&mut self, record: Retirement) -> RecordResult {
        let Ok(active) = self.scope_state(&record.scope) else {
            return RecordResult::Conflict;
        };
        if let Some(existing) = self
            .retirements
            .iter()
            .find(|row| row.scope == record.scope && row.epoch == record.epoch)
        {
            return if existing == &record {
                RecordResult::Recorded
            } else {
                RecordResult::Conflict
            };
        }
        if active != Some(record.epoch.as_str()) {
            return RecordResult::Unavailable;
        }
        self.retirements.push(record);
        RecordResult::Appended
    }

    fn accept(&mut self, record: Acceptance) -> RecordResult {
        let Ok(active) = self.scope_state(&record.scope) else {
            return RecordResult::Conflict;
        };
        if let Some(existing) = self.acceptances.iter().find(|row| {
            (row.scope == record.scope && row.event_id == record.event_id)
                || (row.scope.workspace_id == record.scope.workspace_id
                    && row.delivery_id == record.delivery_id)
        }) {
            return if existing == &record {
                RecordResult::Recorded
            } else {
                RecordResult::Conflict
            };
        }
        if active != Some(record.epoch.as_str()) {
            return RecordResult::Unavailable;
        }
        self.acceptances.push(record);
        RecordResult::Appended
    }
}

impl StoreHandle {
    /// Record verified intake after checking the latest epoch under the store lock.
    /// A missing journal supplies no authority to accept the event.
    pub fn record_ingress_acceptance(
        &self,
        record: Acceptance,
    ) -> Result<RecordResult, StoreError> {
        self.update_latest(|store| {
            store
                .ingress_records
                .as_mut()
                .map_or(RecordResult::Unavailable, |records| records.accept(record))
        })
    }
}

fn distinct<'a, T: Clone + Eq + Hash + 'a>(rows: impl Iterator<Item = &'a T>) -> Vec<T> {
    let mut seen = HashSet::new();
    rows.filter(|row| seen.insert(*row)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingress_acceptance_remains_unavailable_after_an_offline_legacy_rewrite() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture-store.json");
        let (epoch, event) = fixture_records("workspace", "session", "delivery");
        let writer = StoreHandle::open(path.clone(), "fixture");
        writer
            .update_latest(|store| {
                assert_eq!(
                    store
                        .ingress_records
                        .get_or_insert_with(IngressRecords::default)
                        .issue(epoch),
                    RecordResult::Appended
                );
            })
            .unwrap();
        assert_eq!(
            writer.record_ingress_acceptance(event.clone()).unwrap(),
            RecordResult::Appended
        );
        drop(writer);

        let mut legacy: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(legacy
            .as_object_mut()
            .unwrap()
            .remove("ingress_records")
            .is_some());
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();

        let reopened = StoreHandle::open(path, "fixture");
        assert!(reopened.read(|store| store.ingress_records.is_none()));
        assert_eq!(
            reopened.record_ingress_acceptance(event).unwrap(),
            RecordResult::Unavailable
        );
    }

    #[test]
    fn ingress_acceptance_rejects_retirement_saved_by_another_handle() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture-store.json");
        let writer = StoreHandle::open(path.clone(), "fixture");
        let (epoch, event) = fixture_records("workspace", "session", "delivery");
        assert_eq!(
            writer
                .update_latest(|store| {
                    store
                        .ingress_records
                        .get_or_insert_with(IngressRecords::default)
                        .issue(epoch.clone())
                })
                .unwrap(),
            RecordResult::Appended
        );
        let retiring = StoreHandle::open(path.clone(), "fixture");
        assert_eq!(
            retiring
                .update_latest(
                    |store| store.ingress_records.as_mut().unwrap().retire(Retirement {
                        scope: epoch.scope,
                        epoch: epoch.epoch,
                        retired_at: "2026-11-30T23:02:00Z".into(),
                    })
                )
                .unwrap(),
            RecordResult::Appended
        );
        assert_eq!(
            writer.record_ingress_acceptance(event.clone()).unwrap(),
            RecordResult::Unavailable
        );
        drop(writer);
        drop(retiring);
        let reopened = StoreHandle::open(path, "fixture");
        assert_eq!(
            reopened.record_ingress_acceptance(event).unwrap(),
            RecordResult::Unavailable
        );
    }

    #[test]
    fn ingress_records_preserve_the_original_event_through_epoch_retirement() {
        let scope = RuntimeScope {
            workspace_id: "workspace".into(),
            producer_id: "producer".into(),
            session_id: "session".into(),
        };
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture-store.json");
        let store = StoreHandle::open(path.clone(), "fixture");
        let epoch = Incarnation {
            scope: scope.clone(),
            epoch: "epoch-1".into(),
            issued_at: "2026-11-30T23:00:00Z".into(),
        };
        assert_eq!(
            store
                .update(|store| store
                    .ingress_records
                    .get_or_insert_with(IngressRecords::default)
                    .issue(epoch.clone()))
                .unwrap(),
            RecordResult::Appended
        );
        let event = Acceptance {
            scope: scope.clone(),
            epoch: epoch.epoch.clone(),
            event_id: "event".into(),
            message_id: "message".into(),
            delivery_id: "delivery".into(),
            sender_id: "sender".into(),
            recipient_id: "recipient".into(),
            owner_id: "owner".into(),
            intent_id: "intent".into(),
            received_at: "2026-11-30T23:01:00Z".into(),
        };
        store
            .update(|store| {
                let records = store.ingress_records.as_mut().unwrap();
                assert_eq!(records.accept(event.clone()), RecordResult::Appended);
                assert_eq!(records.accept(event.clone()), RecordResult::Recorded);
                assert_eq!(
                    records.accept(Acceptance {
                        event_id: "another-event".into(),
                        sender_id: "another-sender".into(),
                        owner_id: "another-owner".into(),
                        received_at: "2026-11-30T23:01:01Z".into(),
                        ..event.clone()
                    }),
                    RecordResult::Conflict
                );
                assert_eq!(
                    records.accept(Acceptance {
                        scope: RuntimeScope {
                            session_id: "other-session".into(),
                            ..event.scope.clone()
                        },
                        event_id: "another-event".into(),
                        ..event.clone()
                    }),
                    RecordResult::Conflict
                );
                assert_eq!(
                    records.retire(Retirement {
                        scope,
                        epoch: epoch.epoch,
                        retired_at: "2026-11-30T23:02:00Z".into(),
                    }),
                    RecordResult::Appended
                );
            })
            .unwrap();
        drop(store);
        let reopened = StoreHandle::open(path, "fixture");
        let mut reopened = reopened.read(|store| store.ingress_records.clone().unwrap());
        assert_eq!(reopened.accept(event.clone()), RecordResult::Recorded);
        assert_eq!(
            reopened.accept(Acceptance {
                received_at: "2026-11-30T23:03:00Z".into(),
                ..event.clone()
            }),
            RecordResult::Conflict
        );
        assert_eq!(
            reopened.accept(Acceptance {
                event_id: "another-event".into(),
                delivery_id: "another-delivery".into(),
                ..event
            }),
            RecordResult::Unavailable
        );
    }

    fn fixture_records(
        workspace: &str,
        session: &str,
        delivery: &str,
    ) -> (Incarnation, Acceptance) {
        let scope = RuntimeScope {
            workspace_id: workspace.into(),
            producer_id: "fixture-producer".into(),
            session_id: session.into(),
        };
        let incarnation = Incarnation {
            scope: scope.clone(),
            epoch: "fixture-epoch".into(),
            issued_at: "2026-11-30T23:00:00Z".into(),
        };
        let acceptance = Acceptance {
            scope,
            epoch: incarnation.epoch.clone(),
            event_id: "fixture-event".into(),
            message_id: "fixture-message".into(),
            delivery_id: delivery.into(),
            sender_id: "fixture-sender".into(),
            recipient_id: "fixture-recipient".into(),
            owner_id: "fixture-owner".into(),
            intent_id: "fixture-intent".into(),
            received_at: "2026-11-30T23:01:00Z".into(),
        };
        (incarnation, acceptance)
    }

    #[test]
    fn ingress_records_legacy_none_cannot_remove_history_in_either_merge_shortcut() {
        use crate::relay::store::Store;

        let (incarnation, acceptance) = fixture_records("workspace", "session", "delivery");
        let mut journal = IngressRecords::default();
        assert_eq!(journal.issue(incarnation), RecordResult::Appended);
        assert_eq!(journal.accept(acceptance.clone()), RecordResult::Appended);
        let base = Store {
            ingress_records: Some(journal),
            ..Store::default()
        };
        let mut legacy = base.clone();
        legacy.ingress_records = None;
        for snapshot in [
            Store::merged(&base, &base, &legacy),
            Store::merged(&base, &legacy, &base),
        ] {
            let mut retained = snapshot.ingress_records.expect("append-only history");
            assert_eq!(retained.accept(acceptance.clone()), RecordResult::Recorded);
        }
    }

    #[test]
    fn ingress_records_distinct_event_aliases_conflict_across_sessions_after_reopen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture-store.json");
        let writer = StoreHandle::open(path.clone(), "fixture");
        let (first_epoch, first) = fixture_records("workspace", "first-session", "delivery");
        let (second_epoch, mut second) = fixture_records("workspace", "second-session", "delivery");
        second.event_id = "second-event".into();
        writer
            .update(|store| {
                let records = store
                    .ingress_records
                    .get_or_insert_with(IngressRecords::default);
                assert_eq!(records.issue(first_epoch), RecordResult::Appended);
                assert_eq!(records.issue(second_epoch), RecordResult::Appended);
            })
            .unwrap();

        let other_writer = StoreHandle::open(path.clone(), "fixture");
        writer
            .update(|store| {
                assert_eq!(
                    store
                        .ingress_records
                        .as_mut()
                        .unwrap()
                        .accept(first.clone()),
                    RecordResult::Appended
                );
            })
            .unwrap();
        other_writer
            .update(|store| {
                assert_eq!(
                    store
                        .ingress_records
                        .as_mut()
                        .unwrap()
                        .accept(second.clone()),
                    RecordResult::Appended
                );
            })
            .unwrap();
        drop(writer);
        drop(other_writer);

        let reopened = StoreHandle::open(path, "fixture");
        reopened
            .update(|store| {
                let records = store.ingress_records.as_mut().unwrap();
                assert_eq!(records.acceptances.len(), 2);
                assert_eq!(records.accept(first), RecordResult::Conflict);
                assert_eq!(records.accept(second), RecordResult::Conflict);
                let (independent_epoch, independent) =
                    fixture_records("workspace", "independent-session", "independent-delivery");
                assert_eq!(records.issue(independent_epoch), RecordResult::Appended);
                assert_eq!(records.accept(independent), RecordResult::Appended);
            })
            .unwrap();
    }

    #[test]
    fn ingress_records_concurrent_attribution_conflict_survives_real_reopen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture-store.json");
        let writer = StoreHandle::open(path.clone(), "fixture");
        let (incarnation, original) = fixture_records("workspace", "session", "delivery");
        assert_eq!(
            writer
                .update(|store| {
                    store
                        .ingress_records
                        .get_or_insert_with(IngressRecords::default)
                        .issue(incarnation)
                })
                .unwrap(),
            RecordResult::Appended,
        );
        let other_writer = StoreHandle::open(path.clone(), "fixture");
        assert_eq!(
            writer
                .update(|store| store
                    .ingress_records
                    .as_mut()
                    .unwrap()
                    .accept(original.clone()))
                .unwrap(),
            RecordResult::Appended,
        );
        let conflicting = Acceptance {
            received_at: "2026-11-30T23:01:01Z".into(),
            ..original.clone()
        };
        // Both writers saw the issued epoch before either event was written.
        other_writer
            .update(|store| {
                assert_eq!(
                    store.ingress_records.as_mut().unwrap().accept(conflicting),
                    RecordResult::Appended,
                );
            })
            .unwrap();
        drop(writer);
        drop(other_writer);

        let reopened = StoreHandle::open(path, "fixture");
        reopened
            .update(|store| {
                let records = store.ingress_records.as_mut().unwrap();
                assert_eq!(records.acceptances.len(), 2);
                let mut another_event = original.clone();
                another_event.event_id = "another-event".into();
                assert_eq!(records.accept(original), RecordResult::Conflict);
                assert_eq!(records.accept(another_event), RecordResult::Conflict);
                let (separate_epoch, separate_event) =
                    fixture_records("other-workspace", "other-session", "other-delivery");
                assert_eq!(records.issue(separate_epoch), RecordResult::Appended);
                assert_eq!(records.accept(separate_event), RecordResult::Appended);
            })
            .unwrap();
    }
}
