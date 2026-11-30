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

#[derive(Default, Serialize, Deserialize)]
pub struct IngressRecords {
    incarnations: Vec<Incarnation>,
    retirements: Vec<Retirement>,
    acceptances: Vec<Acceptance>,
}

impl IngressRecords {
    pub fn issue(&mut self, record: Incarnation) -> RecordResult {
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
        if let Some(existing) = self.acceptances.iter().find(|row| {
            row.scope == record.scope && row.event_id == record.event_id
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ingress_records_preserve_the_original_event_through_epoch_retirement() {
        let scope = RuntimeScope {
            workspace_id: "workspace".into(),
            producer_id: "producer".into(),
            session_id: "session".into(),
        };
        let mut records = IngressRecords::default();
        let epoch = Incarnation {
            scope: scope.clone(),
            epoch: "epoch-1".into(),
            issued_at: "2026-11-30T23:00:00Z".into(),
        };
        assert_eq!(records.issue(epoch.clone()), RecordResult::Appended);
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
        assert_eq!(records.accept(event.clone()), RecordResult::Appended);
        assert_eq!(records.retire(Retirement {
            scope, epoch: epoch.epoch, retired_at: "2026-11-30T23:02:00Z".into(),
        }), RecordResult::Appended);
        let mut reopened: IngressRecords =
            serde_json::from_slice(&serde_json::to_vec(&records).unwrap()).unwrap();
        assert_eq!(reopened.accept(event.clone()), RecordResult::Recorded);
        assert_eq!(reopened.accept(Acceptance {
            received_at: "2026-11-30T23:03:00Z".into(), ..event.clone()
        }), RecordResult::Conflict);
        assert_eq!(reopened.accept(Acceptance {
            event_id: "another-event".into(), ..event
        }), RecordResult::Unavailable);
    }
}
