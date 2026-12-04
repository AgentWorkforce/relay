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
    expired: AtomicBool,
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
    // Fixture-owned only: normal controls retain their exact30s safety bound.
    safety: Duration,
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
        let (held, _) = self
            .gate
            .changed
            .wait_timeout_while(held, self.safety, |released| !*released)
            .unwrap();
        let explicitly_released = *held;
        drop(held);
        if !explicitly_released {
            self.gate.expired.store(true, Ordering::SeqCst);
        }
        assert!(
            explicitly_released,
            "refresh fixture safety deadline expired before explicit release"
        );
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
    configured_core_with_settings(
        home,
        Arc::new(HeldRefreshSettings {
            gate,
            marker,
            safety: Duration::from_secs(30),
        }),
    )
}

fn configured_core_with_settings(
    home: &Path,
    settings: Arc<dyn SettingsExtension>,
) -> (Arc<Core>, mpsc::UnboundedReceiver<PushSignal>) {
    configured_core_with_settings_and_outbound(home, settings, None)
}

fn configured_core_with_settings_and_outbound(
    home: &Path,
    settings: Arc<dyn SettingsExtension>,
    outbound: Option<crate::relay::outbound::RelaySend>,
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
    plugins.relay_send = outbound;
    Core::with_plugins(config, plugins)
}

struct ProbeDirect;
impl crate::relay::setup::DirectDelivery for ProbeDirect {
    fn delivers_directly(&self) -> bool {
        false
    }
    fn managed_value(&self) -> Option<String> {
        None
    }
    fn user_choice(&self) -> Option<String> {
        None
    }
    fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
        panic!("startup probe never edits direct-delivery settings")
    }
}
fn probe_outbound(home: &Path) -> crate::relay::outbound::RelaySend {
    crate::relay::outbound::RelaySend {
        socket: home.join("probe-send.sock"),
        pointer: home.join("probe-send.pointer"),
        direct_delivery: Arc::new(ProbeDirect),
        serving: Default::default(),
        agent_led_defaults_at_start: false,
    }
}

#[tokio::test]
async fn n32_outbound_start_probe_requires_an_actual_bound_optional_service() {
    let home = tempfile::tempdir().unwrap();
    let (absent, _) = super::lifecycle_probe::core(home.path(), Plugins::default());
    let absent_probe = super::lifecycle_probe::SyncProbe::new(&absent.store.path());
    let no_service = super::serve_relay_send(&absent).is_none();
    let absent_marked = absent_probe.outbound_started();
    absent.stop().await;
    drop(absent_probe);
    drop(absent);
    let config = probe_outbound(home.path());
    let serving = config.serving.clone();
    let path = config.socket.clone();
    let (actual, _) = super::lifecycle_probe::core(
        home.path(),
        Plugins {
            relay_send: Some(config),
            ..Default::default()
        },
    );
    let actual_probe = super::lifecycle_probe::SyncProbe::new(&actual.store.path());
    let service = super::serve_relay_send(&actual);
    let started = actual_probe.outbound_started();
    let advertised = serving.get() == Some(path);
    let healthy = match service {
        Some(service) => service.stop().await,
        None => false,
    };
    actual.stop().await;
    assert!(no_service && !absent_marked);
    assert!(
        started && advertised && healthy,
        "probe observes a real successful RelaySocket::start, not a shutdown path"
    );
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
        let phases = super::lifecycle_probe::SyncProbe::new(&core.store.path());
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
                if let Some(timing) = settlement.timing() {
                    break timing;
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
            .map(|(started, _)| started)
            .unwrap_or_else(tokio::time::Instant::now);
        let mut early_exit = None;
        let mut deadline_seen = false;
        let shutdown_elapsed = if slow && entered && armed.is_some() {
            // Poll both real runner completion and actual grace-expiry event
            // while advancing only this runtime's clock. This never releases
            // the blocking condvar or pretends it follows Tokio virtual time.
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
            let mut waiting_completed = false;
            for _ in 0..14 {
                if let std::task::Poll::Ready(seen) = futures_util::poll!(&mut waiting) {
                    deadline_seen = seen;
                    waiting_completed = true;
                    break;
                }
                tokio::task::yield_now().await;
                tokio::time::advance(Duration::from_secs(1)).await;
            }
            // Preserve the virtual grace-budget witness independently of
            // how long the real-wall event watchdog takes to wake the task.
            let virtual_elapsed = shutdown_started.elapsed();
            tokio::time::resume();
            if !waiting_completed {
                // Timer advancement is not publication proof. Keep this SAME
                // future alive until the actual warning/early exit arrives;
                // a completed Ready(false) must never be polled again.
                deadline_seen =
                    super::lifecycle_probe::within(Duration::from_secs(2), &mut waiting)
                        .await
                        .unwrap_or(false);
            }
            virtual_elapsed
        } else {
            shutdown_started.elapsed()
        };
        if slow && entered && deadline_seen {
            // The real clock is running again. Give the regressed abort path
            // its former flush grace while the actual callback remains held.
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        let runner_pending_while_held = !task.is_finished();
        let worker_held = !gate.finished.load(Ordering::SeqCst);
        let no_early_write = !marker.exists();
        // Real OS lock contention, no replacement process or configuration.
        let blocked_while_held = InstanceLock::acquire(&core.config.paths).is_err();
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
            armed
                .is_some_and(|(started, deadline)| deadline.duration_since(started)
                    == Duration::from_secs(10)),
            "actual advertised deadline is ten seconds after its independently captured start"
        );
        assert!(worker_finished && late_write_finished && joined);
        assert!(
            write_before_unlock.load(Ordering::SeqCst),
            "real refresh write completed before the runner released its outer lock"
        );
        assert_eq!(
            phases.retained_drains(),
            usize::from(slow),
            "only actual missed grace invokes the retained second drain"
        );
        assert!(
            available_after_join,
            "instance lock available only after real runner has joined"
        );
        drop(core);
        drop(retained.0.take().unwrap());
    }
}

fn settled_listener_absent(path: &Path) -> bool {
    #[cfg(unix)]
    {
        match fs::symlink_metadata(path) {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => panic!(
                "could not inspect settled listener {}: {error}",
                path.display()
            ),
        }
    }
    #[cfg(windows)]
    {
        !crate::relay::transport::is_served(path)
    }
}

#[cfg(unix)]
#[test]
fn n44_settled_listener_absence_requires_confirmed_missing_metadata() {
    let home = tempfile::tempdir().unwrap();
    let missing = home.path().join("missing.sock");
    let absent = settled_listener_absent(&missing);
    let present = home.path().join("present");
    fs::write(&present, b"present").unwrap();
    let file_present = !settled_listener_absent(&present);
    let socket = home.path().join("live.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let socket_present = !settled_listener_absent(&socket);
    drop(listener);
    fs::remove_file(&socket).unwrap();
    let socket_removed = settled_listener_absent(&socket);
    let dangling = home.path().join("dangling.sock");
    std::os::unix::fs::symlink(&missing, &dangling).unwrap();
    let dangling_present = !settled_listener_absent(&dangling);
    // A regular-file ancestor gives a deterministic real metadata error;
    // no permission changes or assumptions about the test user's UID.
    let invalid = present.join("child.sock");
    let error = fs::symlink_metadata(&invalid).unwrap_err();
    let not_absence = error.kind() != std::io::ErrorKind::NotFound;
    let rejected = std::panic::catch_unwind(|| settled_listener_absent(&invalid)).is_err();
    assert!(absent && file_present && socket_present && socket_removed && dangling_present);
    assert!(
        not_absence && rejected,
        "metadata inspection failure must fail the cleanup proof"
    );
}

#[tokio::test]
async fn shutdown_during_actual_startup_sync_settles_started_workers_without_starting_services() {
    use crate::relay::push::PushState;
    let mut retained = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
    let home = retained.0.as_ref().unwrap().path().to_path_buf();
    let marker = home.join("startup-refresh-completed");
    let gate = Arc::new(RefreshGate::default());
    let release = ReleaseRefresh(gate.clone());
    // A real optional outbound listener is configured: a false marker must
    // mean startup was skipped, not merely that this fixture has no plugin.
    let outbound = probe_outbound(&home);
    let outbound_path = outbound.socket.clone();
    let serving = outbound.serving.clone();
    let (core, _core_signals) = configured_core_with_settings_and_outbound(
        &home,
        Arc::new(HeldRefreshSettings {
            gate: gate.clone(),
            marker: marker.clone(),
            safety: Duration::from_secs(30),
        }),
        Some(outbound),
    );
    let (tx, signals) = mpsc::unbounded_channel();
    let _stop_on_panic = StopOnDrop(core.clone());
    // Real sync_agents awaits Core::sync_push on this mutex. The pump and
    // refresher are spawned first, so they can supply independent witnesses.
    let push_guard = core.push.lock().await;
    let bound = BoundSocket::bind(&core.config.paths).unwrap();
    #[cfg(windows)]
    let endpoint_was_served = crate::relay::transport::is_served(&core.config.paths.socket);
    let mut events = core.hub.subscribe();
    let settlement = super::settlement_probe::SettlementProbe::new(&core.store.path());
    let service_probe = super::lifecycle_probe::SyncProbe::new(&core.store.path());
    let running = core.clone();
    let exit_snapshot = Arc::new(std::sync::Mutex::new(None));
    let observed_exit = exit_snapshot.clone();
    let exit_gate = gate.clone();
    let exit_marker = marker.clone();
    let mut runner = tokio::spawn(async move {
        let result = run_with(running, bound, signals, None).await;
        // Observe at the actual runner return, before another task can
        // complete a missing drain and make a later marker check pass.
        *observed_exit.lock().unwrap() = Some((
            exit_gate.finished.load(Ordering::SeqCst),
            exit_marker.exists(),
        ));
        result
    });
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
    let refresh_pending = super::lifecycle_probe::within(Duration::from_secs(5), async {
        while service_probe.refresh_join_pending().is_none() {
            if runner.is_finished() {
                return false;
            }
            tokio::task::yield_now().await;
        }
        service_probe.refresh_join_pending() == Some(true)
    })
    .await
    .unwrap_or(false);
    let early = tokio::time::timeout(Duration::from_millis(50), &mut runner).await;
    let waited_for_refresh =
        refresh_pending && early.is_err() && !gate.finished.load(Ordering::SeqCst);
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
        !started_later_services
            && !service_probe.outbound_started()
            && serving.get().is_none()
            && !crate::relay::transport::is_served(&outbound_path),
        "stop after sync must not announce/start later services"
    );
    assert_eq!(
        *exit_snapshot.lock().unwrap(),
        Some((true, true)),
        "actual startup runner return observed both callback completion and marker"
    );
    assert!(gate.finished.load(Ordering::SeqCst) && marker.exists());
    #[cfg(windows)]
    assert!(
        endpoint_was_served,
        "cleanup follows an actual bound named-pipe positive"
    );
    assert!(
        settled_listener_absent(&core.config.paths.socket),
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
    #[cfg(windows)]
    let endpoint_was_served = crate::relay::transport::is_served(&core.config.paths.socket);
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
    #[cfg(windows)]
    assert!(
        endpoint_was_served,
        "cleanup follows an actual bound named-pipe positive"
    );
    assert!(settled_listener_absent(&core.config.paths.socket));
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

#[tokio::test(start_paused = true)]
async fn a_failed_real_refresh_pass_logs_retries_next_tick_and_still_fails_settlement() {
    let mut home = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
    let settings = Arc::new(FailOnceRefresh(std::sync::atomic::AtomicUsize::new(0)));
    let (core, _signals) =
        configured_core_with_settings(home.0.as_ref().unwrap().path(), settings.clone());
    let _stop = StopOnDrop(core.clone());
    let mut events = core.hub.subscribe();
    let submissions = super::lifecycle_probe::SyncProbe::new(&core.store.path());
    // Paused BEFORE interval construction: no late first tick can shift Delay.
    let next_tick = tokio::time::Instant::now() + core.config.rediscover_every;
    let mut refresh = tokio::spawn(super::refresh::run(core.clone()));
    let warned = crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), async {
        loop {
            match events.try_recv() {
                Ok(event) if event.data["message"] == "A periodic refresh pass failed." => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => return false,
                _ => {}
            }
            // Keep a runnable observer so paused time cannot auto-advance
            // while the actual blocking callback reports its JoinError.
            tokio::task::yield_now().await;
        }
        true
    })
    .await
    .unwrap_or(false);
    // Only the periodic timer is virtual; no held blocking callback remains.
    let before_tick = next_tick - Duration::from_millis(1);
    tokio::time::advance(before_tick.saturating_duration_since(tokio::time::Instant::now())).await;
    // Keep virtual time below the scheduled tick while allowing ready work
    // and the blocking callback to run; this wall watchdog cannot auto-advance.
    let early_retry =
        crate::relay::daemon::lifecycle_probe::within(Duration::from_millis(50), async {
            loop {
                if settings.0.load(Ordering::SeqCst) != 1 {
                    return true;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or(false);
    let count_before_tick = settings.0.load(Ordering::SeqCst);
    let submitted_before_tick = submissions.refresh_submissions();
    tokio::time::advance(Duration::from_millis(2)).await;
    let retried = crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), async {
        while settings.0.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let submitted = submissions.refresh_submissions();
    tokio::time::resume();
    core.request_shutdown();
    let result = tokio::time::timeout(Duration::from_secs(5), &mut refresh).await;
    assert!(
        warned && !early_retry && count_before_tick == 1 && retried,
        "failed pass must wait for the next tick: warned={warned} early_retry={early_retry} count_before_tick={count_before_tick} retried={retried}"
    );
    assert_eq!(
        submitted_before_tick.len(),
        1,
        "no retry was submitted before the tick, even if a worker starts late"
    );
    assert_eq!(
        submitted.len(),
        2,
        "both actual blocking refresh submissions observed"
    );
    assert!(
        submitted[1] >= next_tick,
        "retry task submission must honor virtual cadence, independently of callback execution"
    );
    assert!(
        matches!(result, Ok(Ok(Err(())))),
        "the real blocking failure remains payload-free settlement evidence: {result:?}"
    );
    drop(core);
    drop(home.0.take().unwrap());
}

struct DestructiveRefreshPayload(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for DestructiveRefreshPayload {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
        panic!("fixture refresh payload destructor must never run");
    }
}
struct TwoPoisonedRefreshPasses {
    calls: std::sync::atomic::AtomicUsize,
    payload_drops: Arc<std::sync::atomic::AtomicUsize>,
}
impl SettingsExtension for TwoPoisonedRefreshPasses {
    fn get(&self) -> Map<String, Value> {
        Map::new()
    }
    fn set(&self, _: &str, _: &Value) -> Option<Result<(), String>> {
        None
    }
    fn reclaim(&self) {
        if self.calls.fetch_add(1, Ordering::SeqCst) < 2 {
            std::panic::panic_any(DestructiveRefreshPayload(self.payload_drops.clone()));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn destructive_refresh_payloads_do_not_stop_later_ticks_or_escape_settlement() {
    use crate::relay::daemon::lifecycle_probe::within;
    let mut home = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
    let drops = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let settings = Arc::new(TwoPoisonedRefreshPasses {
        calls: std::sync::atomic::AtomicUsize::new(0),
        payload_drops: drops.clone(),
    });
    let (core, _) =
        configured_core_with_settings(home.0.as_ref().unwrap().path(), settings.clone());
    let _stop = StopOnDrop(core.clone());
    let mut events = core.hub.subscribe();
    let mut running = tokio::spawn(super::refresh::run(core.clone()));
    let mut observations = Vec::new();
    for pass in 1..=3 {
        let reached = within(Duration::from_secs(5), async {
            loop {
                if pass < 3 {
                    if let Ok(event) = events.try_recv() {
                        if event.data["message"] == "A periodic refresh pass failed." {
                            break;
                        }
                    }
                } else if settings.calls.load(Ordering::SeqCst) >= pass {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        observations.push(reached);
        if !reached || pass == 3 {
            break;
        }
        tokio::time::advance(core.config.rediscover_every).await;
    }
    tokio::time::resume();
    core.request_shutdown();
    let exit = within(Duration::from_secs(5), &mut running).await;
    assert_eq!(observations, vec![true, true, true]);
    assert_eq!(settings.calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        drops.load(Ordering::SeqCst),
        0,
        "unknown payloads were never dropped"
    );
    assert!(
        matches!(exit, Ok(Ok(Err(())))),
        "failed health survives without payload: {exit:?}"
    );
    drop(core);
    drop(home.0.take());
}

#[tokio::test]
async fn actual_refresh_safety_expiry_fails_before_any_marker_write() {
    let mut retained = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
    let home = retained.0.as_ref().unwrap().path().to_path_buf();
    let gate = Arc::new(RefreshGate::default());
    let release = ReleaseRefresh(gate.clone());
    let marker = home.join("must-not-write-on-expiry");
    let settings = Arc::new(HeldRefreshSettings {
        gate: gate.clone(),
        marker: marker.clone(),
        safety: Duration::from_millis(20),
    });
    let (core, signals) = configured_core_with_settings(&home, settings);
    let _stop = StopOnDrop(core.clone());
    let phases = super::lifecycle_probe::SyncProbe::new(&core.store.path());
    let mut events = core.hub.subscribe();
    let bound = BoundSocket::bind(&core.config.paths).unwrap();
    let running = core.clone();
    let mut task = tokio::spawn(run_with(running, bound, signals, None));
    let expired = super::lifecycle_probe::within(Duration::from_secs(5), async {
        while !gate.expired.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    core.request_shutdown();
    drop(release);
    let stopped = super::lifecycle_probe::within(Duration::from_secs(5), &mut task).await;
    assert!(expired);
    assert!(matches!(stopped, Ok(Ok(Err(_)))));
    assert_eq!(
        phases.retained_drains(),
        0,
        "a completed failed settlement is not an expired grace"
    );
    let warned = std::iter::from_fn(|| events.try_recv().ok()).any(|e| {
        e.data["message"]
            .as_str()
            .is_some_and(|m| m.contains("Stopped before background work settled"))
    });
    assert!(
        warned,
        "completed failure still emits the settlement warning"
    );
    assert!(
        !gate.wrote.load(Ordering::SeqCst) && !marker.exists(),
        "actual safety expiry must never authorize a fixture write"
    );
    drop(retained.0.take().unwrap());
}

#[tokio::test]
async fn actual_greeted_bridge_observes_shutdown_before_held_refresh_finishes() {
    use crate::relay::transport::CoreStream;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut retained = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
    let home = retained.0.as_ref().unwrap().path().to_path_buf();
    let marker = home.join("bridge-shutdown-held-refresh");
    let gate = Arc::new(RefreshGate::default());
    let release = ReleaseRefresh(gate.clone());
    let (core, signals) = configured_refresh_core(&home, gate.clone(), marker.clone());
    let _stop = StopOnDrop(core.clone());
    let outer = InstanceLock::acquire(&core.config.paths).unwrap();
    let bound = BoundSocket::bind(&core.config.paths).unwrap();
    #[cfg(windows)]
    let endpoint_was_served = crate::relay::transport::is_served(&core.config.paths.socket);
    let socket = core.config.paths.socket.clone();
    let written_at_exit = Arc::new(AtomicBool::new(false));
    let exit = written_at_exit.clone();
    let exiting_gate = gate.clone();
    let exiting_marker = marker.clone();
    let running = core.clone();
    let mut owner = tokio::spawn(async move {
        let result = run_with(running, bound, signals, None).await;
        exit.store(
            exiting_gate.finished.load(Ordering::SeqCst)
                && std::fs::read(exiting_marker).ok().as_deref()
                    == Some(b"refresh-write-finished".as_slice())
                && result.is_ok(),
            Ordering::SeqCst,
        );
        drop(outer);
        result
    });
    let stream = CoreStream::connect(&socket).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    write.write_all(format!("{}\n",serde_json::json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"bridge_version":crate::relay::protocol::BRIDGE_VERSION}})).as_bytes()).await.unwrap();
    let hello = super::lifecycle_probe::within(Duration::from_secs(5), lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let hello: Value = serde_json::from_str(&hello).unwrap();
    let greeted = hello["id"] == 1
        && hello.get("error").is_none()
        && serde_json::from_value::<crate::relay::contract::connection::HelloResult>(
            hello["result"].clone(),
        )
        .is_ok_and(|reply| reply.bridge_version == crate::relay::protocol::BRIDGE_VERSION);
    let entered = super::lifecycle_probe::within(Duration::from_secs(5), async {
        while !gate.entered.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    core.request_shutdown();
    let observed = super::lifecycle_probe::within(Duration::from_secs(3), async {
        let mut shutdown = false;
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    let value: Value = serde_json::from_str(&line).unwrap();
                    shutdown |= value["params"]["topic"] == "shutdown";
                }
                Ok(None) => return (shutdown, true),
                Err(_) => return (shutdown, false),
            }
        }
    })
    .await;
    let held = !owner.is_finished()
        && InstanceLock::acquire(&core.config.paths).is_err()
        && !gate.finished.load(Ordering::SeqCst)
        && !marker.exists();
    drop(release);
    drop(write);
    drop(lines);
    let result = super::lifecycle_probe::within(Duration::from_secs(15), &mut owner).await;
    assert!(greeted && entered && held);
    assert!(matches!(observed,Ok((true,true))),"actual idle greeted client gets shutdown then EOF while refresh remains held: {observed:?}");
    assert!(matches!(result, Ok(Ok(Ok(())))));
    assert!(written_at_exit.load(Ordering::SeqCst));
    assert!(InstanceLock::acquire(&core.config.paths).is_ok());
    #[cfg(windows)]
    assert!(
        endpoint_was_served,
        "cleanup follows an actual bound named-pipe positive"
    );
    assert!(settled_listener_absent(&socket));
    drop(retained.0.take().unwrap());
}

struct CountRefreshPass(std::sync::atomic::AtomicUsize);
impl SettingsExtension for CountRefreshPass {
    fn get(&self) -> Map<String, Value> {
        Map::new()
    }
    fn set(&self, _: &str, _: &Value) -> Option<Result<(), String>> {
        None
    }
    fn reclaim(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
#[tokio::test]
async fn stop_after_actual_workspace_refresh_skips_the_next_maintenance_pass() {
    use crate::relay::daemon::lifecycle_probe::{within, SyncProbe};
    for stopping in [false, true] {
        let mut home = KeepUntilJoined(Some(tempfile::tempdir().unwrap()));
        let settings = Arc::new(CountRefreshPass(std::sync::atomic::AtomicUsize::new(0)));
        let (core, _signals) =
            configured_core_with_settings(home.0.as_ref().unwrap().path(), settings.clone());
        let probe = SyncProbe::new(&core.store.path());
        if stopping {
            probe.stop_after_workspace_refresh();
        }
        let mut running = tokio::spawn(super::refresh::run(core.clone()));
        let observed = within(Duration::from_secs(5), async {
            while probe.refresh_completed() == 0
                || (!stopping && settings.0.load(Ordering::SeqCst) == 0)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        core.request_shutdown();
        let exit = within(Duration::from_secs(5), &mut running).await;
        let maintenance = probe.refresh_maintenance();
        let passes = settings.0.load(Ordering::SeqCst);
        if matches!(exit, Ok(Ok(_))) {
            drop(home.0.take());
        }
        assert!(observed && matches!(exit, Ok(Ok(Ok(())))));
        if stopping {
            assert_eq!((maintenance, passes), (0, 0));
        } else {
            assert!(maintenance >= 1 && passes >= 1);
        }
    }
}
