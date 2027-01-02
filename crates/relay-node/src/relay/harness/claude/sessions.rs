//! Local Code (including desktop-hosted Code) and cloud session integration.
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
use crate::relay::{claude, store::SessionKind};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{
    facts::{self, Transcript},
    runtimes,
};
use crate::relay::{
    contract::agents::{SessionDetail, SessionNavigation, SessionPermissions},
    harness::runtime::{self, ApprovalChannel, BuiltinSessions},
};

pub(super) struct Sessions;
impl BuiltinSessions for Sessions {
    fn partition(&self) -> crate::relay::sessions::SessionPartition {
        crate::relay::sessions::SessionPartition::Claude
    }

    fn mobile_reply<'a>(
        &self,
        core: &'a crate::relay::daemon::Core,
        registration: &'a crate::relay::store::Registration,
        delivery: &'a crate::relay::delivery::policy::Delivery,
    ) -> futures_util::future::BoxFuture<'a, Option<crate::relay::spawn::drive::OwnerReply>> {
        Box::pin(core.mobile_permission_reply(registration, delivery))
    }

    fn channel(&self, target: &Target) -> Option<&'static ApprovalChannel> {
        (target.kind == crate::relay::store::SessionKind::ClaudeTerminal)
            .then_some(runtimes::MANAGED.approvals)
            .flatten()
    }
    fn navigate(&self, local: &LocalSessions, target: &Target) -> SessionNavigation {
        runtimes::navigate(local, target)
    }
}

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

fn transcript(local: &LocalSessions, home: &Path, target: &Target) -> Option<PathBuf> {
    remembered(home, target, || {
        claude::transcript::path(&local.configuration().claude, local.processes(), &target.id)
            .map(|(path, _)| path)
    })
}

pub(super) fn registry(status: Option<&str>) -> State {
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
        self.discover_with_proof(local, &mut Default::default())
    }

    fn discover_with_proof(
        &self,
        local: &LocalSessions,
        proof: &mut crate::relay::sessions::DiscoveryProof,
    ) -> Option<Vec<DiscoveredSession>> {
        let config = local.configuration();
        let mut found =
            claude::discover_with_owners(&config.claude, local.scan(), &mut proof.owners);
        crate::relay::claude_web::extend(config, &mut found);
        Some(found)
    }

    fn pending(&self, target: &Target) -> Requests {
        self.channel(target)
            .map(|c| (c.pending)(&target.id))
            .unwrap_or_default()
    }

    fn work(&self, local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, WorkObservation> {
        let mut result = HashMap::new();
        if !targets
            .iter()
            .any(|t| t.kind == SessionKind::ClaudeTerminal)
        {
            return result;
        }
        let (config, table) = (local.configuration(), local.processes());
        let records = claude::registry(&config.claude, table);
        let mut statuses = HashMap::new();
        for session in &records.sessions {
            if runtimes::current(config, table, session).is_none() {
                continue;
            }
            let adapter = runtimes::classify(config, table, &records, session);
            if let Some(observe) = adapter.status {
                statuses
                    .entry(&session.session_id)
                    .and_modify(|old: &mut WorkObservation| old.state = State::Unknown)
                    .or_insert_with(|| observe(session));
            }
        }
        for &target in targets {
            if target.kind == SessionKind::ClaudeTerminal {
                if let Some(sample) = statuses.get(&target.id) {
                    result.insert(target.clone(), *sample);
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
                .or_else(|| activity::transcript_task(&transcript(local, home, target)?))
                .flatten();
        }
    }

    fn facts(&self, local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, SessionFacts> {
        let config = &local.configuration().claude;
        let desktop = config.app_sessions.as_deref().and_then(Path::parent);
        let desktop = desktop.map(|root| root.join("claude-code-sessions"));
        let mut listed = BTreeSet::new();
        let facts = targets
            .iter()
            .filter(|target| target.kind == SessionKind::ClaudeTerminal)
            .filter_map(|&target| {
                let said = match transcript(local, &config.home, target) {
                    Some(path) => {
                        let said = Transcript::read(&path);
                        listed.insert(path);
                        Some(said?)
                    }
                    None => None,
                };
                let parent = desktop
                    .as_deref()
                    .and_then(|root| facts::desktop_parent(root, &target.id))
                    .map(|id| Target::new(SessionKind::ClaudeTerminal, id));
                let facts = SessionFacts {
                    git: None,
                    links: said.as_ref().map(Transcript::links),
                    model: said.as_ref().and_then(|t| t.model.clone()),
                    created_at_ms: said.as_ref().and_then(|t| t.created_at_ms),
                    parent,
                };
                Some((target.clone(), facts))
            })
            .collect();
        facts::keep_only(&listed);
        facts
    }

    fn details(
        &self,
        local: &LocalSessions,
        target: &Target,
        include: &[SessionDetail],
    ) -> AdapterDetails {
        if target.kind != SessionKind::ClaudeTerminal {
            return AdapterDetails::default();
        }
        let config = &local.configuration().claude;
        let path = transcript(local, &config.home, target);
        // A second login keeps its task lists beside its own transcripts:
        // `<login>/projects/<folder>/<id>.jsonl`.
        let login = path
            .as_deref()
            .and_then(|path| path.ancestors().nth(3))
            .unwrap_or(&config.home);
        let tasks = || {
            activity::claude_tasks(&login.join("tasks").join(&target.id))
                .filter(|items| !items.is_empty())
                .or_else(|| activity::transcript_tasks(path.as_deref()?))
                .map(|items| session_facts::tasks(&items))
        };
        let permissions = || {
            let mode = Transcript::read(path.as_deref()?)?.permission_mode?;
            Some(SessionPermissions {
                approvals: Some(mode),
                sandbox: None,
            })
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
