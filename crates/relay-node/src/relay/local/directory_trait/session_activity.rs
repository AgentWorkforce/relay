//! What this computer's sessions are doing (`relay::activity`), from their
//! own records: Claude Code's registry status, task list and TodoWrite
//! calls, and Codex's rollout turns and `update_plan` calls.
use super::*;
use crate::relay::activity::{self, AgentTurn, SessionActivity};

/// Transcripts found before, by session: finding one can scan every
/// project folder, and a session's transcript does not move.
static TRANSCRIPTS: std::sync::LazyLock<std::sync::Mutex<HashMap<Target, PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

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

fn remembered(target: &Target, find: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    let mut known = TRANSCRIPTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = known.get(target).filter(|path| path.is_file()) {
        return Some(path.clone());
    }
    let path = find()?;
    if known.len() >= 512 {
        known.clear();
    }
    known.insert(target.clone(), path.clone());
    Some(path)
}

impl LocalSessions {
    pub(super) fn local_work(
        &self,
        targets: &[Target],
    ) -> HashMap<Target, crate::relay::session_status::WorkObservation> {
        use crate::relay::session_status::{
            SessionWorkSource as Source, SessionWorkState as State, WorkObservation,
        };
        let mut result = HashMap::new();
        if targets
            .iter()
            .any(|t| t.kind == SessionKind::ClaudeTerminal)
        {
            let mut statuses = HashMap::new();
            for session in claude::terminal_sessions(&self.config.claude, &*self.table) {
                let state = State::registry(session.status.as_deref());
                statuses
                    .entry(session.session_id)
                    .and_modify(|old| *old = State::Unknown)
                    .or_insert(state);
            }
            for target in targets
                .iter()
                .filter(|t| t.kind == SessionKind::ClaudeTerminal)
            {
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
        if targets.iter().any(|t| t.kind == SessionKind::Codex) {
            // Recent database rows can be present without a running process.
            // Require independent ownership before consulting a historical rollout.
            let ids = targets
                .iter()
                .filter(|t| t.kind == SessionKind::Codex)
                .map(|t| t.id.to_lowercase())
                .collect();
            let held: std::collections::HashSet<_> =
                codex::processes::process_sessions(&*self.scans, self.config.uid, &ids)
                    .into_iter()
                    .map(|p| p.thread)
                    .collect();
            let homes = super::super::codex_homes::HomeSet::read(&self.config);
            for target in targets
                .iter()
                .filter(|t| t.kind == SessionKind::Codex && held.contains(&t.id.to_lowercase()))
            {
                let Some(config) = homes.hinted(&self.codex_home_index, &target.id) else {
                    continue;
                };
                let Some(path) = remembered_rollout(&config.home, target, || {
                    rollout::rollout_path(&config, &target.id)
                }) else {
                    continue;
                };
                if let Some(summary) = RolloutSummary::read(&path) {
                    result.insert(
                        target.clone(),
                        WorkObservation {
                            state: summary.work_state(),
                            source: Source::CodexRollout,
                        },
                    );
                }
            }
        }
        result
    }

    pub(super) fn session_activity(
        &self,
        sessions: &[(Target, Option<String>)],
    ) -> HashMap<Target, SessionActivity> {
        let claude_live: HashMap<String, claude::TerminalSession> = if sessions
            .iter()
            .any(|(t, _)| t.kind == SessionKind::ClaudeTerminal)
        {
            claude::terminal_sessions(&self.config.claude, &*self.table)
                .into_iter()
                .map(|session| (session.session_id.clone(), session))
                .collect()
        } else {
            HashMap::new()
        };
        let mut found = HashMap::new();
        let homes = super::super::codex_homes::HomeSet::read(&self.config);
        for (target, directory) in sessions {
            let mut seen = SessionActivity::default();
            let live_claude = claude_live.get(&target.id);
            let directory = directory
                .clone()
                .or_else(|| live_claude.and_then(|s| s.cwd.clone()));
            if let Some((repo, branch)) = directory
                .as_deref()
                .filter(|d| !d.is_empty())
                .and_then(|d| activity::repo_and_branch(Path::new(d)))
            {
                seen.repo = Some(repo);
                seen.branch = branch;
            }
            match target.kind {
                SessionKind::ClaudeTerminal => {
                    seen.turn = live_claude.and_then(|s| match s.status.as_deref() {
                        Some("busy") => Some(AgentTurn::Working),
                        _ if s.is_idle() => Some(AgentTurn::Idle),
                        _ => None,
                    });
                    // Claude Code's task list, kept beside its own login's registry.
                    let home = live_claude
                        .and_then(|s| s.registry.as_deref())
                        .and_then(Path::parent)
                        .unwrap_or(&self.config.claude.home);
                    let tasks = activity::claude_task(&home.join("tasks").join(&target.id));
                    seen.task = tasks
                        .or_else(|| {
                            let path = remembered(target, || {
                                claude::transcript::path(
                                    &self.config.claude,
                                    &*self.table,
                                    &target.id,
                                )
                                .map(|(path, _)| path)
                            })?;
                            activity::transcript_task(&path)
                        })
                        .flatten();
                }
                SessionKind::Codex => {
                    // Read in the Codex home the thread is in, decided before
                    // any remembered path is used: a home no longer shared
                    // is not read at all.
                    let path =
                        homes
                            .hinted(&self.codex_home_index, &target.id)
                            .and_then(|config| {
                                remembered_rollout(&config.home, target, || {
                                    rollout::rollout_path(&config, &target.id)
                                })
                            });
                    if let Some(path) = path {
                        seen.turn = RolloutSummary::read(&path).map(|summary| {
                            if summary.is_idle() {
                                AgentTurn::Idle
                            } else {
                                AgentTurn::Working
                            }
                        });
                        seen.task = activity::transcript_task(&path).flatten();
                    }
                }
                _ => {}
            }
            found.insert(target.clone(), seen);
        }
        found
    }
}
