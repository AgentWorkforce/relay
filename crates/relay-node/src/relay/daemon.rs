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

mod watchers;
use crate::relay::agents::KeyedLocks;
use crate::relay::backoff::{RelaycastBackoff, WorkspaceScope};
use crate::relay::claude_delivery_policy::ClaudeDeliveryPolicy;
use crate::relay::connect::{ConnectState, CONNECT_STORE_FILE};
use crate::relay::delivery::{DeliveryState, DeliveryTiming};
use crate::relay::messaging::MessagingState;
use crate::relay::paths::{self, CorePaths};
use crate::relay::protocol::{ErrorKind, RpcError, BRIDGE_VERSION};
use crate::relay::push::{PushContext, PushManager, PushSignal, PushTiming};
use crate::relay::state::{
    now_ms, DaemonInfo, Hub, Level, MachineInfo, Verification, WorkspaceStatus,
};
use crate::relay::store::{PublishedJournal, Registration, StoreHandle};
use crate::relay::workspace::{Secret, Workspace};
use crate::relay::{app_store, client, machine};
use anyhow::Result;
use std::collections::BTreeMap;
#[cfg(test)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

mod core_state;
pub mod key_rotation;
mod lifecycle;
pub(crate) use lifecycle::stop_on_signals;
#[cfg(test)]
use lifecycle::{own_defaults, OwnDefaults};
pub use lifecycle::{
    serve, serve_with, set_plugin_builder, BoundSocket, InstanceLock, PluginBuilder, StopSignals,
};
mod plugins;
pub use plugins::{
    AccountPlugin, CallContext, ConnectSeats, ConnectionCaller, ExternalCaller, MethodExtension,
    NoConnectSeats, Permit, Plugins, SessionPolicy, SpawnCall, SpawnCallers, SpawnRequest,
    TurnEndAdvisories, TurnEndAdvisory,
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
    /// Only discover sessions and report on them (`relay::observer`), beside
    /// whichever core owns messaging here.
    pub observer: bool,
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
        // An observer never opens the store of a core that owns messaging.
        let data_dir = options.app_data_dir.as_deref().or(options
            .observer
            .then_some(Path::new(crate::relay::observer::DATA_DIR)));
        let app_data_dir = app_store::resolve_data_dir(data_dir, &lookup, &home);
        if options.observer && !crate::relay::observer::is_data_dir(&app_data_dir) {
            return Err(SafeError(format!(
                "An observer's --app-data-dir must be a folder named {}, not a link to one.",
                crate::relay::observer::DATA_DIR
            ))
            .into());
        }
        Ok(Config {
            paths,
            home,
            app_data_dir,
            // Read before `env` moves into the config.
            delivery_timing: DeliveryTiming::from_env(&lookup),
            env,
            version: crate::version().to_string(),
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
    pub(super) discovery_problem: Mutex<Option<String>>,
    pub(super) push: tokio::sync::Mutex<PushManager>,
    pub(super) shutdown: watch::Sender<bool>,
    pub machine_prefix: String,
    #[doc(hidden)]
    pub store: StoreHandle,
    #[doc(hidden)]
    pub plugins: Plugins,
    pub(crate) native_input_cursor: std::sync::atomic::AtomicUsize,
    pub(crate) native_recovery_cursor: std::sync::atomic::AtomicUsize,
    pub(crate) native_unsaved_inputs: Mutex<
        std::collections::BTreeMap<
            std::path::PathBuf,
            crate::relay::native_consumption::RecoveredInput,
        >,
    >,
    /// Retry fences for native selections whose durable save failed.
    /// Separate from the store so a failed pin cannot poison later writes.
    pub(crate) owner_input_unsaved: Mutex<std::collections::BTreeSet<(String, String, String)>>,
    #[cfg(test)]
    pub(crate) owner_input_clock: std::sync::atomic::AtomicI64,
    #[cfg(test)]
    pub(crate) owner_input_before_mobile_journal: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(all(test, unix))]
    pub(crate) owner_input_before_mobile_commit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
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
    /// Desktop agents whose owner recovery could not be settled yet, by id.
    /// Tried again every discovery pass until Relaycast answers.
    pub(crate) desktop_recovery_pending: std::sync::Mutex<BTreeMap<String, u64>>,
    pub(crate) desktop_recovery_sequence: std::sync::atomic::AtomicU64,
    /// Agents being renamed away from: what is already addressed to them
    /// is still delivered, to the same session, until they are removed.
    pub(crate) retiring: Mutex<BTreeMap<String, (Registration, Secret)>>,
    /// Renewals of agents enrolled through relaygate: one at a time per
    /// agent, and when each may be tried again.
    pub(crate) gate_locks: KeyedLocks,
    pub(crate) gate_renewals: Mutex<crate::relay::agents::GateRenewals>,
    /// Gate agents whose undo could not delete them yet; empty without a
    /// gate.
    pub(crate) gate_cleanups: Mutex<Vec<crate::relay::agents::GateCleanup>>,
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
    /// This core only observes (`--observer`): the bridge answers
    /// `observer::METHODS` and nothing shared with other cores is written.
    pub(crate) observer: std::sync::atomic::AtomicBool,
    /// Bridge connections open now; an observer stops once it has none.
    pub(crate) bridge_clients: tokio::sync::watch::Sender<usize>,
    /// The spawn node, while spawns are on (`relay::spawn`).
    pub(crate) spawn_node: tokio::sync::Mutex<Option<crate::relay::spawn::node::SpawnNode>>,
    /// The workspace's leaders, read on first need (`relay::leaders`).
    pub(crate) leaders: crate::relay::leaders::Cache,
    /// Cloud's delegation keys, read on first need (`relay::delegation`).
    pub(crate) delegation_keys: crate::relay::delegation::Keys,
    /// Which of a session's identities received each verified approval.
    pub(crate) delegation_recipients: crate::relay::delegation::Recipients,
    /// Provider credentials leased to this computer's sessions, in memory
    /// only (`relay::credential_lease`).
    pub(crate) credential_leases: crate::relay::credential_lease::Leases,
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
                build_revision: Some(crate::build_revision().into()),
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
            app_store::store_path(&config.app_data_dir),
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
            machine_prefix,
            store,
            plugins,
            project_names,
            session_snapshot: Default::default(),
            runtime_presence: Default::default(),
            roster_revision: std::sync::atomic::AtomicU64::new(0),
            native_input_cursor: Default::default(),
            native_recovery_cursor: Default::default(),
            native_unsaved_inputs: Default::default(),
            owner_input_unsaved: Mutex::default(),
            #[cfg(test)]
            owner_input_clock: std::sync::atomic::AtomicI64::new(0),
            #[cfg(test)]
            owner_input_before_mobile_journal: Mutex::new(None),
            #[cfg(all(test, unix))]
            owner_input_before_mobile_commit: Mutex::new(None),
            codex_discovery_refresh: std::sync::atomic::AtomicBool::new(false),
            target_locks: KeyedLocks::default(),
            agent_locks: KeyedLocks::default(),
            roster_locks: KeyedLocks::default(),
            claiming: Mutex::default(),
            auto_activation: tokio::sync::Mutex::new(None),
            presence_announced: std::sync::atomic::AtomicBool::new(false),
            integration_settings: std::sync::Mutex::new(()),
            presence_pending: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            desktop_recovery_pending: std::sync::Mutex::default(),
            desktop_recovery_sequence: std::sync::atomic::AtomicU64::new(0),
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
            observer: Default::default(),
            bridge_clients: Default::default(),
            spawn_node: tokio::sync::Mutex::new(None),
            leaders: Default::default(),
            delegation_keys: Default::default(),
            delegation_recipients: Default::default(),
            credential_leases: Default::default(),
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
}

#[cfg(target_os = "macos")]
pub(super) fn watch_macos_app_takeover(core: Arc<Core>) {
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
    lifecycle::run_with(core, socket, signals, StopSignals::register()).await
}

#[cfg(test)]
mod connect_startup_tests {
    use super::*;

    #[test]
    fn an_ephemeral_connect_core_changes_no_automatic_settings() {
        let options = ServeOptions {
            socket: None,
            app_data_dir: None,
            exit_on_stdin_eof: false,
            headless: true,
            connect_ephemeral: true,
            cli_managed: false,
            observer: false,
        };
        assert_eq!(
            own_defaults(&options),
            OwnDefaults {
                agent_led: false,
                integration: false,
            }
        );
    }

    #[test]
    fn a_cli_managed_core_turns_nothing_on_by_itself() {
        let options = |headless, cli_managed| ServeOptions {
            socket: None,
            app_data_dir: None,
            exit_on_stdin_eof: false,
            headless,
            connect_ephemeral: false,
            cli_managed,
            observer: false,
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

    fn registration(name: &str, key: &str) -> Registration {
        Registration {
            owner_input_generation: None,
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
            registered_target: None,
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
        core.resolve_pending_key_migration(Some("rw_one"));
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

        core.resolve_pending_key_migration(Some("rw_two"));

        assert!(core
            .store
            .read(|store| store.pending_key_migrations.is_some()));
        assert_eq!(
            core.store
                .read(|store| store.registrations[0].workspace_key.clone()),
            Some(Secret::new("rk_live_old"))
        );

        // Back on the debt's workspace: the record still resolves.
        core.resolve_pending_key_migration(Some("rw_one"));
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
        core.resolve_pending_key_migration(Some("rw_one"));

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
        core.resolve_pending_key_migration(Some("rw_one"));
        assert_eq!(
            core.store
                .read(|store| store.registrations[0].workspace_key.clone()),
            Some(Secret::new("rk_live_old"))
        );

        // Storage recovers: the unchanged-refresh resolve migrates the copy.
        fs::set_permissions(&app_data, fs::Permissions::from_mode(0o755)).unwrap();
        core.resolve_pending_key_migration(Some("rw_one"));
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
        core.resolve_pending_key_migration(Some("rw_one"));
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
