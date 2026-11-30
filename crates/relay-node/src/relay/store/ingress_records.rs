//! Records for native registration incarnations and authenticated pre-wait intake.
//! Callers must establish authority and persist changes before relying on them.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeScope {
    pub workspace_id: String,
    pub producer_id: String,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incarnation {
    pub scope: RuntimeScope,
    pub epoch: String,
    pub issued_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retirement {
    pub scope: RuntimeScope,
    pub epoch: String,
    pub retired_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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
        let mut merged = None;
        for records in records.into_iter().flatten() {
            let merged = merged.get_or_insert_with(Self::default);
            append_distinct(&mut merged.incarnations, &records.incarnations);
            append_distinct(&mut merged.retirements, &records.retirements);
            append_distinct(&mut merged.acceptances, &records.acceptances);
        }
        merged
    }

    fn unambiguous(&self, scope: &RuntimeScope) -> bool {
        let incarnations = self.incarnations.iter().filter(|row| &row.scope == scope);
        let retirements = self.retirements.iter().filter(|row| &row.scope == scope);
        let acceptances = self.acceptances.iter().filter(|row| &row.scope == scope);
        !repeated(incarnations.clone().map(|row| row.epoch.as_str()))
            && !repeated(retirements.map(|row| row.epoch.as_str()))
            && !repeated(acceptances.clone().map(|row| row.event_id.as_str()))
            && acceptances.clone().all(|row| {
                self.acceptances.iter().filter(|other| {
                    other.scope.workspace_id == row.scope.workspace_id
                        && other.delivery_id == row.delivery_id
                }).take(2).count() == 1
            })
            && incarnations.filter(|row| self.active(scope, &row.epoch)).take(2).count() < 2
    }

    pub fn issue(&mut self, record: Incarnation) -> RecordResult {
        if !self.unambiguous(&record.scope) {
            return RecordResult::Conflict;
        }
        if let Some(existing) = self.incarnations.iter().find(|row| {
            row.scope == record.scope && row.epoch == record.epoch
        }) {
            return if existing == &record { RecordResult::Recorded } else { RecordResult::Conflict };
        }
        if self.incarnations.iter().any(|row| {
            row.scope == record.scope && self.active(&row.scope, &row.epoch)
        }) {
            return RecordResult::Conflict;
        }
        self.incarnations.push(record);
        RecordResult::Appended
    }

    pub fn retire(&mut self, record: Retirement) -> RecordResult {
        if !self.unambiguous(&record.scope) {
            return RecordResult::Conflict;
        }
        if let Some(existing) = self.retirements.iter().find(|row| {
            row.scope == record.scope && row.epoch == record.epoch
        }) {
            return if existing == &record { RecordResult::Recorded } else { RecordResult::Conflict };
        }
        if !self.active(&record.scope, &record.epoch) {
            return RecordResult::Unavailable;
        }
        self.retirements.push(record);
        RecordResult::Appended
    }

    pub fn accept(&mut self, record: Acceptance) -> RecordResult {
        if !self.unambiguous(&record.scope) {
            return RecordResult::Conflict;
        }
        if let Some(existing) = self.acceptances.iter().find(|row| {
            (row.scope == record.scope && row.event_id == record.event_id)
                || (row.scope.workspace_id == record.scope.workspace_id
                    && row.delivery_id == record.delivery_id)
        }) {
            return if existing == &record { RecordResult::Recorded } else { RecordResult::Conflict };
        }
        if !self.active(&record.scope, &record.epoch) {
            return RecordResult::Unavailable;
        }
        self.acceptances.push(record);
        RecordResult::Appended
    }

    fn active(&self, scope: &RuntimeScope, epoch: &str) -> bool {
        self.incarnations.iter().any(|row| row.scope == *scope && row.epoch == epoch)
            && !self.retirements.iter().any(|row| row.scope == *scope && row.epoch == epoch)
    }
}

fn append_distinct<T: Clone + PartialEq>(target: &mut Vec<T>, source: &[T]) {
    for item in source {
        if !target.contains(item) {
            target.push(item.clone());
        }
    }
}

fn repeated<'a>(values: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = std::collections::HashSet::new();
    for value in values {
        if !seen.insert(value) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::StoreHandle;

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
            store.update(|store| store.ingress_records.get_or_insert_with(IngressRecords::default).issue(epoch.clone())).unwrap(),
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
        store.update(|store| {
            let records = store.ingress_records.as_mut().unwrap();
            assert_eq!(records.accept(event.clone()), RecordResult::Appended);
            assert_eq!(records.accept(event.clone()), RecordResult::Recorded);
            assert_eq!(records.accept(Acceptance {
                event_id: "another-event".into(),
                sender_id: "another-sender".into(),
                owner_id: "another-owner".into(),
                received_at: "2026-11-30T23:01:01Z".into(),
                ..event.clone()
            }), RecordResult::Conflict);
            assert_eq!(records.accept(Acceptance {
                scope: RuntimeScope { session_id: "other-session".into(), ..event.scope.clone() },
                event_id: "another-event".into(),
                ..event.clone()
            }), RecordResult::Conflict);
            assert_eq!(records.retire(Retirement {
                scope, epoch: epoch.epoch, retired_at: "2026-11-30T23:02:00Z".into(),
            }), RecordResult::Appended);
        }).unwrap();
        drop(store);
        let reopened = StoreHandle::open(path, "fixture");
        let mut reopened = reopened.read(|store| store.ingress_records.clone().unwrap());
        assert_eq!(reopened.accept(event.clone()), RecordResult::Recorded);
        assert_eq!(reopened.accept(Acceptance {
            received_at: "2026-11-30T23:03:00Z".into(), ..event.clone()
        }), RecordResult::Conflict);
        assert_eq!(reopened.accept(Acceptance {
            event_id: "another-event".into(), delivery_id: "another-delivery".into(), ..event
        }), RecordResult::Unavailable);
    }

    fn fixture_records(workspace: &str, session: &str, delivery: &str) -> (Incarnation, Acceptance) {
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
        writer.update(|store| {
            let records = store.ingress_records.get_or_insert_with(IngressRecords::default);
            assert_eq!(records.issue(first_epoch), RecordResult::Appended);
            assert_eq!(records.issue(second_epoch), RecordResult::Appended);
        }).unwrap();

        let other_writer = StoreHandle::open(path.clone(), "fixture");
        writer.update(|store| {
            assert_eq!(store.ingress_records.as_mut().unwrap().accept(first.clone()), RecordResult::Appended);
        }).unwrap();
        other_writer.update(|store| {
            assert_eq!(store.ingress_records.as_mut().unwrap().accept(second.clone()), RecordResult::Appended);
        }).unwrap();
        drop(writer);
        drop(other_writer);

        let reopened = StoreHandle::open(path, "fixture");
        reopened.update(|store| {
            let records = store.ingress_records.as_mut().unwrap();
            assert_eq!(records.acceptances.len(), 2);
            assert_eq!(records.accept(first), RecordResult::Conflict);
            assert_eq!(records.accept(second), RecordResult::Conflict);
            let (independent_epoch, independent) =
                fixture_records("workspace", "independent-session", "independent-delivery");
            assert_eq!(records.issue(independent_epoch), RecordResult::Appended);
            assert_eq!(records.accept(independent), RecordResult::Appended);
        }).unwrap();
    }

    #[test]
    fn ingress_records_concurrent_attribution_conflict_survives_real_reopen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("fixture-store.json");
        let writer = StoreHandle::open(path.clone(), "fixture");
        let (incarnation, original) = fixture_records("workspace", "session", "delivery");
        assert_eq!(
            writer.update(|store| {
                store.ingress_records.get_or_insert_with(IngressRecords::default).issue(incarnation)
            }).unwrap(),
            RecordResult::Appended,
        );
        let other_writer = StoreHandle::open(path.clone(), "fixture");
        assert_eq!(
            writer.update(|store| store.ingress_records.as_mut().unwrap().accept(original.clone())).unwrap(),
            RecordResult::Appended,
        );
        let conflicting = Acceptance {
            received_at: "2026-11-30T23:01:01Z".into(),
            ..original.clone()
        };
        // Both writers saw the issued epoch before either event was written.
        other_writer.update(|store| {
            assert_eq!(
                store.ingress_records.as_mut().unwrap().accept(conflicting),
                RecordResult::Appended,
            );
        }).unwrap();
        drop(writer);
        drop(other_writer);

        let reopened = StoreHandle::open(path, "fixture");
        reopened.update(|store| {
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
        }).unwrap();
    }

}
