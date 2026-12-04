//! Source-authored lifetime regressions. No live provider or shared process.
use super::lifecycle_probe::{core as fixture_core, within, SyncProbe};
use super::*;
use crate::relay::contract::{Availability, Done, Method, MethodSpec, NoParams};
use crate::relay::daemon::MethodExtension;
use crate::relay::protocol::{ErrorKind, RpcError, BRIDGE_VERSION};
use crate::relay::transport::CoreStream;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn dropped_actual_writer_panic_is_sticky_across_zero_fences_and_runner_shutdown() {
    let home = watcher_write_probe::RetainedHome::new();
    let (core, signals) = fixture_core(home.path(), Plugins::default());
    let entered = Arc::new(AtomicBool::new(false));
    let witness = entered.clone();
    let writer = core.spawn_blocking_write(move || {
        witness.store(true, Ordering::Release);
        panic!("test-only owned write panic");
    });
    drop(writer);
    let first = within(Duration::from_secs(5), core.blocking_writes_stopped())
        .await
        .unwrap();
    assert!(entered.load(Ordering::Acquire));
    assert!(!first);
    assert!(
        !within(Duration::from_secs(5), core.blocking_writes_stopped())
            .await
            .unwrap()
    );
    // Later healthy work cannot reset the failed Core's sticky history.
    let marker = home.path().join("later-healthy-write");
    let path = marker.clone();
    core.spawn_blocking_write(move || fs::write(path, b"finished").unwrap())
        .await
        .unwrap();
    assert_eq!(fs::read(marker).unwrap(), b"finished");
    assert!(
        !within(Duration::from_secs(5), core.blocking_writes_stopped())
            .await
            .unwrap()
    );
    core.request_shutdown();
    let socket = BoundSocket::bind(&core.config.paths).unwrap();
    let settled = within(
        Duration::from_secs(5),
        run_with(core, socket, signals, None),
    )
    .await
    .unwrap();
    assert!(
        matches!(settled,Err(ref error) if error.to_string().contains("background work did not settle")),
        "actual runner must report the retained writer settlement failure: {settled:?}"
    );
    home.finish();
}

struct LifecycleRpc;
impl Method for LifecycleRpc {
    const NAME: &'static str = "extension.lifecycle";
    type Params = NoParams;
    type Result = Done;
}
struct RpcFault {
    panic: bool,
    entered: Arc<AtomicBool>,
}
impl MethodExtension for RpcFault {
    fn specs(&self) -> Vec<MethodSpec> {
        vec![MethodSpec::of::<LifecycleRpc>(Availability::Always)]
    }
    fn call<'a>(
        &'a self,
        _: &'a Arc<Core>,
        _: &'a CallContext,
        method: &'a str,
        _: Value,
    ) -> BoxFuture<'a, Option<Result<Value, RpcError>>> {
        Box::pin(async move {
            if method != LifecycleRpc::NAME {
                return None;
            }
            self.entered.store(true, Ordering::Release);
            if self.panic {
                panic!("test-only actual admitted RPC panic");
            }
            Some(Err(RpcError::new(
                ErrorKind::Busy,
                "test-only ordinary RPC refusal",
            )))
        })
    }
}
#[tokio::test]
async fn real_native_bridge_distinguishes_rpc_error_from_child_task_panic() {
    for panics in [false, true] {
        let home = watcher_write_probe::RetainedHome::new();
        let entered = Arc::new(AtomicBool::new(false));
        let plugins = Plugins {
            extensions: vec![Arc::new(RpcFault {
                panic: panics,
                entered: entered.clone(),
            })],
            ..Plugins::default()
        };
        let (core, _signals) = fixture_core(home.path(), plugins);
        let listener =
            crate::relay::transport::CoreListener::bind(&core.config.paths.socket).unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let mut server = tokio::spawn(crate::relay::server::accept_loop(
            listener,
            core.clone(),
            stopped,
        ));
        let (read, mut write) = CoreStream::connect(&core.config.paths.socket)
            .await
            .unwrap()
            .into_split();
        let mut lines = BufReader::new(read).lines();
        write.write_all(format!("{}\n",json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"bridge_version":BRIDGE_VERSION}})).as_bytes()).await.unwrap();
        let hello = within(Duration::from_secs(5), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(serde_json::from_str::<Value>(&hello).unwrap()["result"].is_object());
        write
            .write_all(
                format!(
                    "{}\n",
                    json!({"jsonrpc":"2.0","id":2,"method":LifecycleRpc::NAME,"params":{}})
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        within(Duration::from_secs(5), async {
            while !entered.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut normal_error = false;
        if !panics {
            let line = within(Duration::from_secs(5), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let response: Value = serde_json::from_str(&line).unwrap();
            normal_error = response["id"] == json!(2)
                && response["error"]["code"]
                    == json!(crate::relay::protocol::ErrorKind::Busy.code())
                && response["error"]["data"]["kind"] == json!("busy");
        }
        drop(lines);
        drop(write);
        stop.send_replace(true);
        core.request_shutdown();
        let result = within(Duration::from_secs(5), &mut server).await;
        assert!(matches!(result,Ok(Ok(healthy)) if healthy == !panics));
        assert!(
            panics || normal_error,
            "ordinary RPC error response is not child failure"
        );
        core.stop().await;
        home.finish();
    }
}

#[cfg(unix)]
fn actual_signal_child() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let home = watcher_write_probe::RetainedHome::new();
        let (core, _unused) = fixture_core(home.path(), Plugins::default());
        let probe = SyncProbe::new(&core.store.path());
        let bound = BoundSocket::bind(&core.config.paths).unwrap();
        let socket = core.config.paths.socket.clone();
        let mut events = core.hub.subscribe();
        let blocked = core.spawn_node.lock().await;
        let (tx, signals) = mpsc::unbounded_channel();
        let running = core.clone();
        let registered = StopSignals::register().expect("owned child's OS signal registration");
        let mut task = tokio::spawn(run_with(running, bound, signals, Some(registered)));
        let started = within(Duration::from_secs(5), async {
            while !probe.started() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        // Only this OWNED test child is signalled. The parent/shared daemon is never a target.
        let sent = unsafe { libc::kill(std::process::id() as i32, libc::SIGTERM) } == 0;
        let mut stopping = core.shutdown_requested();
        let observed = within(Duration::from_secs(3), async {
            stopping.wait_for(|stop| *stop).await.is_ok()
        })
        .await
        .unwrap_or(false);
        drop(blocked);
        core.request_shutdown();
        let result = within(Duration::from_secs(5), &mut task).await;
        let no_started = std::iter::from_fn(|| events.try_recv().ok())
            .all(|e| e.data["message"] != "Agent Relay core started.");
        let pump_gone = tx
            .send(crate::relay::push::PushSignal::State {
                agent: "after-return".into(),
                state: crate::relay::push::PushState::Live,
            })
            .is_err();
        assert!(started && sent && observed && no_started && pump_gone);
        assert!(matches!(result, Ok(Ok(Ok(())))));
        assert!(!socket.exists());
        home.finish();
    });
}
#[cfg(unix)]
#[test]
fn startup_os_signal_is_observed_while_real_sync_is_held() {
    const CHILD: &str = "RELAY_TEST_C13_OWNED_SIGNAL_CHILD";
    if std::env::var_os(CHILD).is_some() {
        actual_signal_child();
        let marker =
            std::env::var_os("RELAY_TEST_C13_SIGNAL_COMPLETION").expect("owned child marker path");
        std::fs::write(marker, b"owned-signal-child-complete\n").unwrap();
        return;
    }
    let completed = tempfile::tempdir().unwrap();
    let marker = completed.path().join("signal-completed");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "relay::daemon::lifecycle_tests::startup_os_signal_is_observed_while_real_sync_is_held",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("RELAY_TEST_C13_SIGNAL_COMPLETION", &marker)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        status.is_some_and(|status| status.success())
            && std::fs::read(&marker).ok().as_deref() == Some(b"owned-signal-child-complete\n"),
        "owned signal child must execute its assertions and finish safely: {status:?}"
    );
}

#[tokio::test]
async fn n38_actual_trusted_members_callback_panic_is_sanitized_and_retains_failed_settlement() {
    struct DestructivePayload(Arc<AtomicBool>);
    impl Drop for DestructivePayload {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            panic!("test-only trusted callback payload destructor");
        }
    }
    let home = watcher_write_probe::RetainedHome::new();
    let entered = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let call_entered = entered.clone();
    let payload = dropped.clone();
    let trusted = crate::relay::trusted::TrustedSettings::new(
        crate::relay::trusted::TrustedSenders::new(home.path()),
        move || {
            call_entered.store(true, Ordering::Release);
            std::panic::panic_any(DestructivePayload(payload.clone()));
        },
    );
    let (core, _signals) = fixture_core(
        home.path(),
        Plugins {
            trusted: Some(Arc::new(trusted)),
            ..Plugins::default()
        },
    );
    let running = core.clone();
    let members = tokio::spawn(crate::relay::trusted::keep_members_current(running));
    let completed = within(Duration::from_secs(5), async {
        while !members.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let healthy = stop_cancellable_background_task(members).await;
    core.request_shutdown();
    core.stop().await;
    assert!(completed && entered.load(Ordering::Acquire));
    assert!(
        !healthy && !dropped.load(Ordering::Acquire),
        "actual TrustedSettings failure is reported without destructing an arbitrary payload"
    );
    home.finish();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n38_startup_defaults_refuse_retained_stop_but_drain_prior_admission() {
    struct Direct(std::path::PathBuf);
    impl crate::relay::setup::DirectDelivery for Direct {
        fn delivers_directly(&self) -> bool {
            self.0.exists()
        }
        fn managed_value(&self) -> Option<String> {
            None
        }
        fn user_choice(&self) -> Option<String> {
            None
        }
        fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
            let _held = watcher_write_probe::before(&self.0, "startup-default-test");
            std::fs::write(&self.0, b"actual startup default").map_err(|error| error.to_string())
        }
    }
    for stopped in [false, true] {
        let home = watcher_write_probe::RetainedHome::new();
        let marker = home.path().join("actual-default");
        let held =
            watcher_write_probe::Probe::new(home.clone(), &marker, "startup-default-test", true);
        let relay_send = crate::relay::outbound::RelaySend {
            socket: home.path().join("session.sock"),
            pointer: home.path().join("session.path"),
            direct_delivery: Arc::new(Direct(marker.clone())),
            serving: Default::default(),
            agent_led_defaults_at_start: true,
        };
        let (core, _signals) = fixture_core(
            home.path(),
            Plugins {
                relay_send: Some(relay_send),
                ..Plugins::default()
            },
        );
        if stopped {
            core.request_shutdown();
        }
        let socket = serve_relay_send(&core);
        let serving = socket.is_some();
        let entered = if stopped {
            false
        } else {
            within(Duration::from_secs(5), async {
                while held.started() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_ok()
        };
        core.request_shutdown();
        let retained_after_stop = {
            let writers = core.blocking_writes_stopped();
            tokio::pin!(writers);
            futures_util::poll!(&mut writers).is_pending()
        };
        let unchanged_while_held = !marker.exists();
        // Probe Drop also releases on unwind; the actual callback retains its
        // fixture home until completion. Always release before settlement.
        held.release();
        let writers = within(Duration::from_secs(5), core.blocking_writes_stopped()).await;
        let activated = core.store.read(|s| s.auto_activates());
        let changed = marker.exists();
        let socket_stopped = match socket {
            Some(socket) => {
                let mut stopping = tokio::spawn(socket.stop());
                let (on_time, mut stopped) =
                    super::lifecycle_probe::joined_within(Duration::from_secs(5), &mut stopping)
                        .await;
                if stopped.is_err() {
                    let (_, cleanup) = super::lifecycle_probe::joined_within(
                        Duration::from_secs(5),
                        &mut stopping,
                    )
                    .await;
                    stopped = cleanup;
                }
                // RetainedHome has failure retention; never call finish()
                // until the actual service and all writers settled.
                if stopped.is_err() {
                    panic!("socket cleanup did not settle after writer watchdog");
                }
                on_time && matches!(stopped, Ok(Ok(true)))
            }
            None => false,
        };
        core.stop().await;
        assert!(
            serving && socket_stopped && matches!(writers, Ok(true)),
            "actual startup service and writers settle"
        );
        assert_eq!((activated, changed), (!stopped, !stopped),
            "stop-before-admission never starts defaults; previously admitted healthy defaults finish");
        assert_eq!(
            entered, !stopped,
            "only the admitted default reaches its held callback"
        );
        assert_eq!(
            retained_after_stop, !stopped,
            "actual writer fence stays pending after stop while the admitted callback is held"
        );
        assert!(unchanged_while_held && (stopped || held.finished() > 0));
        home.finish();
    }
}
