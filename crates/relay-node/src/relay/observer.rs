//! `serve --observer`: a core that finds this computer's sessions and says
//! what each is doing, and does nothing else.
//!
//! One core per user owns messaging: the desktop app's, or the one `relay
//! init` started. An observer runs beside it, for tools that only show
//! sessions, while there is no such core or it is too old to report session
//! states (`relay::observe` decides). So it must be harmless next to any
//! other core:
//!
//! - its own socket ([`socket_name`]), so nothing looking for the core that
//!   delivers messages, an older CLI included, attaches to it;
//! - its own data directory ([`DATA_DIR`]), so no registration, setting or
//!   queued message of another core is opened;
//! - no session socket or pointer, hooks, settings, workspace, account,
//!   injector or spawner (`local::discovery_plugins`), and no record of the configuration
//!   folders running agents use, which it only reads;
//! - only [`METHODS`] on the bridge.
//!
//! What it cannot see follows from that: evidence kept in another core's own
//! records (the hooks of Cursor, Devin and Antigravity) leaves a session
//! `unknown`; remote sessions need an account; OpenClaw's
//! agents are not listed, as asking its Gateway means pairing a device that
//! may write there; and an agent running with a
//! configuration folder that is neither beside the default one, set in the
//! environment nor recorded by another core is not found.

use crate::relay::contract::method;
use crate::relay::daemon::{self, BoundSocket, Core, StopSignals};
use crate::relay::protocol::BRIDGE_VERSION;
use crate::relay::server;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::time::Duration;

/// The observer's data directory, beside the desktop app's. The name makes
/// it a profile build (`outbound::Build`), which owns no shared integration.
pub const DATA_DIR: &str = "com.agentrelay.desktop.observer";

/// Whether `path` is an observer's data directory. `serve --observer` takes
/// no other, so it can never open a messaging core's store.
pub(crate) fn is_data_dir(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == DATA_DIR)
        // Not another core's directory under this name. Rebuilt without a
        // trailing `/` or `/.`, which would follow the link.
        && !std::fs::symlink_metadata(path.with_file_name(DATA_DIR)).is_ok_and(|found| found.file_type().is_symlink())
}

/// The shared observer's socket, beside the default one. It names the bridge
/// version so tools on different ones never replace each other's observer.
pub fn socket_name() -> PathBuf {
    PathBuf::from(format!("core.observer.v{BRIDGE_VERSION}.sock"))
}

/// Everything an observer answers.
pub const METHODS: &[&str] = &[
    method::Hello::NAME,
    method::Subscribe::NAME,
    method::Unsubscribe::NAME,
    method::DaemonShutdown::NAME,
    method::StatusGet::NAME,
    method::SessionsList::NAME,
    method::SessionsNavigation::NAME,
    method::SessionsSurfaces::NAME,
    method::SessionsDetails::NAME,
];

/// Whether `core` answers `name`: an observer only [`METHODS`].
pub(crate) fn admits(core: &Core, name: &str) -> bool {
    !core.observer.load(SeqCst) || METHODS.contains(&name)
}

/// How long a shared observer waits for another client before it stops.
const IDLE: Duration = Duration::from_secs(30);

/// Serves until shutdown or, when `retire_idle`, until nobody has been
/// connected for [`IDLE`]. Runs none of the loops that register, deliver,
/// answer or refresh.
pub(crate) async fn run(
    core: Arc<Core>,
    mut socket: BoundSocket,
    signals: Option<StopSignals>,
    retire_idle: bool,
) -> Result<()> {
    let signal_watch = tokio::spawn(daemon::stop_on_signals(core.clone(), signals));
    let sessions = tokio::spawn(crate::relay::local_methods::watch(core.clone()));
    let listener = socket
        .take_listener()
        .context("the socket is already being served")?;
    let bridge = tokio::spawn(server::accept_loop(
        listener,
        core.clone(),
        core.shutdown_requested(),
    ));
    if retire_idle {
        tokio::spawn(retire(core.clone(), IDLE));
    }
    let _ = core.shutdown_requested().wait_for(|stop| *stop).await;
    core.stop().await;
    sessions.abort();
    signal_watch.abort();
    let _ = tokio::time::timeout(Duration::from_secs(1), bridge).await;
    drop(socket);
    Ok(())
}

/// A client that connects as the observer stops is closed unanswered and
/// starts another, as after any lost connection.
async fn retire(core: Arc<Core>, idle: Duration) {
    let mut clients = core.bridge_clients.subscribe();
    while clients.wait_for(|count| *count == 0).await.is_ok() {
        // Any client since, however brief, starts the wait over.
        if tokio::time::timeout(idle, clients.changed()).await.is_err() {
            core.request_shutdown();
            return;
        }
    }
}

/// Counts one bridge connection for as long as it lives.
pub(crate) struct OpenConnection(Arc<Core>);

impl OpenConnection {
    pub(crate) fn new(core: Arc<Core>) -> OpenConnection {
        core.bridge_clients.send_modify(|count| *count += 1);
        OpenConnection(core)
    }
}

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.0.bridge_clients.send_modify(|count| *count -= 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::daemon::{Config, Plugins};
    use crate::relay::paths::CorePaths;

    fn core(home: &std::path::Path) -> Arc<Core> {
        Core::with_plugins(
            Config {
                paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
                home: home.into(),
                app_data_dir: home.join("app"),
                env: Default::default(),
                version: "test".into(),
                host_name: "test".into(),
                rediscover_every: Duration::from_secs(3600),
                push_timing: Default::default(),
                delivery_timing: Default::default(),
            },
            Plugins::default(),
        )
        .0
    }

    #[tokio::test]
    async fn an_observer_stops_once_its_last_client_has_been_gone_a_while() {
        let home = tempfile::tempdir().unwrap();
        let core = core(home.path());
        // `run` waits on this; without a receiver the request is not kept.
        let stopping = core.shutdown_requested();
        let client = OpenConnection::new(core.clone());
        let idle = Duration::from_millis(100);
        let retiring = tokio::spawn(retire(core.clone(), idle));
        tokio::time::sleep(idle * 4).await;
        assert!(!core.stopping(), "stopped with a client connected");
        drop(client);
        tokio::time::timeout(Duration::from_secs(5), retiring)
            .await
            .expect("it retires")
            .unwrap();
        assert!(*stopping.borrow());
    }

    #[tokio::test(start_paused = true)]
    async fn a_brief_client_starts_the_wait_over() {
        let home = tempfile::tempdir().unwrap();
        let core = core(home.path());
        let _stopping = core.shutdown_requested();
        let started = tokio::time::Instant::now();
        let retiring = tokio::spawn(retire(core.clone(), IDLE));
        tokio::time::sleep(IDLE - Duration::from_millis(800)).await;
        let client = OpenConnection::new(core.clone());
        tokio::time::sleep(Duration::from_millis(400)).await;
        drop(client);
        let gone = started.elapsed();
        retiring.await.unwrap();
        assert!(core.stopping());
        assert!(started.elapsed() >= gone + IDLE);
    }

    #[test]
    fn only_an_observer_limits_its_methods() {
        let home = tempfile::tempdir().unwrap();
        let core = core(home.path());
        assert!(admits(&core, "settings.set"));
        core.observer.store(true, SeqCst);
        assert!(!admits(&core, "settings.set"));
        assert!(admits(&core, "sessions.list"));
    }
}
