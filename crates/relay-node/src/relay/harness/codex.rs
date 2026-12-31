//! Codex. A spawned Codex is a thread on Codex's local app-server daemon
//! (`codex app-server daemon start`, then `thread/start` and `turn/start`
//! through `codex app-server proxy`). The daemon may unload an idle thread
//! after this core's client goes. The thread survives a core restart, and later
//! messages resume that registered spawn through the app-server route.
//! On Linux under a systemd user manager, a daemon the core has to start
//! runs in a transient scope of its own, outside the core's cgroup.
//!
//! Watching it: the thread is archived (ended, completed) or loaded in
//! Codex's app-server (running). Any other thread is unknown and keeps its
//! place: with no app-server running, or one that has not loaded it, it is
//! paused, not ended, and comes back when Codex loads it again; freeing its
//! place would let new spawns fill the node past its maximum. Its rollout
//! says whether a turn runs.

use super::{
    Builtin, Descriptor, FullAccess, HarnessAdapter, HarnessContext, HarnessId, Installed,
    SpawnFacet,
};
use crate::relay::codex::app_server;
use crate::relay::codex::rollout::{rollout_path, RolloutSummary};
use crate::relay::codex::runner::{CodexRunner, SystemRunner};
use crate::relay::codex::{self, processes, threads, CodexConfig};
use crate::relay::codex_dirs::{CodexHomes, Origin};
use crate::relay::inject::InjectOutcome;
use crate::relay::local::{same_codex_home, CodexHomeIndex, CodexHomeKey};
use crate::relay::process::ProcessTable;
use crate::relay::spawn::account::SpawnAccount;
use crate::relay::spawn::intents::Intent;
use crate::relay::spawn::launch::{
    stop_process, Launch, LaunchError, Launched, Message, SpawnedProcess, Started,
};
use crate::relay::spawn::lifecycle::{self, Observation};
use crate::relay::spawn::observe::Watched;
use crate::relay::state::{ProcessLiveness, WorkState};
use crate::relay::store::{SessionKind, Target};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const ID: HarnessId = HarnessId("codex");

pub const DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    label: "Codex",
    full_access: Some(FullAccess {
        detail: "Full access lets spawned Codex run outside the sandbox and use shell commands and MCP tools without approval prompts. Off uses the workspace sandbox, and its approval prompts go to the agent that spawned it, or to you if that agent cannot answer them.",
        default: true,
    }),
    billing: true,
};

mod daemon;
pub(crate) mod runtimes;
mod sessions;
mod spawn;
#[cfg(test)]
use daemon::daemon_start_problem;
pub use daemon::{codex_daemon_possible, managed_daemon_executable, CodexDaemon};
pub(super) const SESSIONS: &dyn super::runtime::BuiltinSessions = &sessions::Sessions;

pub const BUILTIN: Builtin = Builtin {
    descriptor: &DESCRIPTOR,
    adapter,
};

fn adapter(cx: &HarnessContext) -> Arc<dyn HarnessAdapter> {
    Arc::new(CodexAdapter::new(cx))
}

/// How long Codex's daemon gets to come up.
const DAEMON_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the app-server gets for the thread and then for its first turn.
const START_TIMEOUT: Duration = Duration::from_secs(12);
/// How many of Codex's most recently updated threads are searched for a
/// spawn's first turn; only those created since the spawn began are read.
const SCANNED_THREADS: usize = 500;
/// Leeway for clocks between the intent and Codex's record of the thread.
const CREATED_LEEWAY_MS: i64 = 60_000;

/// A spawned thread whose home the person stopped sharing.
const HOME_NOT_SHARED: &str = "This Codex thread's Codex home is no longer shared.";

/// Why Codex is installed but cannot be spawned here.
pub const CODEX_NO_DAEMON: &str = "Codex here cannot start its app-server daemon, which spawned Codex agents run on. Install Codex with its own installer (https://chatgpt.com/codex/install.sh) or open the Codex app, then try again.";

/// Codex on this computer.
pub struct CodexAdapter {
    pub codex: CodexConfig,
    pub table: Arc<dyn ProcessTable>,
    pub uid: u32,
    pub runner: Arc<dyn CodexRunner>,
    pub systemd_run: Option<PathBuf>,
    /// The other Codex homes the core watches (`codex_dirs`), which a
    /// spawn may choose (`Launch::account`).
    pub homes: CodexHomes,
    /// Which home each thread a spawn started in another home is in,
    /// kept in the relay home's `codex-thread-homes.json` with discovery's
    /// bindings, so a restart still reaches it there.
    pub index: CodexHomeIndex,
}

impl CodexAdapter {
    pub fn new(cx: &HarnessContext) -> CodexAdapter {
        let env = |key: &str| cx.var(key);
        let codex = cx
            .codex
            .clone()
            .unwrap_or_else(|| CodexConfig::for_startup(&env, &cx.home));
        let relay_home = crate::relay::workspace::relay_home(&env, &cx.home);
        let index = CodexHomeIndex::default();
        index.attach(
            relay_home.join(crate::relay::local::CODEX_INDEX_FILE),
            &codex.home,
        );
        CodexAdapter {
            homes: CodexHomes::from_env(&env, &cx.home, &relay_home),
            codex,
            table: cx.table.clone(),
            uid: cx.uid,
            runner: Arc::new(SystemRunner),
            systemd_run: cx.systemd_run.clone(),
            index,
        }
    }

    /// The shared home `home` names, with its configuration: the default
    /// home's is [`Self::codex`] itself. `None` once it is no longer
    /// watched and shared.
    fn shared_home(&self, home: &Path) -> Option<(PathBuf, CodexConfig)> {
        self.homes
            .shared_configs(&self.codex)
            .into_iter()
            .find(|(path, _)| same_codex_home(path, home))
    }

    /// The configuration `thread` is reached with: the home a spawn
    /// started it in, while that home is still watched and shared, else
    /// the default home. `None` for a thread bound to a home the person
    /// stopped sharing: nothing of it is read or reached then.
    fn config_for(&self, thread: &str) -> Option<CodexConfig> {
        match self.index.get(thread) {
            Some(CodexHomeKey::Home(home)) => self.shared_home(&home).map(|(_, config)| config),
            _ => Some(self.codex.clone()),
        }
    }

    /// The thread, created since the spawn began, whose rollout holds the
    /// turn the spawn's first message started.
    /// The default home first, then every other shared home a spawn may
    /// have chosen; a thread found in another is bound to it.
    fn thread_of(&self, intent: &Intent) -> Option<Target> {
        let since = intent.created_ms.saturating_sub(CREATED_LEEWAY_MS);
        let message_id = intent.message_id.as_str();
        let found = |config: &CodexConfig| {
            threads::created_since(config, since, SCANNED_THREADS)?
                .into_iter()
                .find(|id| {
                    rollout_path(config, id)
                        .and_then(|path| RolloutSummary::read(&path))
                        .is_some_and(|summary| summary.turn_for(message_id).is_some())
                })
        };
        if let Some(id) = found(&self.codex) {
            return Some(Target::new(SessionKind::Codex, id.to_lowercase()));
        }
        self.homes
            .shared_configs(&self.codex)
            .into_iter()
            .filter(|(path, _)| !same_codex_home(path, &self.codex.home))
            .find_map(|(path, config)| {
                let id = found(&config)?.to_lowercase();
                self.index.bind_found(&id, &path).then_some(id)
            })
            .map(|id| Target::new(SessionKind::Codex, id))
    }

    /// Whether the turn `message_id` started in `thread` is over by its
    /// rollout: the claim on a driven turn ends with it.
    fn turn_ended(
        &self,
        codex: &CodexConfig,
        thread: &str,
        message_id: &str,
    ) -> app_server::drive::Ended {
        let codex = codex.clone();
        let (thread, message_id) = (thread.to_string(), message_id.to_string());
        Box::new(move || crate::relay::codex::rollout::turn_ended(&codex, &thread, &message_id))
    }

    fn work(&self, thread: &str) -> (WorkState, bool) {
        if app_server::drive::awaiting_input(thread) {
            return (WorkState::Waiting, true);
        }
        let Some(codex) = self.config_for(thread) else {
            return (WorkState::Unknown, false);
        };
        match rollout_path(&codex, thread).map(|path| RolloutSummary::load(&path)) {
            Some(Ok(summary)) if summary.active_turn.is_some() => (WorkState::Working, true),
            Some(Ok(_)) => (WorkState::Idle, false),
            // A thread with no rollout yet has run no turn.
            None => (WorkState::Idle, false),
            Some(Err(_)) => (WorkState::Unknown, false),
        }
    }

    fn observe_one(
        &self,
        agent: &Watched,
        daemon: &dyn Fn(&str) -> ProcessLiveness,
    ) -> Observation {
        if !agent.alive {
            // Archived: finished with.
            return Observation {
                process: ProcessLiveness::Exited,
                work: WorkState::Completed,
                turn_in_progress: false,
            };
        }
        let (work, turn_in_progress) = self.work(&agent.target.id);
        match daemon(&agent.target.id) {
            ProcessLiveness::Exited => Observation {
                process: ProcessLiveness::Exited,
                work: lifecycle::ended_work(turn_in_progress),
                turn_in_progress,
            },
            process => Observation {
                process,
                work,
                turn_in_progress,
            },
        }
    }
}

impl HarnessAdapter for CodexAdapter {
    fn attach(&self, core: &Arc<crate::relay::daemon::Core>) {
        crate::relay::codex::startup_sync::attach(&self.codex, core);
    }

    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn detect(&self) -> Installed {
        match self.codex.executable() {
            None => Installed::No,
            Some(_) if !codex_daemon_possible(&self.codex.home) => {
                Installed::Unusable(CODEX_NO_DAEMON.into())
            }
            Some(_) => Installed::Yes,
        }
    }

    fn spawn(&self) -> Option<&dyn SpawnFacet> {
        Some(self)
    }
}

impl SpawnFacet for CodexAdapter {
    fn owns(&self, target: &Target) -> bool {
        target.kind == SessionKind::Codex
    }

    fn native_input(&self, target: &Target) -> bool {
        self.owns(target)
    }

    /// Every Codex home the core watches (`codex_dirs`), the default
    /// first, each with the person's sharing choice.
    fn accounts(&self) -> Option<Vec<SpawnAccount>> {
        Some(
            self.homes
                .watched(&self.codex.home)
                .into_iter()
                .map(|dir| SpawnAccount::new(dir.path, dir.origin == Origin::Default, dir.shared))
                .collect(),
        )
    }

    /// A shared home whose daemon can start, though the default home's
    /// cannot: the same files `launch` checks before it starts one there,
    /// so what is offered and what launches agree. A home no longer
    /// watched and shared, or whose sharing choice cannot be read
    /// (`CodexHomes::watched`), is not.
    fn spawnable_in(&self, account: &Path) -> bool {
        self.codex.executable().is_some()
            && self.shared_home(account).is_some_and(|(_, config)| {
                codex_daemon_possible(&config.home) || codex_daemon_possible(&self.codex.home)
            })
    }

    /// An unarchived thread in this Codex home, by its recorded folder.
    fn fork_directory(&self, target: &Target) -> Option<PathBuf> {
        if !self.owns(target) {
            return None;
        }
        let directory =
            PathBuf::from(threads::read_unarchived(&self.codex, &target.id)?.directory?);
        directory.is_absolute().then_some(directory)
    }

    fn deliver(&self, target: &Target, message: &Message) -> Option<InjectOutcome> {
        self.deliver_guarded(target, message, None)
    }
    fn deliver_checked(
        &self,
        target: &Target,
        message: &Message,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        self.deliver_guarded(target, message, Some(admit))
    }

    fn launch(&self, launch: &Launch, on_started: Started) -> Result<Launched, LaunchError> {
        let result = self.launch_inner(launch, on_started);
        if let Err(error) = &result {
            crate::relay::diagnostics::write(format_args!("Agent Relay Codex launch failed: {}; argv=not applicable (app-server RPC); exit_status and stderr_tail: in the reason (proxy and daemon start)",
                super::diagnostics::redact(&error.code())));
        }
        result
    }

    /// By its thread, reported as soon as Codex creates it, or else by the
    /// first turn's message id among the threads created since the spawn
    /// began.
    fn find(&self, intent: &Intent) -> Option<(Target, Option<SpawnedProcess>)> {
        intent
            .target
            .clone()
            .or_else(|| self.thread_of(intent))
            .map(|target| (target, None))
    }

    /// Codex's daemon hosts the thread; it lives while the thread is not
    /// archived.
    /// A thread in a home no longer shared is not read: it keeps its
    /// place, as any thread Codex says nothing of.
    fn alive(&self, target: &Target, _: Option<&SpawnedProcess>) -> bool {
        let Some(codex) = self.config_for(&target.id) else {
            return true;
        };
        !threads::archived_ids(&codex, vec![target.id.as_str()]).contains(&target.id)
    }

    fn stop(&self, target: &Target, process: Option<&SpawnedProcess>) {
        if let Some(process) = process {
            stop_process(self.table.as_ref(), process.pid, Some(process.start));
        }
        let _ = self.archive(&target.id, false);
    }

    /// Released once its thread is archived: by this release, or already
    /// (by the person, or a release whose answer was lost).
    fn release(&self, target: &Target, process: Option<&SpawnedProcess>) -> Result<(), String> {
        if let Some(process) = process {
            stop_process(self.table.as_ref(), process.pid, Some(process.start));
        }
        match self.archive(&target.id, true) {
            Err(_) if !self.alive(target, process) => Ok(()),
            archived => archived,
        }
    }

    fn observe(&self, agents: &[Watched]) -> Vec<Observation> {
        // Codex is asked only when a live Codex agent needs the answer.
        // Each home's daemon is asked once, and only when a live Codex agent
        // in that home needs the answer.
        let running = agents.iter().any(|agent| agent.alive)
            && processes::running_executable(self.table.as_ref(), self.uid).is_some();
        let daemons: std::cell::RefCell<Vec<(CodexConfig, CodexDaemon)>> = Default::default();
        let hosts = |thread: &str| {
            if !running {
                return CodexDaemon::NotRunning.hosts(thread);
            }
            let Some(config) = self.config_for(thread) else {
                return ProcessLiveness::Unknown;
            };
            let mut daemons = daemons.borrow_mut();
            if !daemons.iter().any(|(known, _)| *known == config) {
                let loaded = codex::app_server_loaded(&config, self.table.as_ref(), self.uid);
                daemons.push((config.clone(), CodexDaemon::Loaded(loaded)));
            }
            daemons
                .iter()
                .find(|(known, _)| *known == config)
                .map_or(ProcessLiveness::Unknown, |(_, daemon)| daemon.hosts(thread))
        };
        agents
            .iter()
            .map(|agent| self.observe_one(agent, &hosts))
            .collect()
    }
}

#[cfg(test)]
mod tests;
