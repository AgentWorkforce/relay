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
use crate::relay::codex::app_server::{self, Access, TurnError};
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
    scope_arguments, scope_unit, stop_process, Launch, LaunchError, Launched, Message,
    SpawnedProcess, Started, TaskHandoff,
};
use crate::relay::spawn::lifecycle::{self, Observation};
use crate::relay::spawn::observe::Watched;
use crate::relay::state::{ProcessLiveness, WorkState};
use crate::relay::store::{random_uuid, SessionKind, Target};
use std::collections::BTreeSet;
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

pub(crate) mod runtimes;
mod sessions;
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

/// Whether Codex can host a spawned thread here: a spawned thread runs on
/// Codex's app-server daemon, and `codex app-server daemon start` only works
/// for a Codex that manages its daemon (`packages/app-server-daemon`), for
/// the standalone install (`packages/standalone`), or when a daemon was
/// already set up (its control socket). A Codex installed only through npm
/// or a version manager has none, so Codex is not offered there. Files only:
/// whether a daemon happens to be running must not change what the node
/// offers. The package's own binary starts it ([`managed_daemon_executable`]);
/// an older command-line install cannot start the app-server package.
/// On Windows the same packages hold `codex.exe`.
pub fn codex_daemon_possible(home: &Path) -> bool {
    // A daemon already set up, or a managed binary the starter would run:
    // the same predicate as `managed_daemon_executable`, so a dangling link
    // or a file that is not executable is not offered.
    std::fs::symlink_metadata(home.join("app-server-control/app-server-control.sock")).is_ok()
        || managed_daemon_executable(home).is_some()
}

/// The managed packages' binaries under Codex home, the app-server package
/// before the older standalone installer; on Windows, their `codex.exe`
/// first. [`codex_daemon_possible`] and [`managed_daemon_executable`] both
/// read this one list, so the offer and the starter cannot disagree.
fn managed_binaries() -> impl Iterator<Item = &'static str> {
    const UNIX: [&str; 2] = [
        "packages/app-server-daemon/current/bin/codex",
        "packages/standalone/current/codex",
    ];
    const WINDOWS: [&str; 2] = [
        "packages/app-server-daemon/current/bin/codex.exe",
        "packages/standalone/current/codex.exe",
    ];
    let windows: &[&str] = if cfg!(windows) { &WINDOWS } else { &[] };
    windows.iter().chain(UNIX.iter()).copied()
}

/// The managed package's own `codex`. `daemon start` from an older
/// command-line install looks only for `packages/standalone` and exits
/// with "managed standalone Codex install not found" when the home has
/// `packages/app-server-daemon` instead, so the proxy then closes before
/// a thread exists. The app-server package is preferred over the older
/// standalone installer when both are present.
pub fn managed_daemon_executable(home: &Path) -> Option<PathBuf> {
    managed_binaries()
        .map(|path| home.join(path))
        .find(|path| crate::platform::exe::is_executable(path))
}

/// Why `codex app-server daemon start` failed, in words; `None` when it
/// exited 0. A start that fails leaves only the proxy's own error (no
/// control socket) without this, which does not say why no daemon runs:
/// for example "managed standalone Codex install not found" from a
/// command-line Codex whose home has no managed package.
fn daemon_start_problem(
    starter: &Path,
    outcome: &crate::relay::codex::runner::RunOutcome,
) -> Option<String> {
    use crate::relay::codex::runner::{stderr_tail, RunOutcome};
    let command = format!("`{} app-server daemon start`", starter.display());
    match outcome {
        RunOutcome::Exited { code: 0, .. } => None,
        RunOutcome::Exited {
            code,
            stdout,
            stderr,
        } => {
            let tail = stderr_tail(if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            });
            Some(if tail.is_empty() {
                format!("{command} exited {code} with no output")
            } else {
                format!("{command} exited {code}: {tail}")
            })
        }
        RunOutcome::TimedOut => Some(format!(
            "{command} did not finish within {}s",
            DAEMON_TIMEOUT.as_secs()
        )),
        RunOutcome::InputIncomplete => Some(format!("{command} did not take its input")),
        RunOutcome::NotStarted(error) => Some(format!("{command} could not run: {error}")),
    }
}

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

    /// Starts the daemon if it is not running; one already running answers
    /// at once. Its answer does not stop the launch (the proxy fails if no
    /// daemon came up), but a failed start is returned in words so that
    /// failure can say why no daemon came up. The managed package's binary is used when it is
    /// installed, not `cli`: a version-managed CLI older than that package
    /// cannot start it. It starts in `config`'s home; with `account`,
    /// without the variables that would sign it in some other way
    /// (`CodexRunner::run_in_account`). Another home without a managed
    /// package of its own runs the default home's.
    fn start_daemon_in(&self, cli: &Path, config: &CodexConfig, account: bool) -> Option<String> {
        let starter = managed_daemon_executable(&config.home)
            .or_else(|| managed_daemon_executable(&self.codex.home))
            .unwrap_or_else(|| cli.to_path_buf());
        let (home, sqlite_home) = (&config.home, &config.sqlite_home);
        let start = ["app-server", "daemon", "start"].map(String::from);
        let outcome = match &self.systemd_run {
            // A daemon started from the core's cgroup would end with it.
            Some(systemd_run) => {
                let arguments: Vec<String> = scope_arguments(&scope_unit(&random_uuid()))
                    .into_iter()
                    .chain(std::iter::once(starter.to_string_lossy().into_owned()))
                    .chain(start)
                    .collect();
                if account {
                    self.runner.run_in_account(
                        systemd_run,
                        &arguments,
                        DAEMON_TIMEOUT,
                        home,
                        sqlite_home,
                    )
                } else {
                    self.runner.run_in_home(
                        systemd_run,
                        &arguments,
                        DAEMON_TIMEOUT,
                        home,
                        sqlite_home,
                    )
                }
            }
            None if account => {
                self.runner
                    .run_in_account(&starter, &start, DAEMON_TIMEOUT, home, sqlite_home)
            }
            None => self
                .runner
                .run_in_home(&starter, &start, DAEMON_TIMEOUT, home, sqlite_home),
        };
        daemon_start_problem(&starter, &outcome)
    }

    /// The home a Codex process without `CODEX_HOME` runs in: `~/.codex`.
    fn implicit_home(&self) -> PathBuf {
        crate::relay::paths::home()
            .map(|home| home.join(".codex"))
            .unwrap_or_else(|_| self.codex.home.clone())
    }

    /// What `app-server proxy` runs for `config`'s home: the binary of the
    /// daemon running in that home, else the package its daemon is started
    /// with (its own, else the default home's), else `cli`, which started
    /// it. Any home, the default included: an app-server running in
    /// another home may be another version, so no running process is taken
    /// without knowing its home.
    fn proxy_executable(&self, cli: &Path, config: &CodexConfig) -> PathBuf {
        let table = self.table.as_ref();
        processes::running_app_server_in(table, self.uid, &config.home, &self.implicit_home())
            .or_else(|| managed_daemon_executable(&config.home))
            .or_else(|| managed_daemon_executable(&self.codex.home))
            .unwrap_or_else(|| cli.to_path_buf())
    }

    /// Ends a Codex thread on the daemon that hosts it, saying why it could
    /// not: no Codex, no daemon reached, or Codex refused or did not answer.
    /// With `start`, a daemon not running is started first, as a launch
    /// does, so a thread whose daemon stopped can still be archived.
    fn archive(&self, thread_id: &str, start: bool) -> Result<(), String> {
        let config = self
            .config_for(thread_id)
            .ok_or_else(|| HOME_NOT_SHARED.to_string())?;
        let other = !same_codex_home(&config.home, &self.codex.home);
        let (home, sqlite_home) = (&config.home, &config.sqlite_home);
        let cli = self.codex.executable().map(Path::to_path_buf);
        // A terminal Codex is not the daemon. Start the package when no
        // app-server is up, then proxy with that package rather than the CLI.
        // Started whenever it can be, as a launch does: a running
        // app-server may be another home's (the process says not which), and
        // starting one already running answers at once.
        if start
            && (codex_daemon_possible(home) || (other && codex_daemon_possible(&self.codex.home)))
        {
            if let Some(cli) = &cli {
                let _ = self.start_daemon_in(cli, &config, other);
            }
        }
        let Some(cli) =
            cli.or_else(|| processes::running_executable(self.table.as_ref(), self.uid))
        else {
            return Err("Codex is not installed on this computer".into());
        };
        let executable = self.proxy_executable(&cli, &config);
        let mut stream = if other {
            self.runner.proxy_in_account(&executable, home, sqlite_home)
        } else {
            self.runner.proxy_in_home(&executable, home, sqlite_home)
        }
        .map_err(|error| format!("could not reach Codex's app-server: {error}"))?;
        app_server::archive_thread(stream.as_mut(), thread_id, START_TIMEOUT)
            .map_err(|error| format!("Codex did not archive its thread: {error}"))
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
        let result = (|| {
            let Some(cli) = self.codex.executable().map(Path::to_path_buf) else {
                return Err(LaunchError::Unavailable(
                    "Codex is not installed on this computer".into(),
                ));
            };
            // The chosen home, as watched; `None` is the default home. It
            // was checked before the spawn took its place, but its owner
            // may have stopped sharing it since.
            let chosen = match &launch.account {
                None => None,
                Some(account) => Some(self.shared_home(account).ok_or_else(|| {
                    LaunchError::Failed(format!(
                        "{} is no longer a shared Codex home",
                        account.display()
                    ))
                })?),
            };
            let config = chosen
                .as_ref()
                .map_or_else(|| self.codex.clone(), |(_, config)| config.clone());
            let other = chosen
                .as_ref()
                .filter(|(path, _)| !same_codex_home(path, &self.codex.home))
                .map(|(path, _)| path.clone());
            if !codex_daemon_possible(&config.home) && !codex_daemon_possible(&self.codex.home) {
                return Err(LaunchError::Unavailable(CODEX_NO_DAEMON.into()));
            }
            let account = launch.account.is_some();
            // A daemon already up there keeps the environment it started
            // with: one signed in by an API key would run the thread on it.
            if account {
                if let Some(problem) = processes::app_server_login_problem(
                    self.table.as_ref(),
                    self.uid,
                    &config.home,
                    &self.implicit_home(),
                ) {
                    return Err(LaunchError::Failed(problem));
                }
            }
            let daemon = self.start_daemon_in(&cli, &config, account);
            // A failure after a failed daemon start carries that start's answer.
            let with_daemon = |message: String| match &daemon {
                Some(problem) => format!("{message}; {problem}"),
                None => message,
            };
            let (home, sqlite_home) = (&config.home, &config.sqlite_home);
            let executable = self.proxy_executable(&cli, &config);
            let stream = if account {
                self.runner.proxy_in_account(&executable, home, sqlite_home)
            } else {
                self.runner.proxy_in_home(&executable, home, sqlite_home)
            }
            .map_err(|error| {
                LaunchError::Failed(with_daemon(format!(
                    "could not reach Codex's app-server: {error}"
                )))
            })?;
            let access = if launch.full_access {
                Access::Full
            } else {
                Access::Workspace
            };
            // The thread runs on the person's own app-server with their own
            // configuration, MCP servers included, as the broker's workers do.
            let started = app_server::start_spawned_thread(
                stream,
                &launch.directory.to_string_lossy(),
                access,
                &launch.text,
                &launch.message_id,
                START_TIMEOUT,
                app_server::StartOptions {
                    model: launch.model_options.model.as_deref(),
                    reasoning_effort: launch.model_options.reasoning_effort.as_deref(),
                    created: Some(&|thread| {
                        // Bound before anything else learns of it, so every
                        // later read and delivery finds it in its own home.
                        if let Some(home) = &other {
                            self.index.bind_found(thread, home);
                        }
                        on_started(
                            &Target::new(SessionKind::Codex, thread.to_lowercase()),
                            None,
                        )
                    }),
                    ended: Some(&|thread| self.turn_ended(&config, thread, &launch.message_id)),
                    fork: launch.fork.as_deref(),
                },
            )
            .map_err(|error| {
                LaunchError::Failed(with_daemon(format!(
                    "Codex did not start a thread: {error}"
                )))
            })?;
            let target = Target::new(SessionKind::Codex, started.thread_id.to_lowercase());
            let task = match started.turn {
                Ok(()) => TaskHandoff::Confirmed,
                Err(TurnError::InDoubt(_)) => TaskHandoff::Unconfirmed("in_doubt"),
                Err(TurnError::Refused(reason)) => {
                    // The thread exists but has no agent: archive it, as a
                    // release would, rather than leave it loaded.
                    let _ = self.archive(&started.thread_id, false);
                    return Err(LaunchError::Failed(format!(
                        "Codex refused the first turn: {reason}"
                    )));
                }
            };
            Ok(Launched {
                target,
                process: None,
                task,
            })
        })();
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

/// What Codex's app-server says of the threads it has loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexDaemon {
    /// No Codex runs here, so no app-server hosts a thread.
    NotRunning,
    /// These threads are loaded (lowercase); an empty answer says nothing.
    Loaded(BTreeSet<String>),
}

impl CodexDaemon {
    /// Running when loaded; otherwise unknown, never ended: only archiving
    /// ends a thread.
    pub fn hosts(&self, thread: &str) -> ProcessLiveness {
        match self {
            CodexDaemon::Loaded(loaded) if loaded.contains(&thread.to_lowercase()) => {
                ProcessLiveness::Running
            }
            CodexDaemon::NotRunning | CodexDaemon::Loaded(_) => ProcessLiveness::Unknown,
        }
    }
}

#[cfg(test)]
mod tests;

impl CodexAdapter {
    fn deliver_guarded(
        &self,
        target: &Target,
        message: &Message,
        admit: Option<&(dyn crate::relay::inject::NativeAdmission + Send + Sync)>,
    ) -> Option<InjectOutcome> {
        if !self.owns(target) {
            return None;
        }
        // Fails closed: an unreadable rollout, or a turn this process is
        // starting or still drives (which the rollout may not show yet), is
        // a busy thread. The claim holds the thread until its connection
        // closes, so no second turn can start meanwhile.
        let Some(codex) = self.config_for(&target.id) else {
            return Some(InjectOutcome::Refused(HOME_NOT_SHARED.into()));
        };
        let other = !same_codex_home(&codex.home, &self.codex.home);
        // A daemon there restarted with an API key would run the turn on it.
        if other {
            if let Some(problem) = processes::app_server_login_problem(
                self.table.as_ref(),
                self.uid,
                &codex.home,
                &self.implicit_home(),
            ) {
                return Some(InjectOutcome::Waiting(problem));
            }
        }
        let claim = app_server::drive::claim(&target.id)
            .filter(|_| crate::relay::codex::rollout::idle(&codex, &target.id));
        let Some(claim) = claim else {
            return Some(InjectOutcome::WaitingForTurn(
                "Codex is finishing its current turn".into(),
            ));
        };
        // An archived thread is never resumed: it was released.
        if crate::relay::codex::threads::contains_unarchived(&codex, &target.id) != Some(true) {
            return Some(InjectOutcome::Waiting(
                crate::relay::codex::router::NOT_RUNNING.into(),
            ));
        }
        // Proxy as a launch does: the live app-server's own binary, else the
        // managed package, never an older terminal Codex that cannot reach
        // the daemon a spawned thread runs on.
        let Some(live) = processes::running_app_server_executable(self.table.as_ref(), self.uid)
            .or_else(|| processes::running_executable(self.table.as_ref(), self.uid))
        else {
            return Some(InjectOutcome::Waiting(
                "Codex's app-server is not running".into(),
            ));
        };
        let executable = self.proxy_executable(&live, &codex);
        let stream = if other {
            self.runner
                .proxy_in_account(&executable, &codex.home, &codex.sqlite_home)
        } else {
            self.runner
                .proxy_in_home(&executable, &codex.home, &codex.sqlite_home)
        };
        let Ok(stream) = stream else {
            return Some(InjectOutcome::Waiting(
                "Codex's app-server is unavailable".into(),
            ));
        };
        let denied = std::sync::Mutex::new(None);
        let check = || {
            if let Some(admit) = admit {
                if let Err(outcome) = admit.check() {
                    *denied.lock().expect("only this assignment locks it") = Some(outcome);
                    return Err(TurnError::Refused("Native admission deferred.".into()));
                }
            }
            Ok(())
        };
        let result = app_server::send_spawned_checked(
            stream,
            (
                claim,
                self.turn_ended(&codex, &target.id, message.message_id),
            ),
            (message.text, message.message_id),
            // As every Codex delivery: a peer-framed message is hidden
            // when relay messages are (`show_relay_messages` off); native
            // input (the owner's plain text, or a requester's or leader's
            // text under the native-input header) stays visible.
            match crate::relay::codex::compact::enabled() {
                true => app_server::Hide::IfAble,
                false => app_server::Hide::Never,
            },
            START_TIMEOUT,
            message.codex_full_access_cwd,
            Some(&check),
        );
        if let Some(outcome) = denied.into_inner().expect("its only holder just assigns") {
            return Some(outcome);
        }
        Some(match result {
            Ok(true) => InjectOutcome::Delivered,
            Ok(false) => InjectOutcome::Waiting("Codex has not loaded its thread".into()),
            Err(TurnError::Refused(reason)) => InjectOutcome::Retry(reason),
            Err(TurnError::InDoubt(reason)) => InjectOutcome::InDoubt(reason),
        })
    }
}
