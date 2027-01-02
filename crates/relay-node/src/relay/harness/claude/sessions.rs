//! Local Code (including desktop-hosted Code) and cloud session integration.
use crate::relay::{
    activity::{self, AgentTurn},
    harness::{
        messaging::MessagingRegistry,
        sessions::{ActivityRow, SessionFacet},
    },
    local::{LocalInjector, LocalSessions},
    process::ProcessTable,
    session_status::{Requests, SessionWorkState as State, WorkObservation},
    sessions::DiscoveredSession,
    store::Target,
};
use crate::relay::{claude, store::SessionKind};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use super::runtimes;
use crate::relay::{
    contract::agents::SessionNavigation,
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

/// The transcript of `target`, which `session` runs when it is open.
fn transcript(
    config: &claude::ClaudeConfig,
    table: &dyn ProcessTable,
    target: &Target,
    session: Option<&claude::TerminalSession>,
) -> Option<PathBuf> {
    remembered(login(config, session), target, || {
        claude::transcript::path(config, table, &target.id).map(|(path, _)| path)
    })
}

/// The Claude home `session` is signed in to.
fn login<'a>(
    config: &'a claude::ClaudeConfig,
    session: Option<&'a claude::TerminalSession>,
) -> &'a Path {
    session
        .and_then(|s| s.registry.as_deref())
        .and_then(Path::parent)
        .unwrap_or(&config.home)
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
        self.discover_with_owners(local, &mut Default::default())
    }

    fn discover_with_owners(
        &self,
        local: &LocalSessions,
        owners: &mut crate::relay::sessions::SessionOwners,
    ) -> Option<Vec<DiscoveredSession>> {
        let config = local.configuration();
        let mut found = claude::discover_with_owners(&config.claude, local.scan(), owners);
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
                let Some(sample) = statuses.get(&target.id) else {
                    continue;
                };
                let session = records.sessions.iter().find(|s| s.session_id == target.id);
                let asked = sample.state != State::Unknown
                    && transcript(&config.claude, table, target, session)
                        .is_some_and(|path| claude::turn_end::has_open_question(&path));
                result.insert(target.clone(), sample.asking(asked));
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
            let home = login(config, session);
            row.activity.task = activity::claude_task(&home.join("tasks").join(&target.id))
                .or_else(|| {
                    let path = transcript(config, local.processes(), target, session)?;
                    activity::transcript_task(&path)
                })
                .flatten();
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
