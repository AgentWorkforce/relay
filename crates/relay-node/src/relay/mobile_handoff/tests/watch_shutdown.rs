//! Actual mobile watch HTTP lifecycle; no provider input or user credential.
use super::*;
use crate::relay::daemon::{self, BoundSocket};
use crate::relay::outbound::{RelaySend, RelaySocket};
use crate::relay::transport::CoreStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct PreserveWatchHome(Option<tempfile::TempDir>);
impl Drop for PreserveWatchHome {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            eprintln!(
                "retained incomplete mobile-watch fixture: {}",
                dir.keep().display()
            );
        }
    }
}
struct StopWatchCore(Arc<crate::relay::daemon::Core>);
impl Drop for StopWatchCore {
    fn drop(&mut self) {
        self.0.request_shutdown();
    }
}

fn watch_core(
    home: &std::path::Path,
) -> (
    Arc<crate::relay::daemon::Core>,
    tokio::sync::mpsc::UnboundedReceiver<crate::relay::push::PushSignal>,
    Target,
    std::path::PathBuf,
) {
    let target = Target::new(
        crate::relay::store::SessionKind::ClaudeTerminal,
        "00000000-0000-4000-8000-000000000099",
    );
    let session = DiscoveredSession {
        target: target.clone(),
        title: "watch fixture".into(),
        directory: None,
        updated_at_ms: None,
        host: None,
        live: true,
        holder: None,
    };
    // Existing Directory's kernel-caller fixture names only this synthetic
    // Claude session for the test pid; no provider/kernel-private discovery.
    let sessions = Directory(
        session,
        Arc::new(std::sync::Mutex::new(Some(Runtime {
            pid: 4100,
            start: 99,
            idle: false,
        }))),
        Arc::new(std::sync::atomic::AtomicBool::new(false)), // no plugin install roots
        home.join(".claude"),
    );
    let socket = home.join("r.sock");
    let plugins = Plugins {
        sessions: Arc::new(sessions),
        relay_send: Some(RelaySend {
            socket: socket.clone(),
            pointer: home.join("pointer"),
            direct_delivery: Arc::new(NoDirect),
            serving: Default::default(),
            agent_led_defaults_at_start: false,
        }),
        ..Plugins::default()
    };
    let (core, signals) = crate::relay::daemon::Core::with_plugins(fixture_config(home), plugins);
    // No workspace/registrations/account: watch does not authorize input or
    // make provider calls. Existing mobile-owner/send tests own that boundary.
    (core, signals, target, socket)
}

async fn open_watch(socket: &std::path::Path) -> CoreStream {
    let mut door = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match CoreStream::connect(socket).await {
                Ok(door) => return door,
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await
    .expect("actual session socket becomes ready");
    door.write_all(b"GET /claude/mobile-handoff/watch HTTP/1.1\r\nHost: relay\r\n\r\n")
        .await
        .unwrap();
    let mut ready = String::new();
    read_until(&mut door, &mut ready, "{\"ring\":\"ready\"}\n").await;
    assert!(ready.starts_with("HTTP/1.1 200 OK\r\n"), "{ready}");
    assert!(!ready.contains("queued"), "no initial ring is fabricated");
    door
}

async fn server_eof_while_client_stays_open(door: &mut CoreStream) -> bool {
    // Reading does NOT close either client half. A successful result proves
    // server shutdown caused EOF without ring or client disconnect.
    let mut tail = Vec::new();
    let closed = matches!(
        tokio::time::timeout(Duration::from_secs(3), door.read_to_end(&mut tail)).await,
        Ok(Ok(_))
    );
    closed && !String::from_utf8_lossy(&tail).contains("queued")
}

#[tokio::test]
async fn actual_daemon_shutdown_ends_ready_watch_without_ring_or_client_disconnect() {
    let mut retained = PreserveWatchHome(Some(tempfile::tempdir().unwrap()));
    let home = retained.0.as_ref().unwrap().path().to_path_buf();
    let (core, signals, target, socket) = watch_core(&home);
    let _stop_on_panic = StopWatchCore(core.clone());
    let bound = BoundSocket::bind(&core.config.paths).unwrap();
    let mut running = tokio::spawn(daemon::run_with_manual_replies(
        core.clone(),
        bound,
        signals,
    ));
    let mut door = open_watch(&socket).await;
    let quiet_before_shutdown = quiet(&mut door).await;
    let listening_before = core.mobile_claude_plugins.listening(&target);
    let no_input_authority = !core.mobile_claude_plugins.plugin_seen(&target);
    core.request_shutdown();
    let peer_closed_without_client_drop = server_eof_while_client_stays_open(&mut door).await;
    let listener_freed_before_client_drop = !core.mobile_claude_plugins.listening(&target);
    // Cleanup fallback for old source: only now close client, allowing a
    // regressed server to finish before asserting the pre-drop observations.
    drop(door);
    let exit = tokio::time::timeout(Duration::from_secs(5), &mut running).await;
    let settled = matches!(&exit, Ok(Ok(Ok(()))));
    let owned_socket_removed = !socket.exists();
    assert!(
        quiet_before_shutdown && listening_before && no_input_authority,
        "watch was held and silent before shutdown, not completed by an unrelated ring/disconnect"
    );
    assert!(
        peer_closed_without_client_drop,
        "Core shutdown ends held read-only watch without ring/disconnect"
    );
    assert!(
        listener_freed_before_client_drop,
        "cancelled watch drops RAII Doorbell listener"
    );
    assert!(settled, "actual daemon drains successfully: {exit:?}");
    assert!(
        owned_socket_removed,
        "owned session socket removed on orderly stop before fixture cleanup"
    );
    // Consume the retained home only after every shutdown assertion passes.
    // A settled daemon can still leave invalid state worth preserving.
    drop(core);
    drop(retained.0.take());
}

#[tokio::test]
async fn ordinary_watch_rings_and_socket_stop_alone_closes_it_and_frees_listener() {
    let mut retained = PreserveWatchHome(Some(tempfile::tempdir().unwrap()));
    let home = retained.0.as_ref().unwrap().path().to_path_buf();
    let (core, _signals, target, socket_path) = watch_core(&home);
    let bridge = Arc::new(Outbound::new(core.clone(), Arc::new(NoDirect)));
    let socket = RelaySocket::start(
        bridge,
        &socket_path,
        &home.join("owned-pointer"),
        Default::default(),
    )
    .unwrap();
    let mut door = open_watch(&socket_path).await;
    assert!(
        !core.stopping(),
        "independent socket-stop test starts without Core shutdown"
    );
    assert!(core.mobile_claude_plugins.listening(&target));
    core.mobile_claude_plugins.ring(&target);
    let mut ring = String::new();
    read_until(&mut door, &mut ring, "{\"ring\":\"queued\"}\n").await;
    assert!(
        ring.contains("queued"),
        "ordinary watch still rings before stop"
    );
    assert!(
        quiet(&mut door).await,
        "watch must remain open and quiet after its ring"
    );
    assert!(
        core.mobile_claude_plugins.listening(&target),
        "listener must still be installed before the independent socket stop"
    );
    let mut stopping = tokio::spawn(socket.stop());
    let peer_closed_without_client_drop = server_eof_while_client_stays_open(&mut door).await;
    let listener_freed_before_client_drop = !core.mobile_claude_plugins.listening(&target);
    drop(door); // fallback cleanup only AFTER observing server EOF/RAII state.
    let stopped = tokio::time::timeout(Duration::from_secs(5), &mut stopping).await;
    let settled = matches!(&stopped, Ok(Ok(true)));
    let core_kept_running = !core.stopping();
    let owned_socket_removed = !socket_path.exists();
    assert!(peer_closed_without_client_drop && listener_freed_before_client_drop);
    assert!(
        settled,
        "actual RelaySocket::stop reports completed drain: {stopped:?}"
    );
    assert!(
        core_kept_running,
        "socket-local cancellation does not request global Core shutdown"
    );
    assert!(
        owned_socket_removed,
        "socket path gone before deleting its fixture home"
    );
    // A successful fallback stop cannot authorize deletion before the
    // original server-driven closure and listener assertions succeed.
    drop(core);
    drop(retained.0.take());
}
