//! Actual detached delivery-pump failure, plus matching-owner CAS control.
use super::*;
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
    let running = core.clone();
    let mut owner = tokio::spawn(async move {
        let result = running.deliveries_stopped().await;
        drop(outer);
        result
    });
    let early = tokio::time::timeout(Duration::from_millis(50), &mut owner).await;
    let retained = early.is_err()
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
    assert!(
        within(
            Duration::from_secs(5),
            crate::relay::daemon::run_with_manual_replies(core, bound, signals)
        )
        .await
        .unwrap()
        .is_err(),
        "retained failed-pump state cannot become healthy early return"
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
