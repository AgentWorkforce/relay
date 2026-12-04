//! Actual runner branches and actual spawned push consumer; no provider calls.
use super::lifecycle_probe::{core as fixture_core, within, PumpPanic, SyncProbe};
use super::*;

#[tokio::test]
async fn actual_push_consumer_panic_fails_normal_and_startup_stop_settlement() {
    for (during_startup, panics) in [(true, true), (true, false), (false, true), (false, false)] {
        let home = tempfile::tempdir().unwrap();
        let (core, original_signals) = fixture_core(home.path(), Plugins::default());
        drop(original_signals);
        let sync = if during_startup {
            Some(core.spawn_node.lock().await)
        } else {
            None
        };
        let observed_sync = SyncProbe::new(&core.store.path());
        let panic = PumpPanic::new(&core.store.path());
        let mut events = core.hub.subscribe(); // subscribed before spawn
        let bound = BoundSocket::bind(&core.config.paths).unwrap();
        let (tx, signals) = mpsc::unbounded_channel();
        let running = core.clone();
        let mut runner = tokio::spawn(run_with_replies(running, bound, signals, None, false));
        let stage = within(Duration::from_secs(5), async {
            if during_startup {
                while !observed_sync.started() {
                    tokio::task::yield_now().await;
                }
                true
            } else {
                loop {
                    match events.recv().await {
                        Ok(event) if event.data["message"] == "Agent Relay core started." => {
                            break true
                        }
                        Err(_) => break false,
                        _ => {}
                    }
                }
            }
        })
        .await
        .unwrap_or(false);
        if panics {
            panic.arm();
        }
        let queued = tx
            .send(PushSignal::Wake {
                agent: "scoped-pump-failure".into(),
                frame: None,
            })
            .is_ok();
        let actual_child_failed = within(Duration::from_secs(5), async {
            while panic.wakes() == 0 || (panics && (panic.hits() != 1 || !tx.is_closed())) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        #[cfg(windows)]
        let endpoint_was_served = crate::relay::transport::is_served(&core.config.paths.socket);
        core.request_shutdown();
        drop(sync);
        let result = within(Duration::from_secs(15), &mut runner).await;
        #[cfg(unix)]
        let socket_gone = !core.config.paths.socket.exists();
        #[cfg(windows)]
        let socket_gone = !crate::relay::transport::is_served(&core.config.paths.socket);
        if result.is_err() {
            let _ = home.keep();
            panic!("failed push fixture did not settle; backing state retained");
        }
        assert!(stage && queued && actual_child_failed);
        if panics {
            assert!(
                matches!(result,Ok(Ok(Err(ref error))) if error.to_string().contains("background work did not settle")),
                "actual push panic must reach runner settlement: {result:?}"
            );
        } else {
            assert!(
                matches!(result, Ok(Ok(Ok(())))),
                "matching healthy pump: {result:?}"
            );
        }
        #[cfg(windows)]
        assert!(
            endpoint_was_served,
            "named-pipe cleanup requires an actual live endpoint before shutdown"
        );
        assert!(socket_gone);
        assert_eq!(panic.hits(), usize::from(panics));
    }
}

#[tokio::test]
async fn deliberate_push_shutdown_abort_and_normal_completion_are_healthy() {
    let (entered, started) = tokio::sync::oneshot::channel();
    let running = tokio::spawn(async move {
        let _ = entered.send(());
        std::future::pending::<()>().await;
    });
    started.await.unwrap();
    assert!(stop_push_pump(running).await);
    let completed = tokio::spawn(async {});
    // Prove the normal Ok-join branch, not a second deliberate abort.
    within(Duration::from_secs(5), async {
        while !completed.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("normal push helper completion");
    assert!(stop_push_pump(completed).await);
    let failed = tokio::spawn(async {
        panic!("fixed owned push helper panic");
    });
    while !failed.is_finished() {
        tokio::task::yield_now().await;
    }
    assert!(!stop_push_pump(failed).await);
}

#[tokio::test]
async fn n32_push_join_does_not_drop_an_arbitrary_panicking_payload() {
    struct PanicOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            panic!("unknown pump payload destructor");
        }
    }
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = dropped.clone();
    let failed = tokio::spawn(async move {
        std::panic::panic_any(PanicOnDrop(observed));
    });
    let completed = within(Duration::from_secs(5), async {
        while !failed.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let healthy = stop_push_pump(failed).await;
    assert!(completed && !healthy && !dropped.load(std::sync::atomic::Ordering::SeqCst));
}
