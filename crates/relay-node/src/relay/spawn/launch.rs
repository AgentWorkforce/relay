//! Starting a spawned agent headless, through each vendor's own interface
//! rather than a terminal wrapped in a PTY. Each harness's own launch is in
//! its adapter (`relay::harness`); `RegistrySpawner` answers the spawn
//! module's `Spawner` by asking the adapter of the harness, or of the
//! session, at hand.
//!
//! On Linux under a systemd user manager, everything the core starts is in
//! the core's own cgroup, which `systemctl --user restart agent-relay.service`
//! (an update) ends however it was detached. So what a launch starts runs in
//! a transient scope of its own (`systemd-run --user --scope`), outside it.
//! A harness that reads its input from a pipe starts through
//! `start_with_input`, which keeps the pipe open, and on disk for the core
//! to write to, for as long as the agent runs.
//!
//! Spawned Codex keeps an app-server client for permission prompts, and
//! spawned Claude its stream-json input and output, both routed through
//! Relay. Other harnesses run with full access (the person's choice in
//! Settings) or confined as their harness allows.

use crate::relay::harness::{HandoverFacet, HarnessId, Installed, Registry, RunningSession};
use crate::relay::inject::{DeliveryRoute, InjectOutcome, Injector};
use crate::relay::process::ProcessInfo;
use crate::relay::store::{Registration, Target};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The folder under the app data directory where spawned agents write
/// their output, `<session id>.jsonl`.
pub const SPAWN_LOGS: &str = "spawned-agents";

/// One agent to start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub model_options: super::wire::ModelOptions,
    pub harness: HarnessId,
    pub name: String,
    /// The first message, as the agent reads it.
    pub text: String,
    pub directory: PathBuf,
    pub full_access: bool,
    /// An id for the first message, decided before it starts (Codex's
    /// `clientUserMessageId` for the first turn).
    pub message_id: String,
    /// An id for the session, decided before it starts (Claude's
    /// `--session-id`).
    pub session_id: String,
    /// The harness's own id of the session this agent starts as a copy of:
    /// its whole conversation so far, then `text` as the next turn.
    pub fork: Option<String>,
    /// The login it runs under: a config folder the person shares
    /// (`account::resolve` checked it). `None` is the harness's default.
    pub account: Option<PathBuf>,
}

/// Told the agent's session and process as soon as the launch started them,
/// before it knows whether the agent took its task.
pub type Started<'a> = &'a dyn Fn(&Target, Option<SpawnedProcess>);

/// The process a spawn started, when it is one this core must watch: pid
/// and kernel start time, so a recycled pid is never taken for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnedProcess {
    pub pid: i32,
    pub start: u64,
}

impl SpawnedProcess {
    pub fn of(info: ProcessInfo) -> SpawnedProcess {
        SpawnedProcess {
            pid: info.pid,
            start: info.start,
        }
    }

    /// Whether `info` is this process, not another that took its pid.
    pub fn is(&self, info: Option<ProcessInfo>) -> bool {
        info.is_some_and(|info| info.start == self.start)
    }
}

/// Whether the harness was seen to take the first message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskHandoff {
    Confirmed,
    /// Handed over without the harness confirming it; the reason is what
    /// Cloud records as the verification.
    Unconfirmed(&'static str),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launched {
    pub target: Target,
    pub process: Option<SpawnedProcess>,
    pub task: TaskHandoff,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LaunchError {
    /// The harness is not installed here.
    Unavailable(String),
    Failed(String),
    /// The harness did not copy the session a fork starts from: the whole
    /// `spawn_fork_*` error, as Cloud shows it.
    Fork(String),
}

impl LaunchError {
    pub(crate) fn diagnose(self, executable: &Path, arguments: &[String], log: &Path) -> Self {
        let diagnosed = |reason: String| {
            crate::relay::harness::diagnostics::launch_failure(&reason, executable, arguments, log)
        };
        match self {
            Self::Unavailable(reason) => Self::Unavailable(diagnosed(reason)),
            Self::Failed(reason) => Self::Failed(diagnosed(reason)),
            // Its code says what the person can do; a log path adds nothing.
            Self::Fork(code) => Self::Fork(code),
        }
    }
    /// The `action.result` error Cloud shows.
    pub fn code(&self) -> String {
        match self {
            LaunchError::Unavailable(reason) => format!("spawn_harness_unavailable: {reason}"),
            LaunchError::Failed(reason) => format!("spawn_failed: {reason}"),
            LaunchError::Fork(code) => code.clone(),
        }
    }
}

/// Starts and watches spawned agents; the seam that keeps tests from
/// running Codex or Claude.
pub trait Spawner: Send + Sync {
    /// Connects deferred local availability to its core without blocking startup.
    fn attach(&self, _core: &std::sync::Arc<crate::relay::daemon::Core>) {}

    fn supports_effort(&self, _harness: HarnessId) -> bool {
        true
    }

    /// The harnesses installed on this computer.
    fn available(&self) -> Vec<HarnessId>;
    /// Why `harness`, missing from `available`, cannot be spawned here when
    /// it is installed; `None` when it simply is not.
    fn unavailable_reason(&self, _harness: HarnessId) -> Option<String> {
        None
    }
    /// Starts one agent. Blocking, for up to about a minute (Muse waits 60 s).
    fn launch(&self, launch: &Launch, started: Started) -> Result<Launched, LaunchError>;
    /// Every login folder `harness` watches here, shared or not
    /// (`account::SpawnAccount`); `None` when it has no logins to choose.
    fn accounts(&self, _harness: HarnessId) -> Option<Vec<super::account::SpawnAccount>> {
        None
    }
    /// Whether `harness` is in [`Self::available`], asking only that one.
    fn is_available(&self, harness: HarnessId) -> bool {
        self.available().contains(&harness)
    }
    /// Whether `harness` can start an agent under `account`, a shared
    /// login folder it watches, though it is not in [`Self::available`]
    /// with its default login. Blocking: it reads the folder.
    fn available_in(&self, _harness: HarnessId, _account: &Path) -> bool {
        false
    }
    /// What this computer's spawn node offers: [`Self::available`], then
    /// each harness that is not but can still host an agent under one of
    /// its shared logins ([`Self::available_in`]). Only those logins are
    /// listed for it (`account::offered`). Blocking.
    fn offered(&self) -> Vec<HarnessId> {
        self.available()
    }
    /// The folder of `target`'s session when `harness` can start an agent
    /// as a copy of it (`Launch::fork`); `None` when it cannot. Blocking.
    fn fork_directory(&self, _harness: HarnessId, _target: &Target) -> Option<PathBuf> {
        None
    }
    /// The session and process of a spawn a restart interrupted, when they
    /// can be found; whether it still runs is `alive`'s to say.
    fn find(&self, intent: &super::intents::Intent) -> Option<(Target, Option<SpawnedProcess>)> {
        intent.target.clone().map(|target| (target, intent.process))
    }
    /// Whether the agent's session still runs.
    fn alive(&self, target: &Target, process: Option<&SpawnedProcess>) -> bool;
    /// Ends the agent's process, if it has one of its own.
    fn stop(&self, target: &Target, process: Option<&SpawnedProcess>);
    /// Ends the agent for a release and confirms it ended: an error keeps
    /// the agent registered, so the release can be asked again. Blocking.
    fn release(&self, target: &Target, process: Option<&SpawnedProcess>) -> Result<(), String> {
        self.stop(target, process);
        Ok(())
    }
    /// What a launcher knows of its agents first-hand (a scope that ended,
    /// an exit status), answered before the general observer; `None` leaves
    /// it to the observer.
    fn observe(
        &self,
        _agents: &[super::observe::Watched],
    ) -> Option<Vec<super::lifecycle::Observation>> {
        None
    }
    /// Delivers a later message into an agent it started, through its
    /// harness's own route; `None` leaves it to the session's usual one.
    fn deliver(&self, _target: &Target, _message: &Message) -> Option<InjectOutcome> {
        None
    }
    fn observe_native_receipt(&self, _target: &Target, _message_id: &str) -> Option<InjectOutcome> {
        None
    }
    /// Carry the owner's last-admission verdict through harness preflight.
    /// Facets that wait on a writer override this and check after that wait.
    fn deliver_checked(
        &self,
        target: &Target,
        message: &Message,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        let _ = (target, message, admit);
        Some(InjectOutcome::Refused(
            "This harness has no guarded native owner route.".into(),
        ))
    }
    /// Whether a message may reach a spawned agent as its own user turn.
    fn native_input(&self, _target: &Target) -> bool {
        false
    }
    fn owner_native_supported(&self, target: &Target) -> bool {
        self.native_input(target)
    }
    /// Takes up a spawned agent's pending permission requests (see
    /// `SpawnFacet::poll_requests`). Blocking.
    fn poll_requests(&self, _target: &Target) -> Option<bool> {
        None
    }
    /// One message into `registration`'s agent: a spawned one through its
    /// harness's own route when it has one, anything else through `injector`.
    fn deliver_registered(
        &self,
        injector: &dyn Injector,
        registration: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
    ) -> InjectOutcome {
        let message = Message {
            delivery_id: route.delivery_id,
            message_id: route.message_id,
            text,
            native: route.native,
            codex_full_access_cwd: registration
                .spawn
                .as_ref()
                .filter(|spawn| spawn.codex_full_access && spawn.taken_over_at.is_none())
                .and_then(|spawn| spawn.worker_cwd.as_deref()),
        };
        injector.inject_spawned(registration, route, text, &|| {
            self.deliver(&registration.target, &message)
        })
    }
    fn deliver_registered_checked(
        &self,
        injector: &dyn Injector,
        registration: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        let message = Message {
            delivery_id: route.delivery_id,
            message_id: route.message_id,
            text,
            native: route.native,
            codex_full_access_cwd: registration
                .spawn
                .as_ref()
                .filter(|spawn| spawn.codex_full_access && spawn.taken_over_at.is_none())
                .and_then(|spawn| spawn.worker_cwd.as_deref()),
        };
        injector.inject_spawned_checked(
            registration,
            route,
            text,
            &|| self.deliver_checked(&registration.target, &message, admit),
            Some(admit),
        )
    }
    /// Whether `target`'s agent can be taken over (`HandoverFacet`).
    fn hands_over(&self, _target: &Target) -> bool {
        false
    }
    /// What `target`'s agent has said, from its own output; `None` when its
    /// harness has no transcript of its own.
    fn transcript(&self, _target: &Target, _cursor: Option<&TranscriptCursor>) -> Option<Page> {
        None
    }
    /// The process running `target`'s session now, found by the session.
    fn session(&self, _target: &Target) -> Option<RunningSession> {
        None
    }
}

/// A message on its way into a spawned agent.
#[derive(Clone, Copy, Debug)]
pub struct Message<'a> {
    /// Relaycast's delivery, which a delivery journal keys on.
    pub delivery_id: &'a str,
    pub message_id: &'a str,
    pub text: &'a str,
    /// From the machine's verified owner, by a direct message: plain text,
    /// for the agent's own user turn.
    pub native: bool,
    /// Saved launch policy and directory for a managed Codex cold resume.
    pub codex_full_access_cwd: Option<&'a str>,
}

type TranscriptCursor = crate::relay::contract::transcript::LocalTranscriptCursor;
type Page = Result<crate::relay::contract::transcript::LocalTranscriptPage, String>;

/// Spawns nothing.
pub struct NoSpawner;

impl Spawner for NoSpawner {
    fn available(&self) -> Vec<HarnessId> {
        Vec::new()
    }

    fn launch(&self, _: &Launch, _: Started) -> Result<Launched, LaunchError> {
        Err(LaunchError::Unavailable(
            "this computer does not spawn agents".into(),
        ))
    }

    fn alive(&self, _: &Target, _: Option<&SpawnedProcess>) -> bool {
        false
    }

    fn stop(&self, _: &Target, _: Option<&SpawnedProcess>) {}
}

mod scope;
pub(crate) use scope::start_scoped_or_plain;
pub use scope::{scope_arguments, scope_unit, systemd_run};

/// Spawns on this computer, through each harness's adapter.
pub struct RegistrySpawner(pub Registry);

mod directory;
#[cfg(test)]
use directory::directory_error;
pub(super) use directory::{check_directory, DirectoryError};

impl Spawner for RegistrySpawner {
    fn attach(&self, core: &std::sync::Arc<crate::relay::daemon::Core>) {
        for adapter in self.0.adapters() {
            adapter.attach(core);
        }
    }

    fn supports_effort(&self, harness: HarnessId) -> bool {
        self.0
            .get(harness)
            .and_then(|adapter| adapter.spawn())
            .is_some_and(|facet| facet.supports_effort())
    }

    fn available(&self) -> Vec<HarnessId> {
        self.0
            .adapters()
            .filter(|adapter| adapter.spawn().is_some() && adapter.detect() == Installed::Yes)
            .map(|adapter| adapter.descriptor().id)
            .collect()
    }

    fn unavailable_reason(&self, harness: HarnessId) -> Option<String> {
        let adapter = self.0.get(harness)?;
        adapter.spawn()?;
        match adapter.detect() {
            Installed::Unusable(reason) => Some(reason),
            Installed::Yes | Installed::No => None,
        }
    }

    fn launch(&self, launch: &Launch, started: Started) -> Result<Launched, LaunchError> {
        if !launch.directory.is_dir() {
            // A fork's folder came from its source session, so one that is
            // gone is answered without its path.
            return Err(match launch.fork {
                Some(_) => LaunchError::Fork(super::fork::FOLDER_GONE.into()),
                None => LaunchError::Failed(format!(
                    "{} is not a folder on this computer",
                    launch.directory.display()
                )),
            });
        }
        let result = match self
            .0
            .get(launch.harness)
            .and_then(|adapter| adapter.spawn())
        {
            Some(facet) => {
                let notify = |target: &Target, process| {
                    if launch.harness.allows(target) {
                        started(target, process);
                    }
                };
                facet.launch(launch, &notify).and_then(|result| {
                    if launch.harness.allows(&result.target) {
                        Ok(result)
                    } else {
                        // Only the launching facet owns cleanup. Dispatching
                        // via the rejected target could stop a different agent.
                        facet.stop(&result.target, result.process.as_ref());
                        Err(LaunchError::Failed(
                            "session outside harness namespace".into(),
                        ))
                    }
                })
            }
            None => Err(LaunchError::Unavailable(format!(
                "this computer cannot spawn {} yet",
                launch.harness.label()
            ))),
        };
        if let Err(error) = &result {
            let reason = crate::relay::harness::diagnostics::redact(&error.code());
            if !reason.contains("argv=") {
                crate::relay::diagnostics::write(format_args!("Agent Relay {} launch failed: {reason}; argv=unavailable (preflight or managed session); exit_status=not observed; stderr_tail=unavailable",
                    launch.harness.name()));
            }
        }
        result
    }

    fn fork_directory(&self, harness: HarnessId, target: &Target) -> Option<PathBuf> {
        if !harness.allows(target) {
            return None;
        }
        self.0.get(harness)?.spawn()?.fork_directory(target)
    }

    fn accounts(&self, harness: HarnessId) -> Option<Vec<super::account::SpawnAccount>> {
        self.0.get(harness)?.spawn()?.accounts()
    }

    fn is_available(&self, harness: HarnessId) -> bool {
        self.0
            .get(harness)
            .is_some_and(|adapter| adapter.spawn().is_some() && adapter.detect() == Installed::Yes)
    }

    fn available_in(&self, harness: HarnessId, account: &Path) -> bool {
        self.0
            .get(harness)
            .and_then(|adapter| adapter.spawn())
            .is_some_and(|facet| facet.spawnable_in(account))
    }

    fn offered(&self) -> Vec<HarnessId> {
        let available = self.available();
        self.0
            .adapters()
            .filter(|adapter| adapter.spawn().is_some())
            .map(|adapter| adapter.descriptor().id)
            .filter(|harness| {
                available.contains(harness)
                    || self.accounts(*harness).is_some_and(|accounts| {
                        accounts.iter().any(|account| {
                            account.shared && self.available_in(*harness, &account.path)
                        })
                    })
            })
            .collect()
    }

    fn find(&self, intent: &super::intents::Intent) -> Option<(Target, Option<SpawnedProcess>)> {
        self.0
            .get(intent.harness)?
            .spawn()?
            .find(intent)
            .filter(|(target, _)| intent.harness.allows(target))
    }

    fn alive(&self, target: &Target, process: Option<&SpawnedProcess>) -> bool {
        self.0
            .spawner_of(target)
            .is_some_and(|facet| facet.alive(target, process))
    }

    fn stop(&self, target: &Target, process: Option<&SpawnedProcess>) {
        if let Some(facet) = self.0.spawner_of(target) {
            facet.stop(target, process);
        }
    }

    fn release(&self, target: &Target, process: Option<&SpawnedProcess>) -> Result<(), String> {
        match self.0.spawner_of(target) {
            Some(facet) => facet.release(target, process),
            // No harness here starts such a session: nothing of it to end.
            None => Ok(()),
        }
    }

    fn deliver(&self, target: &Target, message: &Message) -> Option<InjectOutcome> {
        self.0.spawner_of(target)?.deliver(target, message)
    }
    fn observe_native_receipt(&self, target: &Target, message_id: &str) -> Option<InjectOutcome> {
        self.0
            .spawner_of(target)?
            .observe_native_receipt(target, message_id)
    }
    fn deliver_checked(
        &self,
        target: &Target,
        message: &Message,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        self.0
            .spawner_of(target)?
            .deliver_checked(target, message, admit)
    }

    fn native_input(&self, target: &Target) -> bool {
        self.0
            .spawner_of(target)
            .is_some_and(|facet| facet.native_input(target))
    }

    fn owner_native_supported(&self, target: &Target) -> bool {
        self.0
            .spawner_of(target)
            .is_some_and(|facet| facet.owner_native_supported(target))
    }
    fn poll_requests(&self, target: &Target) -> Option<bool> {
        self.0.spawner_of(target)?.poll_requests(target)
    }

    fn hands_over(&self, target: &Target) -> bool {
        self.handover(target).is_some()
    }

    fn transcript(&self, target: &Target, cursor: Option<&TranscriptCursor>) -> Option<Page> {
        Some(self.handover(target)?.transcript(target, cursor))
    }

    fn session(&self, target: &Target) -> Option<RunningSession> {
        self.handover(target)?.session(target)
    }
}

impl RegistrySpawner {
    fn handover(&self, target: &Target) -> Option<&dyn HandoverFacet> {
        self.0.spawner_of(target)?.handover()
    }
}

mod process;
#[cfg(test)]
use process::child_environment;
pub(crate) use process::{agent_environment, start_with_input, stop_process};
#[cfg(test)]
#[cfg(windows)]
pub(crate) use process::{hold_input, release_input};
#[cfg(windows)]
pub(crate) use process::{holds_input, write_input, write_input_checked};
#[cfg(test)]
#[cfg(unix)]
use process::{make_fifo, start_detached};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::harness::claude::first_message;
    use std::collections::BTreeMap;
    #[cfg(unix)]
    use std::process::Command;

    /// No spawned agent inherits a workspace credential variable, whatever
    /// the harness put in its environment.
    #[cfg(unix)]
    #[test]
    fn spawned_agents_never_inherit_a_workspace_credential_variable() {
        let environment: BTreeMap<String, String> = [
            ("RELAY_WORKSPACE_KEY", "sh_wk_fixture_value"),
            ("AGENT_RELAY_WORKSPACE_KEY", "rk_live_fixture"),
            ("RELAY_API_KEY", "ar_ws_fixture"),
            ("KEPT_VARIABLE", "kept"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        let output = Command::new("/usr/bin/env")
            .env_clear()
            .envs(child_environment(&environment))
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(printed.contains("KEPT_VARIABLE=kept"));
        for name in crate::relay::workspace::WORKSPACE_KEY_ENV {
            assert!(
                !printed.contains(&format!("{name}=")),
                "{name} reached the child"
            );
        }
    }
    /// A child never gets a `RELAY_LAUNCH_CREDENTIAL` (the node redeems a
    /// launch's credential itself), not even a stale one from the node's
    /// environment, and never `CLOUD_API_ACCESS_TOKEN`.
    #[test]
    fn a_child_gets_no_launch_credential_and_no_cloud_token() {
        let environment: BTreeMap<String, String> = [
            ("CLOUD_API_ACCESS_TOKEN", "at_fixture_cloud"),
            ("RELAY_LAUNCH_CREDENTIAL", "sh_lt_fixture_stale"),
            ("KEPT_VARIABLE", "kept"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        let child = child_environment(&environment);
        assert_eq!(child.get("KEPT_VARIABLE").map(String::as_str), Some("kept"));
        assert!(!child.contains_key("RELAY_LAUNCH_CREDENTIAL"));
        assert!(!child.contains_key("CLOUD_API_ACCESS_TOKEN"));
    }

    /// No spawned agent inherits the Cloudflare Access service token or the
    /// path of its secret file; the origins list, which is not secret, stays.
    #[cfg(unix)]
    #[test]
    fn spawned_agents_never_inherit_the_cloudflare_access_token() {
        let environment: BTreeMap<String, String> = [
            ("AGENT_RELAY_CF_ACCESS_CLIENT_ID", "fixture-id.access"),
            ("AGENT_RELAY_CF_ACCESS_CLIENT_SECRET", "fixture-cf-secret"),
            (
                "AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE",
                "/fixture/secret",
            ),
            ("AGENT_RELAY_CF_ACCESS_ORIGINS", "https://api.example.test"),
            ("KEPT_VARIABLE", "kept"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        let output = Command::new("/usr/bin/env")
            .env_clear()
            .envs(child_environment(&environment))
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(printed.contains("KEPT_VARIABLE=kept"));
        assert!(printed.contains("AGENT_RELAY_CF_ACCESS_ORIGINS="));
        for name in [
            "AGENT_RELAY_CF_ACCESS_CLIENT_ID=",
            "AGENT_RELAY_CF_ACCESS_CLIENT_SECRET=",
            "AGENT_RELAY_CF_ACCESS_CLIENT_SECRET_FILE=",
        ] {
            assert!(!printed.contains(name), "{name} reached the child");
        }
        assert!(!printed.contains("fixture-cf-secret"));
    }

    use std::time::{Duration, Instant};

    #[test]
    fn spawned_codex_driver_waits_use_the_router_and_takeover_revokes_authority() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        struct BusySpawner(AtomicUsize);
        impl Spawner for BusySpawner {
            fn available(&self) -> Vec<HarnessId> {
                vec![]
            }
            fn launch(&self, _: &Launch, _: Started) -> Result<Launched, LaunchError> {
                unreachable!()
            }
            fn alive(&self, _: &Target, _: Option<&SpawnedProcess>) -> bool {
                true
            }
            fn stop(&self, _: &Target, _: Option<&SpawnedProcess>) {
                unreachable!()
            }
            fn deliver(&self, _: &Target, _: &Message) -> Option<InjectOutcome> {
                self.0.fetch_add(1, SeqCst);
                Some(InjectOutcome::WaitingForTurn("busy".into()))
            }
        }
        struct Router(AtomicUsize);
        impl Injector for Router {
            fn inject(&self, _: &Target, _: &str, _: &str) -> InjectOutcome {
                InjectOutcome::Delivered
            }
            fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
                None
            }
            fn waiting_codex_turn(
                &self,
                registration: &Registration,
                id: &str,
                text: &str,
            ) -> Option<InjectOutcome> {
                assert!(registration.spawn.as_ref().unwrap().taken_over_at.is_none());
                assert_eq!((id, text), ("m", "peer message"));
                // Still waiting, then steered by stall recovery.
                Some(match self.0.fetch_add(1, SeqCst) {
                    0 => InjectOutcome::Waiting("tracked by router".into()),
                    _ => InjectOutcome::Delivered,
                })
            }
        }
        let spawner = BusySpawner(AtomicUsize::new(0));
        let router = Router(AtomicUsize::new(0));
        let mut registration: Registration = serde_json::from_value(serde_json::json!({
            "name": "spawned", "agentID": "a", "target": {"kind": "codex", "id": "thread"},
            "title": "worker", "baseURL": "https://example.test", "registeredAt": "2026-10-21T00:00:00Z",
            "spawn": {"nodeID": "node", "nodeName": "desktop", "invocationID": "i", "harness": "codex"}
        })).unwrap();
        let route = DeliveryRoute {
            delivery_id: "d",
            message_id: "m",
            ..DeliveryRoute::default()
        };
        // A router wait keeps the turn's acceptance, so the reply
        // permission stays; only a recovery outcome replaces it.
        assert_eq!(
            spawner.deliver_registered(&router, &registration, &route, "peer message"),
            InjectOutcome::WaitingForTurn("busy".into())
        );
        assert_eq!(
            spawner.deliver_registered(&router, &registration, &route, "peer message"),
            InjectOutcome::Delivered
        );
        registration.spawn.as_mut().unwrap().taken_over_at = Some("2026-10-21T01:00:00Z".into());
        assert_eq!(
            spawner.deliver_registered(&router, &registration, &route, "peer message"),
            InjectOutcome::Delivered
        );
        assert_eq!(spawner.0.load(SeqCst), 2);
        assert_eq!(router.0.load(SeqCst), 2);
    }

    #[test]
    fn a_working_folder_must_be_readable_not_just_present() {
        let folder = tempfile::tempdir().unwrap();
        assert_eq!(check_directory(folder.path()), Ok(()));
        let file = folder.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert_eq!(
            check_directory(&file).unwrap_err().to_string(),
            format!("{} is not a folder on this computer", file.display())
        );
        let missing = folder.path().join("missing");
        assert_eq!(
            check_directory(&missing),
            Err(DirectoryError::Missing(missing.clone()))
        );
        assert_eq!(
            check_directory(&missing).unwrap_err().to_string(),
            format!("{} is not a folder on this computer", missing.display())
        );

        // Root bypasses mode bits. The error mapping is also checked below,
        // including EPERM (the macOS privacy denial) and EACCES. Windows has
        // no mode bits to deny reading with.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o111))
                .unwrap();
            assert!(folder.path().is_dir());
            let denied = check_directory(folder.path());
            std::fs::set_permissions(folder.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            assert!(matches!(
                denied,
                Err(DirectoryError::Unreadable(reason))
                    if reason.contains("could not read the working folder")
            ));
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_access_denial_explains_access() {
        // ERROR_ACCESS_DENIED.
        let error = directory_error(
            Path::new(r"C:\work\project"),
            std::io::Error::from_raw_os_error(5),
        )
        .to_string();
        assert!(error.contains(r"C:\work\project"));
        assert!(error.contains("permission to read and search this folder"));
        let error = directory_error(Path::new(r"C:\work\project"), std::io::Error::other("disk"))
            .to_string();
        assert!(error.contains("could not read the working folder"));
        assert!(!error.contains("permission"));
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_agent_reads_its_first_message_from_the_held_input() {
        let folder = tempfile::tempdir().unwrap();
        let fifo = folder.path().join("in");
        let log = folder.path().join("out");
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let mut environment: BTreeMap<String, String> = BTreeMap::new();
        environment.insert("SystemRoot".into(), root.clone());
        environment.insert("AGENT_RELAY_SPAWN_INPUT".into(), first_message("hello"));
        // `set /p` stands in for the agent: it reads the first line and exits.
        let pid = start_with_input(
            None,
            &Path::new(&root).join(r"System32\cmd.exe"),
            &[
                "/V:ON".into(),
                "/D".into(),
                "/C".into(),
                "set /p line=&echo !line!".into(),
            ],
            &fifo,
            &log,
            folder.path(),
            &environment,
        )
        .unwrap();
        assert!(pid > 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !log.with_extension("exit").exists() {
            assert!(Instant::now() < deadline, "the agent never read its input");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            std::fs::read_to_string(&log).unwrap().trim(),
            first_message("hello")
        );
        assert!(!fifo.exists(), "Windows makes no input file");
        let missing = folder.path().join("no-such-folder");
        assert!(start_with_input(
            None,
            &Path::new(&root).join(r"System32\cmd.exe"),
            &[],
            &fifo,
            &log,
            &missing,
            &environment,
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn permission_denials_explain_access_instead_of_descriptor_limits() {
        for errno in [libc::EACCES, libc::EPERM] {
            let error = directory_error(
                Path::new("/work/project"),
                std::io::Error::from_raw_os_error(errno),
            )
            .to_string();
            assert!(error.contains("/work/project"));
            assert!(!error.contains("not a folder"));
            assert!(!error.contains("ulimit"));
            #[cfg(target_os = "macos")]
            assert!(error.contains("System Settings → Privacy & Security → Files and Folders"));
            #[cfg(not(target_os = "macos"))]
            assert!(error.contains("permission to read and search this folder"));
        }
        let error = directory_error(
            Path::new("/work/project"),
            std::io::Error::from_raw_os_error(libc::EIO),
        )
        .to_string();
        assert!(error.contains("could not read the working folder"));
        assert!(!error.contains("permission"));
    }

    #[test]
    fn a_scope_is_used_only_where_a_user_manager_runs() {
        let env = |runtime: Option<&'static str>| {
            move |key: &str| {
                (key == "XDG_RUNTIME_DIR")
                    .then_some(runtime)
                    .flatten()
                    .map(String::from)
            }
        };
        let all = |_: &Path| true;
        let found = systemd_run(&env(Some("/run/user/1000")), &all);
        if cfg!(target_os = "linux") {
            assert_eq!(found, Some(PathBuf::from("/usr/bin/systemd-run")));
            let no_manager = |path: &Path| !path.ends_with("systemd/private");
            assert_eq!(systemd_run(&env(Some("/run/user/1000")), &no_manager), None);
            assert_eq!(systemd_run(&env(None), &all), None);
        } else {
            assert_eq!(found, None);
        }
    }

    #[test]
    fn a_scope_is_named_for_the_session_and_runs_the_command_in_place() {
        assert_eq!(
            scope_unit("2d4f3d2b-85ba_45d7"),
            "agent-relay-spawn-2d4f3d2b-85ba-45d7"
        );
        let arguments = scope_arguments("agent-relay-spawn-x");
        assert_eq!(&arguments[..2], ["--user", "--scope"]);
        assert!(arguments.contains(&"--unit=agent-relay-spawn-x".to_string()));
        assert_eq!(arguments.last().map(String::as_str), Some("--"));
    }

    #[cfg(unix)]
    #[test]
    fn a_launched_shell_reports_the_agent_and_feeds_it_the_first_message() {
        let folder = tempfile::tempdir().unwrap();
        let fifo = folder.path().join("in");
        let log = folder.path().join("out");
        make_fifo(&fifo).unwrap();
        let mut environment: BTreeMap<String, String> = BTreeMap::new();
        environment.insert("PATH".into(), "/usr/bin:/bin".into());
        environment.insert("AGENT_RELAY_SPAWN_INPUT".into(), first_message("hello"));
        // `head -n 1` stands in for the agent: it reads the first line and exits.
        let pid = start_detached(
            None,
            Path::new("/usr/bin/head"),
            &["-n".into(), "1".into()],
            &fifo,
            &log,
            folder.path(),
            &environment,
        )
        .unwrap();
        assert!(pid > 1);
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read_to_string(&log).unwrap_or_default().is_empty() {
            assert!(Instant::now() < deadline, "the agent never read its input");
            std::thread::sleep(Duration::from_millis(50));
        }
        let written = std::fs::read_to_string(&log).unwrap();
        assert_eq!(written.trim(), first_message("hello"));
    }

    #[cfg(unix)]
    #[test]
    fn each_agent_gets_its_input_however_its_pipe_opens_race_the_launcher() {
        // The pipe was once unlinked when the starter shell exited, before
        // the agent and its holder had opened it in the background; some
        // agents then never got their input.
        let folder = tempfile::tempdir().unwrap();
        let mut environment: BTreeMap<String, String> = BTreeMap::new();
        environment.insert("PATH".into(), "/usr/bin:/bin".into());
        environment.insert("AGENT_RELAY_SPAWN_INPUT".into(), first_message("hello"));
        let runs: Vec<_> = (0..20)
            .map(|run| {
                let fifo = folder.path().join(format!("{run}.input"));
                let log = folder.path().join(format!("{run}.out"));
                start_with_input(
                    None,
                    Path::new("/usr/bin/head"),
                    &["-n".into(), "1".into()],
                    &fifo,
                    &log,
                    folder.path(),
                    &environment,
                )
                .unwrap();
                (fifo, log)
            })
            .collect();
        let deadline = Instant::now() + Duration::from_secs(20);
        for (fifo, log) in runs {
            while std::fs::read_to_string(&log).unwrap_or_default().is_empty() || fifo.exists() {
                assert!(
                    Instant::now() < deadline,
                    "{} never read its input or its pipe was left behind",
                    log.display()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(
                std::fs::read_to_string(&log).unwrap().trim(),
                first_message("hello")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_scoped_start_stops_its_scope_before_starting_without_one() {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        let log = bin.path().join("systemctl.log");
        let systemctl = bin.path().join("systemctl");
        std::fs::write(
            &systemctl,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
        let systemd_run = bin.path().join("systemd-run");
        let attempts = std::sync::Mutex::new(Vec::new());
        let started = start_scoped_or_plain(&systemd_run, "agent-relay-spawn-s1", |scope| {
            let scoped = scope.is_some();
            // The scope must already be stopped when the plain start runs.
            attempts
                .lock()
                .unwrap()
                .push((scoped, std::fs::read_to_string(&log).unwrap_or_default()));
            if scoped {
                Err("its launcher failed".into())
            } else {
                Ok(42)
            }
        });
        assert_eq!(started, Ok(42));
        let attempts = attempts.into_inner().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0], (true, String::new()));
        assert_eq!(
            attempts[1],
            (
                false,
                "--user stop agent-relay-spawn-s1.scope\n".to_string()
            )
        );

        // A scoped start that works stops nothing.
        std::fs::remove_file(&log).unwrap();
        assert_eq!(
            start_scoped_or_plain(&systemd_run, "agent-relay-spawn-s2", |_| Ok(7)),
            Ok(7)
        );
        assert!(!log.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_start_removes_its_input_pipe() {
        let folder = tempfile::tempdir().unwrap();
        let fifo = folder.path().join("in");
        let missing = folder.path().join("no-such-folder");
        let started = start_with_input(
            None,
            Path::new("/usr/bin/head"),
            &[],
            &fifo,
            &folder.path().join("out"),
            &missing,
            &BTreeMap::new(),
        );
        assert!(started.is_err());
        assert!(std::fs::symlink_metadata(&fifo).is_err());
    }

    mod registry {
        use super::super::*;
        use crate::relay::harness::fake::FakeAdapter;
        use crate::relay::harness::{claude, codex, HarnessAdapter, Installed, Registry};
        use crate::relay::store::SessionKind;
        use std::sync::Arc;

        fn registry(
            codex: FakeAdapter,
            claude: FakeAdapter,
        ) -> (RegistrySpawner, [Arc<FakeAdapter>; 2]) {
            let (codex, claude) = (Arc::new(codex), Arc::new(claude));
            let adapters: Vec<Arc<dyn HarnessAdapter>> = vec![codex.clone(), claude.clone()];
            (RegistrySpawner(Registry::new(adapters)), [codex, claude])
        }

        fn fakes() -> (FakeAdapter, FakeAdapter) {
            (
                FakeAdapter::new(&codex::DESCRIPTOR, SessionKind::Codex),
                FakeAdapter::new(&claude::DESCRIPTOR, SessionKind::ClaudeTerminal),
            )
        }

        fn launch(harness: crate::relay::harness::HarnessId, directory: &Path) -> Launch {
            Launch {
                model_options: Default::default(),
                harness,
                name: "w1".into(),
                text: "hi".into(),
                directory: directory.to_path_buf(),
                full_access: true,
                message_id: "m1".into(),
                session_id: "s1".into(),
                fork: None,
                account: None,
            }
        }

        #[test]
        fn installed_spawning_harnesses_are_offered_in_order() {
            let (codex_fake, claude_fake) = fakes();
            assert_eq!(
                registry(codex_fake, claude_fake).0.available(),
                [codex::ID, claude::ID]
            );
            let (mut codex_fake, mut claude_fake) = fakes();
            codex_fake.installed = Installed::Unusable("no daemon".into());
            claude_fake.installed = Installed::No;
            let (spawner, _) = registry(codex_fake, claude_fake);
            assert!(spawner.available().is_empty());
            assert_eq!(
                spawner.unavailable_reason(codex::ID).as_deref(),
                Some("no daemon")
            );
            assert_eq!(spawner.unavailable_reason(claude::ID), None);
            // Known, installed, but without a spawn facet: not offered.
            let (codex_fake, mut claude_fake) = fakes();
            claude_fake.spawns = false;
            let (spawner, _) = registry(codex_fake, claude_fake);
            assert_eq!(spawner.available(), [codex::ID]);
        }

        #[test]
        fn a_launch_goes_to_its_harness_and_a_session_to_its_owner() {
            let folder = tempfile::tempdir().unwrap();
            let (codex_fake, mut claude_fake) = fakes();
            claude_fake.spawns = false;
            let (spawner, [codex_fake, _]) = registry(codex_fake, claude_fake);
            let missing = folder.path().join("missing");
            assert!(matches!(
                spawner.launch(&launch(codex::ID, &missing), &|_, _| {}),
                Err(LaunchError::Failed(reason)) if reason.contains("is not a folder")
            ));
            // A fork's folder is its source's, so its path is not repeated.
            let fork = Launch {
                fork: Some("0b6f2d0e-8a51-4a5c-9c3e-5d1f0a2b3c4d".into()),
                ..launch(codex::ID, &missing)
            };
            assert_eq!(
                spawner.launch(&fork, &|_, _| {}).unwrap_err(),
                LaunchError::Fork(crate::relay::spawn::fork::FOLDER_GONE.into())
            );
            assert!(matches!(
                spawner.launch(&launch(claude::ID, folder.path()), &|_, _| {}),
                Err(LaunchError::Unavailable(reason)) if reason == "this computer cannot spawn Claude yet"
            ));
            let launched = spawner
                .launch(&launch(codex::ID, folder.path()), &|_, _| {})
                .unwrap();
            assert_eq!(launched.target, Target::new(SessionKind::Codex, "s1"));
            assert_eq!(codex_fake.launched.lock().unwrap().len(), 1);
            assert!(spawner.alive(&launched.target, None));
            spawner.stop(&launched.target, None);
            assert!(!spawner.alive(&launched.target, None));
            assert_eq!(*codex_fake.stopped.lock().unwrap(), [launched.target]);
            // A session no harness here started is neither alive nor stopped.
            let grok = Target::new(SessionKind::Grok, "g1");
            assert!(!spawner.alive(&grok, None));
            spawner.stop(&grok, None);
            assert_eq!(codex_fake.stopped.lock().unwrap().len(), 1);
        }
    }
}
