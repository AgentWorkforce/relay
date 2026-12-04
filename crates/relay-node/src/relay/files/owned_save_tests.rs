//! Actual timed attachment save: its await ends before its owned writer does.
use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
#[derive(Default)]
struct SaveGate {
    entered: AtomicBool,
    finished: AtomicBool,
    watchdog_exited: AtomicBool,
    released: Mutex<bool>,
    changed: std::sync::Condvar,
}
static HOLDS: Mutex<Vec<(PathBuf, Arc<SaveGate>)>> = Mutex::new(Vec::new());
struct SaveHold(PathBuf, Arc<SaveGate>);
impl Drop for SaveHold {
    fn drop(&mut self) {
        *self.1.released.lock().unwrap() = true;
        self.1.changed.notify_all();
        HOLDS
            .lock()
            .unwrap()
            .retain(|(p, g)| p != &self.0 || !Arc::ptr_eq(g, &self.1));
    }
}
pub(super) struct SaveFinished(Arc<SaveGate>);
impl Drop for SaveFinished {
    fn drop(&mut self) {
        self.0.finished.store(true, Ordering::SeqCst);
    }
}
pub(super) fn before_save(path: &Path) -> Option<SaveFinished> {
    let held = HOLDS
        .lock()
        .unwrap()
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, g)| g.clone());
    if let Some(gate) = held {
        let released = gate.released.lock().unwrap();
        gate.entered.store(true, Ordering::SeqCst);
        let waited = gate
            .changed
            .wait_timeout_while(released, Duration::from_secs(30), |r| !*r);
        let explicitly_released = waited
            .as_ref()
            .is_ok_and(|(released, timeout)| **released && !timeout.timed_out());
        if !explicitly_released {
            gate.watchdog_exited.store(true, Ordering::SeqCst);
        }
        drop(waited);
        Some(SaveFinished(gate))
    } else {
        None
    }
}
struct MemoryFile;
impl FileSource for MemoryFile {
    fn file<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<RemoteFile, String>> {
        Box::pin(async {
            Ok(RemoteFile {
                download_url: "https://never-called.fixture/bytes".into(),
                filename: Some("test.txt".into()),
                content_type: Some("text/plain".into()),
                size_bytes: Some(3),
                status: Some("complete".into()),
            })
        })
    }
    fn download<'a>(
        &'a self,
        _: &'a str,
        _: u64,
        _: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(async { Ok(b"abc".to_vec()) })
    }
}
struct Preserve(Option<tempfile::TempDir>);
impl Drop for Preserve {
    fn drop(&mut self) {
        if let Some(home) = self.0.take() {
            eprintln!(
                "retained attachment writer fixture: {}",
                home.keep().display()
            );
        }
    }
}
#[tokio::test]
async fn expired_attachment_await_keeps_real_store_writer_owned_until_bytes_are_saved() {
    use crate::relay::daemon::{Config, Core, InstanceLock, Plugins};
    use crate::relay::paths::CorePaths;
    for fetch in [false, true] {
        let mut home = Preserve(Some(tempfile::tempdir().unwrap()));
        let folder = home.0.as_ref().unwrap().path().to_path_buf();
        let config = Config {
            paths: CorePaths::for_socket(folder.join("core.sock")).unwrap(),
            home: folder.clone(),
            app_data_dir: folder.join("app-data"),
            env: Default::default(),
            version: "test".into(),
            host_name: "Fixture".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        };
        let (core, _signals) = Core::with_plugins(config, Plugins::default());
        let root = folder.join(ATTACHMENTS_DIR);
        let attachment: Attachment = Attachment::parse(
            &serde_json::json!({"file_id":"owned-timeout","filename":"test.txt","size_bytes":3}),
        )
        .unwrap();
        let path = attachment_path(&root, &attachment);
        let gate = Arc::new(SaveGate::default());
        HOLDS.lock().unwrap().push((path.clone(), gate.clone()));
        let release = SaveHold(path.clone(), gate.clone());
        let saving_core = core.clone();
        let saving_root = root.clone();
        // Freeze only this runtime's deadline before enqueue; a real-wall
        // watchdog below keeps startup bounded without expiring the budget.
        tokio::time::pause();
        let mut saving = tokio::spawn(async move {
            if fetch {
                fetch_by_id_owned(
                    &saving_core,
                    &MemoryFile,
                    &saving_root,
                    &attachment.file_id,
                    Duration::from_secs(1),
                )
                .await
                .map(|attachment| attachment.local.unwrap().unwrap())
            } else {
                let mut delivery = Delivery::default();
                delivery.attachments = vec![attachment];
                save_delivery_attachments_owned(
                    &saving_core,
                    &MemoryFile,
                    &saving_root,
                    &mut delivery,
                    Duration::from_secs(1),
                )
                .await;
                delivery.attachments.remove(0).local.unwrap()
            }
        });
        let entered =
            crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), async {
                while !gate.entered.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_ok();
        // Only AFTER the actual store writer is held do we expire its await.
        tokio::time::advance(Duration::from_secs(2)).await;
        let (timed_on_time, timed) = crate::relay::daemon::lifecycle_probe::joined_within(
            Duration::from_secs(5),
            &mut saving,
        )
        .await;
        let deadline_expired_while_held = entered
            && !*gate.released.lock().unwrap()
            && !gate.finished.load(Ordering::SeqCst)
            && !gate.watchdog_exited.load(Ordering::SeqCst);
        tokio::time::resume();
        let was_timeout =
            timed_on_time && matches!(&timed,Ok(Ok(Err(reason))) if reason=="timed out");
        let outer = InstanceLock::acquire(&core.config.paths).unwrap();
        let owner_core = core.clone();
        let saved_path = path.clone();
        let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
        let mut owner = tokio::spawn(async move {
            // Actual owned-writer wait+EXPLICIT outer lock, not full serve_with.
            let waiting = owner_core.blocking_writes_stopped();
            tokio::pin!(waiting);
            let first = futures_util::poll!(&mut waiting);
            let _ = observed_tx.send(first.is_pending());
            let healthy = match first {
                std::task::Poll::Ready(healthy) => healthy,
                std::task::Poll::Pending => waiting.await,
            };
            let written = std::fs::read(saved_path).ok().as_deref() == Some(b"abc".as_slice());
            drop(outer);
            (healthy, written)
        });
        let fence_observed_pending = matches!(
            crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), observed_rx)
                .await,
            Ok(Ok(true))
        );
        let waited = tokio::time::timeout(Duration::from_millis(50), &mut owner).await;
        let still_owned = fence_observed_pending
            && waited.is_err()
            && InstanceLock::acquire(&core.config.paths).is_err()
            && !path.exists();
        drop(release);
        let real_writer_finished = tokio::time::timeout(Duration::from_secs(5), async {
            while !gate.finished.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        // Even a regressed missing-owner implementation must finish its real
        // worker before this fixture asserts or permits directory cleanup.
        if timed.is_err() {
            let _ = tokio::time::timeout(Duration::from_secs(5), &mut saving).await;
        }
        let done = match waited {
            Ok(value) => Some(value),
            Err(_) => tokio::time::timeout(Duration::from_secs(5), &mut owner)
                .await
                .ok(),
        };
        assert!(
            !gate.watchdog_exited.load(Ordering::SeqCst),
            "actual save hold must be released explicitly before its watchdog"
        );
        assert!(entered && was_timeout && deadline_expired_while_held && still_owned && real_writer_finished,
            "fetch={fetch} entered={entered} timeout={was_timeout} held_at_timeout={deadline_expired_while_held} owned={still_owned} finished={real_writer_finished}");
        assert!(
            matches!(done, Some(Ok((true, true)))),
            "healthy writer settlement and real bytes must precede outer lock release: {done:?}"
        );
        assert!(InstanceLock::acquire(&core.config.paths).is_ok());
        let mut healthy = Delivery::default();
        healthy.attachments = vec![Attachment::parse(
            &serde_json::json!({"file_id":"owned-healthy","filename":"test.txt","size_bytes":3}),
        )
        .unwrap()];
        save_delivery_attachments_owned(
            &core,
            &MemoryFile,
            &root,
            &mut healthy,
            Duration::from_secs(5),
        )
        .await;
        assert!(healthy.attachments[0]
            .local
            .as_ref()
            .is_some_and(Result::is_ok));
        assert!(
            matches!(
                crate::relay::daemon::lifecycle_probe::within(
                    Duration::from_secs(5),
                    core.blocking_writes_stopped()
                )
                .await,
                Ok(true)
            ),
            "healthy actual writer must settle successfully within its watchdog"
        );
        let fetched = fetch_by_id_owned(
            &core,
            &MemoryFile,
            &root,
            "fetch-healthy",
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert!(fetched.local.as_ref().is_some_and(Result::is_ok));
        assert!(
            matches!(
                crate::relay::daemon::lifecycle_probe::within(
                    Duration::from_secs(5),
                    core.blocking_writes_stopped()
                )
                .await,
                Ok(true)
            ),
            "healthy actual writer must settle successfully within its watchdog"
        );
        drop(core);
        drop(home.0.take().unwrap());
    }
}
