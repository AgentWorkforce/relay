//! Actual detached delivery-pump failure, plus matching-owner CAS control.
use super::*;
use crate::relay::daemon::lifecycle_probe::joined_within;
use crate::relay::daemon::lifecycle_probe::{core as fixture_core, within};
use crate::relay::daemon::{BoundSocket, InstanceLock, Plugins};
use crate::relay::harness::HarnessId;
use crate::relay::spawn::launch::{
    Launch, LaunchError, Launched, SpawnedProcess, Spawner, Started,
};
use crate::relay::store::{Registration, Target};
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Condvar, Mutex,
};

#[derive(Default)]
struct NativeGate {
    entered: AtomicBool,
    released: Mutex<bool>,
    changed: Condvar,
    finished: AtomicBool,
}
impl NativeGate {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }
}
struct Release(Arc<NativeGate>);
impl Drop for Release {
    fn drop(&mut self) {
        self.0.release();
    }
}
struct CallbackSpawner {
    panicked: AtomicBool,
    healthy: Arc<NativeGate>,
}
impl Spawner for CallbackSpawner {
    fn available(&self) -> Vec<HarnessId> {
        vec![]
    }
    fn launch(&self, _: &Launch, _: Started) -> Result<Launched, LaunchError> {
        Err(LaunchError::Failed("fixture never launches".into()))
    }
    fn alive(&self, _: &Target, _: Option<&SpawnedProcess>) -> bool {
        true
    }
    fn stop(&self, _: &Target, _: Option<&SpawnedProcess>) {}
    fn native_input(&self, target: &Target) -> bool {
        if target.id == "panic-session" {
            self.panicked.store(true, Ordering::Release);
            panic!("test-only actual native_input panic");
        }
        if target.id == "healthy-session" {
            let released = self.healthy.released.lock().unwrap();
            self.healthy.entered.store(true, Ordering::Release);
            let (released, _) = self
                .healthy
                .changed
                .wait_timeout_while(released, Duration::from_secs(30), |done| !*done)
                .unwrap();
            let explicitly_released = *released;
            drop(released);
            assert!(explicitly_released, "native callback safety bound expired");
            self.healthy.finished.store(true, Ordering::Release);
        }
        false // No native input/network/real process is performed by this fixture.
    }
}
fn add(core: &Core, name: &str, target: &str) {
    let r:Registration=serde_json::from_value(json!({"name":name,"agentID":format!("agent-{name}"),"target":{"kind":"codex","id":target},"title":"fixture","baseURL":"http://127.0.0.1:9","registeredAt":"2026-12-01T00:00:00Z","spawn":{"nodeID":"fixture-node","nodeName":"fixture","invocationID":format!("inv-{name}"),"harness":"codex","requester":{"name":"parent","agentID":"parent-id"}}})).unwrap();
    core.store
        .update_current(|s| {
            s.add(r, Secret::new("test-only-token"));
        })
        .unwrap();
}
fn message(id: &str) -> Delivery {
    Delivery {
        id: id.into(),
        message_id: format!("msg-{id}"),
        status: "delivered".into(),
        reason: Some("dm".into()),
        sender: Some("parent".into()),
        sender_id: Some("parent-id".into()),
        text: Some("regular requester input".into()),
        ..Delivery::default()
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_native_input_panic_clears_only_dead_pump_and_waits_for_healthy_admitted_pump() {
    let home = crate::relay::daemon::watcher_write_probe::RetainedHome::new();
    let gate = Arc::new(NativeGate::default());
    let release = Release(gate.clone());
    let spawner = Arc::new(CallbackSpawner {
        panicked: AtomicBool::new(false),
        healthy: gate.clone(),
    });
    let (core, signals) = fixture_core(
        home.path(),
        Plugins {
            spawner: spawner.clone(),
            ..Plugins::default()
        },
    );
    add(&core, "panic-agent", "panic-session");
    add(&core, "healthy-agent", "healthy-session");
    core.enqueue("panic-agent", Some(message("panic-delivery")));
    core.enqueue("healthy-agent", Some(message("healthy-delivery")));
    let started = within(Duration::from_secs(5), async {
        while !spawner.panicked.load(Ordering::Acquire) || !gate.entered.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let dead_cleared = within(Duration::from_secs(5), async {
        loop {
            let removed = {
                let state = core.delivery.lock().unwrap();
                state.pump_failed && !state.lines.contains_key("panic-agent")
            };
            if removed {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let outer = InstanceLock::acquire(&core.config.paths).unwrap();
    core.request_shutdown();
    let drain = crate::relay::delivery::drain_probe::DeliveryDrainProbe::new(&core.store.path());
    let running = core.clone();
    let mut owner = tokio::spawn(async move {
        let result = running.deliveries_stopped().await;
        drop(outer);
        result
    });
    let actually_pending = within(Duration::from_secs(5), async {
        while !drain.observed_pending() {
            if owner.is_finished() {
                return false;
            }
            tokio::task::yield_now().await;
        }
        true
    })
    .await
    .unwrap_or(false);
    let early = tokio::time::timeout(Duration::from_millis(50), &mut owner).await;
    let retained = actually_pending
        && early.is_err()
        && InstanceLock::acquire(&core.config.paths).is_err()
        && !gate.finished.load(Ordering::Acquire);
    drop(release);
    let result = match early {
        Ok(value) => Some(value),
        Err(_) => within(Duration::from_secs(5), &mut owner).await.ok(),
    };
    assert!(started && dead_cleared && retained);
    assert!(matches!(result, Some(Ok(false))));
    assert!(gate.finished.load(Ordering::Acquire));
    assert!(InstanceLock::acquire(&core.config.paths).is_ok());
    assert!(
        !within(Duration::from_secs(5), core.deliveries_stopped())
            .await
            .unwrap(),
        "failed pump stays failed on repeated settlement"
    );
    assert!(
        !core.store.read(|s| s
            .injected_delivery_ids
            .contains(&"panic-delivery".to_string())),
        "no fabricated injection/ack verdict after callback panic"
    );
    let bound = BoundSocket::bind(&core.config.paths).unwrap();
    let runner = within(
        Duration::from_secs(5),
        crate::relay::daemon::run_with_manual_replies(core, bound, signals),
    )
    .await;
    assert!(
        matches!(runner, Ok(Err(ref error))
        if error.to_string() == "background work did not settle; daemon state cannot be reused safely"),
        "retained failed pump must reach the runner's exact settlement refusal: {runner:?}"
    );
    home.finish();
}
#[tokio::test]
async fn old_completed_pump_owner_cannot_remove_a_new_same_name_line() {
    let home = crate::relay::daemon::watcher_write_probe::RetainedHome::new();
    let (core, _) = fixture_core(home.path(), Plugins::default());
    let old = Arc::new(());
    let newer = Arc::new(());
    core.delivery.lock().unwrap().lines.insert(
        "same".into(),
        Line {
            owner: Some(newer.clone()),
            running: true,
            ..Line::default()
        },
    );
    drop(PumpOwner {
        core: core.clone(),
        name: "same".into(),
        identity: old,
        completed: true,
    });
    {
        let state = core.delivery.lock().unwrap();
        assert!(!state.pump_failed);
        assert!(Arc::ptr_eq(
            state.lines["same"].owner.as_ref().unwrap(),
            &newer
        ));
    }
    // The exact current owner cleans its own unfinished line and reports failure.
    drop(PumpOwner {
        core: core.clone(),
        name: "same".into(),
        identity: newer,
        completed: false,
    });
    assert!(!within(Duration::from_secs(5), core.deliveries_stopped())
        .await
        .unwrap());
    home.finish();
}

// Actual loopback push protocol fixture; no live Relaycast or installed core.
#[path = "../../../tests/support/fake_relaycast.rs"]
mod early_stop_relaycast;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn early_stopped_runner_closes_actual_push_before_draining_healthy_effects_and_retains_failure(
) {
    use crate::relay::push::{PushSignal, PushState, PushTarget};
    use early_stop_relaycast::{Behaviour, FakeRelaycast};
    #[cfg(unix)]
    fn lock_entry_identity(path: &std::path::Path) -> Result<(u64, u64), std::io::ErrorKind> {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(path)
            .map(|metadata| (metadata.dev(), metadata.ino()))
            .map_err(|error| error.kind())
    }
    // Both results retain actual callback/write ownership. A later writer
    // panic remains Err, even though every effect really completed first.
    for (writer_panics, native_first) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let fake = FakeRelaycast::start(Behaviour::default()).await;
        let home = crate::relay::daemon::watcher_write_probe::RetainedHome::new();
        let native = Arc::new(NativeGate::default());
        let native_release = Release(native.clone());
        let writer_gate = Arc::new(NativeGate::default());
        let writer_release = Release(writer_gate.clone());
        let spawner = Arc::new(CallbackSpawner {
            panicked: AtomicBool::new(false),
            healthy: native.clone(),
        });
        let (core, mut signals) = fixture_core(
            home.path(),
            Plugins {
                spawner,
                ..Plugins::default()
            },
        );
        let token = Secret::new("at_live_alice");
        core.sync_push(vec![PushTarget {
            agent: "alice".into(),
            base_url: fake.base_url.clone(),
            workspace: crate::relay::backoff::WorkspaceScope::credential(
                &fake.base_url,
                &token,
                "test workspace",
            ),
            token,
            machine_address: None,
        }])
        .await;
        let live = within(Duration::from_secs(5), async {
            while let Some(signal) = signals.recv().await {
                if matches!(
                    signal,
                    PushSignal::State {
                        state: PushState::Live,
                        ..
                    }
                ) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        // The actual live push socket and an independently admitted healthy
        // delivery are deliberately distinct witnesses. PushChannel emits
        // wakes; it does not itself own the Core delivery line.
        add(&core, "healthy-agent", "healthy-session");
        core.enqueue(
            "healthy-agent",
            Some(message("early-stop-healthy-delivery")),
        );
        let marker = home.path().join("early-stop-actual-owned-write");
        let write_path = marker.clone();
        let waiting = writer_gate.clone();
        drop(core.spawn_blocking_write(move || {
            let released = waiting.released.lock().unwrap();
            waiting.entered.store(true, Ordering::Release);
            let (released, _) = waiting
                .changed
                .wait_timeout_while(released, Duration::from_secs(30), |done| !*done)
                .unwrap();
            let explicitly_released = *released;
            drop(released);
            assert!(
                explicitly_released,
                "early-stop owned writer safety expired before explicit release"
            );
            std::fs::write(write_path, b"actually completed before owner exit").unwrap();
            waiting.finished.store(true, Ordering::Release);
            if writer_panics {
                panic!("test-only completed early-stop writer panic");
            }
        }));
        let entered = within(Duration::from_secs(5), async {
            while !native.entered.load(Ordering::Acquire)
                || !writer_gate.entered.load(Ordering::Acquire)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let outer = InstanceLock::acquire(&core.config.paths).unwrap();
        #[cfg(unix)]
        let lock_entry_before = lock_entry_identity(&core.config.paths.lock);
        let outer_dropped = Arc::new(AtomicBool::new(false));
        let observe_drop = outer_dropped.clone();
        let bound = BoundSocket::bind(&core.config.paths).unwrap();
        let socket = core.config.paths.socket.clone();
        #[cfg(windows)]
        let socket_was_live = match within(
            Duration::from_secs(5),
            crate::relay::transport::CoreStream::connect(&socket),
        )
        .await
        {
            Ok(Ok(probe)) => {
                drop(probe);
                true
            }
            _ => false,
        };
        core.request_shutdown();
        let actual_exit = Arc::new(AtomicBool::new(false));
        let exit = actual_exit.clone();
        let running = core.clone();
        let native_at_exit = native.clone();
        let writer_at_exit = writer_gate.clone();
        let marker_at_exit = marker.clone();
        let mut owner = tokio::spawn(async move {
            // Explicit real-runner + outer InstanceLock composition, not the
            // literal serve_with command/runtime.shutdown_timeout wrapper.
            let result =
                crate::relay::daemon::run_with_manual_replies(running, bound, signals).await;
            exit.store(
                native_at_exit.finished.load(Ordering::Acquire)
                    && writer_at_exit.finished.load(Ordering::Acquire)
                    && std::fs::read(marker_at_exit).ok().as_deref()
                        == Some(b"actually completed before owner exit".as_slice())
                    && result.is_ok() == !writer_panics,
                Ordering::Release,
            );
            drop(outer);
            observe_drop.store(true, Ordering::Release);
            result
        });
        // Old ordering waits on this live delivery BEFORE closing the actual
        // push socket, so it deterministically misses this pre-release witness.
        let push_closed_while_held = within(Duration::from_secs(3), async {
            while fake.client_closes() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let held = !owner.is_finished()
            && InstanceLock::acquire(&core.config.paths).is_err()
            && !native.finished.load(Ordering::Acquire)
            && !writer_gate.finished.load(Ordering::Acquire)
            && !marker.exists();
        // Independently finish one effect while the other is still held.
        // Both release orders distinguish a missing pump fence from a missing
        // writer fence. Always release both before reporting an assertion.
        if native_first {
            native.release();
        } else {
            writer_gate.release();
        }
        let first_finished = within(Duration::from_secs(5), async {
            while !(if native_first {
                native.finished.load(Ordering::Acquire)
            } else {
                writer_gate.finished.load(Ordering::Acquire)
            }) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let first_owner_settled = if native_first {
            matches!(
                within(Duration::from_secs(5), core.deliveries_stopped()).await,
                Ok(true)
            )
        } else {
            matches!(within(Duration::from_secs(5), core.blocking_writes_stopped()).await, Ok(healthy) if healthy == !writer_panics)
        };
        let (premature_on_time, premature) =
            joined_within(Duration::from_millis(100), &mut owner).await;
        let separately_held = first_finished
            && first_owner_settled
            && premature.is_err()
            && InstanceLock::acquire(&core.config.paths).is_err()
            && !(if native_first {
                writer_gate.finished.load(Ordering::Acquire)
            } else {
                native.finished.load(Ordering::Acquire)
            });
        drop(native_release);
        drop(writer_release);
        let (joined_on_time, result) = match premature {
            Ok(result) => (premature_on_time, Ok(result)),
            Err(_) => joined_within(Duration::from_secs(10), &mut owner).await,
        };
        assert!(
            separately_held,
            "each live effect retains the actual runner/instance lock, native_first={native_first}"
        );
        let actual_finished =
            native.finished.load(Ordering::Acquire) && writer_gate.finished.load(Ordering::Acquire);
        // Only this FIRST real admission decides the existing lock oracle.
        // Diagnostics below must never turn a later acquisition into success.
        let lock_attempt = InstanceLock::acquire(&core.config.paths);
        let lock_available = lock_attempt.is_ok();
        let first_lock_refused = lock_attempt.as_ref().err().is_some_and(|error| {
            error
                .downcast_ref::<crate::relay::daemon::SafeError>()
                .is_some_and(|error| {
                    error.0 == "Agent Relay core is already running for this socket."
                })
        });
        let first_lock_io = lock_attempt.as_ref().err().and_then(|error| {
            error.chain().find_map(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .map(|error| (error.kind(), error.raw_os_error()))
            })
        });
        drop(lock_attempt); // release any successfully admitted diagnostic owner
        let outer_drop_observed = outer_dropped.load(Ordering::Acquire);
        #[cfg(unix)]
        let lock_entry_diagnostic = {
            let after = lock_entry_identity(&core.config.paths.lock);
            (
                lock_entry_before
                    .as_ref()
                    .ok()
                    .zip(after.as_ref().ok())
                    .map(|(before, after)| before == after),
                lock_entry_before.err(),
                after.err(),
            )
        };
        #[cfg(not(unix))]
        let lock_entry_diagnostic = "physical entry identity not observed on this platform";
        let failed_lock_probe = if lock_available {
            None
        } else {
            // Reopen only this fixture's existing lock path, without create
            // or truncation. Its outcome is diagnostic and cannot rescue the
            // first InstanceLock refusal or affect the assertion below.
            Some(
                match std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&core.config.paths.lock)
                {
                    Ok(file) => match fs2::FileExt::try_lock_exclusive(&file) {
                        Ok(()) => ("acquired", None, None),
                        Err(error) => ("lock-refused", Some(error.kind()), error.raw_os_error()),
                    },
                    Err(error) => ("open-refused", Some(error.kind()), error.raw_os_error()),
                },
            )
        };
        assert!(live&&entered&&push_closed_while_held&&held,
            "live={live} entered={entered} push_closed_while_held={push_closed_while_held} held={held}");
        let expected_health = if writer_panics {
            matches!(&result, Ok(Ok(Err(error))) if error.to_string() == "background work did not settle; daemon state cannot be reused safely")
        } else {
            matches!(&result, Ok(Ok(Ok(()))))
        };
        assert!(
            joined_on_time && expected_health,
            "actual early-stop health: {result:?}"
        );
        let exit_observed = actual_exit.load(Ordering::Acquire);
        #[cfg(unix)]
        let socket_gone = !socket.exists();
        #[cfg(windows)]
        let socket_gone = socket_was_live
            && matches!(
                within(
                    Duration::from_secs(5),
                    crate::relay::transport::CoreStream::connect(&socket)
                )
                .await,
                Ok(Err(_))
            );
        assert!(actual_finished && exit_observed && outer_drop_observed && lock_available && socket_gone,
            "native_first={native_first} writer_panics={writer_panics} actual_finished={actual_finished} exit_observed={exit_observed} outer_drop_observed={outer_drop_observed} lock_available={lock_available} socket_gone={socket_gone} first_lock_refused={first_lock_refused} first_lock_io={first_lock_io:?} lock_entry={lock_entry_diagnostic:?} failed_lock_probe={failed_lock_probe:?}");
        assert_eq!(
            within(Duration::from_secs(5), core.blocking_writes_stopped())
                .await
                .unwrap(),
            !writer_panics,
            "quiescing push must not erase a failed actual writer"
        );
        assert!(fake.client_closes() >= 1);
        home.finish();
    }
}

#[tokio::test]
async fn n46_terminal_cleanup_transfers_its_writer_permit_before_spawning() {
    let home = tempfile::tempdir().unwrap();
    let (core, _signals) = fixture_core(home.path(), Plugins::default());
    let registration: Registration = serde_json::from_value(json!({
        "name":"unregistered-terminal", "agentID":"terminal-id",
        "target":{"kind":"codex","id":"terminal-session"}, "title":"fixture",
        "baseURL":"http://127.0.0.1:9", "registeredAt":"2026-12-01T00:00:00Z"
    }))
    .unwrap();
    clean_terminal(&core, &registration, None);
    let empty_ready = {
        let empty = core.blocking_writes_stopped();
        tokio::pin!(empty);
        matches!(
            futures_util::poll!(&mut empty),
            std::task::Poll::Ready(true)
        )
    };
    clean_terminal(
        &core,
        &registration,
        Some(("subscription".into(), "slack".into(), "channel".into())),
    );
    let (owned_before_poll, settled) = {
        let drain = core.blocking_writes_stopped();
        tokio::pin!(drain);
        match futures_util::poll!(&mut drain) {
            std::task::Poll::Pending => {
                (true, within(Duration::from_secs(5), &mut drain).await.ok())
            }
            std::task::Poll::Ready(result) => (false, Some(result)),
        }
    };
    core.request_shutdown();
    assert!(
        empty_ready,
        "no unrelated daemon or writer makes this fence pending"
    );
    assert!(
        owned_before_poll,
        "terminal cleanup acquires its actual writer before the detached future's first poll"
    );
    assert_eq!(
        settled,
        Some(true),
        "the real no-registration cleanup settles its owned writer"
    );
    // This exercises admission/settlement only. No registered subscription or
    // remote DELETE exists in this fixture.
}
