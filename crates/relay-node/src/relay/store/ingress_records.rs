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
}
