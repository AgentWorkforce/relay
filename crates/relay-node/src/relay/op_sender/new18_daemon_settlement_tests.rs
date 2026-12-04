//! Actual daemon settlement and pump lifetime controls.
use super::*;
use futures_util::FutureExt as _;
use std::sync::atomic::{AtomicBool, Ordering};

struct KeepDeliveryHome(Option<tempfile::TempDir>);
impl Drop for KeepDeliveryHome {
    fn drop(&mut self) {
        if let Some(home) = self.0.take() {
            eprintln!(
                "retained delivery lifetime fixture: {}",
                home.keep().display()
            );
        }
    }
}
struct StopDeliveryCore(Arc<Core>);
impl Drop for StopDeliveryCore {
    fn drop(&mut self) {
        self.0.request_shutdown();
    }
}

struct InjectionRelease(Arc<FakeInjector>);
impl Drop for InjectionRelease {
    fn drop(&mut self) {
        self.0.hold.store(false, Ordering::SeqCst);
    }
}

async fn actual_daemon_with_recorded_exit() -> (Harness, Arc<Mutex<Vec<Result<(), String>>>>) {
    let exits = Arc::new(Mutex::new(Vec::new()));
    let recorded = exits.clone();
    let h = Harness::start_inner_using(
        true,
        false,
        false,
        false,
        true,
        move |core, bound, signals| {
            let recorded = recorded.clone();
            async move {
                // Actual run_with_replies, delivery_loop and per-agent pump;
                // only automatic reply polling is disabled in this fixture.
                let result = daemon::run_with_manual_replies(core, bound, signals).await;
                recorded
                    .lock()
                    .unwrap()
                    .push(result.as_ref().map(|_| ()).map_err(ToString::to_string));
                result
            }
        },
    )
    .await;
    (h, exits)
}

async fn wait_actual_injection(injector: &FakeInjector) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !injector.holding.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

async fn drain_actual_pump(core: &Core) -> Option<bool> {
    // Some(false) completed unhealthy; None is still unfinished. Neither
    // qualifies a healthy restart. Preserve the real pump's Boolean result.
    tokio::time::timeout(Duration::from_secs(5), core.deliveries_stopped())
        .await
        .ok()
}

#[tokio::test]
async fn real_daemon_failed_grace_retains_outer_lock_until_held_pump_bookkeeping_finishes() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "real_daemon_failed_grace_retains_outer_lock_until_held_pump_bookkeeping_finishes"
    )) {
        return;
    }
    use crate::relay::protocol::Topic;
    let expected = Arc::new(Mutex::new(None::<String>));
    let exit_saved = Arc::new(AtomicBool::new(false));
    let exit_acked = Arc::new(AtomicBool::new(false));
    type AckProbe = Box<dyn Fn() -> bool + Send + Sync>;
    let ack_probe: Arc<Mutex<Option<AckProbe>>> = Arc::default();
    let ack_probe_for_runner = ack_probe.clone();
    let acked_for_runner = exit_acked.clone();
    let expected_for_runner = expected.clone();
    let saved_for_runner = exit_saved.clone();
    let mut h = Harness::start_inner_using(
        true,
        false,
        false,
        false,
        true,
        move |core, bound, signals| {
            let expected = expected_for_runner.clone();
            let saved = saved_for_runner.clone();
            let ack_probe = ack_probe_for_runner.clone();
            let acked = acked_for_runner.clone();
            async move {
                // Explicit run-level outer lock composition, not serve_with.
                let outer = daemon::InstanceLock::acquire(&core.config.paths).unwrap();
                let result = daemon::run_with_manual_replies(core.clone(), bound, signals).await;
                saved.store(
                    expected.lock().unwrap().as_ref().is_some_and(|id| {
                        crate::relay::store::StoreHandle::open(
                            core.store.path(),
                            &core.machine_prefix,
                        )
                        .read(|s| s.injected_delivery_ids.contains(id))
                    }),
                    Ordering::SeqCst,
                );
                acked.store(
                    ack_probe
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|read| read()),
                    Ordering::SeqCst,
                );
                drop(outer);
                result
            }
        },
    )
    .await;
    let mut retained_home = KeepDeliveryHome(Some(std::mem::replace(
        &mut h._temp,
        tempfile::tempdir().unwrap(),
    )));
    let _stop = StopDeliveryCore(h.core.clone());
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let core = h.core.clone();
    h.injector.hold.store(true, Ordering::SeqCst);
    let release = InjectionRelease(h.injector.clone());
    let (delivery, _) = h
        .fake
        .send_dm("alice", "codex-api", "hold actual settlement");
    *expected.lock().unwrap() = Some(delivery.clone());
    let delivery_state = h.fake.delivery_state_observer(&delivery);
    *ack_probe.lock().unwrap() = Some(Box::new(move || {
        delivery_state().is_some_and(|row| row.state == "acked")
    }));
    core.request_drain("codex-api");
    let entered = wait_actual_injection(&h.injector).await;
    let settlement = daemon::settlement_probe::SettlementProbe::new(&core.store.path());
    let mut events = core.hub.subscribe();
    let mut runner = h.task.take().unwrap();
    core.request_shutdown();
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
    let paused = entered && armed.is_some();
    if paused {
        tokio::time::pause();
    }
    let mut early = None;
    let mut warned = false;
    {
        let waiting = async {
            loop {
                tokio::select! {
                    result = &mut runner => { early = Some(result); return false; }
                    event = events.recv() => match event {
                        Ok(event) if event.topic == Topic::Activity && event.data["message"] == "Stopped before background work settled; state must not be reused yet." => return true,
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
                warned = seen;
                waiting_completed = true;
                break;
            }
            tokio::task::yield_now().await;
            if paused {
                tokio::time::advance(Duration::from_secs(1)).await;
            } else {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        if paused {
            // Cross even the former two-second runtime grace while writer held.
            tokio::time::advance(Duration::from_secs(3)).await;
            tokio::task::yield_now().await;
            tokio::time::resume();
        }
        if !waiting_completed {
            // Advancing does not prove this producer published its warning.
            // Await the REAL event or early runner exit after the final jump.
            warned =
                crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(2), &mut waiting)
                    .await
                    .unwrap_or(false);
        }
    }
    let pending_while_held = early.is_none() && !runner.is_finished();
    let lock_held = daemon::InstanceLock::acquire(&core.config.paths).is_err();
    let not_saved_while_held = !exit_saved.load(Ordering::SeqCst)
        && !core
            .store
            .read(|s| s.injected_delivery_ids.contains(&delivery));
    drop(release); // no assertion strands an actual blocking injector
    let result = match early {
        Some(result) => Some(result),
        None => tokio::time::timeout(Duration::from_secs(15), &mut runner)
            .await
            .ok(),
    };
    let drained = drain_actual_pump(&core).await;
    if result.is_none() || drained.is_none() {
        panic!(
            "undrained actual pump retained at {}",
            retained_home.0.as_ref().unwrap().path().display()
        );
    }
    assert_eq!(
        drained,
        Some(true),
        "actual pump completed, but unhealthy completion is not a healthy drain"
    );
    assert!(entered && armed.is_some() && warned);
    assert!(
        pending_while_held && lock_held && not_saved_while_held,
        "failed grace is not permission to return/release outer lock before actual bookkeeping"
    );
    assert!(
        matches!(result, Some(Ok(Err(ref error))) if error.to_string().contains("background work did not settle")),
        "missed grace remains Err AFTER real work completes: {result:?}"
    );
    assert!(
        exit_saved.load(Ordering::SeqCst) && exit_acked.load(Ordering::SeqCst),
        "same delivery injection and actual Relaycast ACK observed before explicit outer lock release"
    );
    assert_eq!(h.fake.delivery_state(&delivery).unwrap().state, "acked");
    assert!(daemon::InstanceLock::acquire(&core.config.paths).is_ok());
    drop(h);
    retained_home
        .0
        .take()
        .unwrap()
        .close()
        .expect("settled original fixture home closes");
}

#[tokio::test]
async fn real_daemon_healthy_settlement_drains_held_pump_before_restart_edit() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "real_daemon_healthy_settlement_drains_held_pump_before_restart_edit"
    )) {
        return;
    }
    let (mut h, exits) = actual_daemon_with_recorded_exit().await;
    let mut retained_home = KeepDeliveryHome(Some(std::mem::replace(
        &mut h._temp,
        tempfile::tempdir().unwrap(),
    )));
    let _stop_on_early_failure = StopDeliveryCore(h.core.clone());
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let old_core = h.core.clone();
    h.injector.hold.store(true, Ordering::SeqCst);
    let release = InjectionRelease(h.injector.clone());
    let (delivery, _) = h
        .fake
        .send_dm("alice", "codex-api", "settle actual injection");
    h.core.request_drain("codex-api");
    let entered = wait_actual_injection(&h.injector).await;
    let drain_probe =
        crate::relay::delivery::drain_probe::DeliveryDrainProbe::new(&old_core.store.path());
    let stage_injector = h.injector.clone();
    h.core.request_shutdown();
    let edit_entered = Arc::new(AtomicBool::new(false));
    let edit_entered_witness = edit_entered.clone();
    let edit_saw_completed = Arc::new(AtomicBool::new(false));
    let edit_witness = edit_saw_completed.clone();
    let edit_saw_ack = Arc::new(AtomicBool::new(false));
    let ack_witness = edit_saw_ack.clone();
    let observe_ack = h.fake.delivery_state_observer(&delivery);
    let edit_core = old_core.clone();
    let expected_delivery = delivery.clone();
    let (restarted, saw_pending_drain, held_at_drain, unedited_at_drain, runner_waiting_at_drain) = {
        let attempted = std::panic::AssertUnwindSafe(h.restart_after(move |_| {
            edit_entered_witness.store(true, Ordering::SeqCst);
            edit_witness.store(
                crate::relay::store::StoreHandle::open(
                    edit_core.store.path(),
                    &edit_core.machine_prefix,
                )
                .read(|s| s.injected_delivery_ids.contains(&expected_delivery)),
                Ordering::SeqCst,
            );
            ack_witness.store(
                observe_ack().is_some_and(|d| d.state == "acked"),
                Ordering::SeqCst,
            );
        }))
        .catch_unwind();
        tokio::pin!(attempted);
        let mut early = None;
        let saw_pending = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut attempted => { early = Some(result); break false; }
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {
                        if drain_probe.observed_pending() { break true; }
                    }
                }
            }
        })
        .await
        .unwrap_or(false);
        let held = stage_injector.holding.load(Ordering::SeqCst);
        let unedited = !edit_entered.load(Ordering::SeqCst);
        let waiting = exits.lock().unwrap().is_empty();
        // Only now release the actual blocking injection. No assertion is
        // permitted before release/drain cleanup, even for a missing witness.
        drop(release);
        let result = match early {
            Some(result) => result,
            None => attempted.await,
        };
        (result, saw_pending, held, unedited, waiting)
    };
    let drained = drain_actual_pump(&old_core).await;
    let old_exit = exits.lock().unwrap().first().cloned();
    let acked = h.fake.delivery_state(&delivery).map(|d| d.state);
    // Settle the actual replacement even when an assertion would fail.
    h.core.request_shutdown();
    let stopped = match h.task.take() {
        Some(mut task) => {
            let result = tokio::time::timeout(Duration::from_secs(15), &mut task).await;
            if result.is_err() {
                // Failed test cleanup only: preserve the original home and
                // the timeout verdict, and join this owned replacement task.
                // Its cancellation is never healthy daemon settlement.
                h.core.request_shutdown();
                task.abort();
                let _ = task.await;
            }
            Some(result)
        }
        None => None,
    };
    let replacement_settled = stopped
        .as_ref()
        .is_some_and(|r| matches!(r, Ok(Ok(Ok(())))));
    if replacement_settled {
        h._temp.disable_cleanup(false); // the spare used by restart_after is settled too
    }
    if drained.is_none() || !replacement_settled {
        let preserved = retained_home.0.take().unwrap().keep();
        panic!(
            "healthy/replacement work did not settle; retained fixture state at {}",
            preserved.display()
        );
    }
    assert_eq!(
        drained,
        Some(true),
        "healthy restart requires the real pump health result"
    );
    assert!(entered);
    assert!(
        saw_pending_drain,
        "actual deliveries_stopped observed a live line before release"
    );
    assert!(
        held_at_drain && unedited_at_drain && runner_waiting_at_drain,
        "daemon settlement was waiting on real held work, with no edit or completed runner"
    );
    assert!(restarted.is_ok(), "healthy actual daemon permits restart");
    assert!(
        matches!(old_exit, Some(Ok(()))),
        "actual daemon must finish healthy"
    );
    assert!(
        edit_saw_completed.load(Ordering::SeqCst),
        "persisted injection precedes allowed state edit"
    );
    assert!(
        edit_saw_ack.load(Ordering::SeqCst),
        "actual server ACK precedes the allowed state edit"
    );
    assert_eq!(acked.as_deref(), Some("acked"));
    assert!(
        matches!(stopped, Some(Ok(Ok(Ok(()))))),
        "replacement also settles successfully"
    );
    assert_eq!(
        h.injector
            .injected()
            .iter()
            .filter(|i| i.text.contains("settle actual injection"))
            .count(),
        1,
        "no second injection across the actual healthy restart"
    );
    drop(h);
    retained_home
        .0
        .take()
        .unwrap()
        .close()
        .expect("settled original fixture home closes");
}

struct StartupSyncRelease(tokio::sync::watch::Sender<bool>);
impl Drop for StartupSyncRelease {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

#[tokio::test]
async fn shutdown_during_real_startup_sync_waits_for_already_running_injection() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "shutdown_during_real_startup_sync_waits_for_already_running_injection"
    )) {
        return;
    }
    use crate::relay::push::{PushSignal, PushState};
    let blocked = Arc::new(AtomicBool::new(false));
    let gate = blocked.clone();
    let (release_sync, _) = tokio::sync::watch::channel(false);
    let sync_for_runner = release_sync.clone();
    let startup_events = Arc::new(std::sync::Mutex::new(None));
    let events_for_runner = startup_events.clone();
    let actual_daemon_done = Arc::new(AtomicBool::new(false));
    let done_for_runner = actual_daemon_done.clone();
    let mut h = Harness::start_inner_using(
        false,
        false,
        false,
        false,
        true,
        move |core, bound, signals| {
            let blocked = gate.load(Ordering::SeqCst);
            let mut released = sync_for_runner.subscribe();
            let events_for_runner = events_for_runner.clone();
            let actual_done = done_for_runner.clone();
            async move {
                if !blocked {
                    return daemon::run_with_manual_replies(core, bound, signals).await;
                }
                // Real startup reaches sync_spawn_node after creating its push
                // pump; the test holds that actual reconciliation mutex.
                let sync = core.spawn_node.lock().await;
                let (tx, supplied) = tokio::sync::mpsc::unbounded_channel();
                drop(signals); // this fixture supplies a pump phase sentinel
                tx.send(PushSignal::State {
                    agent: "startup-polled".into(),
                    state: PushState::Live,
                })
                .unwrap();
                // Capture before the replacement can publish any startup event.
                *events_for_runner.lock().unwrap() = Some(core.hub.subscribe());
                let running = core.clone();
                let task = tokio::spawn(async move {
                    let result = daemon::run_with_manual_replies(running, bound, supplied).await;
                    actual_done.store(true, Ordering::SeqCst);
                    result
                });
                while !*released.borrow() {
                    if released.changed().await.is_err() {
                        break;
                    }
                }
                drop(sync);
                task.await.expect("actual startup runner")
            }
        },
    )
    .await;
    let mut retained = KeepDeliveryHome(Some(std::mem::replace(
        &mut h._temp,
        tempfile::tempdir().unwrap(),
    )));
    let _old_stop = StopDeliveryCore(h.core.clone());
    let sync_release = StartupSyncRelease(release_sync);
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    tokio::time::timeout(Duration::from_secs(5), h.core.deliveries_stopped())
        .await
        .expect("initial setup delivery lines settle");
    h.restart_after(move |_| {
        blocked.store(true, Ordering::SeqCst);
    })
    .await;
    let _new_stop = StopDeliveryCore(h.core.clone());
    let startup_polled = tokio::time::timeout(Duration::from_secs(5), async {
        while h.core.hub.snapshot().push.get("startup-polled") != Some(&PushState::Live) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    h.injector.hold.store(true, Ordering::SeqCst);
    let release = InjectionRelease(h.injector.clone());
    let (delivery, _) = h
        .fake
        .send_dm("alice", "codex-api", "already running during startup");
    h.core.request_drain("codex-api");
    let entered = wait_actual_injection(&h.injector).await;
    let drain = crate::relay::delivery::drain_probe::DeliveryDrainProbe::new(&h.core.store.path());
    let mut events = startup_events
        .lock()
        .unwrap()
        .take()
        .expect("replacement subscribed before runner spawn");
    h.core.request_shutdown();
    drop(sync_release);
    let actual_drain_seen = tokio::time::timeout(Duration::from_secs(5), async {
        while !drain.observed_pending() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let pending_before_release = !h.task.as_ref().unwrap().is_finished();
    let actual_pending_before_release = !actual_daemon_done.load(Ordering::SeqCst);
    drop(release);
    let mut task = h.task.take().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(15), &mut task).await;
    if result.is_err() {
        panic!(
            "undrained startup fixture retained at {}",
            retained.0.as_ref().unwrap().path().display()
        );
    }
    if matches!(&result, Ok(Ok(Ok(())))) {
        h._temp.disable_cleanup(false); // settled manually joined replacement's spare
    }
    let no_successful_start = observed_no_successful_start(&mut events);
    assert!(
        startup_polled
            && entered
            && actual_drain_seen
            && pending_before_release
            && actual_pending_before_release
            && actual_daemon_done.load(Ordering::SeqCst)
    );
    assert!(
        matches!(result, Ok(Ok(Ok(())))),
        "healthy actual startup injection settles: {result:?}"
    );
    assert!(no_successful_start);
    assert!(h
        .core
        .store
        .read(|s| s.injected_delivery_ids.contains(&delivery)));
    assert_eq!(h.fake.delivery_state(&delivery).unwrap().state, "acked");
    drop(h);
    retained
        .0
        .take()
        .unwrap()
        .close()
        .expect("settled original fixture home closes");
}

// Only a fully inspected queue ending in Empty proves absence. A lost or
// closed observation must fail this negative startup witness.
fn observed_no_successful_start(
    events: &mut tokio::sync::broadcast::Receiver<crate::relay::protocol::Event>,
) -> bool {
    loop {
        match events.try_recv() {
            Ok(event) if event.data["message"] == "Agent Relay core started." => return false,
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => return true,
            Err(
                tokio::sync::broadcast::error::TryRecvError::Lagged(_)
                | tokio::sync::broadcast::error::TryRecvError::Closed,
            ) => return false,
        }
    }
}
#[test]
fn absent_startup_requires_empty_not_lagged_or_present_event() {
    use crate::relay::protocol::{Event, Topic};
    let (tx, mut rx) = tokio::sync::broadcast::channel(2);
    assert!(observed_no_successful_start(&mut rx));
    let event = |seq, message: &str| Event {
        seq,
        topic: Topic::Activity,
        data: json!({"message":message}),
    };
    tx.send(event(1, "other event")).unwrap();
    assert!(observed_no_successful_start(&mut rx));
    tx.send(event(2, "Agent Relay core started.")).unwrap();
    assert!(!observed_no_successful_start(&mut rx));
    for seq in 3..7 {
        tx.send(event(seq, "nonstartup but lost observation"))
            .unwrap();
    }
    assert!(
        !observed_no_successful_start(&mut rx),
        "lagging is not proof of absence"
    );
    while rx.try_recv().is_ok() {}
    drop(tx);
    assert!(
        !observed_no_successful_start(&mut rx),
        "closed is not an Empty observation"
    );
}
