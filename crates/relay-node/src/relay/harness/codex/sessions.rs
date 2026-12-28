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
    session_status::{
        Requests, SessionWorkSource as Source, SessionWorkState as State, WorkObservation,
    },
    sessions::DiscoveredSession,
    store::Target,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) struct Sessions;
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

impl SessionFacet for Sessions {
    fn discover(&self, local: &LocalSessions) -> Option<Vec<DiscoveredSession>> {
        local.codex_sessions()
    }
    fn retained(&self, local: &LocalSessions) -> Vec<DiscoveredSession> {
        local.retained_codex()
    }
    fn pending(&self, target: &Target) -> Requests {
        codex::app_server::drive::work_requests(&target.id)
    }

    fn work(&self, local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, WorkObservation> {
        // A recent database row or a window alone is insufficient.
        let ids = targets.iter().map(|t| t.id.to_lowercase()).collect();
        let held: std::collections::HashSet<_> =
            codex::processes::process_sessions(local.scan(), local.configuration().uid, &ids)
                .into_iter()
                .map(|p| p.thread)
                .collect();
        let path = paths(local);
        let mut result = HashMap::new();
        for &target in targets {
            if !held.contains(&target.id.to_lowercase()) {
                continue;
            }
            if let Some(summary) = path(target).and_then(|p| RolloutSummary::read(&p)) {
                result.insert(
                    target.clone(),
                    WorkObservation {
                        state: summary.work_state(),
                        source: Source::CodexRollout,
                    },
                );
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

    fn messaging(&self, injector: Arc<LocalInjector>) -> MessagingRegistry {
        crate::relay::local::messaging::codex_routes(injector)
    }
}
