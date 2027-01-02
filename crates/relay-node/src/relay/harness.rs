//! Built-in runtime catalogs for local sessions and gateway agents.
//! Products Relay can launch also publish a spawn descriptor.
//!
//! A harness is known by a stable id (`codex`, `claude`), the one Relaycast
//! routes spawns by (`spawn:<id>`) and the settings are keyed by
//! (`spawn_harnesses.<id>`). Each product owns its descriptor (label, full-access wording and default,
//! whether billing may be stated), whether it is installed, and optional
//! facets. Spawning is the spawn facet (`SpawnFacet`): starting an
//! agent headless and watching it, behind the spawn module's `Spawner` and
//! `Observe` seams (`spawn::launch::RegistrySpawner`,
//! `spawn::observe::RegistryObserver`). Per-runtime message delivery lives
//! behind `messaging::MessagingHarness`. Runtime catalogs bind transports,
//! work observations, approval channels and focus plans through `runtime`.
//!
//! The registry pairs local session facets with optional spawn factories.
//! Hosts can link trusted additional harnesses
//! through `extension::install` before building their core. Snapshot reports
//! are a separate presentation-only input.
//! One special case is `HarnessContext::antigravity`:
//! a spawned `agy` shares the core's Antigravity hook inbox with the
//! Antigravity hooks, so the core hands it to the context. The apps render the per-harness settings from the
//! descriptors the core publishes (`SpawnStatus::harness_descriptors`).

pub mod agy;
pub mod claude;
pub mod codex;
pub mod devin;
pub(crate) mod diagnostics;
pub mod droid;
pub mod extension;
#[cfg(test)]
pub mod fake;
pub mod grok;
pub mod messaging;
pub mod muse;
pub mod opencode;
pub mod relay_mcp;
pub(crate) mod reports;
pub(crate) mod runtime;
pub mod sessions;
pub mod surface;
pub mod t3;

use crate::relay::claude::AgentEnvironment;
use crate::relay::contract::transcript::{LocalTranscriptCursor, LocalTranscriptPage};
use crate::relay::inject::InjectOutcome;
use crate::relay::local::adapters;
use crate::relay::process::{ProcessTable, SystemProcesses};
use crate::relay::spawn::intents::Intent;
use crate::relay::spawn::launch::{
    Launch, LaunchError, Launched, Message, SpawnedProcess, Started,
};
use crate::relay::spawn::lifecycle::Observation;
use crate::relay::spawn::observe::Watched;
use crate::relay::state::{FullAccessDescriptor, HarnessDescriptor};
use crate::relay::store::Target;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// One session catalog per discovery domain. Only products with a spawn
/// factory appear in spawn settings, wire capabilities or recovery.
struct Registration {
    builtin: Option<Builtin>,
    /// Where this catalog's sessions can be reached in their harness (`surface`).
    surface: Option<surface::Surfaces>,
    sessions: &'static dyn runtime::BuiltinSessions,
    // Stable, independent ordering of the pre-existing public lists.
    scan: u8,
    display: u8,
    messaging: u8,
}

impl Registration {
    const fn new(
        sessions: &'static dyn runtime::BuiltinSessions,
        builtin: Option<Builtin>,
        [scan, display, messaging]: [u8; 3],
    ) -> Self {
        Self {
            builtin,
            surface: None,
            sessions,
            scan,
            display,
            messaging,
        }
    }

    /// Names where this catalog's sessions can be reached (`surface::SurfaceFacet`).
    const fn surface(mut self, surface: surface::Surfaces) -> Self {
        self.surface = Some(surface);
        self
    }
}

/// Spawn order is declaration order. The final column gives the directory,
/// sessions.list and transport orders. Ordering never establishes authority.
static BUILTINS: &[Registration] = &[
    Registration::new(&t3::ui::SESSIONS, None, [0, 17, 15]),
    Registration::new(codex::SESSIONS, Some(codex::BUILTIN), [1, 1, 2])
        .surface(surface::Surfaces::Built(surface::codex::facet)),
    Registration::new(claude::SESSIONS, Some(claude::BUILTIN), [2, 2, 1])
        .surface(surface::Surfaces::Built(surface::claude::facet)),
    Registration::new(&adapters::OPENCODE, Some(opencode::BUILTIN), [7, 6, 11])
        .surface(surface::Surfaces::Built(surface::opencode::facet)),
    Registration::new(&adapters::GROK, Some(grok::BUILTIN), [4, 3, 10])
        .surface(surface::Surfaces::Built(surface::grok::facet)),
    Registration::new(&adapters::MUSE, Some(muse::BUILTIN), [5, 4, 12]),
    Registration::new(&adapters::DEVIN, Some(devin::BUILTIN), [8, 7, 3])
        .surface(surface::Surfaces::Static(&surface::devin::FACET)),
    Registration::new(&adapters::DROID, Some(droid::BUILTIN), [9, 12, 5]),
    Registration::new(&adapters::ANTIGRAVITY, Some(agy::BUILTIN), [12, 13, 7]),
    Registration::new(&adapters::CURSOR, None, [10, 8, 4]),
    Registration::new(&adapters::COPILOT, None, [11, 9, 6]),
    Registration::new(&adapters::PI, None, [6, 5, 9]),
    Registration::new(&adapters::ASIDE, None, [13, 14, 8]),
    Registration::new(&adapters::OPENCLAW, None, [14, 10, 13]).surface(surface::Surfaces::Static(&surface::NoResume {
        kinds: &[crate::relay::store::SessionKind::OpenClaw],
        detail:
            "OpenClaw gives each sender a session on its Gateway; there is no thread to reopen.",
    })),
    Registration::new(&adapters::HERMES, None, [15, 11, 14]).surface(surface::Surfaces::Static(&surface::NoResume {
        kinds: &[crate::relay::store::SessionKind::Hermes],
        detail: "Hermes gives each sender a session of its own; there is no thread to reopen.",
    })),
];

fn builtins() -> impl Iterator<Item = &'static Builtin> {
    BUILTINS.iter().filter_map(|entry| entry.builtin.as_ref())
}

/// A harness by its stable id, as Relaycast and the settings name it: only
/// ids of built-ins or explicitly installed host extensions exist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HarnessId(&'static str);

impl HarnessId {
    /// The known harness named `name`.
    pub fn from_name(name: &str) -> Option<HarnessId> {
        descriptors().map(|d| d.id).find(|id| id.0 == name)
    }

    pub fn name(self) -> &'static str {
        self.0
    }

    /// `spawn:<id>`, the capacity Relaycast routes this harness's spawns by.
    pub fn capability(self) -> String {
        format!("spawn:{}", self.0)
    }

    /// Its descriptor.
    pub fn descriptor(self) -> &'static Descriptor {
        descriptors()
            .find(|descriptor| descriptor.id == self)
            .unwrap_or(&UNKNOWN)
    }

    /// The product name, such as `Codex`.
    pub fn label(self) -> &'static str {
        self.descriptor().label
    }
}

/// Defensive fallback for an invalid internal descriptor.
const UNKNOWN: Descriptor = Descriptor {
    id: HarnessId("unknown"),
    label: "Unknown",
    full_access: None,
    billing: false,
};

impl std::fmt::Display for HarnessId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl Serialize for HarnessId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0)
    }
}

impl<'de> Deserialize<'de> for HarnessId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<HarnessId, D::Error> {
        let name = String::deserialize(deserializer)?;
        HarnessId::from_name(&name)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown harness {name}")))
    }
}

/// What a harness is, as the core and the apps show it: fixed facts, the
/// same on every computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Descriptor {
    pub id: HarnessId,
    /// The product name, such as `Codex`.
    pub label: &'static str,
    /// Its full-access setting (`spawn_harnesses.<id>.full_access`); `None`
    /// when it has none and always runs as it is set up.
    pub full_access: Option<FullAccess>,
    /// Whether how it is paid for may be stated
    /// (`spawn_harnesses.<id>.billing`), as advertised to requesters.
    pub billing: bool,
}

/// A harness's full-access setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FullAccess {
    /// What on and off mean for this harness, as Settings says it under
    /// "<label>: full access".
    pub detail: &'static str,
    /// The value until the person chooses.
    pub default: bool,
}

/// Whether a harness can be used on this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Installed {
    Yes,
    No,
    /// Installed, but not usable here, with the reason to show.
    Unusable(String),
}

/// What an adapter is built from: the computer it runs on.
#[derive(Clone)]
pub struct HarnessContext {
    pub env: BTreeMap<String, String>,
    pub home: PathBuf,
    pub app_data_dir: PathBuf,
    pub table: Arc<dyn ProcessTable>,
    pub uid: u32,
    /// The environment agent command lines are launched with.
    pub environment: Option<AgentEnvironment>,
    /// `systemd-run`, where a systemd user manager runs this user's
    /// services (`spawn::launch::systemd_run`).
    pub systemd_run: Option<PathBuf>,
    /// The T3 Code access a build of the core installed (`t3::install`):
    /// with it, and only with it, local discovery and delivery use T3 MCP.
    pub t3_code: Option<Arc<dyn t3::T3CodeAccess>>,
    /// The core's Antigravity hook inbox, which a spawned `agy` claims each
    /// message from before writing it to its input (`agy`). `None` when
    /// this context was not given the inbox (`HarnessContext::system` gives
    /// none; the core's own context does): a spawned `agy` then writes each
    /// message to its input without claiming it from the hooks first.
    pub antigravity: Option<crate::relay::antigravity::AntigravityConfig>,
    /// The core's session socket for OpenCode's managed owner-inbox tools.
    pub opencode_owner_socket: Option<PathBuf>,
    /// CLI discovery shared with the core plugins.
    pub codex: Option<crate::relay::codex::CodexConfig>,
}

impl HarnessContext {
    /// This computer, as `env` and `home` describe it.
    pub fn system(
        env: &BTreeMap<String, String>,
        home: &Path,
        app_data_dir: &Path,
        table: Arc<dyn ProcessTable>,
    ) -> HarnessContext {
        let lookup = |key: &str| env.get(key).cloned();
        HarnessContext {
            env: env.clone(),
            home: home.to_path_buf(),
            app_data_dir: app_data_dir.to_path_buf(),
            table,
            uid: crate::relay::peer::current_uid(),
            environment: None,
            systemd_run: crate::relay::spawn::launch::systemd_run(&lookup, &|path| path.exists()),
            t3_code: t3::installed(),
            antigravity: None,
            opencode_owner_socket: None,
            codex: None,
        }
    }

    /// `system` with this computer's own process table.
    pub fn local(
        env: &BTreeMap<String, String>,
        home: &Path,
        app_data_dir: &Path,
    ) -> HarnessContext {
        HarnessContext::system(
            env,
            home,
            app_data_dir,
            Arc::new(SystemProcesses::default()),
        )
    }

    /// An environment variable, as the context sees it.
    pub fn var(&self, key: &str) -> Option<String> {
        self.env.get(key).cloned()
    }

    /// Where spawned agents write their output, under the app data folder.
    pub fn spawn_logs(&self) -> PathBuf {
        self.app_data_dir
            .join(crate::relay::spawn::launch::SPAWN_LOGS)
    }
}

/// One harness. Facets are optional: a harness without one is known (its
/// descriptor is published) but not offered for it.
pub trait HarnessAdapter: Send + Sync {
    /// Connects deferred availability to the core, without waiting for discovery.
    fn attach(&self, _core: &std::sync::Arc<crate::relay::daemon::Core>) {}

    fn descriptor(&self) -> &'static Descriptor;
    /// Whether it is installed and usable here. Files and `PATH` only:
    /// whether it happens to be running must not change what is offered.
    fn detect(&self) -> Installed;
    /// Starting it headless for Agent Relay, and watching what it started.
    fn spawn(&self) -> Option<&dyn SpawnFacet> {
        None
    }
}

/// How long a released agent gets to end before the release fails.
const RELEASE_WAIT: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(test) { 1 } else { 15 });
const RELEASE_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Waits up to `RELEASE_WAIT` for `target`'s session, asked to stop, to end:
/// an error when it still runs.
pub(crate) fn await_ended<F: SpawnFacet + ?Sized>(
    facet: &F,
    target: &Target,
    process: Option<&SpawnedProcess>,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + RELEASE_WAIT;
    while facet.alive(target, process) {
        if std::time::Instant::now() >= deadline {
            return Err("it is still running after being asked to stop".into());
        }
        std::thread::sleep(RELEASE_POLL);
    }
    Ok(())
}

/// Starting agents headless and watching them: the per-harness half of the
/// spawn module's `Spawner` and `Observe`. Every method may block.
pub trait SpawnFacet: Send + Sync {
    /// Some older installs can select a model but have no effort control.
    fn supports_effort(&self) -> bool {
        true
    }

    /// Whether `target`, a session a spawn saved, is one this harness
    /// started: alive, stop and observe are asked of the facet that owns it.
    fn owns(&self, target: &Target) -> bool;
    /// Starts one agent, for up to about half a minute. The spawner has
    /// checked that `launch.directory` is a folder.
    fn launch(&self, launch: &Launch, started: Started) -> Result<Launched, LaunchError>;
    /// The folder of `target`'s session, when this harness can start an
    /// agent as a copy of it (`Launch::fork`). Blocking.
    fn fork_directory(&self, _target: &Target) -> Option<PathBuf> {
        None
    }
    /// Every login folder this harness watches, shared or not, for a spawn
    /// to run under (`Launch::account`); `None` when it has no logins to
    /// choose between, so a spawn naming one is refused.
    fn accounts(&self) -> Option<Vec<crate::relay::spawn::account::SpawnAccount>> {
        None
    }
    /// Whether it can start an agent under `account`, a folder
    /// [`Self::accounts`] lists as shared, even though its default login
    /// cannot host one (`HarnessAdapter::detect` is not `Installed::Yes`).
    /// Blocking: it reads the folder. `false` whenever that cannot be
    /// confirmed, so a spawn is never admitted on a guess.
    fn spawnable_in(&self, _account: &std::path::Path) -> bool {
        false
    }
    /// The session and process of a spawn a restart interrupted, from what
    /// its intent recorded.
    fn find(&self, intent: &Intent) -> Option<(Target, Option<SpawnedProcess>)> {
        intent.target.clone().map(|target| (target, intent.process))
    }
    /// Whether the agent's session still runs.
    fn alive(&self, target: &Target, process: Option<&SpawnedProcess>) -> bool;
    /// Ends the agent, idempotently.
    fn stop(&self, target: &Target, process: Option<&SpawnedProcess>);
    /// Ends the agent for a release and confirms it ended: by default, its
    /// session no longer alive within `RELEASE_WAIT` of `stop`.
    fn release(&self, target: &Target, process: Option<&SpawnedProcess>) -> Result<(), String> {
        self.stop(target, process);
        await_ended(self, target, process)
    }
    /// One observation per agent, in order; each is one this facet owns.
    fn observe(&self, agents: &[Watched]) -> Vec<Observation>;
    /// Delivers a later message into an agent it started, when its harness
    /// reaches spawned agents by a route of its own; `None` leaves it to the
    /// session's usual route (Claude's inbox, Codex's app-server).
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
    /// Whether a message may reach `target`'s agent as its own user turn,
    /// over a channel of its harness (`Message::native`).
    fn native_input(&self, _target: &Target) -> bool {
        false
    }
    fn owner_native_supported(&self, target: &Target) -> bool {
        self.native_input(target)
    }
    /// Takes up `target`'s pending permission requests and writes the
    /// answers due, where its harness's channel carries them: `Some(false)`
    /// once that channel is gone, `None` when it has none. Blocking.
    fn poll_requests(&self, _target: &Target) -> Option<bool> {
        None
    }
    /// Joining and taking over its agents from the apps; `None` when the
    /// apps open its sessions live in its own app instead (Codex).
    fn handover(&self) -> Option<&dyn HandoverFacet> {
        None
    }
}

/// Joining a spawned agent from the apps (following what it says) and
/// taking it over: stopping it headless so the person resumes its session
/// in an interactive client, which then owns the session alone. Every
/// method may block.
pub trait HandoverFacet: Send + Sync {
    /// What the agent has said, from its own output, from `cursor` on.
    fn transcript(
        &self,
        target: &Target,
        cursor: Option<&LocalTranscriptCursor>,
    ) -> Result<LocalTranscriptPage, String>;
    /// The process running `target`'s session now and its folder, found by
    /// the session itself rather than by the process a spawn started: the
    /// headless one before a take over, whichever client the person resumed
    /// it in after.
    fn session(&self, target: &Target) -> Option<RunningSession>;
}

/// A session found running (`HandoverFacet::session`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningSession {
    pub process: SpawnedProcess,
    /// The folder it runs in, when known.
    pub directory: Option<PathBuf>,
}

/// A harness in `BUILTINS`: its descriptor and how its adapter is made.
pub struct Builtin {
    pub descriptor: &'static Descriptor,
    pub adapter: fn(&HarnessContext) -> Arc<dyn HarnessAdapter>,
}

/// Every known harness's descriptor, in order.
pub fn descriptors() -> impl Iterator<Item = &'static Descriptor> {
    builtins().map(|builtin| builtin.descriptor).chain(
        extension::installed()
            .iter()
            .map(extension::Extension::descriptor),
    )
}

/// Every known harness, in order.
pub fn ids() -> Vec<HarnessId> {
    descriptors().map(|descriptor| descriptor.id).collect()
}

/// Every known harness's descriptor as the apps read it
/// (`SpawnStatus::harness_descriptors`).
pub fn published() -> Vec<HarnessDescriptor> {
    descriptors()
        .map(|descriptor| HarnessDescriptor {
            id: descriptor.id.name().to_string(),
            label: descriptor.label.to_string(),
            full_access: descriptor
                .full_access
                .map(|full_access| FullAccessDescriptor {
                    detail: full_access.detail.to_string(),
                    default_on: full_access.default,
                }),
            billing: descriptor.billing,
        })
        .collect()
}

/// Where `session` can be reached: the answer of the first harness whose surface facet
/// (its `BUILTINS` line's `Registration::surface`, built on `cx`) handles it,
/// with `installed` telling whether that harness is installed here; `None`
/// when no harness claims it. Blocking: a facet reads its harness's records.
pub fn surface_answer(
    cx: &HarnessContext,
    session: &surface::SurfaceSession<'_>,
    installed: &dyn Fn(HarnessId) -> Installed,
) -> Option<surface::Answer> {
    BUILTINS.iter().find_map(|entry| {
        let facet = entry.surface.as_ref()?.facet(cx);
        if !facet.handles(session.target) {
            return None;
        }
        let descriptor = entry.builtin.as_ref().map(|builtin| builtin.descriptor);
        Some(surface::Answer {
            descriptor,
            installed: descriptor.map(|d| installed(d.id)),
            plan: facet.plan(session),
        })
    })
}

/// Builds every harness's facet once. Blocking: building one may read the
/// harness's install.
pub fn surface_facets(cx: &HarnessContext) -> surface::Facets {
    surface::Facets::new(
        BUILTINS
            .iter()
            .filter_map(|entry| entry.surface.as_ref().map(|surfaces| surfaces.facet(cx)))
            .collect(),
    )
}

/// The adapters of a computer, in order.
#[derive(Clone)]
pub struct Registry {
    adapters: Vec<Arc<dyn HarnessAdapter>>,
}

impl Registry {
    /// Every built-in and linked harness, built for `cx`.
    pub fn builtin(cx: &HarnessContext) -> Registry {
        Registry::new(
            builtins()
                .map(|builtin| (builtin.adapter)(cx))
                .chain(extension::installed().iter().map(|e| {
                    let adapter = (e.build)(cx, e.descriptor());
                    assert_eq!(
                        adapter.descriptor(),
                        e.descriptor(),
                        "adapter changed its registered descriptor"
                    );
                    adapter
                }))
                .collect(),
        )
    }

    pub fn new(adapters: Vec<Arc<dyn HarnessAdapter>>) -> Registry {
        Registry { adapters }
    }

    /// The adapters, in order.
    pub fn adapters(&self) -> impl Iterator<Item = &dyn HarnessAdapter> {
        self.adapters.iter().map(|adapter| adapter.as_ref())
    }

    pub fn get(&self, id: HarnessId) -> Option<&dyn HarnessAdapter> {
        self.adapters()
            .find(|adapter| adapter.descriptor().id == id)
    }

    /// The spawn facets, with their harness, in order.
    pub fn spawners(&self) -> impl Iterator<Item = (HarnessId, &dyn SpawnFacet)> {
        self.adapters()
            .filter_map(|adapter| Some((adapter.descriptor().id, adapter.spawn()?)))
    }

    /// The spawn facet that owns `target`.
    pub fn spawner_of(&self, target: &Target) -> Option<&dyn SpawnFacet> {
        self.spawners()
            .find(|(id, facet)| id.allows(target) && facet.owns(target))
            .map(|(_, facet)| facet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_the_known_harnesses_in_order() {
        assert_eq!(
            ids(),
            [
                codex::ID,
                claude::ID,
                opencode::ID,
                grok::ID,
                muse::ID,
                devin::ID,
                droid::ID,
                agy::ID
            ]
        );
        assert_eq!(HarnessId::from_name("codex"), Some(codex::ID));
        assert_eq!(HarnessId::from_name("claude"), Some(claude::ID));
        assert_eq!(HarnessId::from_name("opencode"), Some(opencode::ID));
        assert_eq!(opencode::ID.capability(), "spawn:opencode");
        assert_eq!(opencode::ID.label(), "OpenCode");
        assert_eq!(HarnessId::from_name("grok"), Some(grok::ID));
        assert_eq!(grok::ID.capability(), "spawn:grok");
        assert_eq!(HarnessId::from_name("agy"), Some(agy::ID));
        assert_eq!(agy::ID.capability(), "spawn:agy");
        assert_eq!(agy::ID.label(), "Antigravity CLI");
        assert_eq!(HarnessId::from_name("Codex"), None);
        assert_eq!(HarnessId::from_name("aider"), None);
        assert_eq!(codex::ID.capability(), "spawn:codex");
        assert_eq!(claude::ID.label(), "Claude");
        assert_eq!(codex::ID.to_string(), "codex");
    }

    #[test]
    fn an_id_serializes_as_its_name_and_only_a_known_one_reads() {
        assert_eq!(serde_json::to_value(codex::ID).unwrap(), "codex");
        assert_eq!(
            serde_json::from_value::<HarnessId>(serde_json::json!("claude")).unwrap(),
            claude::ID
        );
        assert!(serde_json::from_value::<HarnessId>(serde_json::json!("aider")).is_err());
    }

    #[test]
    fn every_descriptor_is_complete_and_its_id_unique() {
        let mut seen = std::collections::HashSet::new();
        for descriptor in descriptors() {
            assert!(seen.insert(descriptor.id), "{} twice", descriptor.id);
            let name = descriptor.id.name();
            assert!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
                "{name}: ids are lowercase letters and digits, as settings keys use them"
            );
            assert!(!descriptor.label.is_empty());
            if let Some(full_access) = descriptor.full_access {
                assert!(full_access.detail.ends_with('.'), "{name}");
            }
            assert_eq!(descriptor.id.descriptor(), descriptor);
        }
    }

    #[test]
    fn the_apps_read_each_harness_as_published() {
        // The Mac's SpawnCopyTests decode this same JSON.
        assert_eq!(
            serde_json::to_value(published()).unwrap(),
            serde_json::json!([
                {"id": "codex", "label": "Codex", "billing": true,
                 "full_access": {"detail": "Full access lets spawned Codex run outside the sandbox and use shell commands and MCP tools without approval prompts. Off uses the workspace sandbox, and its approval prompts go to the agent that spawned it, or to you if that agent cannot answer them.", "default_on": true}},
                {"id": "claude", "label": "Claude", "billing": true,
                 "full_access": {"detail": "Spawned Claude runs with --dangerously-skip-permissions. Off lets it edit files; anything else that would ask goes to the agent that spawned it, or to you if that agent cannot answer it.", "default_on": true}},
                {"id": "opencode", "label": "OpenCode", "billing": true,
                 "full_access": {"detail": "Spawned OpenCode runs with every permission set to allow. Off allows file work in its folder and questions in the owner's Agent Relay inbox.", "default_on": true}},
                {"id": "grok", "label": "Grok", "billing": true,
                 "full_access": {"detail": "Spawned Grok runs with --always-approve and without its sandbox. Off runs it in Grok's workspace sandbox, which keeps it to its workspace folder.", "default_on": true}},
                {"id": "muse", "label": "Muse Code", "billing": true,
                 "full_access": {"detail": "Spawned Muse Code runs with --yolo. Off keeps Muse Code's sandbox and refuses actions that would ask for approval.", "default_on": false}},
                {"id": "devin", "label": "Devin", "billing": true,
                 "full_access": {"detail": "Spawned Devin uses dangerous permission mode. Off uses accept-edits and permits only the private Agent Relay send tool; other approval requests are refused.", "default_on": false}},
                {"id": "droid", "label": "Factory Droid", "billing": true},
                {"id": "agy", "label": "Antigravity CLI", "billing": true,
                 "full_access": {"detail": "Spawned agy runs with --dangerously-skip-permissions. Off uses its accept-edits mode, which lets it edit files; anything else that would ask for approval cannot be answered remotely.", "default_on": true}},
            ])
        );
    }

    #[test]
    fn the_registry_finds_each_adapter_and_the_owner_of_a_session() {
        let home = tempfile::tempdir().unwrap();
        let cx = HarnessContext::system(
            &BTreeMap::new(),
            home.path(),
            home.path(),
            Arc::new(crate::relay::process::FakeProcesses::default()),
        );
        let registry = Registry::builtin(&cx);
        for id in ids() {
            let adapter = registry.get(id).unwrap();
            assert_eq!(adapter.descriptor().id, id);
            assert!(adapter.spawn().is_some(), "{id} spawns");
        }
        use crate::relay::store::SessionKind;
        let owner = |kind| {
            let target = Target::new(kind, "s1");
            registry
                .spawners()
                .find(|(_, facet)| facet.owns(&target))
                .map(|(id, _)| id)
        };
        assert_eq!(owner(SessionKind::Codex), Some(codex::ID));
        assert_eq!(owner(SessionKind::ClaudeTerminal), Some(claude::ID));
        assert_eq!(owner(SessionKind::OpenCode), Some(opencode::ID));
        assert_eq!(owner(SessionKind::OpenCodeOpen), None);
        assert_eq!(owner(SessionKind::Grok), Some(grok::ID));
        assert_eq!(owner(SessionKind::GrokOpen), None);
        assert_eq!(owner(SessionKind::MuseOpen), Some(muse::ID));
        // Antigravity chats are agy's only once it started them.
        assert_eq!(owner(SessionKind::Antigravity), None);
        assert!(registry
            .spawner_of(&Target::new(SessionKind::Devin, "d"))
            .is_none());
    }
}
