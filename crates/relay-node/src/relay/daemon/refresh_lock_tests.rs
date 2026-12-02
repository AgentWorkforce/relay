//! Actual refresh-runner + EXPLICIT OUTER InstanceLock regression.
//! Not a full serve_with/runtime.shutdown_timeout composition test.
use super::*;
use crate::relay::protocol::Topic;
use crate::relay::settings_watch::SettingsExtension;
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct RefreshGate {
    entered: AtomicBool,
    released: std::sync::Mutex<bool>,
    changed: std::sync::Condvar,
    finished: AtomicBool,
    wrote: AtomicBool,
}
impl RefreshGate {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }
}
struct ReleaseRefresh(Arc<RefreshGate>);
impl Drop for ReleaseRefresh {
    fn drop(&mut self) {
        self.0.release();
    }
}
struct StopOnDrop(Arc<Core>);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.request_shutdown();
    }
}
struct KeepUntilJoined(Option<tempfile::TempDir>);
impl Drop for KeepUntilJoined {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            eprintln!(
                "retained undrained refresh fixture: {}",
                dir.keep().display()
            );
        }
    }
}

struct HeldRefreshSettings {
    gate: Arc<RefreshGate>,
    marker: PathBuf,
}
impl SettingsExtension for HeldRefreshSettings {
    fn get(&self) -> Map<String, Value> {
        Map::new()
    }
    fn set(&self, _: &str, _: &Value) -> Option<Result<(), String>> {
        None
    }
    fn reclaim(&self) {
        // Called by the REAL refresh defaults spawn_blocking closure; no
        // manually spawned stand-in worker and no production config writes.
        let held = self.gate.released.lock().unwrap();
        self.gate.entered.store(true, Ordering::SeqCst);
        let _ = self
            .gate
            .changed
            .wait_timeout_while(held, Duration::from_secs(30), |released| !*released);
        // A real fixture-local filesystem write AFTER the held work is let go.
        self.gate.wrote.store(
            fs::write(&self.marker, b"refresh-write-finished").is_ok(),
            Ordering::SeqCst,
        );
        self.gate.finished.store(true, Ordering::SeqCst);
    }
}

fn configured_refresh_core(
    home: &Path,
    gate: Arc<RefreshGate>,
    marker: PathBuf,
) -> (Arc<Core>, mpsc::UnboundedReceiver<PushSignal>) {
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
    // Same no-workspace/default NoSessions/NoInjector/SignedOut fakes as the
    // existing startup controls: refresh selects no provider/network client.
    let mut plugins = Plugins::default();
    plugins
        .settings
        .push(Arc::new(HeldRefreshSettings { gate, marker }));
    Core::with_plugins(config, plugins)
}

#[tokio::test]
async fn actual_refresh_write_keeps_outer_instance_lock_past_grace_until_completion() {
    for slow in [true, false] {
        let mut retained = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
        let home = retained.0.as_ref().unwrap().path().to_path_buf();
        let marker = home.join("fixture-refresh-write");
        let gate = Arc::new(RefreshGate::default());
        let release = ReleaseRefresh(gate.clone());
        let (core, signals) = configured_refresh_core(&home, gate.clone(), marker.clone());
        let _stop_on_panic = StopOnDrop(core.clone());
        let outer_lock = InstanceLock::acquire(&core.config.paths).unwrap();
        let bound = BoundSocket::bind(&core.config.paths).unwrap();
        let mut events = core.hub.subscribe();
        let running = core.clone();
        let mut task = tokio::spawn(async move {
            // Deliberately mirrors serve_with's OUTER lock lifetime around
            // the actual runner; it is NOT real serve_with/runtime shutdown.
            let result = run_with(running, bound, signals, None).await;
            drop(outer_lock);
            result
        });
        let entered = tokio::time::timeout(Duration::from_secs(5), async {
            while !gate.entered.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        if slow && entered {
            tokio::time::pause();
        }
        let shutdown_started = tokio::time::Instant::now();
        core.request_shutdown();
        let mut early_exit = None;
        let mut deadline_seen = false;
        if slow && entered {
            // Poll both real runner completion and actual grace-expiry event
            // while advancing only this runtime's clock. This never releases
            // the blocking condvar or pretends it follows Tokio virtual time.
            {
                let waiting = async {
                    loop {
                        tokio::select! {
                            result = &mut task => { early_exit = Some(result); return false; }
                            event = events.recv() => match event {
                                Ok(e) if e.topic == Topic::Activity && e.data["message"] == "Stopped before background work settled; state must not be reused yet." => return true,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                                _ => {},
                            }
                        }
                    }
                };
                tokio::pin!(waiting);
                for _ in 0..14 {
                    if let std::task::Poll::Ready(seen) = futures_util::poll!(&mut waiting) {
                        deadline_seen = seen;
                        break;
                    }
                    tokio::task::yield_now().await;
                    tokio::time::advance(Duration::from_secs(1)).await;
                }
                if !deadline_seen {
                    tokio::task::yield_now().await;
                    if let std::task::Poll::Ready(seen) = futures_util::poll!(&mut waiting) {
                        deadline_seen = seen;
                    }
                }
            }
        }
        let shutdown_elapsed = shutdown_started.elapsed();
        if slow && entered && deadline_seen {
            // Let the regressed abort/cleanup path run past its old server
            // flush grace BEFORE checking ownership. Observing the warning
            // alone could race ahead of the wrapper abort and falsely pass.
            for _ in 0..4 {
                tokio::task::yield_now().await;
                tokio::time::advance(Duration::from_millis(500)).await;
            }
        }
        let runner_pending_while_held = !task.is_finished();
        let worker_held = !gate.finished.load(Ordering::SeqCst);
        let no_early_write = !marker.exists();
        // Real OS lock contention, no replacement process or configuration.
        let blocked_while_held = InstanceLock::acquire(&core.config.paths).is_err();
        if slow && entered {
            tokio::time::resume();
        }
        // No assertion can strand the actual blocking settings callback.
        drop(release);
        let worker_finished = tokio::time::timeout(Duration::from_secs(5), async {
            while !gate.finished.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        let exit = match early_exit {
            Some(result) => Some(result),
            None => tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .ok(),
        };
        let late_write_finished = gate.wrote.load(Ordering::SeqCst)
            && fs::read(&marker).ok().as_deref() == Some(b"refresh-write-finished".as_slice());
        let joined = exit.is_some();
        let replacement_lock = InstanceLock::acquire(&core.config.paths).ok();
        let available_after_join = replacement_lock.is_some();
        drop(replacement_lock);
        // KeepUntilJoined retains backing state on every assertion failure.
        assert!(
            entered,
            "actual refresh closure entered SettingsExtension::reclaim"
        );
        assert!(worker_held && no_early_write);
        assert!(
            blocked_while_held,
            "actual outer InstanceLock retained while refresh work is held"
        );
        if slow {
            assert!(deadline_seen, "observed actual ten-second grace expiry");
            assert!(
                shutdown_elapsed >= Duration::from_secs(10)
                    && shutdown_elapsed < Duration::from_secs(15)
            );
            assert!(
                runner_pending_while_held,
                "missed grace cannot finish runner/release lock before blocking write"
            );
            assert!(
                matches!(exit, Some(Ok(Err(ref e))) if e.to_string().contains("background work did not settle")),
                "missed grace remains Err after real refresh completion: {exit:?}"
            );
        } else {
            assert!(
                matches!(exit, Some(Ok(Ok(())))),
                "release within grace is healthy: {exit:?}"
            );
        }
        assert!(worker_finished && late_write_finished && joined);
        assert!(
            available_after_join,
            "instance lock available only after real runner has joined"
        );
        drop(core);
        drop(retained.0.take().unwrap());
    }
}
