//! Pi and OMP share extension code, never a runtime directory or recipient.
use super::*;
use crate::relay::pi::{self, PiConfig};

pub(crate) struct Evidence(bool);

impl Evidence {
    pub(super) fn map(&self) -> WorkObservation {
        observed(if self.0 {
            State::Idle
        } else {
            State::InProgress
        })
    }
}

fn config(local: &LocalSessions, kind: SessionKind) -> Option<&PiConfig> {
    match kind {
        SessionKind::Pi => Some(&local.config.pi),
        SessionKind::Omp => Some(&local.config.omp),
        _ => None,
    }
}

impl KindEvidence for Evidence {
    fn collect(local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, (i64, Self)> {
        let mut result = HashMap::new();
        let table = local.processes();
        for kind in [SessionKind::Pi, SessionKind::Omp] {
            let Some(config) = config(local, kind) else {
                continue;
            };
            if !targets.iter().any(|t| t.kind == kind) {
                continue;
            }
            for binding in pi::bindings(config, table, local.config.uid) {
                let target = Target::new(kind, binding.session_id());
                if !targets.contains(&&target) {
                    continue;
                }
                if let Some((at, idle)) = binding.idle_sample(kind, local.config.uid) {
                    result.insert(target, (at, Self(idle)));
                }
            }
        }
        result
    }
    fn owner(local: &LocalSessions, target: &Target) -> Option<ProcessInfo> {
        let table = local.processes();
        let binding = pi::binding(
            config(local, target.kind)?,
            table,
            local.config.uid,
            &target.id,
        )?;
        let (pid, start) = binding.holder()?;
        table
            .process(pid)
            .filter(|p| p.start == start && p.uid == local.config.uid && table.has_terminal(pid))
    }
}
