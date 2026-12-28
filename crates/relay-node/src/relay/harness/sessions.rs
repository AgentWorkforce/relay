//! Local session facet of a registered harness. One provider owns a disjoint
//! partition. Only the directory may select targets or assign IDs to results.
use super::messaging::MessagingRegistry;
use crate::relay::{
    activity::{self, SessionActivity},
    local::{LocalInjector, LocalSessions},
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
    super::BUILTINS.iter().filter_map(|r| r.sessions).chain(
        super::extension::installed()
            .iter()
            .map(|e| (SessionPartition::Extension(e.descriptor().id), e.sessions)),
    )
}

pub(crate) fn facet(partition: SessionPartition) -> Option<&'static dyn SessionFacet> {
    registered().find(|(p, _)| *p == partition).map(|(_, s)| s)
}

pub(crate) fn work(local: &LocalSessions, targets: &[Target]) -> HashMap<Target, WorkObservation> {
    let mut result = HashMap::new();
    for (partition, provider) in registered() {
        let batch: Vec<_> = targets.iter().filter(|t| partition.contains(t)).collect();
        if batch.is_empty() {
            continue;
        }
        let mut observations = provider.work(local, &batch);
        for t in batch {
            if let Some(observation) = observations.remove(t) {
                result.insert(t.clone(), observation);
            }
        }
    }
    result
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
