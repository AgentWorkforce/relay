//! `agent-relay-node serve`: the long-running core the desktop UIs
//! drive.
//!
//! One daemon per socket, enforced by an exclusive lock held for the
//! process's life. It serves the bridge on a 0600 Unix socket in a 0700
//! directory (on Windows, on the named pipe `relay::transport` derives from
//! the socket path, limited to this user by its DACL), rediscovers the
//! workspace every 30 s and on request, verifies a newly found key with
//! Relaycast, keeps push channels for registered agents, and stops on
//! SIGTERM/SIGINT (Ctrl-C, Ctrl-Break, console close or system shutdown on
//! Windows), `daemon.shutdown`, or — with `--exit-on-stdin-eof`, when a
//! parent app hosts it — its stdin closing.

mod blocking_writes;
pub(crate) use blocking_writes::SocketWrites;
mod watchers;
use crate::relay::agents::KeyedLocks;
use crate::relay::backoff::{BackoffNotice, RelaycastBackoff, WorkspaceScope};
use crate::relay::claude_delivery_policy::ClaudeDeliveryPolicy;
use crate::relay::connect::{ConnectState, CONNECT_STORE_FILE};
use crate::relay::delivery::{DeliveryState, DeliveryTiming};
use crate::relay::messaging::MessagingState;
use crate::relay::outbound::{Outbound, RelaySocket};
use crate::relay::paths::{self, CorePaths};
use crate::relay::protocol::{ErrorKind, RpcError, BRIDGE_VERSION};
use crate::relay::push::{PushContext, PushManager, PushSignal, PushTarget, PushTiming};
use crate::relay::state::{
    now_ms, DaemonInfo, Hub, Level, MachineInfo, Status, Verification, WorkspaceStatus,
};
use crate::relay::store::{PublishedJournal, Registration, StoreHandle};
use crate::relay::transport::CoreListener;
use crate::relay::workspace::{self, Secret, Workspace};
use crate::relay::{app_store, client, machine, server};
use anyhow::{Context, Result};
use fs2::FileExt;
use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

pub mod key_rotation;
mod plugins;
pub use plugins::{
    AccountPlugin, CallContext, ConnectionCaller, ExternalCaller, MethodExtension, Permit, Plugins,
    SessionPolicy, SpawnCall, SpawnCallers, SpawnRequest, TurnEndAdvisories, TurnEndAdvisory,
};
mod relaycast_writes;
mod workspace_verification;

/// A failure whose message is safe to print as is.
#[derive(Debug)]
pub struct SafeError(pub String);

impl std::fmt::Display for SafeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SafeError {}

/// How the daemon was started. The Agent Relay site is not among the
/// options: a build signs in to the site it was made for
/// (`links::built_in_site_url`).
#[derive(Clone, Debug)]
pub struct ServeOptions {
    pub socket: Option<PathBuf>,
    pub app_data_dir: Option<PathBuf>,
    pub exit_on_stdin_eof: bool,
    /// Run as the Linux headless service: the systemd user unit owns
    /// startup, so the GUI's autostart entry is removed and never written,
    /// and the agent-led setup defaults apply at start.
    pub headless: bool,
    pub connect_ephemeral: bool,
    /// Started by the relay CLI (`relay init`, `--cli-managed`): headless,
    /// but the desktop app's login entry is kept, and neither the agent-led
    /// defaults at start nor the integration defaults of each refresh pass
    /// are applied, because the CLI turns on exactly the settings the person
    /// chose (and turns them off again on `relay init --uninstall`).
    pub cli_managed: bool,
}

/// Everything the core reads from its surroundings, fixed at start. Its
/// `Debug` names the environment's variables but never their values, which
/// can be keys.
#[derive(Clone)]
pub struct Config {
    pub paths: CorePaths,
    pub home: PathBuf,
    pub app_data_dir: PathBuf,
    pub env: BTreeMap<String, String>,
    pub version: String,
    pub host_name: String,
    pub rediscover_every: Duration,
    pub push_timing: PushTiming,
    pub delivery_timing: DeliveryTiming,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("paths", &self.paths)
            .field("home", &self.home)
            .field("app_data_dir", &self.app_data_dir)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("version", &self.version)
            .field("host_name", &self.host_name)
            .field("rediscover_every", &self.rediscover_every)
            .field("push_timing", &self.push_timing)
            .field("delivery_timing", &self.delivery_timing)
            .finish()
    }
}

impl Config {
    pub fn from_process(options: &ServeOptions) -> Result<Config> {
        let home = paths::home()?;
        let env: BTreeMap<String, String> = std::env::vars().collect();
        let lookup = |key: &str| env.get(key).cloned();
        let paths = CorePaths::resolve(options.socket.as_deref(), lookup, &home)
            .map_err(|error| SafeError(error.to_string()))?;
        let app_data_dir =
            app_store::resolve_data_dir(options.app_data_dir.as_deref(), &lookup, &home);
        Ok(Config {
            paths,
            home,
            app_data_dir,
            // Read before `env` moves into the config.
            delivery_timing: DeliveryTiming::from_env(&lookup),
            env,
            version: crate::VERSION.to_string(),
            host_name: machine::host_name(),
            rediscover_every: Duration::from_secs(30),
            push_timing: PushTiming::default(),
        })
    }
}

/// The running core: state, workspace, the agent store, push channels,
/// delivery and messaging state, and the stop signal.
pub struct Core {
    #[doc(hidden)]
    pub config: Config,
    #[doc(hidden)]
    pub hub: Hub,
    pub(crate) workspace: Mutex<Option<Workspace>>,
    /// Why the last discovery could not use the CLI's workspace, once
    /// reported, so the same reason is not repeated every pass.
    discovery_problem: Mutex<Option<String>>,
    push: tokio::sync::Mutex<PushManager>,
    shutdown: watch::Sender<bool>,
    // OP admission/dispatch and delivery attachment stores can outlive a cancelled request await.
    // The actual closure owns a permit until all its local writes finish.
    blocking_writes: Arc<blocking_writes::Tracker>,
    // Nested maintenance producers are quiesced by the daemon, not by a
    // standalone socket stop while unrelated Core watchers may remain live.
    blocking_write_producers: Arc<blocking_writes::Tracker>,
    pub machine_prefix: String,
    #[doc(hidden)]
    pub store: StoreHandle,
    #[doc(hidden)]
    pub plugins: Plugins,
    /// Project metadata shared by local discovery and upload history.
    #[doc(hidden)]
    pub project_names: crate::relay::project::Names,
    /// Completed provider snapshots. Bridge reads never scan providers.
    pub(crate) session_snapshot: crate::relay::local_methods::PresentationSnapshot,
    /// Presence from completed background discovery; listings never query
    /// provider databases to derive a delivery-wait explanation.
    pub(crate) runtime_presence: Mutex<
        Option<(
            std::time::Instant,
            std::collections::HashSet<crate::relay::store::Target>,
        )>,
    >,
    /// Native title and mobile-state publications fence older roster snapshots.
    pub(crate) roster_revision: std::sync::atomic::AtomicU64,
    /// Coalesces authenticated startup signals; never selects a chat.
    pub(crate) codex_discovery_refresh: std::sync::atomic::AtomicBool,
    /// One change at a time per session (`target.key()`).
    pub(crate) target_locks: KeyedLocks,
    /// One delivery at a time per agent name; a removal waits for it.
    pub(crate) agent_locks: KeyedLocks,
    /// Serialize roster metadata and presence writes for each relay name.
    pub(crate) roster_locks: KeyedLocks,
    /// Names being registered right now, so two sessions cannot claim one.
    pub(crate) claiming: Mutex<std::collections::HashSet<String>>,
    /// Setup routes and the delivery supervisor can both request a pass;
    /// admission limits and lifecycle state are reconciled by one at a
    /// time. The guard also carries the activation journal last mirrored
    /// onto roster metadata — `None` until this daemon has mirrored — so
    /// a failed patch or a cleared journal stays dirty until republished.
    pub(crate) auto_activation: tokio::sync::Mutex<Option<PublishedJournal>>,
    /// Whether the first lifecycle pass has told Relaycast which agents
    /// were already absent when this daemon started.
    pub(crate) presence_announced: std::sync::atomic::AtomicBool,
    /// Held while integration defaults are applied and while the person
    /// changes an integration setting, so a default never lands after an
    /// opt-out it did not see.
    pub(crate) integration_settings: std::sync::Mutex<()>,
    /// Presence changes Relaycast has not confirmed yet, by agent name:
    /// `idle` or `active`. Retried every lifecycle pass until the update
    /// succeeds, so an outage never leaves an ended agent shown active.
    pub(crate) presence_pending: std::sync::Mutex<std::collections::BTreeMap<String, &'static str>>,
    /// Agents being renamed away from: what is already addressed to them
    /// is still delivered, to the same session, until they are removed.
    pub(crate) retiring: Mutex<BTreeMap<String, (Registration, Secret)>>,
    /// Renewals of agents enrolled through relaygate: one at a time per
    /// agent, and when each may be tried again.
    pub(crate) gate_locks: KeyedLocks,
    pub(crate) gate_renewals: Mutex<crate::relay::agents::GateRenewals>,
    /// Gate agents whose undo could not delete them yet; empty without a
    /// gate.
    pub(crate) gate_cleanups: Mutex<crate::relay::agents::GateCleanups>,
    pub(crate) delivery: Mutex<DeliveryState>,
    pub(crate) claude_delivery: ClaudeDeliveryPolicy,
    pub(crate) mobile_claude_plugins: crate::relay::claude_mobile_plugin::Installations,
    /// Workspace-wide pacing shared by queue reads, heartbeats, lifecycle
    /// calls and direct-node token refreshes.
    pub(crate) relaycast_backoff: Arc<RelaycastBackoff>,
    /// Accountless Connect credentials are isolated from workspace registrations.
    pub(crate) connect: Mutex<ConnectState>,
    pub(crate) connect_lifetime: super::connect_lifetime::ConnectLifetime,
    /// Per-session send tokens handed out while `session_send_tokens` is on.
    pub(crate) session_tokens: super::session_tokens::SessionTokens,
    #[doc(hidden)]
    pub messaging: Mutex<MessagingState>,
    /// One relayfile subscription change at a time: they share workspace
    /// subscription state.
    pub(crate) integration_lock: tokio::sync::Mutex<()>,
    /// Whether the refresh pass turns on the integration defaults
    /// (`apply_integration_defaults`). Off for a core the relay CLI manages
    /// (`--cli-managed`): it turns on only the tools the person chose.
    pub(crate) integration_defaults: std::sync::atomic::AtomicBool,
    /// The spawn node, while spawns are on (`relay::spawn`).
    pub(crate) spawn_node: tokio::sync::Mutex<Option<crate::relay::spawn::node::SpawnNode>>,
    /// The workspace's leaders, read on first need (`relay::leaders`).
    pub(crate) leaders: crate::relay::leaders::Cache,
    /// Cloud's delegation keys, read on first need (`relay::delegation`).
    pub(crate) delegation_keys: crate::relay::delegation::Keys,
    /// Which of a session's identities received each verified approval.
    pub(crate) delegation_recipients: crate::relay::delegation::Recipients,
    /// Leaders' and delegates' approval DM copies whose tries are over.
    #[cfg(test)]
    pub(crate) notice_copies_settled: std::sync::atomic::AtomicUsize,
    pub(crate) me: std::sync::Weak<Core>,
}

impl Core {
    /// Builds the core with no plugins; see [`Core::with_plugins`].
    pub fn new(config: Config) -> (Arc<Core>, mpsc::UnboundedReceiver<PushSignal>) {
        Core::with_plugins(config, Plugins::default())
    }

    /// Builds the core and loads the agent store; the returned receiver
    /// carries its push signals to [`Core::pump_push_signals`].
    pub fn with_plugins(
        config: Config,
        plugins: Plugins,
    ) -> (Arc<Core>, mpsc::UnboundedReceiver<PushSignal>) {
        plugins.extension_method_names(true); // A repeated name fails at startup.
        let machine_prefix = machine::machine_prefix(&config.host_name);
        let hub = Hub::new(
            DaemonInfo {
                build_revision: Some(crate::BUILD_REVISION.into()),
                history_version: plugins.history_version.map(Into::into),
                version: config.version.clone(),
                bridge_version: BRIDGE_VERSION,
                pid: std::process::id(),
                started_at_ms: now_ms(),
                socket: config.paths.socket.display().to_string(),
            },
            MachineInfo {
                host_name: config.host_name.clone(),
                machine_prefix: machine_prefix.clone(),
            },
        );
        let (signals, signal_rx) = mpsc::unbounded_channel();
        let relaycast_backoff = Arc::new(RelaycastBackoff::default());
        let (shutdown, _) = watch::channel(false);
        let store = StoreHandle::open_agent_store(
            config.app_data_dir.join(app_store::STORE_FILE),
            &machine_prefix,
        );
        // Persist the installation-scoped Cloud reconciliation id before
        // any credential-bearing identity sync can run. It also names this
        // install's provider instance on every node socket.
        let _ = store.update(|store| store.ensure_desktop_sync_source_id());
        let mut push_context = PushContext::new(
            config.version.clone(),
            machine_prefix.clone(),
            config.push_timing,
            signals,
            relaycast_backoff.clone(),
        );
        if let Some(install_id) = store.read(|store| store.desktop_sync_source_id.clone()) {
            push_context = push_context.with_install_id(install_id);
        }
        let push = PushManager::new(push_context);
        let mut connect = ConnectState::load(config.app_data_dir.join(CONNECT_STORE_FILE));
        // This runs before the core is exposed or begins other startup work:
        // a queued terminal handoff from an expired Connect must not become a
        // turn merely because the probe restarted after its expiry.
        connect.reconcile_expired(plugins.injector.as_ref());
        // The account's default for automatic activation: an unset setting
        // becomes on, and a saved choice either way is left alone.
        if plugins
            .account
            .as_ref()
            .is_some_and(|account| account.auto_activate_by_default())
        {
            let _ = store.update(|store| {
                store.auto_activate.get_or_insert(true);
            });
        }
        let claude_delivery = ClaudeDeliveryPolicy::open(&config.app_data_dir);
        let project_names = crate::relay::project::Names::new(crate::relay::workspace::relay_home(
            &|key| config.env.get(key).cloned(),
            &config.home,
        ));
        let core = Arc::new_cyclic(|me| Core {
            config,
            hub,
            workspace: Mutex::new(None),
            discovery_problem: Mutex::new(None),
            push: tokio::sync::Mutex::new(push),
            shutdown,
            blocking_writes: Default::default(),
            blocking_write_producers: Default::default(),
            machine_prefix,
            store,
            plugins,
            project_names,
            session_snapshot: Default::default(),
            runtime_presence: Default::default(),
            roster_revision: std::sync::atomic::AtomicU64::new(0),
            codex_discovery_refresh: std::sync::atomic::AtomicBool::new(false),
            target_locks: KeyedLocks::default(),
            agent_locks: KeyedLocks::default(),
            roster_locks: KeyedLocks::default(),
            claiming: Mutex::default(),
            auto_activation: tokio::sync::Mutex::new(None),
            presence_announced: std::sync::atomic::AtomicBool::new(false),
            integration_settings: std::sync::Mutex::new(()),
            presence_pending: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            retiring: Mutex::default(),
            gate_locks: KeyedLocks::default(),
            gate_renewals: Mutex::default(),
            gate_cleanups: Mutex::default(),
            delivery: Mutex::default(),
            claude_delivery,
            mobile_claude_plugins: Default::default(),
            relaycast_backoff,
            connect: Mutex::new(connect),
            connect_lifetime: Default::default(),
            session_tokens: Default::default(),
            messaging: Mutex::default(),
            integration_lock: tokio::sync::Mutex::new(()),
            integration_defaults: std::sync::atomic::AtomicBool::new(true),
            spawn_node: tokio::sync::Mutex::new(None),
            leaders: Default::default(),
            delegation_keys: Default::default(),
            delegation_recipients: Default::default(),
            #[cfg(test)]
            notice_copies_settled: Default::default(),
            me: me.clone(),
        });
        if let Some(trusted) = &core.plugins.trusted {
            trusted.bind_cloud(core.plugins.cloud.clone());
        }
        crate::relay::settings_watch::attach_plugins(&core);
        (core, signal_rx)
    }

    /// This core, for work that outlives the call that starts it.
    pub(crate) fn arc(&self) -> Option<Arc<Core>> {
        self.me.upgrade()
    }

    /// The workspace last discovered.
    pub fn workspace(&self) -> Option<Workspace> {
        self.workspace.lock().unwrap().clone()
    }

    pub fn hub(&self) -> &Hub {
        &self.hub
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn status(&self) -> Status {
        self.hub.snapshot()
    }

    pub fn relaycast_scope(&self, base_url: &str, key: &Secret) -> WorkspaceScope {
        let label = self
            .workspace()
            .filter(|workspace| workspace.base_url == base_url && workspace.key == *key)
            .and_then(|_| {
                let workspace = self.status().workspace;
                workspace.workspace_name.or(workspace.workspace_id)
            })
            .unwrap_or_else(|| "this workspace".into());
        WorkspaceScope::credential(base_url, key, label)
    }

    pub(crate) fn relaycast_registration_scope(
        &self,
        registration: &Registration,
        agent_token: &Secret,
    ) -> WorkspaceScope {
        if registration.gate.is_some() {
            return self.relaycast_gate_scope(&registration.base_url);
        }
        let key = self
            .key_for(registration)
            .unwrap_or_else(|| agent_token.clone());
        self.relaycast_scope(&registration.base_url, &key)
    }

    /// The one backoff scope of every agent enrolled through the gate at
    /// `gate_url`: Relaycast's 429s pass through the gate for its one
    /// workspace, not for one agent's rotating token. Keyed by the gate
    /// alone, so it is the same before and after the device token is first
    /// read (a delivery read after a restart can come first).
    pub(crate) fn relaycast_gate_scope(&self, gate_url: &str) -> WorkspaceScope {
        let label = self
            .workspace()
            .filter(|workspace| {
                workspace.gate_url.as_deref() == Some(gate_url) || workspace.base_url == gate_url
            })
            .and_then(|_| {
                let workspace = self.status().workspace;
                workspace.workspace_name.or(workspace.workspace_id)
            })
            .unwrap_or_else(|| "this workspace".into());
        WorkspaceScope::id(gate_url, "relaygate", label)
    }

    pub(crate) fn relaycast_workspace_id_scope(
        &self,
        base_url: &str,
        workspace_id: &str,
        label: impl Into<String>,
    ) -> WorkspaceScope {
        WorkspaceScope::id(base_url, workspace_id, label)
    }

    pub(crate) fn relaycast_poll_allowed(&self, workspace: &WorkspaceScope) -> bool {
        self.relaycast_backoff.allowed(workspace)
    }

    pub(crate) fn relaycast_write_allowed(&self, workspace: &WorkspaceScope) -> bool {
        self.relaycast_backoff.allowed_write(workspace)
    }

    pub fn observe_relaycast_result<T>(
        &self,
        workspace: &WorkspaceScope,
        result: &relaycast::Result<T>,
    ) {
        match result {
            Ok(_) => self.relaycast_backoff.record_success(workspace),
            Err(error) => {
                if let Some(notice) = self.relaycast_backoff.record_error(workspace, error) {
                    self.report_relaycast_backoff(workspace, &notice);
                }
                self.schedule_verification_after_refusal(workspace, error);
            }
        }
    }

    fn report_relaycast_backoff(&self, workspace: &WorkspaceScope, notice: &BackoffNotice) {
        self.hub
            .activity(Level::Warning, notice.message(workspace.label()));
    }

    /// The workspace this daemon uses now: the `agent-relay` CLI's when it
    /// selects one, else the signed-in account's (`workspace::resolve`).
    /// `None` when neither names one or the one selected may not be used.
    pub fn discover(&self) -> Option<Workspace> {
        self.discovery().ok().flatten()
    }

    /// Like [`Core::discover`], with the printable reason the selected
    /// workspace may not be used: the CLI's, or in a build for its own site
    /// the account's.
    fn discovery(&self) -> Result<Option<Workspace>, workspace::Refusal> {
        let env = |key: &str| self.config.env.get(key).cloned();
        workspace::resolve_for_site(
            app_store::load_cloud(&self.config.app_data_dir).as_ref(),
            &env,
            &self.config.home,
            crate::relay::links::built_in_site_url(),
        )
    }

    /// The local half of `refresh_workspace`: records the workspace
    /// discovery finds now, and answers whether Relaycast is still to be
    /// asked about it. Nothing here waits on the network.
    pub fn rediscover_workspace(&self) -> bool {
        let (found, problem) = match self.discovery() {
            Ok(found) => (found, None),
            Err(refusal) => (None, Some(refusal.activity())),
        };
        let new_problem = {
            let mut reported = self.discovery_problem.lock().unwrap();
            let new = problem.is_some() && *reported != problem;
            *reported = problem.clone();
            new
        };
        if let (true, Some(problem)) = (new_problem, &problem) {
            self.hub.activity(Level::Warning, problem.clone());
        }
        let changed = {
            let mut current = self.workspace.lock().unwrap();
            let changed = *current != found;
            *current = found.clone();
            if changed {
                #[cfg(test)]
                workspace_verification::discovery_publication_probe::entered(&self.store.path());
                // Publish Pending while the same credential lock still owns
                // the install: no observer may pair this key with the prior
                // key's Verified status.
                self.hub.update(|status| {
                    status.workspace = WorkspaceStatus::discovered(found.as_ref())
                        .keeping_plan_of(&status.workspace);
                });
            }
            changed
        };
        if changed {
            match &found {
                Some(workspace) => self.hub.activity(
                    Level::Info,
                    format!(
                        "Using the Agent Relay workspace from {} at {}.",
                        workspace.source.describe(),
                        workspace.base_url
                    ),
                ),
                // A refused selection was reported above.
                None if problem.is_some() => {}
                None => self.hub.activity(
                    Level::Warning,
                    "Run `relay init` or sign in to use an Agent Relay workspace.",
                ),
            }
            // The spawn node follows the workspace. At start the first agent
            // sync can run before discovery, and nothing else would bring
            // the node up once the workspace is found.
            self.sync_spawn_node_soon();
        } else if found.as_ref().is_some_and(Workspace::is_gate_only) && self.spawn_node_outdated()
        {
            // A gate-only install's node follows the desktop's relay-node
            // credential (`CloudAccess::relay_node_credential`), which can
            // be minted, replaced or forgotten while the workspace stays
            // the same: the desktop rediscovers to have it read again.
            self.sync_spawn_node_soon();
        }
        let verification = self.status().workspace.verification;
        found.is_some()
            && (changed
                || matches!(
                    verification,
                    Verification::Pending | Verification::Unreachable
                ))
    }

    /// Reconciles the spawn node in the background, when there is a
    /// runtime to do it on.
    fn sync_spawn_node_soon(&self) {
        if let (Some(core), Ok(runtime)) = (self.arc(), tokio::runtime::Handle::try_current()) {
            runtime.spawn(async move { core.sync_spawn_node().await });
        }
    }

    /// Keeps one push channel per target (the delivery runtime's call). A
    /// stopped channel leaves the snapshot through its `Stopped` signal.
    pub async fn sync_push(&self, targets: Vec<PushTarget>) {
        self.push.lock().await.sync(targets).await;
    }

    /// Folds push signals into the status snapshot, handing wakes to
    /// `on_wake`, for the daemon's life.
    pub async fn pump_push_signals(
        self: Arc<Core>,
        mut signals: mpsc::UnboundedReceiver<PushSignal>,
        on_wake: impl Fn(String, Option<serde_json::Value>) + Send + 'static,
    ) {
        while let Some(signal) = signals.recv().await {
            match signal {
                PushSignal::State { agent, state } => {
                    self.hub.update(|status| {
                        status.push.insert(agent, state);
                    });
                }
                PushSignal::Stopped { agent } => {
                    self.hub.update(|status| {
                        status.push.remove(&agent);
                    });
                }
                PushSignal::Wake { agent, frame } => on_wake(agent, frame),
                PushSignal::Presence { target, sent_at } => {
                    self.record_push_presence(&target, sent_at);
                }
                PushSignal::Backoff { workspace, notice } => {
                    self.report_relaycast_backoff(&workspace, &notice);
                }
            }
        }
    }

    pub fn request_shutdown(&self) {
        // Every greeted connection can observe this stop immediately. Queue
        // its once-only notice BEFORE waking it, independent of runner delay.
        self.hub.shutting_down();
        // A runner may not have subscribed yet. Keep the request for future
        // receivers too; watch::Sender::send discards it when none exist.
        #[cfg(test)]
        lifecycle_probe::shutdown_stop_boundary(
            &self.store.path(),
            self.hub.shutdown_event().is_some(),
        );
        self.shutdown.send_replace(true);
    }

    pub fn shutdown_requested(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Whether shutdown was requested: no new work starts.
    pub(crate) fn stopping(&self) -> bool {
        *self.shutdown.borrow()
    }

    /// Tracked blocking writes remain owned even if its request deadline
    /// drops the returned JoinHandle. Acquire before enqueueing the closure.
    pub(crate) fn spawn_blocking_write<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        let permit = self.blocking_writes.start();
        let socket = SocketWrites::capture();
        let socket_permit = socket.as_ref().map(SocketWrites::start);
        tokio::task::spawn_blocking(move || {
            let owned = move || {
                let _permit = permit;
                let _socket_permit = socket_permit;
                work()
            };
            match socket {
                Some(scope) => scope.sync_scope(owned),
                None => owned(),
            }
        })
    }

    /// Own a built-in asynchronous write-capable task through the same
    /// final writer fence. Acquire BEFORE spawn; nested tasks must acquire
    /// their own permit before the outer task can release its permit.
    /// The fence observes counts and never prevents this continuous handoff.
    pub(crate) fn spawn_owned_write<T: Send + 'static>(
        &self,
        work: impl std::future::Future<Output = T> + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        let permit = self.blocking_writes.start();
        let socket = SocketWrites::capture();
        let socket_permit = socket.as_ref().map(SocketWrites::start);
        tokio::spawn(async move {
            let owned = async move {
                let _permit = permit;
                let _socket_permit = socket_permit;
                work.await
            };
            match socket {
                Some(scope) => scope.scope(owned).await,
                None => owned.await,
            }
        })
    }

    /// Keep a nested producer counted from before it is spawned until its
    /// future is dropped. A cancelled outer JoinSet may not yet have polled
    /// cancellation of an inner producer that is about to enqueue a writer.
    pub(crate) fn blocking_write_producer(&self) -> impl Send + 'static {
        self.blocking_write_producers.start()
    }

    /// Called only after top maintenance supervisors are stopped/joined.
    /// Then no nested producer can enqueue a writer after the writer fence.
    pub(crate) async fn blocking_write_producers_stopped(&self) -> bool {
        let stopped = self.blocking_write_producers.stopped();
        tokio::pin!(stopped);
        #[cfg(test)]
        {
            let first = futures_util::poll!(&mut stopped);
            lifecycle_probe::producer_fence(&self.store.path(), first.is_pending());
            if let std::task::Poll::Ready(healthy) = first {
                return healthy;
            }
        }
        stopped.await
    }

    pub(crate) async fn blocking_writes_stopped(&self) -> bool {
        self.blocking_writes.stopped().await
    }

    /// Stops every push channel and tells clients the daemon is going.
    pub async fn stop(&self) {
        self.hub.shutting_down();
        self.stop_runtime().await;
    }

    async fn stop_runtime(&self) {
        self.push.lock().await.stop().await;
        // The push consumer is already quiesced during runner shutdown.
        // Its Stopped signals cannot clear the snapshot after it has joined.
        self.hub.update(|status| status.push.clear());
        self.stop_spawn_node().await;
    }
}

/// Holds the single-instance lock for `paths` for as long as it lives.
pub struct InstanceLock {
    _file: fs::File,
}

impl InstanceLock {
    pub fn acquire(paths: &CorePaths) -> Result<InstanceLock> {
        paths::socket_directory(paths.directory()).map_err(|error| SafeError(error.to_string()))?;
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&paths.lock)?;
        // Windows: the lock file inherits the user profile's private ACL.
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.try_lock_exclusive().map_err(|_| {
            SafeError("Agent Relay core is already running for this socket.".into())
        })?;
        Ok(InstanceLock { _file: file })
    }
}

/// The bound socket; removes its own inode (and only that) when dropped.
/// On Windows there is no file: the pipe goes when its last instance closes.
pub struct BoundSocket {
    listener: Option<CoreListener>,
    path: PathBuf,
    #[cfg(unix)]
    inode: (u64, u64),
}

impl BoundSocket {
    /// Binds `paths.socket`. The caller holds the instance lock, so a socket
    /// already at the path belongs to a daemon that is gone and is replaced;
    /// anything that is not a socket is never deleted.
    #[cfg(unix)]
    pub fn bind(paths: &CorePaths) -> Result<BoundSocket> {
        if let Ok(metadata) = fs::symlink_metadata(&paths.socket) {
            if !metadata.file_type().is_socket() {
                return Err(SafeError(format!(
                    "{} exists and is not a socket; move it aside.",
                    paths.socket.display()
                ))
                .into());
            }
            fs::remove_file(&paths.socket)?;
        }
        let listener = CoreListener::bind(&paths.socket)
            .with_context(|| format!("could not listen on {}", paths.socket.display()))?;
        fs::set_permissions(&paths.socket, fs::Permissions::from_mode(0o600))?;
        let metadata = fs::symlink_metadata(&paths.socket)?;
        Ok(BoundSocket {
            listener: Some(listener),
            path: paths.socket.clone(),
            inode: (metadata.dev(), metadata.ino()),
        })
    }

    /// Creates the named pipe for `paths.socket`. A pipe a process that is
    /// gone created closed with it, so there is nothing stale to replace;
    /// one another process holds is never joined.
    #[cfg(windows)]
    pub fn bind(paths: &CorePaths) -> Result<BoundSocket> {
        let listener = CoreListener::bind(&paths.socket).with_context(|| {
            format!(
                "could not listen on {} for {}",
                crate::relay::transport::pipe_name(&paths.socket),
                paths.socket.display()
            )
        })?;
        Ok(BoundSocket {
            listener: Some(listener),
            path: paths.socket.clone(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The listener, for the accept loop; the socket file stays owned here.
    pub fn take_listener(&mut self) -> Option<CoreListener> {
        self.listener.take()
    }
}

#[cfg(unix)]
impl Drop for BoundSocket {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(&self.path) {
            if (metadata.dev(), metadata.ino()) == self.inode {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Runs the daemon until it is told to stop.
pub fn serve(options: ServeOptions) -> Result<()> {
    serve_with(options, default_plugin_builder())
}

/// The plugins `serve` runs with: a build may set its own once, at
/// start. Without one the core works from its workspace key, with no account.
static PLUGIN_BUILDER: std::sync::OnceLock<PluginBuilder> = std::sync::OnceLock::new();

/// Sets what this build adds to the core's plugins.
pub fn set_plugin_builder(builder: PluginBuilder) {
    let _ = PLUGIN_BUILDER.set(builder);
}

fn default_plugin_builder() -> PluginBuilder {
    PLUGIN_BUILDER.get().copied().unwrap_or(PluginBuilder {
        profile: |_| None,
        session_sources: |_| Default::default(),
        finish: |local, _, _| local,
    })
}

/// What a build of the core adds to this computer's plugins before it serves.
#[derive(Clone, Copy)]
pub struct PluginBuilder {
    /// Where this build's agent CLIs keep their settings.
    pub profile: fn(&Config) -> Option<crate::relay::local::ClientProfile>,
    /// What this build knows about sessions beyond this computer's discovery.
    pub session_sources: fn(&Config) -> crate::relay::session_sources::SessionSources,
    /// Adds this build's plugins to this computer's.
    pub finish: fn(Plugins, &Config, &ServeOptions) -> Plugins,
}

/// Serves with the plugins `build` returns from this computer's.
pub fn serve_with(options: ServeOptions, build: PluginBuilder) -> Result<()> {
    let config = Config::from_process(&options)?;
    let _lock = InstanceLock::acquire(&config.paths)?;
    crate::relay::diagnostics::initialize(&config.home, &config.app_data_dir);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("relay-core")
        .build()?;
    let result = runtime.block_on(async move {
        // Before the socket exists: a client that sees it may signal at once.
        let stop_signals = StopSignals::register();
        let socket = BoundSocket::bind(&config.paths)?;
        // A CLI-managed core writes into Pi's folder only once relay init
        // turns `pi_extension` on for a person who chose Pi.
        let mut local = crate::relay::local::plugins_with_options(
            &config,
            None,
            (build.profile)(&config),
            !options.cli_managed,
            (build.session_sources)(&config),
        );
        if let Some(relay_send) = &mut local.relay_send {
            relay_send.agent_led_defaults_at_start = own_defaults(&options).agent_led;
        }
        let plugins = (build.finish)(local, &config, &options);
        let (core, signals) = Core::with_plugins(config, plugins);
        core.integration_defaults.store(
            own_defaults(&options).integration,
            std::sync::atomic::Ordering::SeqCst,
        );
        // A user may install and open the app after a standalone probe was
        // started. Once the app's launchd core is registered for this HOME,
        // yield the socket so its KeepAlive job can take over.
        #[cfg(target_os = "macos")]
        if options.headless {
            watch_macos_app_takeover(core.clone());
        }
        if options.connect_ephemeral {
            watch_connect_idle(core.clone());
        }
        if options.exit_on_stdin_eof {
            watch_stdin(core.clone());
        }
        run_with(core, socket, signals, stop_signals).await
    });
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

#[cfg(target_os = "macos")]
fn watch_macos_app_takeover(core: Arc<Core>) {
    let home = core.config.home.clone();
    let mut stopping = core.shutdown_requested();
    tokio::spawn(async move {
        let mut check = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = check.tick() => {
                    let home = home.clone();
                    let loaded = tokio::task::spawn_blocking(move || macos_app_core_loaded(&home))
                        .await
                        .unwrap_or(false);
                    if loaded {
                        core.hub.activity(Level::Info, "The Agent Relay app core is taking over.");
                        core.request_shutdown();
                        break;
                    }
                }
                changed = stopping.changed() => {
                    if changed.is_err() || *stopping.borrow() {
                        break;
                    }
                }
            }
        }
    });
}

#[cfg(target_os = "macos")]
fn macos_app_core_loaded(home: &Path) -> bool {
    use std::ffi::CStr;
    use std::process::Command;

    // launchd's GUI domain uses the account's login HOME, not an overriding
    // HOME used by tests or a shell. It cannot take over another HOME's socket.
    let uid = unsafe { libc::geteuid() };
    let mut record: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    let mut buffer = vec![0u8; 16 * 1024];
    let looked_up = unsafe {
        libc::getpwuid_r(
            uid,
            &mut record,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    if looked_up != 0 || found.is_null() {
        return false;
    }
    let Some(login_home) = (unsafe { CStr::from_ptr(record.pw_dir) }).to_str().ok() else {
        return false;
    };
    if home != Path::new(login_home) {
        return false;
    }
    let plist = Path::new("Contents/Library/LaunchAgents/com.agentrelay.desktop.core.plist");
    if !Path::new("/Applications/Agent Relay.app")
        .join(plist)
        .is_file()
        && !home
            .join("Applications/Agent Relay.app")
            .join(plist)
            .is_file()
    {
        return false;
    }
    Command::new("/bin/launchctl")
        .arg("print")
        .arg(format!("gui/{uid}/com.agentrelay.desktop.core"))
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Serves on `socket` until shutdown, then stops cleanly. Tests call this
/// with a core built on a temporary home.
pub async fn run(
    core: Arc<Core>,
    socket: BoundSocket,
    signals: mpsc::UnboundedReceiver<PushSignal>,
) -> Result<()> {
    run_with(core, socket, signals, StopSignals::register()).await
}

async fn run_with(
    core: Arc<Core>,
    socket: BoundSocket,
    signals: mpsc::UnboundedReceiver<PushSignal>,
    stop_signals: Option<StopSignals>,
) -> Result<()> {
    run_with_replies(core, socket, signals, stop_signals, true).await
}

/// Deterministic unit fixtures drive `check_replies` themselves. They omit the
/// background reply/inbox loop while retaining the socket, delivery, push and
/// shutdown paths. No installed switch.
#[cfg(test)]
pub(crate) async fn run_with_manual_replies(
    core: Arc<Core>,
    socket: BoundSocket,
    signals: mpsc::UnboundedReceiver<PushSignal>,
) -> Result<()> {
    run_with_replies(core, socket, signals, StopSignals::register(), false).await
}

async fn run_with_replies(
    core: Arc<Core>,
    socket: BoundSocket,
    signals: mpsc::UnboundedReceiver<PushSignal>,
    stop_signals: Option<StopSignals>,
    background_replies: bool,
) -> Result<()> {
    let result = run_owned_with_replies(
        core.clone(),
        socket,
        signals,
        stop_signals,
        background_replies,
    )
    .await;
    #[cfg(test)]
    exit_probe::exiting(&core, result.is_ok());
    result
}

async fn run_owned_with_replies(
    core: Arc<Core>,
    mut socket: BoundSocket,
    signals: mpsc::UnboundedReceiver<PushSignal>,
    stop_signals: Option<StopSignals>,
    background_replies: bool,
) -> Result<()> {
    // Own signal observation before startup effects. Poll a buffered OS signal
    // immediately; later select it alongside sync without cancelling sync work.
    let mut startup_signal = Box::pin(stop_on_signals(core.clone(), stop_signals));
    let _ = futures_util::FutureExt::now_or_never(startup_signal.as_mut());
    // A watcher may request shutdown before the runner is first polled.
    // Do not start discovery, registration, networking or background tasks
    // once that request is already retained.
    if core.stopping() {
        // A public in-process caller may already have used this Core before
        // starting its runner. Quiesce push producers before the final line
        // fence, but retain the spawn runtime used by admitted effects until
        // the actual delivery and writer owners have settled.
        core.push.lock().await.stop().await;
        let pumps_settled = core.deliveries_stopped().await;
        let producers_settled = core.blocking_write_producers_stopped().await;
        let writers_settled = runner_writers_stopped(&core).await;
        core.stop().await;
        if !pumps_settled || !producers_settled || !writers_settled {
            anyhow::bail!("background work did not settle; daemon state cannot be reused safely");
        }
        return Ok(());
    }
    let waker = core.clone();
    let pump = tokio::spawn(
        core.clone()
            .pump_push_signals(signals, move |agent, frame| {
                #[cfg(test)]
                lifecycle_probe::pump_wake(&waker.store.path());
                waker.wake(agent, frame)
            }),
    );
    let mut refresher = Some(tokio::spawn(refresh::run(core.clone())));
    {
        let sync = async {
            if !core.stopping() {
                #[cfg(test)]
                lifecycle_probe::sync_started(&core.store.path());
                core.sync_agents().await;
            }
        };
        tokio::pin!(sync);
        tokio::select! {
            biased;
            _ = startup_signal.as_mut() => { sync.await; }
            _ = &mut sync => {}
        }
    }
    // Account for a signal queued during sync's final Ready poll too.
    // A completed signal future already set stopping=true; never repoll it.
    if !core.stopping() {
        let _ = futures_util::FutureExt::now_or_never(startup_signal.as_mut());
    }
    // sync_agents may have awaited an in-flight reconciliation while a
    // retained stop arrived. Only the pump and refresher exist at this point;
    // own their settlement instead of starting later services after the stop.
    if core.stopping() {
        if let Some(account) = &core.plugins.account {
            account.shutdown().await;
        }
        // Startup sync may have opened channels before observing the stop.
        // Stop those producers without tearing down native effect dependencies.
        core.push.lock().await.stop().await;
        let push_settled = stop_push_pump(pump).await;
        let mut delivery = None;
        let mut replies = None;
        let settlement = background_settlement(
            &core,
            &mut delivery,
            &mut replies,
            &mut refresher,
            core.deliveries_stopped(),
        )
        .await;
        let settled = matches!(settlement, Ok(true));
        if !settled {
            core.hub.activity(
                Level::Warning,
                "Stopped before background work settled; state must not be reused yet.",
            );
        }
        if settlement.is_err() {
            #[cfg(test)]
            lifecycle_probe::retained_drain(&core.store.path());
            // Startup's push pump may already have started an injection. Keep
            // its async save/ack owner AND every blocking pass alive to finish.
            let _ = settle_background(
                &mut delivery,
                &mut replies,
                &mut refresher,
                core.deliveries_stopped(),
                &core.store.path(),
            )
            .await;
        }
        let producers_settled = core.blocking_write_producers_stopped().await;
        let writers_settled = runner_writers_stopped(&core).await;
        core.stop().await;
        if !settled || !producers_settled || !writers_settled || !push_settled {
            anyhow::bail!("background work did not settle; daemon state cannot be reused safely");
        }
        return Ok(());
    }
    let mut delivery = Some(tokio::spawn(core.clone().delivery_loop()));
    let mut replies = background_replies.then(|| tokio::spawn(core.clone().reply_loop()));
    let signal_watch = tokio::spawn(startup_signal);
    let account = core
        .plugins
        .account
        .clone()
        .map(|account| tokio::spawn(account.run()));
    core.hub.activity(Level::Info, "Agent Relay core started.");

    let mut stopping = core.shutdown_requested();
    let listener = socket
        .take_listener()
        .context("the socket is already being served")?;
    let mut server = tokio::spawn(server::accept_loop(
        listener,
        core.clone(),
        core.shutdown_requested(),
    ));
    let relay_send = serve_relay_send(&core);
    let watchers = watchers::start(&core);

    let members = tokio::spawn(crate::relay::trusted::keep_members_current(core.clone()));
    let _ = stopping.wait_for(|stop| *stop).await;
    // Greeted bridge clients begin their bounded flush on this stop watch.
    // Publish before any retained effect/refresh join can outlive that window.
    core.hub.shutting_down();
    // Quiesce this producer before the final delivery/writer observations.
    // A finished panic is not normal shutdown cancellation.
    let push_settled = stop_push_pump(pump).await;

    let outbound_settled = if let Some(relay_send) = relay_send {
        relay_send.stop().await
    } else {
        true
    };
    #[cfg(test)]
    lifecycle_probe::outbound_settled(&core.store.path(), outbound_settled);
    let watchers_settled = watchers.stop().await;
    let producers_settled = core.blocking_write_producers_stopped().await;
    if let Some(account) = account {
        account.abort();
    }
    if let Some(account) = &core.plugins.account {
        account.shutdown().await;
    }
    // Work in progress settles before the core stops: an injection is
    // recorded and acknowledged (or a restart would inject it again), a
    // registration is saved or removed, and an answer claimed is sent.
    let settlement = background_settlement(
        &core,
        &mut delivery,
        &mut replies,
        &mut refresher,
        core.deliveries_stopped(),
    )
    .await;
    let fully_settled = matches!(settlement, Ok(true));
    if !fully_settled {
        core.hub.activity(
            Level::Warning,
            "Stopped before background work settled; state must not be reused yet.",
        );
    }
    if settlement.is_err() {
        #[cfg(test)]
        lifecycle_probe::retained_drain(&core.store.path());
        // The missed grace remains an error, but is not cancellation proof.
        // Retain the real supervisor/reply futures and delivery lines so a
        // blocking effect still gets its async save/ack bookkeeping. This may
        // outlive the grace; never release serve's instance lock around it.
        let _ = settle_background(
            &mut delivery,
            &mut replies,
            &mut refresher,
            core.deliveries_stopped(),
            &core.store.path(),
        )
        .await;
    }
    // Runtime dependencies remain until admitted calls complete bookkeeping;
    // the bridge shutdown frame was already published before retained joins.
    signal_watch.abort();
    let _ = signal_watch.await;
    // Connections flush the shutdown event and close; give them a moment.
    let server_result = match tokio::time::timeout(Duration::from_secs(1), &mut server).await {
        Ok(result) => result,
        Err(_) => {
            // The accept loop owns admitted calls. Dropping/aborting it
            // cancels their async bookkeeping while blocking effects can
            // continue (for example a takeover stopping its process).
            // Socket writer flushing remains bounded inside each connection.
            core.hub.activity(
                Level::Warning,
                "Waiting for admitted calls to finish before stopping.",
            );
            server.await
        }
    };
    let server_stopped = matches!(server_result, Ok(true));
    // Admitted calls can time out while their tracked blocking closure is
    // still writing. No admitted producer remains after both server drains.
    let writers_settled = runner_writers_stopped(&core).await;
    core.stop_runtime().await;
    let members_settled = stop_cancellable_background_task(members).await;
    drop(socket);
    if !fully_settled
        || !outbound_settled
        || !server_stopped
        || !watchers_settled
        || !producers_settled
        || !writers_settled
        || !push_settled
        || !members_settled
    {
        anyhow::bail!("background work did not settle; daemon state cannot be reused safely");
    }
    Ok(())
}

/// Stops only the push-signal consumer; an abort we request is expected,
/// whereas a panic remains failed settlement even if it preceded shutdown.
async fn stop_push_pump(pump: tokio::task::JoinHandle<()>) -> bool {
    stop_cancellable_background_task(pump).await
}

// Read-only background services may be cancelled, but an already-failed
// task retains failure and its arbitrary panic payload must be consumed safely.
async fn stop_cancellable_background_task(pump: tokio::task::JoinHandle<()>) -> bool {
    let requested_abort = !pump.is_finished();
    if requested_abort {
        pump.abort();
    }
    match pump.await {
        Ok(()) => true,
        Err(error) if error.is_cancelled() => requested_abort,
        Err(error) => {
            let _ = background_joined::<()>(Err(error));
            false
        }
    }
}

#[cfg(test)]
mod push_pump_health_tests;

#[cfg(test)]
pub(crate) mod exit_probe;
#[cfg(test)]
pub(crate) mod lifecycle_probe;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
pub(crate) mod settlement_probe;
#[cfg(test)]
pub(crate) mod watcher_write_probe;

// Keep the observer on the actual runner-owned future. A separate caller's
// fence poll cannot prove that this runner reached the boundary.
async fn runner_writers_stopped(core: &Core) -> bool {
    let stopped = core.blocking_writes_stopped();
    tokio::pin!(stopped);
    #[cfg(test)]
    {
        let first = futures_util::poll!(&mut stopped);
        lifecycle_probe::runner_writer_fence(&core.store.path(), first.is_pending());
        if let std::task::Poll::Ready(healthy) = first {
            return healthy;
        }
    }
    stopped.await
}

/// Construct the real grace deadline once. The test probe records this exact
/// deadline, not a guessed number of scheduler yields before timer creation.
async fn background_settlement(
    core: &Core,
    delivery: &mut Option<tokio::task::JoinHandle<()>>,
    replies: &mut Option<tokio::task::JoinHandle<()>>,
    refresher: &mut Option<tokio::task::JoinHandle<std::result::Result<(), ()>>>,
    pumps: impl std::future::Future<Output = bool>,
) -> std::result::Result<bool, tokio::time::error::Elapsed> {
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(10);
    let store_path = core.store.path();
    let settlement = tokio::time::timeout_at(
        deadline,
        settle_background(delivery, replies, refresher, pumps, &store_path),
    );
    #[cfg(test)]
    settlement_probe::armed(&core.store.path(), started, deadline);
    #[cfg(not(test))]
    let _ = core;
    settlement.await
}

/// A failed worker must not take the remaining workers' grace period away.
/// Borrowed handles survive an observation timeout so callers can still join
/// the actual work instead of mistaking a dropped future for cancellation.
async fn settle_background(
    delivery: &mut Option<tokio::task::JoinHandle<()>>,
    replies: &mut Option<tokio::task::JoinHandle<()>>,
    refresher: &mut Option<tokio::task::JoinHandle<std::result::Result<(), ()>>>,
    pumps: impl std::future::Future<Output = bool>,
    _store_path: &Path,
) -> bool {
    let mut joined = true;
    if let Some(task) = delivery.as_mut() {
        joined &= background_joined(task.await).is_some();
        *delivery = None;
    }
    joined &= pumps.await;
    if let Some(handle) = replies.as_mut() {
        joined &= background_joined(handle.await).is_some();
        *replies = None;
    }
    if let Some(handle) = refresher.as_mut() {
        // Both a panic in the async wrapper and the actual blocking pass are
        // failed settlement; neither may be converted into a healthy exit.
        #[cfg(test)]
        let result = {
            let first = futures_util::poll!(&mut *handle);
            lifecycle_probe::refresh_join(_store_path, first.is_pending());
            match first {
                std::task::Poll::Ready(result) => result,
                std::task::Poll::Pending => handle.await,
            }
        };
        #[cfg(not(test))]
        let result = handle.await;
        joined &= matches!(background_joined(result), Some(Ok(())));
        *refresher = None;
    }
    joined
}

// A failed wrapper may itself carry an extension's arbitrary panic payload.
// Consume it safely before checking health or settling the remaining owners.
fn background_joined<T>(result: std::result::Result<T, tokio::task::JoinError>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            if error.is_panic() {
                crate::relay::server::discard_panic_payload(error.into_panic());
            }
            None
        }
    }
}

/// Serves the relay-send socket when the core is built with one; a socket
/// another app already serves is left to it, and said so.
fn serve_relay_send(core: &Arc<Core>) -> Option<RelaySocket> {
    let relay_send = core.plugins.relay_send.as_ref()?;
    let outbound = Arc::new(Outbound::new(
        core.clone(),
        relay_send.direct_delivery.clone(),
    ));
    if relay_send.agent_led_defaults_at_start {
        // Hold the same watch read lock that request_shutdown must acquire
        // for its write: stop and pre-spawn permit admission have one order.
        // A task admitted first keeps its ordinary owned-writer drain.
        let stopping = core.shutdown.borrow();
        if !*stopping {
            let setup = outbound.clone();
            core.spawn_owned_write(async move { setup.setup().apply_defaults().await });
        }
    }
    match RelaySocket::start(
        outbound,
        &relay_send.socket,
        &relay_send.pointer,
        relay_send.serving.clone(),
    ) {
        Ok(socket) => {
            // The actual session listener/serving handle exists now. Shutdown
            // entry is not evidence this optional service ever started.
            #[cfg(test)]
            lifecycle_probe::outbound_started(&core.store.path());
            Some(socket)
        }
        Err(message) => {
            core.hub.activity(Level::Warning, message);
            None
        }
    }
}

/// SIGTERM and SIGINT, registered before the socket exists so neither can
/// arrive while the default disposition would kill the daemon uncleanly.
#[cfg(unix)]
pub struct StopSignals {
    terminate: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl StopSignals {
    /// Must run inside the runtime.
    fn register() -> Option<StopSignals> {
        use tokio::signal::unix::{signal, SignalKind};
        Some(StopSignals {
            terminate: signal(SignalKind::terminate()).ok()?,
            interrupt: signal(SignalKind::interrupt()).ok()?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }
}

/// Windows' console events, registered before the pipe exists: Ctrl-C and
/// Ctrl-Break in a terminal, the console window closing, and the system
/// shutting down. For the last two tokio holds the process open while the
/// core stops, until Windows' own deadline.
#[cfg(windows)]
pub struct StopSignals {
    interrupt: tokio::signal::windows::CtrlC,
    interrupt_break: tokio::signal::windows::CtrlBreak,
    close: tokio::signal::windows::CtrlClose,
    shutdown: tokio::signal::windows::CtrlShutdown,
}

#[cfg(windows)]
impl StopSignals {
    /// Must run inside the runtime.
    fn register() -> Option<StopSignals> {
        use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};
        Some(StopSignals {
            interrupt: ctrl_c().ok()?,
            interrupt_break: ctrl_break().ok()?,
            close: ctrl_close().ok()?,
            shutdown: ctrl_shutdown().ok()?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.interrupt_break.recv() => {}
            _ = self.close.recv() => {}
            _ = self.shutdown.recv() => {}
        }
    }
}

async fn stop_on_signals(core: Arc<Core>, signals: Option<StopSignals>) {
    let Some(mut signals) = signals else {
        std::future::pending::<()>().await;
        return;
    };
    signals.recv().await;
    core.request_shutdown();
}

/// A hosting app holds the daemon's stdin; its closing (the app quit or
/// crashed) stops the daemon.
fn watch_stdin(core: Arc<Core>) {
    std::thread::Builder::new()
        .name("relay-core-stdin".into())
        .spawn(move || {
            use std::io::Read;
            let mut buffer = [0u8; 256];
            let mut stdin = std::io::stdin();
            while matches!(stdin.read(&mut buffer), Ok(read) if read > 0) {}
            core.request_shutdown();
        })
        .expect("spawn the stdin watcher");
}

/// Only a core explicitly started for Connect may retire itself. A signed-in
/// account or ordinary relay registration permanently adopts the core.
fn watch_connect_idle(core: Arc<Core>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if core.stopping() {
                return;
            }
            let shared = core.plugins.cloud.account().is_some()
                || core.store.read(|store| !store.registrations.is_empty());
            let active = !core.connect.lock().unwrap().sessions.is_empty();
            if core
                .connect_lifetime
                .retire_if_idle(active, shared, std::time::Instant::now())
            {
                core.request_shutdown();
                return;
            }
        }
    });
}

/// The defaults a core turns on by itself.
#[derive(Debug, PartialEq, Eq)]
struct OwnDefaults {
    /// The agent-led setup defaults, applied at start (headless only).
    agent_led: bool,
    /// The integration defaults, applied on each refresh pass.
    integration: bool,
}

/// What a core started with `options` turns on by itself: nothing when the
/// relay CLI manages it, since the CLI turns on only what the person chose.
fn own_defaults(options: &ServeOptions) -> OwnDefaults {
    OwnDefaults {
        agent_led: options.headless && !options.cli_managed,
        integration: !options.cli_managed,
    }
}

#[cfg(test)]
mod connect_startup_tests {
    use super::*;

    #[test]
    fn a_cli_managed_core_turns_nothing_on_by_itself() {
        let options = |headless, cli_managed| ServeOptions {
            socket: None,
            app_data_dir: None,
            exit_on_stdin_eof: false,
            headless,
            connect_ephemeral: false,
            cli_managed,
        };
        assert_eq!(
            own_defaults(&options(true, true)),
            OwnDefaults {
                agent_led: false,
                integration: false
            }
        );
        assert_eq!(
            own_defaults(&options(true, false)),
            OwnDefaults {
                agent_led: true,
                integration: true
            }
        );
        assert_eq!(
            own_defaults(&options(false, false)),
            OwnDefaults {
                agent_led: false,
                integration: true
            }
        );
    }
}

#[cfg(test)]
mod key_migration_tests {
    use super::*;
    use crate::relay::store::{PendingKeyMigration, SessionKind, Target};

    fn test_core(home: &Path) -> Arc<Core> {
        let config = Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app-data"),
            env: BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        };
        Core::new(config).0
    }

    #[test]
    fn new18_shutdown_requested_before_a_runner_subscribes_remains_stopped() {
        let home = tempfile::tempdir().unwrap();
        let core = test_core(home.path());
        assert_eq!(
            core.shutdown.receiver_count(),
            0,
            "no daemon task has subscribed"
        );
        assert!(!core.stopping());
        core.request_shutdown();
        assert!(
            core.stopping(),
            "pre-start shutdown is retained without a receiver"
        );
        let later = core.shutdown_requested();
        assert!(
            *later.borrow(),
            "a later runner starts in the stopping state"
        );
        drop(later);
        core.request_shutdown();
        assert!(
            *core.shutdown_requested().borrow(),
            "repeated requests remain retained"
        );
        let active_home = tempfile::tempdir().unwrap();
        let active = test_core(active_home.path());
        let mut receiver = active.shutdown_requested();
        assert!(!*receiver.borrow());
        active.request_shutdown();
        assert!(
            receiver.has_changed().unwrap(),
            "a running subscriber is notified too"
        );
        assert!(*receiver.borrow_and_update());
    }

    fn workspace(key: &str) -> Workspace {
        Workspace {
            key: Secret::new(key),
            base_url: "https://cast.test".into(),
            workspace_id: None,
            source: Default::default(),
            control_url: None,
            gate_url: None,
        }
    }

    // These bookkeeping controls model a completed verification explicitly.
    // The HTTP/race controls use the actual verifier instead of this setup.
    fn resolve_verified_migration(core: &Core, key: &str, id: &str) {
        let expected = workspace(key);
        {
            let current = core.workspace.lock().unwrap();
            if current.as_ref() == Some(&expected) {
                core.hub.update(|status| {
                    status.workspace = WorkspaceStatus::discovered(Some(&expected));
                    status.workspace.verification = Verification::Verified;
                    status.workspace.workspace_id = Some(id.into());
                });
            }
        }
        core.resolve_pending_key_migration(&expected, Some(id));
    }

    fn registration(name: &str, key: &str) -> Registration {
        Registration {
            name: name.into(),
            agent_id: format!("agent-{name}"),
            // Distinct session per registration: a merge keeps only one
            // registration per target.
            target: Target::new(SessionKind::Codex, format!("ses_{name}")),
            title: name.into(),
            base_url: "https://cast.test".into(),
            registered_at: "2026-10-01T12:00:00Z".into(),
            workspace_key: Some(Secret::new(key)),
            machine_prefix: None,
            added_by_session: Some(false),
            auto_activated: None,
            missing_since: None,
            archived_at: None,
            webhook: None,
            reply_with_final_answer: None,
            integration_channel_id: None,
            integration_channel_name: None,
            integrations: None,
            route_binding: None,
            spawn: None,
            mcp: None,
            alias: None,
            retired_aliases: None,
            cleared: None,
            gate: None,
            control_url: None,
        }
    }

    // A failed verify used to drop the displaced key and id with the refresh,
    // so the saved copies pinned to the superseded key could never follow the
    // rotation. The record is persisted before the network call and survives
    // the failure — the next successful verify resolves it.
    #[test]
    fn usage_counts_record_only_for_the_workspace_they_were_read_for() {
        use crate::relay::cloud_session::CloudAccount;
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        *core.workspace.lock().unwrap() = Some(workspace("rk_live_now"));
        // A roster read answered after a switch is another workspace's.
        core.record_agent_usage(&workspace("rk_live_before"), 7);
        assert_eq!(core.status().workspace.usage, None);
        core.record_agent_usage(&workspace("rk_live_now"), 7);
        assert_eq!(
            core.status()
                .workspace
                .usage
                .as_ref()
                .and_then(|usage| usage.agents),
            Some(7)
        );
        // A member list read for an account that is no longer signed in, or
        // for no account, is not this workspace's either.
        core.record_human_usage(None, 2);
        let stale = CloudAccount {
            site_url: "https://agentrelay.com".into(),
            workspace_id: "0f8fad5b-d9cb-469f-a165-70867728950e".into(),
            user_id: Some("user_1".into()),
        };
        core.record_human_usage(Some(&stale), 2);
        assert_eq!(
            core.status()
                .workspace
                .usage
                .as_ref()
                .and_then(|usage| usage.humans),
            None
        );
        // The plan going away drops the counters with it.
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(core.record_workspace_plan(None));
        assert_eq!(core.status().workspace.usage, None);
    }

    #[test]
    fn a_failed_verification_keeps_the_pending_key_migration() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        core.store
            .update(|store| {
                store
                    .registrations
                    .push(registration("agent-a", "rk_live_old"))
            })
            .unwrap();

        // The rotated key is attached (the refresh's local half already ran);
        // the displaced one had verified to rw_one.
        *core.workspace.lock().unwrap() = Some(workspace("rk_live_new"));
        core.record_pending_key_migration(Some(&workspace("rk_live_old")), Some("rw_one"));

        let pending = core
            .store
            .read(|store| store.pending_key_migrations.clone())
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].old_key, Secret::new("rk_live_old"));
        assert_eq!(pending[0].workspace_id, "rw_one");

        // The verify this refresh was about to make failed: nothing ran, the
        // record stays. A later refresh verifies the replacement to the same
        // workspace — the saved copy follows it now.
        resolve_verified_migration(&core, "rk_live_new", "rw_one");
        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_none()));
        assert_eq!(
            core.store
                .read(|store| store.registrations[0].workspace_key.clone()),
            Some(Secret::new("rk_live_new"))
        );
    }

    // A new key verifying to a different workspace id is a workspace switch:
    // the saved copies for the old workspace stay as they were — they still
    // owe their own workspace — and the record stays owed until a key
    // verifies to THAT workspace again. Dropping it on the switch would
    // strand the copies permanently.
    #[test]
    fn a_workspace_switch_keeps_the_debt_without_rewriting() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        core.store
            .update(|store| {
                store
                    .registrations
                    .push(registration("agent-a", "rk_live_old"))
            })
            .unwrap();
        *core.workspace.lock().unwrap() = Some(workspace("rk_live_new"));
        core.record_pending_key_migration(Some(&workspace("rk_live_old")), Some("rw_one"));
        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_some()));

        resolve_verified_migration(&core, "rk_live_new", "rw_two");

        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_some()));
        assert_eq!(
            core.store
                .read(|store| store.registrations[0].workspace_key.clone()),
            Some(Secret::new("rk_live_old"))
        );

        // Back on the debt's workspace: the record still resolves.
        resolve_verified_migration(&core, "rk_live_new", "rw_one");
        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_none()));
        assert_eq!(
            core.store
                .read(|store| store.registrations[0].workspace_key.clone()),
            Some(Secret::new("rk_live_new"))
        );
    }

    // Signed out while the migration was still owed: the record stays until
    // a sign-in produces a verified answer for it.
    #[test]
    fn sign_out_keeps_the_pending_key_migration() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        *core.workspace.lock().unwrap() = Some(workspace("rk_live_new"));
        core.record_pending_key_migration(Some(&workspace("rk_live_old")), Some("rw_one"));
        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_some()));

        *core.workspace.lock().unwrap() = None;
        resolve_verified_migration(&core, "rk_live_new", "rw_one");

        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_some()));
    }

    // Regression for review finding: the record's save failing must not lose
    // the displaced key's context — `remember` keeps it in the in-memory
    // store, the same verify resolves it once storage recovers, and an
    // unchanged refresh's resolve path is enough.
    // Read-only directories by mode bits, which Windows does not have.
    #[cfg(unix)]
    #[test]
    fn a_failed_record_save_still_resolves_once_storage_recovers() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        core.store
            .update(|store| {
                store
                    .registrations
                    .push(registration("agent-a", "rk_live_old"))
            })
            .unwrap();
        *core.workspace.lock().unwrap() = Some(workspace("rk_live_new"));

        // The store directory goes read-only: every save fails until it
        // recovers.
        let app_data = temp.path().join("app-data");
        fs::set_permissions(&app_data, fs::Permissions::from_mode(0o555)).unwrap();
        core.record_pending_key_migration(Some(&workspace("rk_live_old")), Some("rw_one"));

        // Nothing reached disk, but the record is still in the live store —
        // the displaced key's context survived the failed save.
        let store_path = app_data.join(app_store::STORE_FILE);
        assert!(
            !store_path.exists() || {
                let on_disk: serde_json::Value =
                    serde_json::from_slice(&fs::read(&store_path).unwrap()).unwrap();
                on_disk["pendingKeyMigrations"].is_null()
            }
        );
        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_some()));

        // The resolve attempt while storage is still down keeps the debt.
        resolve_verified_migration(&core, "rk_live_new", "rw_one");
        assert_eq!(
            core.store
                .read(|store| store.registrations[0].workspace_key.clone()),
            Some(Secret::new("rk_live_old"))
        );

        // Storage recovers: the unchanged-refresh resolve migrates the copy.
        fs::set_permissions(&app_data, fs::Permissions::from_mode(0o755)).unwrap();
        resolve_verified_migration(&core, "rk_live_new", "rw_one");
        assert_eq!(
            core.store
                .read(|store| store.registrations[0].workspace_key.clone()),
            Some(Secret::new("rk_live_new"))
        );
        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_none()));
    }

    // Regression for review finding: A→B that could not save leaves A owed;
    // B→C must ADD B's record, not overwrite A's — both sources' saved
    // copies follow C once it verifies to the workspace.
    #[test]
    fn a_second_rotation_preserves_an_unfinished_earlier_one() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(temp.path());
        core.store
            .update(|store| {
                store
                    .registrations
                    .push(registration("agent-a", "rk_live_a"));
                store
                    .registrations
                    .push(registration("agent-b", "rk_live_b"));
            })
            .unwrap();

        // A→B verified but its rewrite never saved: the record is still owed.
        core.store
            .update(|store| {
                store.record_pending_key_migration(PendingKeyMigration {
                    base_url: "https://cast.test".into(),
                    old_key: Secret::new("rk_live_a"),
                    workspace_id: "rw_one".into(),
                });
            })
            .unwrap();

        // B→C: the record for the displaced B lands ALONGSIDE the owed A.
        *core.workspace.lock().unwrap() = Some(workspace("rk_live_c"));
        core.record_pending_key_migration(Some(&workspace("rk_live_b")), Some("rw_one"));

        let pending = core
            .store
            .read(|store| store.pending_key_migrations.clone())
            .unwrap();
        assert_eq!(pending.len(), 2);
        assert!(pending
            .iter()
            .any(|m| m.old_key == Secret::new("rk_live_a")));
        assert!(pending
            .iter()
            .any(|m| m.old_key == Secret::new("rk_live_b")));

        // C verifies to the same workspace: both owed sources migrate.
        resolve_verified_migration(&core, "rk_live_c", "rw_one");
        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_none()));
        let keys = core.store.read(|store| {
            store
                .registrations
                .iter()
                .map(|r| r.workspace_key.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            keys,
            vec![
                Some(Secret::new("rk_live_c")),
                Some(Secret::new("rk_live_c"))
            ]
        );
    }
}

mod refresh;

#[cfg(all(test, unix))]
mod retained_prerun_stop_runner_tests {
    use super::*;
    use crate::relay::protocol::Topic;
    use crate::relay::push::PushState;
    use crate::relay::settings_watch::SettingsExtension;
    use serde_json::{Map, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingSettings(Arc<AtomicUsize>);
    impl SettingsExtension for CountingSettings {
        fn get(&self) -> Map<String, Value> {
            Map::new()
        }
        fn set(&self, _key: &str, _value: &Value) -> Option<Result<(), String>> {
            None
        }
        fn reclaim(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    // Requests shutdown if an assertion before the normal stop path panics.
    struct StopOnDrop(Arc<Core>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.request_shutdown();
        }
    }

    fn core_at(home: &Path, reclaims: Arc<AtomicUsize>) -> Arc<Core> {
        let config = Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app-data"),
            env: BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        };
        // Existing default NoSessions/NoInjector/SignedOut fakes; no workspace
        // or registrations mean no real remote client or provider is selected.
        let mut plugins = Plugins::default();
        plugins.settings.push(Arc::new(CountingSettings(reclaims)));
        Core::with_plugins(config, plugins).0
    }

    #[tokio::test]
    async fn a_retained_prerun_stop_skips_real_runner_startup_and_cleans_its_socket() {
        let home = tempfile::tempdir().unwrap();
        let reclaims = Arc::new(AtomicUsize::new(0));
        let core = core_at(home.path(), reclaims.clone());
        let _stop_on_panic = StopOnDrop(core.clone());
        let startup = lifecycle_probe::SyncProbe::new(&core.store.path());
        let socket_path = core.config.paths.socket.clone();
        let socket = BoundSocket::bind(&core.config.paths).unwrap();
        assert!(
            socket_path.exists(),
            "the actual bound socket must need cleanup"
        );
        let store_path = core.config.app_data_dir.join(app_store::STORE_FILE);
        let disk_before = fs::read(&store_path).unwrap();
        core.hub.update(|s| {
            s.push
                .insert("stale-startup-sentinel".into(), PushState::Live);
        });
        let mut events = core.hub.subscribe();
        let (tx, signals) = mpsc::unbounded_channel();
        tx.send(PushSignal::State {
            agent: "queued-pump-sentinel".into(),
            state: PushState::Live,
        })
        .unwrap();
        core.request_shutdown();
        assert!(
            core.stopping(),
            "retained stop is set before entering real run_with"
        );
        tokio::time::timeout(
            Duration::from_secs(5),
            run_with(core.clone(), socket, signals, None),
        )
        .await
        .expect("already-stopped runner must terminate")
        .unwrap();

        let snapshot = core.hub.snapshot();
        assert!(
            !startup.started(),
            "the pre-stopped runner must skip the actual startup sync boundary"
        );
        assert!(
            snapshot.push.is_empty(),
            "normal stop cleanup clears stale push state without starting sync"
        );
        assert!(
            !snapshot.push.contains_key("queued-pump-sentinel"),
            "prequeued input must not be processed by a newly spawned pump"
        );
        assert_eq!(
            reclaims.load(Ordering::SeqCst),
            0,
            "the refresher must not reclaim even a fake settings hook"
        );
        assert_eq!(
            fs::read(&store_path).unwrap(),
            disk_before,
            "this pre-stopped no-provider fixture adds no persistent startup work"
        );
        assert!(
            tx.send(PushSignal::State {
                agent: "after-return".into(),
                state: PushState::Live,
            })
            .is_err(),
            "signal receiver is dropped, not left in a detached pump"
        );
        assert!(
            !socket_path.exists(),
            "BoundSocket return drops only its own socket inode"
        );
        let mut shutdowns = 0;
        while let Ok(event) = events.try_recv() {
            shutdowns += usize::from(event.topic == Topic::Shutdown);
            assert!(
                !(event.topic == Topic::Activity
                    && event.data["message"] == "Agent Relay core started."),
                "pre-stopped runner must never announce successful startup"
            );
        }
        assert_eq!(shutdowns, 1, "Core::stop cleanup still runs exactly once");
    }

    #[tokio::test]
    async fn an_ordinary_real_runner_still_syncs_refreshes_and_pumps_before_clean_stop() {
        let home = tempfile::tempdir().unwrap();
        let reclaims = Arc::new(AtomicUsize::new(0));
        let core = core_at(home.path(), reclaims.clone());
        let _stop_on_panic = StopOnDrop(core.clone());
        let startup = lifecycle_probe::SyncProbe::new(&core.store.path());
        let socket_path = core.config.paths.socket.clone();
        let socket = BoundSocket::bind(&core.config.paths).unwrap();
        core.hub.update(|s| {
            s.push
                .insert("stale-startup-sentinel".into(), PushState::Live);
        });
        let mut events = core.hub.subscribe();
        let (tx, signals) = mpsc::unbounded_channel();
        let running = core.clone();
        let mut task = tokio::spawn(async move { run_with(running, socket, signals, None).await });
        // Record phase results without panicking while the real runner is
        // alive; request shutdown and join before asserting those results.
        let startup_seen = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let Ok(event) = events.recv().await else {
                    return false;
                };
                if event.topic == Topic::Activity
                    && event.data["message"] == "Agent Relay core started."
                {
                    return true;
                }
            }
        })
        .await
        .unwrap_or(false);
        let startup_synced = !core
            .hub
            .snapshot()
            .push
            .contains_key("stale-startup-sentinel");
        let signal_sent = tx
            .send(PushSignal::State {
                agent: "live-pump-positive".into(),
                state: PushState::Live,
            })
            .is_ok();
        let pump_and_refresh = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if core.hub.snapshot().push.get("live-pump-positive") == Some(&PushState::Live)
                    && reclaims.load(Ordering::SeqCst) > 0
                {
                    break;
                }
                // Reclaim happens in spawn_blocking and may publish no event.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        core.request_shutdown();
        let (on_time, mut result) =
            lifecycle_probe::joined_within(Duration::from_secs(15), &mut task).await;
        if result.is_err() {
            let (_, cleanup) =
                lifecycle_probe::joined_within(Duration::from_secs(5), &mut task).await;
            result = cleanup;
        }
        if result.is_err() {
            // A task abort cannot stop an admitted blocking callback.
            // Retain its backing on unproven settlement.
            let _ = home.keep();
            panic!("ordinary runner did not settle after bounded cleanup");
        }
        assert!(
            on_time,
            "ordinary runner exceeded its shutdown watchdog after cleanup"
        );
        assert!(
            matches!(result, Ok(Ok(Ok(())))),
            "clean ordinary shutdown: {result:?}"
        );
        assert!(
            core.status().push.is_empty(),
            "stopped push channels must not remain Live"
        );
        assert!(startup_seen, "ordinary real runner must reach startup");
        assert!(
            startup.started(),
            "the ordinary runner must cross the actual startup sync boundary"
        );
        assert!(
            startup_synced,
            "ordinary startup must still run real sync_agents"
        );
        assert!(
            signal_sent && pump_and_refresh,
            "ordinary pump and fake refresh side effects must occur"
        );
        assert!(!socket_path.exists());
    }
}

#[cfg(all(test, unix))]
mod refresh_lock_tests;

#[cfg(test)]
mod background_grace_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn a_join_error_preserves_other_workers_grace_and_reports_failure_after_their_completion()
    {
        struct DestructivePayload(Arc<AtomicBool>);
        impl Drop for DestructivePayload {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
                panic!("fixture background payload destructor must never run");
            }
        }
        let pumped = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let payload_dropped = Arc::new(AtomicBool::new(false));
        let failed_payload = payload_dropped.clone();
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let mut delivery = Some(tokio::spawn(async move {
            std::panic::panic_any(DestructivePayload(failed_payload))
        }));
        while !delivery.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        let wrote = finished.clone();
        let mut replies = Some(tokio::spawn(async move {
            held.await.unwrap();
            wrote.store(true, Ordering::SeqCst);
        }));
        let mut refresher = Some(tokio::spawn(async { Ok(()) }));
        let drain_witness = pumped.clone();
        let result = {
            let settling = settle_background(
                &mut delivery,
                &mut replies,
                &mut refresher,
                async move {
                    drain_witness.store(true, Ordering::SeqCst);
                    true
                },
                Path::new(""),
            );
            tokio::pin!(settling);
            let early = tokio::time::timeout(Duration::from_millis(50), &mut settling).await;
            let completed_early = early.is_ok();
            let pumps_observed = pumped.load(Ordering::SeqCst);
            let unfinished_while_held = !finished.load(Ordering::SeqCst);
            let _ = release.send(());
            let final_result = match early {
                Ok(value) => value,
                Err(_) => tokio::time::timeout(Duration::from_secs(5), &mut settling)
                    .await
                    .expect("remaining worker drains within grace"),
            };
            (
                completed_early,
                pumps_observed,
                unfinished_while_held,
                final_result,
            )
        };
        assert!(
            !result.0,
            "delivery panic must not skip another admitted worker"
        );
        assert!(
            result.1 && result.2,
            "pumps drain before waiting for the held reply"
        );
        assert!(
            finished.load(Ordering::SeqCst),
            "held worker completes before error returns"
        );
        assert!(!result.3, "panic remains failed settlement");
        assert!(
            !payload_dropped.load(Ordering::SeqCst),
            "settlement never drops arbitrary panic payloads"
        );
        assert!(delivery.is_none() && replies.is_none() && refresher.is_none());

        let mut delivery = Some(tokio::spawn(async {}));
        let mut replies = Some(tokio::spawn(async {}));
        let mut refresher = Some(tokio::spawn(async { Ok(()) }));
        assert!(
            settle_background(
                &mut delivery,
                &mut replies,
                &mut refresher,
                async { true },
                Path::new("")
            )
            .await,
            "healthy completed workers retain success"
        );
    }
}
