//! Local session facet of a registered harness. One provider owns a disjoint
//! partition. Only the directory may select targets or assign IDs to results.
use super::messaging::MessagingRegistry;
use crate::relay::{
    activity::{self, SessionActivity},
    contract::agents::SessionDetail,
    local::{LocalInjector, LocalSessions},
    session_facts::{AdapterDetails, SessionFacts},
    session_status::{Requests, WorkObservation},
    sessions::{DiscoveredSession, SessionPartition},
    store::Target,
};
use std::{collections::HashMap, path::Path, sync::Arc};

/// All methods except pending run on provider workers or at setup.
/// Pending is a cached, synchronous lookup. Never do I/O or re-enter Relay there.
pub trait SessionFacet: Send + Sync {
    /// None means temporarily unavailable, Some(empty) means all gone.
    fn discover(&self, local: &LocalSessions) -> Option<Vec<DiscoveredSession>>;
    fn discover_with_proof(
        &self,
        local: &LocalSessions,
        _proof: &mut crate::relay::sessions::DiscoveryProof,
    ) -> Option<Vec<DiscoveredSession>> {
        self.discover(local)
    }
    fn retained(&self, _local: &LocalSessions) -> Vec<DiscoveredSession> {
        Vec::new()
    }
    fn work(
        &self,
        _local: &LocalSessions,
        _targets: &[&Target],
    ) -> HashMap<Target, WorkObservation> {
        HashMap::new()
    }
    /// Preserve source timestamps for heartbeats and event logs. Existing
    /// synchronous observers are dated at the start of the sampling pass.
    fn timed_work(
        &self,
        local: &LocalSessions,
        targets: &[&Target],
        started: i64,
    ) -> HashMap<Target, (i64, WorkObservation)> {
        self.work(local, targets)
            .into_iter()
            .map(|(t, v)| (t, (started, v)))
            .collect()
    }
    fn pending(&self, _target: &Target) -> Requests {
        Requests::default()
    }
    /// Optional permission channel. Lookup must be in memory, side-effect free
    /// and scoped to the live incarnation. Status alone never authorizes it.
    fn permission_open(&self, _target: &Target, _reference: &str) -> bool {
        false
    }
    /// A verified machine owner's approve/deny for an exact open reference.
    /// Atomically check and consume it. Return false if no longer current.
    fn decide_permission(&self, _target: &Target, _reference: &str, _approve: bool) -> bool {
        false
    }
    fn activity(&self, _local: &LocalSessions, _rows: &mut [ActivityRow<'_>]) {}
    /// Facts for `sessions.list` rows, from the provider's own records. A
    /// fact they do not hold is `None`, never a guess; a session whose
    /// records could not be read is left out. `git` is read for it.
    fn facts(&self, _local: &LocalSessions, _targets: &[&Target]) -> HashMap<Target, SessionFacts> {
        HashMap::new()
    }
    /// What of `include` the provider's records say of one session, read
    /// when a client asks.
    fn details(
        &self,
        _local: &LocalSessions,
        _target: &Target,
        _include: &[SessionDetail],
    ) -> AdapterDetails {
        AdapterDetails::default()
    }
    fn messaging(&self, _injector: Arc<LocalInjector>) -> MessagingRegistry {
        MessagingRegistry::new()
    }
}

pub struct ActivityRow<'a> {
    pub target: &'a Target,
    pub directory: Option<String>,
    pub activity: SessionActivity,
}

pub(crate) fn registered(
) -> impl DoubleEndedIterator<Item = (SessionPartition, &'static dyn SessionFacet)> {
    super::BUILTINS
        .iter()
        .map(|r| (r.sessions.partition(), r.sessions as &dyn SessionFacet))
        .chain(
            super::extension::installed()
                .iter()
                .map(|e| (SessionPartition::Extension(e.descriptor().id), e.sessions)),
        )
}

pub(crate) fn presentation_partitions() -> Vec<SessionPartition> {
    let mut partitions: Vec<_> = super::BUILTINS
        .iter()
        .map(|r| (r.scan, r.sessions.partition()))
        .collect();
    partitions.extend(
        super::extension::installed()
            .iter()
            .map(|e| (3, SessionPartition::Extension(e.descriptor().id))),
    );
    partitions.sort_by_key(|&(order, _)| order);
    partitions
        .into_iter()
        .map(|(_, partition)| partition)
        .collect()
}

pub(crate) fn display_order(partition: SessionPartition) -> u8 {
    match partition {
        SessionPartition::All => 0,
        SessionPartition::Extension(_) => 15,
        SessionPartition::Reports => 16,
        _ => super::BUILTINS
            .iter()
            .find(|r| r.sessions.partition() == partition)
            .map_or(u8::MAX, |r| r.display),
    }
}

pub(crate) fn messaging(local: Arc<LocalInjector>) -> MessagingRegistry {
    let mut routes = MessagingRegistry::new();
    for e in super::extension::installed().iter().rev() {
        routes.extend_partition(
            SessionPartition::Extension(e.descriptor().id),
            e.sessions.messaging(local.clone()),
        );
    }
    let mut providers: Vec<_> = super::BUILTINS.iter().collect();
    providers.sort_by_key(|r| r.messaging);
    for provider in providers {
        routes.extend_partition(
            provider.sessions.partition(),
            provider.sessions.messaging(local.clone()),
        );
    }
    routes
}

pub(crate) fn facet(partition: SessionPartition) -> Option<&'static dyn SessionFacet> {
    registered().find(|(p, _)| *p == partition).map(|(_, s)| s)
}

pub(crate) fn work(local: &LocalSessions, targets: &[Target]) -> HashMap<Target, WorkObservation> {
    current(timed_work(local, targets, crate::relay::state::now_ms()))
}

/// Legacy callers requesting plain observations cannot see a stale flag.
pub(super) fn current(
    samples: HashMap<Target, (i64, WorkObservation)>,
) -> HashMap<Target, WorkObservation> {
    let now = crate::relay::state::now_ms();
    samples
        .into_iter()
        .filter_map(|(target, (at, sample))| {
            crate::relay::session_status::fresh(at, now).then_some((target, sample))
        })
        .collect()
}

pub(crate) fn timed_work(
    local: &LocalSessions,
    targets: &[Target],
    started: i64,
) -> HashMap<Target, (i64, WorkObservation)> {
    let mut batches = HashMap::<_, Vec<_>>::new();
    for target in targets {
        batches
            .entry(SessionPartition::for_target(target))
            .or_default()
            .push(target);
    }
    let mut result = HashMap::new();
    for (partition, provider) in registered() {
        let Some(batch) = batches.remove(&partition) else {
            continue;
        };
        let mut observations = provider.timed_work(local, &batch, started);
        for t in batch {
            if let Some(observation) = observations.remove(t) {
                result.insert(t.clone(), observation);
            }
        }
    }
    result
}

/// The facts of one partition's sessions, git's included: one entry for
/// each of `sessions`. Where the provider's read failed, its `previous`
/// facts stand.
pub(crate) fn facts(
    local: &LocalSessions,
    partition: SessionPartition,
    sessions: &[(Target, Option<String>)],
    mut previous: HashMap<Target, SessionFacts>,
) -> HashMap<Target, SessionFacts> {
    let targets: Vec<&Target> = sessions.iter().map(|(target, _)| target).collect();
    let mut found =
        facet(partition).map_or_else(HashMap::new, |provider| provider.facts(local, &targets));
    sessions
        .iter()
        .map(|(target, directory)| {
            let mut facts = found
                .remove(target)
                .or_else(|| previous.remove(target))
                .unwrap_or_default();
            facts.git = directory
                .as_deref()
                .filter(|directory| !directory.is_empty())
                .and_then(|directory| activity::checkout(Path::new(directory)))
                .map(|checkout| checkout.git);
            (target.clone(), facts)
        })
        .collect()
}

pub(crate) fn activity(
    local: &LocalSessions,
    sessions: &[(Target, Option<String>)],
) -> HashMap<Target, SessionActivity> {
    let mut batches = HashMap::<_, Vec<_>>::new();
    for (target, directory) in sessions {
        batches
            .entry(SessionPartition::for_target(target))
            .or_default()
            .push(ActivityRow {
                target,
                directory: directory.clone(),
                activity: SessionActivity::default(),
            });
    }
    let mut found = HashMap::new();
    for (partition, mut rows) in batches {
        if let Some(provider) = facet(partition) {
            provider.activity(local, &mut rows);
        }
        for mut row in rows {
            if let Some((repo, branch)) = row
                .directory
                .as_deref()
                .filter(|d| !d.is_empty())
                .and_then(|d| activity::repo_and_branch(Path::new(d)))
            {
                row.activity.repo = Some(repo);
                row.activity.branch = branch;
            }
            found.insert(row.target.clone(), row.activity);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use SessionPartition::*;

    #[test]
    fn discovery_and_public_list_keep_their_distinct_orders() {
        let mut partitions = presentation_partitions();
        partitions.retain(|p| !matches!(p, Extension(_)));
        assert_eq!(
            partitions,
            [
                Codex,
                Claude,
                Grok,
                Muse,
                Pi,
                OpenCode,
                Devin,
                Droid,
                CursorCli,
                Copilot,
                Antigravity,
                Aside,
                OpenClaw,
                Hermes,
            ]
        );
        partitions.sort_by_key(|p| display_order(*p));
        assert_eq!(
            partitions,
            [
                Codex,
                Claude,
                Grok,
                Muse,
                Pi,
                OpenCode,
                Devin,
                CursorCli,
                Copilot,
                OpenClaw,
                Hermes,
                Droid,
                Antigravity,
                Aside,
            ]
        );
    }
}
