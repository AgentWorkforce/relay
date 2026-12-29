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
        let table = local.processes();
        targets
            .iter()
            .copied()
            .filter(|t| t.kind == SessionKind::Aside)
            .filter_map(|t| {
                let at = now_ms();
                let open = aside::in_turn(&local.config.aside, table, local.config.uid, &t.id)?;
                Some((t.clone(), (at, Self(open))))
            })
            .collect()
    }
}
