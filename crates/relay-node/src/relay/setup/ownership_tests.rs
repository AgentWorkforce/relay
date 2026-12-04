//! Actual setup writes + Core-owned async task fence, explicit OUTER InstanceLock.
//! This is not a full serve_with/process-exit integration claim.
use super::*;
use crate::relay::contract::{Availability, Method, MethodSpec, NoParams};
use crate::relay::daemon::{CallContext, Config, InstanceLock, MethodExtension, Plugins};
use crate::relay::paths::CorePaths;
use crate::relay::workspace::{Secret, Workspace};
use futures_util::future::BoxFuture;
use std::time::Duration;

#[derive(Default)]
struct Gate {
    entered: AtomicBool,
    released: Mutex<bool>,
    changed: std::sync::Condvar,
}
impl Gate {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.changed.notify_all();
    }
    fn wait(&self) {
        self.entered.store(true, Ordering::SeqCst);
        let held = self.released.lock().unwrap();
        let (held, _) = self
            .changed
            .wait_timeout_while(held, Duration::from_secs(5), |v| !*v)
            .unwrap();
        let released = *held;
        drop(held);
        assert!(released, "fixture safety expired without explicit release");
    }
}
struct Release {
    direct: Arc<Gate>,
    uploader: Arc<Uploader>,
}
impl Drop for Release {
    fn drop(&mut self) {
        self.direct.release();
        self.uploader.release.notify_one();
    }
}
struct Direct {
    gate: Option<Arc<Gate>>,
    marker: std::path::PathBuf,
}
impl DirectDelivery for Direct {
    fn delivers_directly(&self) -> bool {
        self.marker.exists()
    }
    fn managed_value(&self) -> Option<String> {
        None
    }
    fn user_choice(&self) -> Option<String> {
        None
    }
    fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
        if let Some(g) = &self.gate {
            g.wait();
        }
        std::fs::write(&self.marker, b"actual defaults write").map_err(|e| e.to_string())
    }
}
struct UploaderStatus;
impl Method for UploaderStatus {
    const NAME: &'static str = "uploader.status";
    type Params = NoParams;
    type Result = Value;
}
struct Uploader {
    entered: AtomicBool,
    release: tokio::sync::Notify,
}
impl MethodExtension for Uploader {
    fn specs(&self) -> Vec<MethodSpec> {
        vec![MethodSpec::of::<UploaderStatus>(Availability::Always)]
    }
    fn call<'a>(
        &'a self,
        _: &'a Arc<Core>,
        _: &'a CallContext,
        method: &'a str,
        _: Value,
    ) -> BoxFuture<'a, Option<Result<Value, RpcError>>> {
        Box::pin(async move {
            if method != UploaderStatus::NAME {
                return None;
            }
            self.entered.store(true, Ordering::SeqCst);
            self.release.notified().await;
            Some(Ok(json!({"sharing_mode":"selected"})))
        })
    }
}
fn core(home: &std::path::Path, plugins: Plugins) -> Arc<Core> {
    Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app-data"),
            env: Default::default(),
            version: "test".into(),
            host_name: "Fixture".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        },
        plugins,
    )
    .0
}
async fn until(mut f: impl FnMut() -> bool) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .is_ok()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_defaults_and_nested_bootstrap_keep_outer_lock_until_actual_writes_finish() {
    for nested in [false, true] {
        let mut home = Some(tempfile::tempdir().unwrap());
        let gate = Arc::new(Gate::default());
        let uploader = Arc::new(Uploader {
            entered: AtomicBool::new(false),
            release: tokio::sync::Notify::new(),
        });
        // Declared after the private home; an unexpected unwind releases
        // BOTH actual write-capable phases before the fixture owners drop.
        let release = Release {
            direct: gate.clone(),
            uploader: uploader.clone(),
        };
        let core = core(
            home.as_ref().unwrap().path(),
            Plugins {
                extensions: vec![uploader.clone()],
                ..Default::default()
            },
        );
        if nested {
            *core.workspace.lock().unwrap() = Some(Workspace {
                base_url: "http://127.0.0.1:9".into(),
                key: Secret::new("rk_fixture"),
                workspace_id: None,
                source: crate::relay::workspace::WorkspaceSource::Cloud,
                control_url: None,
                gate_url: None,
            });
        }
        let marker = home.as_ref().unwrap().path().join("actual-direct-default");
        let setup = Arc::new(Setup::new(
            core.clone(),
            Arc::new(Direct {
                gate: (!nested).then(|| gate.clone()),
                marker: marker.clone(),
            }),
        ));
        let writing = setup.clone();
        let mut outer = core.spawn_owned_write(async move {
            writing.apply_defaults().await;
        });
        // Record setup failures without an assertion while real work is held.
        let mut outer_finished = false;
        let mut outer_healthy = false;
        let outer_completed_before_nested = if nested {
            match tokio::time::timeout(Duration::from_secs(5), &mut outer).await {
                Ok(result) => {
                    outer_finished = true;
                    outer_healthy = result.is_ok();
                    outer_healthy
                }
                Err(_) => false,
            }
        } else {
            true
        };
        let entered = if nested {
            until(|| uploader.entered.load(Ordering::SeqCst)).await
        } else {
            until(|| gate.entered.load(Ordering::SeqCst)).await
        };
        let initially_unapplied = !nested
            || !core
                .store
                .read(|s| s.agent_led_defaults_applied == Some(true));
        core.request_shutdown();
        let instance = InstanceLock::acquire(&core.config.paths);
        let acquired = instance.is_ok();
        let instance = instance.ok();
        let owned = core.clone();
        let owned_marker = marker.clone();
        let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
        let mut owner = tokio::spawn(async move {
            let waiting = owned.blocking_writes_stopped();
            tokio::pin!(waiting);
            let first = futures_util::poll!(&mut waiting);
            let read_before_unlock = || {
                // Raw reads cannot wait behind the actual writer. In the
                // Ready branch, observe BEFORE the parent is told to release.
                let marker = std::fs::read(&owned_marker).ok().as_deref()
                    == Some(b"actual defaults write".as_slice());
                let bootstrap = !nested
                    || std::fs::read(owned.store.path())
                        .ok()
                        .and_then(|bytes| {
                            serde_json::from_slice::<crate::relay::store::Store>(&bytes).ok()
                        })
                        .is_some_and(|store| store.agent_led_defaults_applied == Some(true));
                (marker, bootstrap)
            };
            let (health, marker_before_unlock, bootstrap_before_unlock) = match first {
                std::task::Poll::Ready(health) => {
                    let (marker, bootstrap) = read_before_unlock();
                    let _ = observed_tx.send(false);
                    (health, marker, bootstrap)
                }
                std::task::Poll::Pending => {
                    let _ = observed_tx.send(true);
                    let health = waiting.await;
                    let (marker, bootstrap) = read_before_unlock();
                    (health, marker, bootstrap)
                }
            };
            drop(instance);
            (health, marker_before_unlock, bootstrap_before_unlock)
        });
        let fence_observed_pending = matches!(
            crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), observed_rx)
                .await,
            Ok(Ok(true))
        );
        let first = tokio::time::timeout(Duration::from_millis(50), &mut owner).await;
        let pending = fence_observed_pending && first.is_err();
        let lock_held = InstanceLock::acquire(&core.config.paths).is_err();
        // Always release both actual futures, then drain all owners BEFORE
        // asserting a stage, pending boundary, health, write or lock result.
        drop(release);
        if !outer_finished {
            if let Ok(result) = tokio::time::timeout(Duration::from_secs(5), &mut outer).await {
                outer_finished = true;
                outer_healthy = result.is_ok();
            }
        }
        let owner_result = match first {
            Ok(result) => Some(result),
            Err(_) => tokio::time::timeout(Duration::from_secs(5), &mut owner)
                .await
                .ok(),
        };
        let final_writers =
            tokio::time::timeout(Duration::from_secs(5), core.blocking_writes_stopped()).await;
        if !outer_finished || owner_result.is_none() || final_writers.is_err() {
            let retained = home.take().unwrap().keep();
            panic!(
                "released setup writers did not settle; retained home {}",
                retained.display()
            );
        }
        assert!(
            entered && outer_completed_before_nested && initially_unapplied,
            "nested={nested} actual setup stage"
        );
        assert!(
            pending && acquired && lock_held,
            "nested={nested} owner fenced actual work"
        );
        assert!(
            outer_healthy
                && matches!(owner_result, Some(Ok((true, true, true))))
                && matches!(final_writers, Ok(true))
                && marker.exists()
        );
        if nested {
            assert!(
                core.store
                    .read(|s| s.agent_led_defaults_applied == Some(true)),
                "actual nested complete_bootstrap write"
            );
        }
        assert!(InstanceLock::acquire(&core.config.paths).is_ok());
    }
}
#[tokio::test]
async fn dropped_async_setup_awaiter_keeps_writer_panic_health_sticky() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path(), Plugins::default());
    let (start, entered) = tokio::sync::oneshot::channel();
    let task = core.spawn_owned_write(async move {
        let _ = start.send(());
        panic!("fixed owned async setup panic");
    });
    drop(task);
    let entered =
        crate::relay::daemon::lifecycle_probe::within(std::time::Duration::from_secs(2), entered)
            .await;
    let first = crate::relay::daemon::lifecycle_probe::within(
        std::time::Duration::from_secs(2),
        core.blocking_writes_stopped(),
    )
    .await;
    let repeated = crate::relay::daemon::lifecycle_probe::within(
        std::time::Duration::from_secs(2),
        core.blocking_writes_stopped(),
    )
    .await;
    if entered.is_err() || first.is_err() || repeated.is_err() {
        // An ownership regression must not drop backing while work is unknown.
        let _ = home.keep();
    }
    assert!(
        matches!(entered, Ok(Ok(()))),
        "actual setup panic task started within budget"
    );
    assert!(
        matches!(first, Ok(false)),
        "first real writer fence is timely and failed"
    );
    assert!(
        matches!(repeated, Ok(false)),
        "repeated timely observation retains failure"
    );
}
