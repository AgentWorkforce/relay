//! An Aside chat's work is read from the daemon's own record of its newest
//! turn, only while this user's Aside daemon runs. A closed Aside, unreadable
//! state and a chat a person cannot put on the relay give no observation.
use super::*;
use crate::relay::aside;

pub(crate) struct Evidence(bool);

impl Evidence {
    pub(super) fn map(&self) -> WorkObservation {
        observed(if self.0 {
            State::InProgress
        } else {
            State::Idle
        })
    }
}

impl KindEvidence for Evidence {
    fn collect(local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, (i64, Self)> {
        let ids: Vec<&str> = targets
            .iter()
            .filter(|t| t.kind == SessionKind::Aside)
            .map(|t| t.id.as_str())
            .collect();
        // Read before the chats: the observation is never newer than its data.
        let at = now_ms();
        aside::in_turn(
            &local.config.aside,
            local.processes(),
            local.config.uid,
            &ids,
        )
        .into_iter()
        .map(|(id, open)| (Target::new(SessionKind::Aside, id), (at, Self(open))))
        .collect()
    }
}
