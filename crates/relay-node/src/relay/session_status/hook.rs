//! Minimal local lifecycle observation. A hook can be polled many times.
//! Date the event at helper launch, never at poll or directory-scan time.
use super::fresh;
use crate::relay::{
    process::{start_epoch_ms, ProcessInfo, ProcessTable},
    state::now_ms,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Phase {
    InProgress,
    Idle,
    Unknown,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Hook {
    session: String,
    pid: i32,
    start: u64,
    helper_start: u64,
    at: i64,
    phase: Phase,
}

impl Hook {
    /// A new or malformed optional status field must never break discovery
    /// or a legacy hook waiting for delivery.
    pub(crate) fn optional<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Self>, D::Error> {
        Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).ok())
    }

    pub(crate) fn capture(
        table: &dyn ProcessTable,
        owner: ProcessInfo,
        helper: ProcessInfo,
        session: &str,
        phase: Phase,
    ) -> Option<Self> {
        let at = start_epoch_ms(table.start_clock(), &helper)?;
        if owner.uid != helper.uid
            || owner.start == 0
            || helper.start < owner.start
            || !fresh(at, now_ms())
            || [owner, helper]
                .iter()
                .any(|p| table.zombie(p.pid) || table.process(p.pid) != Some(*p))
        {
            return None;
        }
        Some(Self {
            session: session.into(),
            pid: owner.pid,
            start: owner.start,
            helper_start: helper.start,
            at,
            phase,
        })
    }

    pub(crate) fn sample(&self, owner: ProcessInfo, session: &str) -> Option<(i64, Phase)> {
        (self.session == session
            && self.pid == owner.pid
            && self.start == owner.start
            && self.helper_start >= owner.start
            && fresh(self.at, now_ms()))
        .then_some((self.at, self.phase))
    }

    /// Hold back Idle until a stop is known not to continue. Never
    /// downgrade a newer event when handling a delayed poll.
    pub(crate) fn defer_idle(&mut self, helper: ProcessInfo) -> Option<Self> {
        if self.helper_start != helper.start || self.phase != Phase::Idle {
            return None;
        }
        let idle = self.clone();
        self.phase = Phase::Unknown;
        Some(idle)
    }

    // A delayed stop poll cannot end a newer invocation. Two different events
    // indistinguishable at the kernel's clock resolution are inconclusive.
    pub(crate) fn merge(mut self, old: Option<Self>) -> Self {
        if let Some(old) = old.filter(|h| {
            fresh(h.at, now_ms())
                && h.pid == self.pid
                && h.start == self.start
                && h.session == self.session
        }) {
            if old.helper_start > self.helper_start {
                return old;
            }
            if old.helper_start == self.helper_start && old.phase != self.phase {
                self.phase = Phase::Unknown;
            }
        }
        self
    }
}
