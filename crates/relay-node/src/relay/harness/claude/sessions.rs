//! Local Code (including desktop-hosted Code) and cloud session integration.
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
use crate::relay::{claude, store::SessionKind};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) struct Sessions;
/// Transcripts found before, by session: finding one can scan every
/// project folder, and a session's transcript does not move.
static TRANSCRIPTS: std::sync::LazyLock<std::sync::Mutex<HashMap<(PathBuf, Target), PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

fn remembered(
    home: &Path,
    target: &Target,
    find: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let key = (home.to_path_buf(), target.clone());
    let mut known = TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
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

fn registry(status: Option<&str>) -> State {
    match status {
        Some("busy" | "working") => State::Working,
        Some("idle" | "shell") => State::Idle,
        Some("waiting_for_permission" | "waiting_for_approval") => State::WaitingForApproval,
        Some("waiting_for_input" | "waiting_for_user_input") => State::NeedsInput,
        Some("failed") => State::Failed,
        _ => State::Unknown,
    }
}

impl SessionFacet for Sessions {
    fn discover(&self, local: &LocalSessions) -> Option<Vec<DiscoveredSession>> {
        let config = local.configuration();
        let mut found = claude::discover(&config.claude, local.scan());
        crate::relay::claude_web::extend(config, &mut found);
        Some(found)
    }

    fn pending(&self, target: &Target) -> Requests {
        if target.kind == SessionKind::ClaudeTerminal {
            super::requests::work_requests(&target.id)
        } else {
            Requests::default()
        }
    }

    fn work(&self, local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, WorkObservation> {
        let mut result = HashMap::new();
        if !targets
            .iter()
            .any(|t| t.kind == SessionKind::ClaudeTerminal)
        {
            return result;
        }
        let mut statuses = HashMap::new();
        for session in claude::terminal_sessions(&local.configuration().claude, local.processes()) {
            statuses
                .entry(session.session_id)
                .and_modify(|old| *old = State::Unknown)
                .or_insert_with(|| registry(session.status.as_deref()));
        }
        for &target in targets {
            if target.kind == SessionKind::ClaudeTerminal {
                if let Some(state) = statuses.get(&target.id) {
                    result.insert(
                        target.clone(),
                        WorkObservation {
                            state: *state,
                            source: Source::ClaudeRegistry,
                        },
                    );
                }
            }
        }
        result
    }

    fn activity(&self, local: &LocalSessions, rows: &mut [ActivityRow<'_>]) {
        if !rows
            .iter()
            .any(|row| row.target.kind == SessionKind::ClaudeTerminal)
        {
            return;
        }
        let config = &local.configuration().claude;
        let live: HashMap<_, _> = claude::terminal_sessions(config, local.processes())
            .into_iter()
            .map(|s| (s.session_id.clone(), s))
            .collect();
        for row in rows
            .iter_mut()
            .filter(|row| row.target.kind == SessionKind::ClaudeTerminal)
        {
            let target = row.target;
            let session = live.get(&target.id);
            if row.directory.is_none() {
                row.directory = session.and_then(|s| s.cwd.clone());
            }
            row.activity.turn = session.and_then(|s| match s.status.as_deref() {
                Some("busy") => Some(AgentTurn::Working),
                _ if s.is_idle() => Some(AgentTurn::Idle),
                _ => None,
            });
            let home = session
                .and_then(|s| s.registry.as_deref())
                .and_then(Path::parent)
                .unwrap_or(&config.home);
            row.activity.task = activity::claude_task(&home.join("tasks").join(&target.id))
                .or_else(|| {
                    let path = remembered(home, target, || {
                        claude::transcript::path(config, local.processes(), &target.id)
                            .map(|(path, _)| path)
                    })?;
                    activity::transcript_task(&path)
                })
                .flatten();
        }
    }

    fn messaging(&self, injector: Arc<LocalInjector>) -> MessagingRegistry {
        crate::relay::local::messaging::claude_routes(injector)
    }
}

#[test]
fn only_explicit_registry_states_are_work_evidence() {
    for (value, expected) in [
        ("waiting", State::Unknown),
        ("running", State::Unknown),
        ("busy", State::Working),
        ("waiting_for_approval", State::WaitingForApproval),
        ("shell", State::Idle),
    ] {
        assert_eq!(registry(Some(value)), expected);
    }
    assert_eq!(registry(None), State::Unknown);
}
