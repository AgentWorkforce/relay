//! Single-instance locking, socket binding, signal handling, plugin builder, and serve loops.

use super::{refresh, watchers, Config, Core, Plugins, SafeError, ServeOptions};
use crate::relay::outbound::{Outbound, RelaySocket};
use crate::relay::paths::{self, CorePaths};
use crate::relay::push::PushSignal;
use crate::relay::server;
use crate::relay::state::Level;
use crate::relay::transport::CoreListener;
use anyhow::{Context, Result};
use fs2::FileExt;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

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
        let plugins = if options.observer {
            crate::relay::local::discovery_plugins(&config, (build.profile)(&config))
        } else {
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
            (build.finish)(local, &config, &options)
        };
        let (core, signals) = Core::with_plugins(config, plugins);
        core.observer
            .store(options.observer, std::sync::atomic::Ordering::SeqCst);
        core.integration_defaults.store(
            own_defaults(&options).integration,
            std::sync::atomic::Ordering::SeqCst,
        );
        // A user may install and open the app after a standalone probe was
        // started. Once the app's launchd core is registered for this HOME,
        // yield the socket so its KeepAlive job can take over.
        #[cfg(target_os = "macos")]
        if options.headless && !options.connect_ephemeral {
            super::watch_macos_app_takeover(core.clone());
        }
        if options.connect_ephemeral {
            watch_connect_idle(core.clone());
        }
        if options.exit_on_stdin_eof {
            watch_stdin(core.clone())?;
        }
        if options.observer {
            return crate::relay::observer::run(
                core,
                socket,
                stop_signals,
                !options.exit_on_stdin_eof,
            )
            .await;
        }
        run_with(core, socket, signals, stop_signals).await
    });
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

pub(super) async fn run_with(
    core: Arc<Core>,
    mut socket: BoundSocket,
    signals: mpsc::UnboundedReceiver<PushSignal>,
    stop_signals: Option<StopSignals>,
) -> Result<()> {
    let waker = core.clone();
    let pump = tokio::spawn(
        core.clone()
            .pump_push_signals(signals, move |agent, frame| waker.wake(agent, frame)),
    );
    let refresher = tokio::spawn(refresh::run(core.clone()));
    core.sync_agents().await;
    let delivery = tokio::spawn(core.clone().delivery_loop());
    let replies = tokio::spawn(core.clone().reply_loop());
    let signal_watch = tokio::spawn(stop_on_signals(core.clone(), stop_signals));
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
    // Before the first client: `sessions.list` must say discovery is under way.
    let watchers = watchers::start(&core);
    let server = tokio::spawn(server::accept_loop(
        listener,
        core.clone(),
        core.shutdown_requested(),
    ));
    let relay_send = serve_relay_send(&core);

    tokio::spawn(crate::relay::trusted::keep_members_current(core.clone()));
    // Questions a managed OpenCode session's question tool asks.
    tokio::spawn(core.clone().opencode_question_loop());
    // Owner-inbox items an earlier run left open, with nothing to read them.
    tokio::spawn(core.clone().cancel_left_inbox_items_loop());
    let _ = stopping.wait_for(|stop| *stop).await;

    if let Some(relay_send) = relay_send {
        relay_send.stop().await;
    }
    drop(watchers);
    if let Some(account) = account {
        account.abort();
    }
    if let Some(account) = &core.plugins.account {
        account.shutdown().await;
    }
    // Work in progress settles before the core stops: an injection is
    // recorded and acknowledged (or a restart would inject it again), a
    // registration is saved or removed, and an answer claimed is sent.
    let settled = async {
        let _ = delivery.await;
        core.deliveries_stopped().await;
        let _ = replies.await;
    };
    if tokio::time::timeout(Duration::from_secs(10), settled)
        .await
        .is_err()
    {
        core.hub.activity(
            Level::Warning,
            "Stopped before a delivery or automatic answer settled.",
        );
    }
    core.stop().await;
    refresher.abort();
    signal_watch.abort();
    // Connections flush the shutdown event and close; give them a moment.
    let _ = tokio::time::timeout(Duration::from_secs(1), server).await;
    pump.abort();
    drop(socket);
    Ok(())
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
        let setup = outbound.clone();
        tokio::spawn(async move { setup.setup().apply_defaults().await });
    }
    match RelaySocket::start(
        outbound,
        &relay_send.socket,
        &relay_send.pointer,
        relay_send.serving.clone(),
    ) {
        Ok(socket) => Some(socket),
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
    pub(super) fn register() -> Option<StopSignals> {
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
    pub(super) fn register() -> Option<StopSignals> {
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

pub(crate) async fn stop_on_signals(core: Arc<Core>, signals: Option<StopSignals>) {
    let Some(mut signals) = signals else { return };
    signals.recv().await;
    core.request_shutdown();
}

/// A hosting app holds the daemon's stdin; its closing (the app quit or
/// crashed) stops the daemon.
fn watch_stdin(core: Arc<Core>) -> Result<()> {
    std::thread::Builder::new()
        .name("relay-core-stdin".into())
        .spawn(move || {
            use std::io::Read;
            let mut buffer = [0u8; 256];
            let mut stdin = std::io::stdin();
            while matches!(stdin.read(&mut buffer), Ok(read) if read > 0) {}
            core.request_shutdown();
        })
        .context("spawn the stdin watcher")?;
    Ok(())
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
            let active = !core
                .connect
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sessions
                .is_empty();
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
pub(super) struct OwnDefaults {
    /// The agent-led setup defaults, applied at start (headless only).
    pub(super) agent_led: bool,
    /// The integration defaults, applied on each refresh pass.
    pub(super) integration: bool,
}

/// What a core started with `options` turns on by itself: nothing when the
/// relay CLI manages it, since the CLI turns on only what the person chose.
pub(super) fn own_defaults(options: &ServeOptions) -> OwnDefaults {
    OwnDefaults {
        agent_led: options.headless && !options.cli_managed && !options.connect_ephemeral,
        integration: !options.cli_managed && !options.connect_ephemeral && !options.observer,
    }
}
