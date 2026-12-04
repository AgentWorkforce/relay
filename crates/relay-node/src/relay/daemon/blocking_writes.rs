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

/// Only finite write-capable work started by one session socket. The same
/// worker retains its Core-global permit as well; daemon shutdown still waits
/// for every Core producer/writer, including work unrelated to this socket.
#[derive(Clone, Default)]
pub(crate) struct SocketWrites(Arc<Tracker>);
tokio::task_local! { static SOCKET_WRITES: SocketWrites; }
impl SocketWrites {
    pub(super) fn capture() -> Option<Self> {
        SOCKET_WRITES.try_with(Clone::clone).ok()
    }
    pub(super) fn start(&self) -> Permit {
        self.0.start()
    }
    pub(crate) fn scope<F: std::future::Future>(
        &self,
        work: F,
    ) -> impl std::future::Future<Output = F::Output> {
        // One pointer avoids embedding the full route/worker future again.
        SOCKET_WRITES.scope(self.clone(), Box::pin(work))
    }
    pub(super) fn sync_scope<T>(&self, work: impl FnOnce() -> T) -> T {
        SOCKET_WRITES.sync_scope(self.clone(), work)
    }
    pub(crate) async fn stopped(&self) -> bool {
        self.0.stopped().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn n47_socket_scope_retains_nested_writers_and_isolates_unrelated_work_and_panics() {
        use crate::relay::op_sender::fifo_test_child;
        let Some(home) = fifo_test_child::home_with_clean_tls_budget(
            concat!(
                module_path!(),
                "::",
                "n47_socket_scope_retains_nested_writers_and_isolates_unrelated_work_and_panics"
            ),
            Duration::from_secs(20),
        ) else {
            return;
        };
        fifo_test_child::loading(&home);
        let (core, _signals) =
            crate::relay::daemon::lifecycle_probe::core(&home, Plugins::default());
        let own = SocketWrites::default();
        let other = SocketWrites::default();
        let (unrelated_entered_tx, unrelated_entered_rx) = tokio::sync::oneshot::channel();
        let (unrelated_release_tx, unrelated_release_rx) = std::sync::mpsc::channel();
        let unrelated = core.spawn_blocking_write(move || {
            let _ = unrelated_entered_tx.send(());
            unrelated_release_rx
                .recv_timeout(Duration::from_secs(5))
                .is_ok()
        });
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let marker = home.join("actual-socket-write");
        let output = marker.clone();
        let nested_core = core.clone();
        let outer = own
            .scope(async {
                core.spawn_owned_write(async move {
                    let deep_core = nested_core.clone();
                    nested_core
                        .spawn_blocking_write(move || {
                            let inherited = SocketWrites::capture().is_some();
                            let deep = deep_core.spawn_owned_write(async move {
                                let _ = entered_tx.send(SocketWrites::capture().is_some());
                                let released = release_rx.await.is_ok();
                                (
                                    released,
                                    std::fs::write(output, b"settled nested socket write").is_ok(),
                                )
                            });
                            (inherited, deep)
                        })
                        .await
                })
            })
            .await;
        let outer_result = outer.await;
        let (blocking_inherited, mut deep) = outer_result.unwrap().unwrap();
        let unrelated_entered = unrelated_entered_rx.await.is_ok();
        let async_inherited = entered_rx.await.unwrap_or(false);
        let local_pending = tokio::time::timeout(Duration::from_millis(50), own.stopped())
            .await
            .is_err();
        let other_healthy = other.stopped().await;
        let global_pending =
            tokio::time::timeout(Duration::from_millis(50), core.blocking_writes_stopped())
                .await
                .is_err();
        let _ = release_tx.send(());
        let first_deep = tokio::time::timeout(Duration::from_secs(2), &mut deep).await;
        let local_done = own.stopped().await;
        let global_still_pending =
            tokio::time::timeout(Duration::from_millis(50), core.blocking_writes_stopped())
                .await
                .is_err();
        let _ = unrelated_release_tx.send(());
        let unrelated_done = unrelated.await;
        let global_done = core.blocking_writes_stopped().await;
        let panicked = own
            .scope(async { core.spawn_owned_write(async { panic!("socket-owned fixture panic") }) })
            .await
            .await;
        if let Err(error) = panicked {
            if error.is_panic() {
                crate::relay::server::discard_panic_payload(error.into_panic());
            }
        }
        let own_failed = !own.stopped().await;
        let other_still_healthy = other.stopped().await;
        let global_failed = !core.blocking_writes_stopped().await;
        assert!(unrelated_entered && blocking_inherited && async_inherited);
        assert!(local_pending && other_healthy && global_pending);
        assert!(matches!(first_deep, Ok(Ok((true, true)))) && local_done && global_still_pending);
        assert!(matches!(unrelated_done, Ok(true)) && global_done);
        assert!(
            std::fs::read(marker).ok().as_deref()
                == Some(b"settled nested socket write".as_slice())
        );
        assert!(own_failed && other_still_healthy && global_failed);
        fifo_test_child::complete(&home);
    }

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
