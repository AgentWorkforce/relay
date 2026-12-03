//! Ownership of tracked blocking writers after their awaiting request ends.
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Tracker {
    active: AtomicUsize,
    // Sticky for this Core: a dropped await must not erase a writer panic.
    failed: AtomicBool,
    changed: Notify,
}
pub(super) struct Permit(Arc<Tracker>);
impl Tracker {
    pub(super) fn start(self: &Arc<Self>) -> Permit {
        self.active.fetch_add(1, Ordering::AcqRel);
        Permit(self.clone())
    }
    // Caller first stops/drains admitted producers. Pending permits include
    // queued closures, running closures and closures with a dropped await.
    pub(super) async fn stopped(&self) -> bool {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active.load(Ordering::Acquire) == 0 {
                return !self.failed.load(Ordering::Acquire);
            }
            notified.await;
        }
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.failed.store(true, Ordering::Release);
        }
        if self.0.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.changed.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::daemon::{Config, Core, InstanceLock, Plugins};
    use crate::relay::paths::CorePaths;
    use std::time::Duration;
    #[test]
    fn a_queued_real_blocking_write_is_owned_before_the_pool_starts_it() {
        let home = tempfile::tempdir().unwrap();
        let marker = home.path().join("queued-write");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let config = Config {
            paths: CorePaths::for_socket(home.path().join("core.sock")).unwrap(),
            home: home.path().into(),
            app_data_dir: home.path().join("app-data"),
            env: Default::default(),
            version: "test".into(),
            host_name: "Fixture".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        };
        let (core, _signals) = Core::with_plugins(config, Plugins::default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        struct Release(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for Release {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let release = Release(Some(release_tx));
        let blocker = runtime.spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (wrote_tx, wrote_rx) = std::sync::mpsc::channel();
        let write_path = marker.clone();
        {
            let _entered = runtime.enter();
            let queued = core.spawn_blocking_write(move || {
                let result = std::fs::write(&write_path, b"queued-real-write");
                let _ = wrote_tx.send(result.is_ok());
            });
            drop(queued); // dropping the actual Core helper's awaiting handle
        }
        let outer = InstanceLock::acquire(&core.config.paths).unwrap();
        let owner_core = core.clone();
        let check_path = marker.clone();
        let mut owner = runtime.spawn(async move {
            owner_core.blocking_writes_stopped().await;
            let wrote =
                std::fs::read(check_path).ok().as_deref() == Some(b"queued-real-write".as_slice());
            drop(outer);
            wrote
        });
        let (pending, held, finished) = runtime.block_on(async {
            let observed = tokio::time::timeout(Duration::from_millis(50), &mut owner).await;
            let pending = observed.is_err() && !marker.exists();
            let held = InstanceLock::acquire(&core.config.paths).is_err();
            drop(release);
            let result = match observed {
                Ok(result) => Some(result),
                Err(_) => tokio::time::timeout(Duration::from_secs(5), &mut owner)
                    .await
                    .ok(),
            };
            let _ = blocker.await;
            (pending, held, result)
        });
        let real_write_finished = wrote_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or(false);
        assert!(pending && held && real_write_finished);
        assert!(
            matches!(finished, Some(Ok(true))),
            "queued actual writer completed before unlock: {finished:?}"
        );
        assert!(InstanceLock::acquire(&core.config.paths).is_ok());
        drop(core);
        drop(runtime);
    }
}
