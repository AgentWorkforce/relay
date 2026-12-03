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
    configured_core_with_settings(home, Arc::new(HeldRefreshSettings { gate, marker }))
}

fn configured_core_with_settings(
    home: &Path,
    settings: Arc<dyn SettingsExtension>,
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
    plugins.settings.push(settings);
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
        let write_before_unlock = Arc::new(AtomicBool::new(false));
        let unlock_witness = write_before_unlock.clone();
        let finishing_gate = gate.clone();
        let finishing_marker = marker.clone();
        let settlement = super::settlement_probe::SettlementProbe::new(&core.store.path());
        let mut task = tokio::spawn(async move {
            // Deliberately mirrors serve_with's OUTER lock lifetime around
            // the actual runner; it is NOT real serve_with/runtime shutdown.
            let result = run_with(running, bound, signals, None).await;
            // Sample inside the owner before its explicit lock release; a
            // later join/write observation cannot establish this ordering.
            unlock_witness.store(
                finishing_gate.finished.load(Ordering::SeqCst)
                    && finishing_gate.wrote.load(Ordering::SeqCst)
                    && fs::read(&finishing_marker).ok().as_deref()
                        == Some(b"refresh-write-finished".as_slice()),
                Ordering::SeqCst,
            );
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
        core.request_shutdown();
        // Observe creation of this runner's real deadline in wall-clock time
        // before charging any virtual grace budget (startup may have awaited).
        let armed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(deadline) = settlement.deadline() {
                    break deadline;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .ok();
        if slow && entered && armed.is_some() {
            tokio::time::pause();
        }
        let shutdown_started = armed
            .map(|d| d - Duration::from_secs(10))
            .unwrap_or_else(tokio::time::Instant::now);
        let mut early_exit = None;
        let mut deadline_seen = false;
        if slow && entered && armed.is_some() {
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
        if slow && entered && armed.is_some() {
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
        assert!(
            armed.is_some(),
            "actual daemon settlement deadline was created"
        );
        assert!(worker_finished && late_write_finished && joined);
        assert!(
            write_before_unlock.load(Ordering::SeqCst),
            "real refresh write completed before the runner released its outer lock"
        );
        assert!(
            available_after_join,
            "instance lock available only after real runner has joined"
        );
        drop(core);
        drop(retained.0.take().unwrap());
    }
}

#[tokio::test]
async fn shutdown_during_actual_startup_sync_settles_started_workers_without_starting_services() {
    use crate::relay::push::PushState;
    let mut retained = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
    let home = retained.0.as_ref().unwrap().path().to_path_buf();
    let marker = home.join("startup-refresh-completed");
    let gate = Arc::new(RefreshGate::default());
    let release = ReleaseRefresh(gate.clone());
    let (core, _core_signals) = configured_refresh_core(&home, gate.clone(), marker.clone());
    let (tx, signals) = mpsc::unbounded_channel();
    let _stop_on_panic = StopOnDrop(core.clone());
    // Real sync_agents awaits Core::sync_push on this mutex. The pump and
    // refresher are spawned first, so they can supply independent witnesses.
    let push_guard = core.push.lock().await;
    let bound = BoundSocket::bind(&core.config.paths).unwrap();
    let mut events = core.hub.subscribe();
    let settlement = super::settlement_probe::SettlementProbe::new(&core.store.path());
    let running = core.clone();
    let mut runner = tokio::spawn(async move { run_with(running, bound, signals, None).await });
    let refresh_entered = tokio::time::timeout(Duration::from_secs(5), async {
        while !gate.entered.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    // Feed the real runner's pump through its supplied receiver. No workspace
    // or provider channels are created by this no-registration fixture.
    tx.send(PushSignal::State {
        agent: "startup-sync-held-pump".into(),
        state: PushState::Live,
    })
    .unwrap();
    let pumped = tokio::time::timeout(Duration::from_secs(5), async {
        while core.hub.snapshot().push.get("startup-sync-held-pump") != Some(&PushState::Live) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    core.request_shutdown();
    drop(push_guard);
    let timer_seen = tokio::time::timeout(Duration::from_secs(5), async {
        while settlement.deadline().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let early = tokio::time::timeout(Duration::from_millis(50), &mut runner).await;
    let waited_for_refresh = early.is_err() && !gate.finished.load(Ordering::SeqCst);
    drop(release);
    let result = match early {
        Ok(result) => Some(result),
        Err(_) => tokio::time::timeout(Duration::from_secs(15), &mut runner)
            .await
            .ok(),
    };
    let started_later_services = std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
        event.topic == Topic::Activity && event.data["message"] == "Agent Relay core started."
    });
    assert!(
        refresh_entered && pumped,
        "already-started real workers reached their witnesses"
    );
    assert!(
        timer_seen && waited_for_refresh,
        "startup stop owns the real blocking refresh pass"
    );
    assert!(
        matches!(result, Some(Ok(Ok(())))),
        "healthy startup-stop settlement: {result:?}"
    );
    assert!(
        !started_later_services,
        "stop after sync must not announce/start later services"
    );
    assert!(gate.finished.load(Ordering::SeqCst) && marker.exists());
    assert!(
        !core.config.paths.socket.exists(),
        "actual bound listener is cleaned up"
    );
    assert!(
        tx.send(PushSignal::State {
            agent: "after-startup-stop".into(),
            state: PushState::Live,
        })
        .is_err(),
        "already-started pump receiver is joined/dropped"
    );
    drop(core);
    drop(retained.0.take().unwrap());
}

struct PanickingRefreshSettings(Arc<AtomicBool>);
impl SettingsExtension for PanickingRefreshSettings {
    fn get(&self) -> Map<String, Value> {
        Map::new()
    }
    fn set(&self, _: &str, _: &Value) -> Option<Result<(), String>> {
        None
    }
    fn reclaim(&self) {
        self.0.store(true, Ordering::SeqCst);
        panic!("fixture actual blocking refresh callback failed");
    }
}

#[tokio::test]
async fn actual_blocking_refresh_panic_is_failed_daemon_settlement() {
    let mut retained = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
    let home = retained.0.as_ref().unwrap().path().to_path_buf();
    let entered = Arc::new(AtomicBool::new(false));
    let (core, signals) =
        configured_core_with_settings(&home, Arc::new(PanickingRefreshSettings(entered.clone())));
    let _stop_on_panic = StopOnDrop(core.clone());
    let bound = BoundSocket::bind(&core.config.paths).unwrap();
    let running = core.clone();
    let mut runner = tokio::spawn(async move { run_with(running, bound, signals, None).await });
    let callback_ran = tokio::time::timeout(Duration::from_secs(5), async {
        while !entered.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    core.request_shutdown();
    let result = tokio::time::timeout(Duration::from_secs(15), &mut runner)
        .await
        .ok();
    assert!(
        callback_ran,
        "the actual refresh spawn_blocking invokes the callback"
    );
    assert!(
        matches!(result, Some(Ok(Err(ref e))) if e.to_string().contains("background work did not settle")),
        "actual blocking JoinError must reach daemon settlement: {result:?}"
    );
    assert!(!core.config.paths.socket.exists());
    drop(core);
    drop(retained.0.take().unwrap());
}

struct FailOnceRefresh(std::sync::atomic::AtomicUsize);
impl SettingsExtension for FailOnceRefresh {
    fn get(&self) -> Map<String, Value> {
        Map::new()
    }
    fn set(&self, _: &str, _: &Value) -> Option<Result<(), String>> {
        None
    }
    fn reclaim(&self) {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("fixture one failed refresh pass");
        }
    }
}

#[tokio::test]
async fn a_failed_real_refresh_pass_logs_retries_next_tick_and_still_fails_settlement() {
    let mut home = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
    let settings = Arc::new(FailOnceRefresh(std::sync::atomic::AtomicUsize::new(0)));
    let (core, _signals) =
        configured_core_with_settings(home.0.as_ref().unwrap().path(), settings.clone());
    let _stop = StopOnDrop(core.clone());
    let mut events = core.hub.subscribe();
    let mut refresh = tokio::spawn(super::refresh::run(core.clone()));
    let warned = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(event) = events.recv().await {
                if event.data["message"]
                    == "A periodic refresh pass failed; Agent Relay will retry on the next tick."
                {
                    break;
                }
            }
        }
    })
    .await
    .is_ok();
    // Only the periodic timer is virtual; no held blocking callback remains.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(3601)).await;
    let retried = tokio::time::timeout(Duration::from_secs(2), async {
        while settings.0.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    tokio::time::resume();
    core.request_shutdown();
    let result = tokio::time::timeout(Duration::from_secs(5), &mut refresh).await;
    assert!(
        warned && retried,
        "one callback panic cannot disable all later refresh passes"
    );
    assert!(
        matches!(result, Ok(Ok(Err(ref error))) if error.is_panic()),
        "the first real blocking failure remains settlement evidence: {result:?}"
    );
    drop(core);
    drop(home.0.take().unwrap());
}
