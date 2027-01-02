//! One Codex session route for CLI and app-server threads, across shared homes.
use crate::relay::codex::{
    self,
    rollout::{self, RolloutSummary, TurnOutcome},
};
use crate::relay::{
    activity::{self, AgentTurn},
    harness::{
        messaging::MessagingRegistry,
        sessions::{ActivityRow, SessionFacet},
    },
    local::{LocalInjector, LocalSessions},
    session_facts::{self, AdapterDetails, SessionFacts},
    session_status::{Requests, SessionWorkState as State, WorkObservation},
    sessions::DiscoveredSession,
    store::Target,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::runtimes;
use crate::relay::{
    contract::agents::{SessionDetail, SessionNavigation},
    harness::runtime::{self, ApprovalChannel, BuiltinSessions},
};

pub(super) struct Sessions;
impl BuiltinSessions for Sessions {
    fn partition(&self) -> crate::relay::sessions::SessionPartition {
        crate::relay::sessions::SessionPartition::Codex
    }

    fn mobile_reply<'a>(
        &self,
        core: &'a crate::relay::daemon::Core,
        registration: &'a crate::relay::store::Registration,
        delivery: &'a crate::relay::delivery::policy::Delivery,
    ) -> futures_util::future::BoxFuture<'a, Option<crate::relay::spawn::drive::OwnerReply>> {
        Box::pin(core.codex_mobile_reply(registration, delivery))
    }

    fn channel(&self, target: &Target) -> Option<&'static ApprovalChannel> {
        (target.kind == crate::relay::store::SessionKind::Codex)
            .then_some(runtimes::MANAGED.approvals)
            .flatten()
    }
    fn navigate(&self, local: &LocalSessions, target: &Target) -> SessionNavigation {
        runtimes::navigate(local, target)
    }
}

/// Codex rollouts found before, by the Codex home they were found in and
/// the thread: a home turned off, or a thread proven in another home, never
/// reaches a path found in the old one.
static ROLLOUTS: std::sync::LazyLock<std::sync::Mutex<HashMap<(PathBuf, Target), PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

fn remembered_rollout(
    home: &Path,
    target: &Target,
    find: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let key = (home.to_path_buf(), target.clone());
    let mut known = ROLLOUTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = known.get(&key).filter(|path| path.is_file()) {
        return Some(path.clone());
    }
    let path = find()?;
    if known.len() >= 512 {
        known.clear();
    }
    known.insert(key, path.clone());
    Some(path)
}

fn paths(local: &LocalSessions) -> impl Fn(&Target) -> Option<PathBuf> + '_ {
    let homes = local.rollout_homes();
    move |target| {
        let config = homes(&target.id)?;
        remembered_rollout(&config.home, target, || {
            rollout::rollout_path(&config, &target.id)
        })
    }
}

impl RolloutSummary {
    pub(crate) fn work_state(&self) -> State {
        if self.active_turn.is_some() {
            return State::InProgress;
        }
        match self.latest_outcome() {
            Some(TurnOutcome::Aborted { .. }) => State::Interrupted,
            Some(TurnOutcome::Completed { .. }) => State::Idle,
            None => State::Unknown,
        }
    }
}

// Discovery and work use identical home and process proofs. The
// discovery scan supplies the cache epoch without reading any rollout.
fn holders(
    local: &LocalSessions,
    homes: &HashMap<String, codex::CodexConfig>,
) -> HashMap<String, Vec<codex::processes::CodexProcessSession>> {
    let (table, uid) = (local.scan(), local.configuration().uid);
    let mut held = HashMap::<_, Vec<_>>::new();
    for record in codex::processes::sessions_in_homes(table, uid, homes) {
        if table
            .process(record.pid)
            .is_some_and(|p| p.start == record.start && p.uid == uid && !table.zombie(p.pid))
        {
            held.entry(record.thread.clone()).or_default().push(record);
        }
    }
    held
}

impl SessionFacet for Sessions {
    fn discover(&self, local: &LocalSessions) -> Option<Vec<DiscoveredSession>> {
        local.codex_sessions()
    }
    fn discover_with_proof(
        &self,
        local: &LocalSessions,
        proof: &mut crate::relay::sessions::DiscoveryProof,
    ) -> Option<Vec<DiscoveredSession>> {
        let rows = self.discover(local)?;
        let home = local.just_listed_homes();
        let homes = rows
            .iter()
            .filter_map(|r| Some((r.target.id.to_lowercase(), home(&r.target.id)?)))
            .collect();
        let (table, uid) = (local.scan(), local.configuration().uid);
        let held = holders(local, &homes);
        for row in &rows {
            if let Some(records) = held.get(&row.target.id.to_lowercase()) {
                if let Some((_, p)) = runtimes::owner(table, uid, records) {
                    proof
                        .owners
                        .insert(row.target.clone(), (p.pid, Some(p.start.to_string())));
                }
            }
        }
        // The list is Codex's recent threads, running or not.
        let idle = || rows.iter().filter(|row| !row.live);
        let threads = idle().map(|row| row.target.id.to_lowercase()).collect();
        let unheld = codex::processes::unheld_threads(table, uid, &threads);
        proof.ended.extend(
            idle()
                .filter(|row| unheld.contains(&row.target.id.to_lowercase()))
                .map(|row| row.target.clone()),
        );
        Some(rows)
    }
    fn retained(&self, local: &LocalSessions) -> Vec<DiscoveredSession> {
        local.retained_codex()
    }
    fn pending(&self, target: &Target) -> Requests {
        self.channel(target)
            .map(|c| (c.pending)(&target.id))
            .unwrap_or_default()
    }

    fn work(&self, local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, WorkObservation> {
        // A recent database row or a window alone is insufficient.
        let home = local.rollout_homes();
        let homes = targets
            .iter()
            .filter_map(|t| Some((t.id.to_lowercase(), home(&t.id)?)))
            .collect();
        let (table, uid) = (local.scan(), local.configuration().uid);
        let held = holders(local, &homes);
        let mut result = HashMap::new();
        for &target in targets {
            let id = target.id.to_lowercase();
            let Some(records) = held.get(&id) else {
                continue;
            };
            let adapter = runtimes::observing(table, uid, records, &target.id);
            let config = &homes[&id];
            let path = remembered_rollout(&config.home, target, || {
                rollout::rollout_path(config, &target.id)
            })
            .and_then(|p| p.canonicalize().ok())
            .filter(|p| {
                config
                    .home
                    .canonicalize()
                    .is_ok_and(|root| p.starts_with(root))
            });
            if let (Some(observe), Some(summary)) =
                (adapter.status, path.and_then(|p| RolloutSummary::read(&p)))
            {
                result.insert(target.clone(), observe(&summary));
            }
        }
        result
    }

    fn activity(&self, local: &LocalSessions, rows: &mut [ActivityRow<'_>]) {
        let resolve = paths(local);
        for row in rows {
            if let Some(path) = resolve(row.target) {
                row.activity.turn = RolloutSummary::read(&path).map(|summary| {
                    if summary.is_idle() {
                        AgentTurn::Idle
                    } else {
                        AgentTurn::Working
                    }
                });
                row.activity.task = activity::transcript_task(&path).flatten();
            }
        }
    }

    fn facts(&self, local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, SessionFacts> {
        let home = local.rollout_homes();
        targets
            .iter()
            .filter_map(|&target| {
                let facts = codex::threads::facts(&home(&target.id)?, &target.id)?;
                Some((target.clone(), facts))
            })
            .collect()
    }

    fn details(
        &self,
        local: &LocalSessions,
        target: &Target,
        include: &[SessionDetail],
    ) -> AdapterDetails {
        let tasks = || {
            let items = activity::transcript_tasks(&paths(local)(target)?)?;
            Some(session_facts::tasks(&items))
        };
        let permissions = || {
            let home = local.rollout_homes()(&target.id)?;
            codex::threads::permissions(&home, &target.id)
        };
        AdapterDetails {
            tasks: include
                .contains(&SessionDetail::Tasks)
                .then(tasks)
                .flatten(),
            permissions: include
                .contains(&SessionDetail::Permissions)
                .then(permissions)
                .flatten(),
        }
    }

    fn messaging(&self, injector: Arc<LocalInjector>) -> MessagingRegistry {
        runtime::routes(
            runtimes::ALL,
            self.partition(),
            injector,
            runtimes::message_runtime,
        )
    }
}
