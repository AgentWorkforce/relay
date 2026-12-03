//! Actual daemon settlement and pump lifetime controls.
use super::*;
use futures_util::FutureExt as _;
use std::sync::atomic::{AtomicBool, Ordering};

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

async fn drain_actual_pump(core: &Core) -> bool {
    // holding=false is earlier than the injection's Store/ack bookkeeping.
    tokio::time::timeout(Duration::from_secs(5), core.deliveries_stopped())
        .await
        .is_ok()
}

#[tokio::test]
async fn real_daemon_settlement_timeout_refuses_restart_until_held_pump_is_released() {
    let (mut h, exits) = actual_daemon_with_recorded_exit().await;
    // Keep the ORIGINAL backing directory outside a caught restart panic. The
    // replacement TempDir is unused; production paths continue to name original.
    let retained_home = std::mem::replace(&mut h._temp, tempfile::tempdir().unwrap());
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let old_core = h.core.clone();
    h.injector.hold.store(true, Ordering::SeqCst);
    let release = InjectionRelease(h.injector.clone());
    let (delivery, _) = h
        .fake
        .send_dm("alice", "codex-api", "hold actual settlement");
    h.core.request_drain("codex-api");
    let entered = wait_actual_injection(&h.injector).await;
    let edited = Arc::new(AtomicBool::new(false));
    let edit_witness = edited.clone();
    let settlement = daemon::settlement_probe::SettlementProbe::new(&old_core.store.path());
    old_core.request_shutdown();
    // Drive the shutdown prelude without consuming either virtual budget. The
    // probe is emitted only after constructing the real ten-second timeout.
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
    let shutdown_started = armed
        .map(|d| d - Duration::from_secs(10))
        .unwrap_or_else(tokio::time::Instant::now);
    // restart_after's independent fifteen-second guard starts below, after
    // observing the daemon timer. A harness timeout cannot masquerade as Err.
    let harness_started = tokio::time::Instant::now();
    let result = {
        let attempted = std::panic::AssertUnwindSafe(h.restart_after(move |_| {
            edit_witness.store(true, Ordering::SeqCst);
        }))
        .catch_unwind();
        tokio::pin!(attempted);
        let mut completed = None;
        // Poll the real restart after the daemon timer is known to exist.
        // Stop before the independent fifteen-second harness deadline.
        for _ in 0..14 {
            if let std::task::Poll::Ready(result) = futures_util::poll!(&mut attempted) {
                completed = Some(result);
                break;
            }
            tokio::task::yield_now().await;
            if paused {
                tokio::time::advance(Duration::from_secs(1)).await;
            } else {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        // The final advance can itself finish the runner. Observe that
        // completion without advancing into the harness's fifteen-second limit.
        if completed.is_none() {
            tokio::task::yield_now().await;
            if let std::task::Poll::Ready(result) = futures_util::poll!(&mut attempted) {
                completed = Some(result);
            }
        }
        completed
    };
    let shutdown_elapsed = shutdown_started.elapsed();
    let harness_elapsed = harness_started.elapsed();
    if paused {
        tokio::time::resume();
    }
    let held_at_result = h.injector.holding.load(Ordering::SeqCst);
    let old_exit = exits.lock().unwrap().first().cloned();
    let edited_before_release = edited.load(Ordering::SeqCst);
    // No assertion can strand the held blocking operation. Keep FakeRelaycast
    // alive until its post-injection ack and Store bookkeeping have drained.
    drop(release);
    let drained = drain_actual_pump(&old_core).await;
    // If a regressed restart incorrectly started another daemon, stop it too.
    h.core.request_shutdown();
    let replacement_exit = match h.task.take() {
        Some(task) => Some(tokio::time::timeout(Duration::from_secs(15), task).await),
        None => None,
    };
    // A bounded driver failure may have dropped the old JoinHandle. Require
    // its independently recorded real runner completion too before deleting.
    let old_runner_finished = tokio::time::timeout(Duration::from_secs(5), async {
        while exits.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok();
    let replacement_settled = replacement_exit
        .as_ref()
        .is_none_or(|r| matches!(r, Ok(Ok(Ok(())))));
    if !drained || !old_runner_finished || !replacement_settled {
        let preserved = retained_home.keep();
        panic!(
            "old/replacement work did not settle; retained fixture state at {}",
            preserved.display()
        );
    }
    assert!(
        result.is_some(),
        "bounded clock driver exhausted fourteen seconds before observing restart completion"
    );
    assert!(entered, "actual delivery pump reached blocking injector");
    assert!(
        armed.is_some(),
        "observed actual daemon settlement deadline while work was held"
    );
    assert!(
        harness_elapsed < Duration::from_secs(15),
        "independent harness deadline was not consumed: {harness_elapsed:?}"
    );
    assert!(
        held_at_result,
        "deadline outcome was observed BEFORE releasing real work"
    );
    assert!(
        shutdown_elapsed >= Duration::from_secs(10) && shutdown_elapsed < Duration::from_secs(15),
        "actual daemon drain deadline precedes the harness timeout: {shutdown_elapsed:?}"
    );
    assert!(
        matches!(old_exit, Some(Err(ref e)) if e.contains("background work did not settle")),
        "actual daemon must report settlement failure, not just harness timeout: {old_exit:?}"
    );
    assert!(
        matches!(result, Some(Err(_))),
        "harness must reject the actual daemon failure"
    );
    assert!(
        !edited_before_release && !edited.load(Ordering::SeqCst),
        "failed settlement never reaches edit closure"
    );
    assert!(
        replacement_exit.is_none(),
        "failure must not start a replacement daemon"
    );
    assert_eq!(
        h.fake.delivery_state(&delivery).unwrap().state,
        "acked",
        "release drains actual injection bookkeeping"
    );
    assert!(old_core
        .store
        .read(|s| s.injected_delivery_ids.contains(&delivery)));
    drop(h);
    drop(retained_home);
}

#[tokio::test]
async fn real_daemon_healthy_settlement_drains_held_pump_before_restart_edit() {
    let (mut h, exits) = actual_daemon_with_recorded_exit().await;
    let retained_home = std::mem::replace(&mut h._temp, tempfile::tempdir().unwrap());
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
    let edit_saw_completed = Arc::new(AtomicBool::new(false));
    let edit_witness = edit_saw_completed.clone();
    let edit_saw_ack = Arc::new(AtomicBool::new(false));
    let ack_witness = edit_saw_ack.clone();
    let observe_ack = h.fake.delivery_state_observer(&delivery);
    let edit_core = old_core.clone();
    let expected_delivery = delivery.clone();
    let (restarted, saw_pending_drain, held_at_drain, unedited_at_drain, runner_waiting_at_drain) = {
        let attempted = std::panic::AssertUnwindSafe(h.restart_after(move |_| {
            edit_witness.store(
                edit_core
                    .store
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
        let unedited =
            !edit_saw_completed.load(Ordering::SeqCst) && !edit_saw_ack.load(Ordering::SeqCst);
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
        Some(task) => Some(tokio::time::timeout(Duration::from_secs(15), task).await),
        None => None,
    };
    let replacement_settled = stopped
        .as_ref()
        .is_some_and(|r| matches!(r, Ok(Ok(Ok(())))));
    if !drained || !replacement_settled {
        let preserved = retained_home.keep();
        panic!(
            "healthy/replacement work did not settle; retained fixture state at {}",
            preserved.display()
        );
    }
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
    drop(retained_home);
}
