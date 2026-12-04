//! Actual built-in watcher write ownership; explicit outer-lock composition,
//! not a claim to exercise the full serve_with command/runtime wrapper.
use super::*;
use crate::relay::daemon::lifecycle_probe::within;
use crate::relay::{
    daemon::{
        watcher_write_probe::{Probe, RetainedHome},
        Config, InstanceLock, Plugins,
    },
    paths::CorePaths,
};
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn core(home: &Path) -> Arc<Core> {
    let config = Config {
        paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
        home: home.into(),
        app_data_dir: home.join("app-data"),
        env: Default::default(),
        version: "test".into(),
        host_name: "Fixture".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: Default::default(),
        delivery_timing: Default::default(),
    };
    Core::with_plugins(config, Plugins::default()).0
}
async fn until(ready: impl FnMut() -> bool) {
    until_stage("actual watcher stage", ready).await;
}
async fn until_stage(stage: &str, mut ready: impl FnMut() -> bool) {
    let limit = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(Instant::now() < limit, "{stage} was not reached");
        tokio::task::yield_now().await;
    }
}
fn insert(db: &rusqlite::Connection, id: &str, payload: &str, created: i64) {
    db.execute(
        "insert into queued_items values (?1,'thread',?2,?3)",
        (id, payload, created),
    )
    .unwrap();
}
fn queue_fixture(home: &Path) -> std::path::PathBuf {
    let directory = home.join(".codex");
    std::fs::create_dir_all(&directory).unwrap();
    let db = rusqlite::Connection::open(directory.join("queue_1.sqlite")).unwrap();
    db.execute_batch("create table queued_items (id text,thread_id text,payload_json text,created_at_ms integer)").unwrap();
    let relay = "[via Agent Relay — from @alice · ref abcdef123456]";
    insert(&db, "old-relay", relay, 1);
    insert(&db, "old-user", "person's own queued prompt", 1);
    insert(&db, "fresh-relay", relay, crate::relay::state::now_ms());
    directory
}
fn ids(directory: &Path) -> Vec<String> {
    let db = rusqlite::Connection::open(directory.join("queue_1.sqlite")).unwrap();
    let mut select = db
        .prepare("select id from queued_items order by id")
        .unwrap();
    select
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}
fn fixture(home: &Path, core: &Core) -> (std::path::PathBuf, std::path::PathBuf) {
    let root = core.config().app_data_dir.join("attachments");
    let file = root.join("kept/file.txt");
    crate::relay::files::store::save(&root, &file, None, b"kept-real-file").unwrap();
    std::fs::create_dir_all(root.join("empty")).unwrap();
    (root, queue_fixture(home))
}
fn completed(root: &Path, codex: &Path, kind: &str) -> bool {
    if kind == "attachments-sweep" {
        !root.join("empty").exists()
            && std::fs::read(root.join("kept/file.txt")).ok().as_deref()
                == Some(b"kept-real-file".as_slice())
    } else {
        ids(codex) == vec!["fresh-relay".to_string(), "old-user".to_string()]
    }
}
async fn held_actual_write(kind: &'static str) {
    let home = RetainedHome::new();
    let core = core(home.path());
    let (root, codex) = fixture(home.path(), &core);
    let path = match kind {
        "attachments-sweep" => root.clone(),
        "codex-cleanup" => codex.clone(),
        "codex-producer" => core.store.path(),
        _ => unreachable!(),
    };
    let probe = Probe::new(home.clone(), &path, kind, true);
    // In the nested case, first hold the ASYNC producer mid-poll, then
    // independently hold the actual SQL closure after that producer drops.
    let cleanup_after_producer =
        (kind == "codex-producer").then(|| Probe::new(home.clone(), &codex, "codex-cleanup", true));
    let watchers = start(&core);
    until(|| probe.started() > 0).await; // the actual write or producer poll is held
    let outer = InstanceLock::acquire(&core.config().paths).unwrap();
    core.request_shutdown();
    let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel();
    let (writer_wait_tx, mut writer_wait_rx) = tokio::sync::oneshot::channel();
    let (producer_wait_tx, producer_wait_rx) = tokio::sync::oneshot::channel();
    let owned = core.clone();
    let root_at_exit = root.clone();
    let codex_at_exit = codex.clone();
    let mut owner = tokio::spawn(async move {
        let top = within(Duration::from_secs(5), watchers.stop()).await;
        let _ = stopped_tx.send(matches!(top, Ok(true)));
        let producers = owned.blocking_write_producers_stopped();
        tokio::pin!(producers);
        let first = futures_util::poll!(&mut producers);
        let _ = producer_wait_tx.send(first.is_pending());
        let producers = match first {
            std::task::Poll::Ready(healthy) => Ok(healthy),
            std::task::Poll::Pending => within(Duration::from_secs(5), &mut producers).await,
        };
        let waiting = owned.blocking_writes_stopped();
        tokio::pin!(waiting);
        let first = futures_util::poll!(&mut waiting);
        let _ = writer_wait_tx.send(first.is_pending());
        let writers = match first {
            std::task::Poll::Ready(healthy) => Ok(healthy),
            std::task::Poll::Pending => within(Duration::from_secs(5), &mut waiting).await,
        };
        let written_before_unlock = completed(&root_at_exit, &codex_at_exit, kind)
            && matches!(producers, Ok(true))
            && matches!(writers, Ok(true));
        drop(outer);
        written_before_unlock
    });
    // Joining the TOP supervisors is not enough for a child held mid-poll.
    // The producer/queued-write permit must still fence the real outer lock.
    let top_stopped = tokio::time::timeout(Duration::from_secs(5), stopped_rx).await;
    let top_joined = matches!(top_stopped, Ok(Ok(true)));
    let observed = tokio::time::timeout(Duration::from_millis(50), &mut owner).await;
    let mut finished = match observed {
        Ok(result) => Some(result),
        Err(_) => None,
    };
    let pending = finished.is_none();
    let lock_held = InstanceLock::acquire(&core.config().paths).is_err();
    let effect_before_release = completed(&root, &codex, kind);
    let owner_wait_before_release = if cleanup_after_producer.is_none() {
        matches!(
            within(Duration::from_secs(5), &mut writer_wait_rx).await,
            Ok(Ok(true))
        )
    } else {
        matches!(
            within(Duration::from_secs(5), producer_wait_rx).await,
            Ok(Ok(true))
        )
    }; // Require the actual producer fence Pending before first release.
    probe.release(); // explicit release even when the ownership assertion failed
    let mut second_handoff = true;
    if let Some(cleanup) = &cleanup_after_producer {
        until(|| cleanup.started() > 0).await;
        // Nested JoinSet cancellation must now have DROPPED the producer
        // future. Only the actual queued/running SQL writer remains held.
        let producer_gone = matches!(
            within(
                Duration::from_secs(5),
                core.blocking_write_producers_stopped()
            )
            .await,
            Ok(true)
        );
        if finished.is_none() {
            if let Ok(result) = tokio::time::timeout(Duration::from_millis(50), &mut owner).await {
                finished = Some(result);
            }
        }
        let actual_owner_wait = matches!(
            within(Duration::from_secs(5), &mut writer_wait_rx).await,
            Ok(Ok(true))
        );
        second_handoff = producer_gone
            && actual_owner_wait
            && finished.is_none()
            && InstanceLock::acquire(&core.config().paths).is_err()
            && !completed(&root, &codex, kind);
        cleanup.release();
        until(|| cleanup.finished() > 0).await;
    }
    if finished.is_none() {
        finished = tokio::time::timeout(Duration::from_secs(5), &mut owner)
            .await
            .ok();
    }
    // A regression returning too early must not delete fixture state under a
    // worker. Retain the temp home and independently wait its actual callback.
    if kind == "codex-producer" {
        until(|| completed(&root, &codex, kind)).await;
    } else {
        until(|| probe.finished() > 0).await;
    }
    assert!(
        top_joined && pending && lock_held && !effect_before_release && owner_wait_before_release,
        "top={top_joined} pending={pending} held={lock_held} early={effect_before_release}"
    );
    assert!(second_handoff,"actual writer must retain the lock AFTER producer cancellation, until its SQL effect finishes");
    assert!(
        matches!(finished, Some(Ok(true))),
        "real persisted effect must precede outer unlock: {finished:?}"
    );
    assert!(InstanceLock::acquire(&core.config().paths).is_ok());
    home.finish();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_real_attachment_sweep_outlives_watcher_stop_and_keeps_outer_lock() {
    held_actual_write("attachments-sweep").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_real_codex_sqlite_cleanup_outlives_watcher_stop_and_keeps_outer_lock() {
    held_actual_write("codex-cleanup").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_discovery_producer_cannot_enqueue_a_write_after_the_zero_fence() {
    held_actual_write("codex-producer").await;
}
#[tokio::test(start_paused = true)]
async fn real_watcher_cadences_preserve_files_and_stop_before_later_mutation() {
    let home = RetainedHome::new();
    let core = core(home.path());
    let (root, codex) = fixture(home.path(), &core);
    let sweep = Probe::new(home.clone(), &root, "attachments-sweep", false);
    let cleanup = Probe::new(home.clone(), &codex, "codex-cleanup", false);
    let watchers = start(&core);
    until_stage("actual first callbacks AND next timers armed", || {
        sweep.finished() >= 1
            && cleanup.finished() >= 1
            && sweep.arm().is_some()
            && cleanup.arm().is_some()
    })
    .await;
    assert!(completed(&root, &codex, "attachments-sweep"));
    assert!(completed(&root, &codex, "codex-cleanup"));
    assert!(
        within(Duration::from_secs(5), core.blocking_writes_stopped())
            .await
            .expect("active real writer fence")
    );
    let (queue_armed, queue_next) = cleanup.arm().unwrap();
    let (sweep_armed, sweep_next) = sweep.arm().unwrap();
    assert_eq!(
        queue_next - queue_armed,
        Duration::from_secs(5),
        "actual queue timer uses independent expected5s period"
    );
    assert_eq!(
        sweep_next - sweep_armed,
        Duration::from_secs(3600),
        "actual sweep timer uses independent expected1h period"
    );
    let cleanup_before = cleanup.started();
    {
        let db = rusqlite::Connection::open(codex.join("queue_1.sqlite")).unwrap();
        insert(
            &db,
            "next-old-relay",
            "[via Agent Relay — from @alice · ref abcdef123456]",
            1,
        );
    }
    tokio::time::advance(queue_next - tokio::time::Instant::now() - Duration::from_millis(1)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        cleanup.started(),
        cleanup_before,
        "no actual queue cleanup before its expected tick"
    );
    assert!(ids(&codex).iter().any(|id| id == "next-old-relay"));
    tokio::time::advance(Duration::from_millis(1)).await;
    until_stage("at-tick real queue mutation and rearm", || {
        cleanup.finished() > cleanup_before
            && !ids(&codex).iter().any(|id| id == "next-old-relay")
            && cleanup.arms() >= 2
    })
    .await;
    let sweep_before = sweep.started();
    std::fs::create_dir_all(root.join("next-empty")).unwrap();
    tokio::time::advance(sweep_next - tokio::time::Instant::now() - Duration::from_millis(1)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        sweep.started(),
        sweep_before,
        "no actual attachment sweep before expected tick"
    );
    assert!(root.join("next-empty").is_dir());
    tokio::time::advance(Duration::from_millis(1)).await;
    until_stage("at-tick real sweep mutation and rearm", || {
        sweep.finished() > sweep_before && !root.join("next-empty").exists() && sweep.arms() >= 2
    })
    .await;
    core.request_shutdown();
    assert!(within(Duration::from_secs(5), watchers.stop())
        .await
        .expect("top watcher stop real-wall deadline"));
    assert!(within(
        Duration::from_secs(5),
        core.blocking_write_producers_stopped()
    )
    .await
    .expect("nested producer fence real-wall deadline"));
    assert!(
        within(Duration::from_secs(5), core.blocking_writes_stopped())
            .await
            .expect("actual writer fence real-wall deadline")
    );
    let counts = (sweep.started(), cleanup.started());
    std::fs::create_dir_all(root.join("after-stop-empty")).unwrap();
    {
        let db = rusqlite::Connection::open(codex.join("queue_1.sqlite")).unwrap();
        insert(
            &db,
            "after-stop-relay",
            "[via Agent Relay — from @alice · ref abcdef123456]",
            1,
        );
    }
    tokio::time::advance(Duration::from_secs(3601)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!((sweep.started(), cleanup.started()), counts);
    assert!(root.join("after-stop-empty").is_dir());
    assert!(ids(&codex).iter().any(|id| id == "after-stop-relay"));
    assert_eq!(
        std::fs::read(root.join("kept/file.txt")).unwrap(),
        b"kept-real-file"
    );
    home.finish();
}

#[tokio::test(start_paused = true)]
async fn a_slow_actual_sweep_rearms_one_hour_after_completion_without_catchup() {
    let home = RetainedHome::new();
    let core = core(home.path());
    let (root, _codex) = fixture(home.path(), &core);
    let sweep = Probe::new(home.clone(), &root, "attachments-sweep", true);
    let watchers = start(&core);
    until_stage("actual held initial sweep", || sweep.started() == 1).await;
    tokio::time::advance(Duration::from_secs(7200)).await;
    assert!(root.join("empty").is_dir());
    sweep.release();
    until_stage(
        "slow callback complete and actual next deadline armed",
        || sweep.finished() == 1 && sweep.arm().is_some(),
    )
    .await;
    let (armed, next) = sweep.arm().unwrap();
    assert_eq!(next - armed, Duration::from_secs(3600));
    assert_eq!(armed, tokio::time::Instant::now());
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        sweep.started(),
        1,
        "no immediate overdue sweep after the slow completion"
    );
    std::fs::create_dir_all(root.join("next-empty")).unwrap();
    tokio::time::advance(next - tokio::time::Instant::now() - Duration::from_millis(1)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(sweep.started(), 1);
    assert!(root.join("next-empty").is_dir());
    tokio::time::advance(Duration::from_millis(1)).await;
    until_stage(
        "second sweep at one full hour after actual completion",
        || sweep.finished() == 2 && !root.join("next-empty").exists(),
    )
    .await;
    core.request_shutdown();
    assert!(within(Duration::from_secs(5), watchers.stop())
        .await
        .unwrap());
    assert!(within(
        Duration::from_secs(5),
        core.blocking_write_producers_stopped()
    )
    .await
    .unwrap());
    assert!(
        within(Duration::from_secs(5), core.blocking_writes_stopped())
            .await
            .unwrap()
    );
    home.finish();
}

#[tokio::test]
async fn watcher_stop_accepts_normal_cancel_but_retains_prior_panic() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct DestructivePayload(Arc<AtomicBool>);
    impl Drop for DestructivePayload {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            panic!("test-only watcher panic payload destructor");
        }
    }
    struct Finished(Arc<AtomicBool>);
    impl Drop for Finished {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    for mode in ["cancel", "string-panic", "destructive-payload"] {
        let dropped_payload = Arc::new(AtomicBool::new(false));
        let payload_flag = dropped_payload.clone();
        let first = tokio::spawn(async move {
            if mode == "string-panic" {
                panic!("test-only actual watcher panic");
            }
            if mode == "destructive-payload" {
                std::panic::panic_any(DestructivePayload(payload_flag));
            }
            std::future::pending::<()>().await;
        });
        if mode != "cancel" {
            within(Duration::from_secs(5), async {
                while !first.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
        let second_stopped = Arc::new(AtomicBool::new(false));
        let second_flag = second_stopped.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let second = tokio::spawn(async move {
            let _finished = Finished(second_flag);
            let _ = entered_tx.send(());
            std::future::pending::<()>().await;
        });
        let entered = within(Duration::from_secs(5), entered_rx).await;
        let watchers = Watchers(vec![first, second]);
        let stopped = within(Duration::from_secs(5), watchers.stop()).await;
        assert!(matches!(entered, Ok(Ok(()))));
        assert_eq!(stopped.unwrap(), mode == "cancel");
        assert!(
            second_stopped.load(Ordering::Acquire),
            "later watcher drop was observed; production stop separately awaits both handles"
        );
        assert!(
            !dropped_payload.load(Ordering::Acquire),
            "unknown panic payload is not destructed"
        );
    }
}

struct NoDirect;
impl crate::relay::setup::DirectDelivery for NoDirect {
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
        panic!("fixture never changes direct-delivery settings")
    }
}
#[tokio::test]
async fn standalone_socket_stop_finishes_while_the_core_maintenance_producer_stays_live() {
    let home = RetainedHome::new();
    let core = core(home.path());
    let (_root, codex) = fixture(home.path(), &core);
    let cleanup = Probe::new(home.clone(), &codex, "codex-cleanup", false);
    let watchers = start(&core);
    until(|| cleanup.finished() >= 1).await;
    let producer_live_before_stop = {
        let fence = core.blocking_write_producers_stopped();
        tokio::pin!(fence);
        matches!(futures_util::poll!(&mut fence), std::task::Poll::Pending)
    };
    let socket_path = home.path().join("r.sock");
    let pointer = home.path().join("pointer");
    let outbound = Arc::new(crate::relay::outbound::Outbound::new(
        core.clone(),
        Arc::new(NoDirect),
    ));
    let socket = crate::relay::outbound::RelaySocket::start(
        outbound,
        &socket_path,
        &pointer,
        Default::default(),
    )
    .unwrap();
    assert!(crate::relay::transport::is_served(&socket_path) && !core.stopping());
    let stopped = tokio::time::timeout(Duration::from_secs(3), socket.stop()).await;
    let socket_done = matches!(stopped, Ok(true));
    let core_kept_serving = !core.stopping();
    let listener_freed = !crate::relay::transport::is_served(&socket_path) && !pointer.exists();
    // Observe the actual producer fence BEFORE requesting Core shutdown.
    let producer_live_after_stop = {
        let fence = core.blocking_write_producers_stopped();
        tokio::pin!(fence);
        matches!(futures_util::poll!(&mut fence), std::task::Poll::Pending)
    };
    core.request_shutdown();
    assert!(within(Duration::from_secs(5), watchers.stop())
        .await
        .expect("top watcher stop real-wall deadline"));
    assert!(within(
        Duration::from_secs(5),
        core.blocking_write_producers_stopped()
    )
    .await
    .expect("nested producer fence real-wall deadline"));
    assert!(
        within(Duration::from_secs(5), core.blocking_writes_stopped())
            .await
            .expect("actual writer fence real-wall deadline")
    );
    assert!(
        socket_done
            && core_kept_serving
            && listener_freed
            && producer_live_before_stop
            && producer_live_after_stop,
        "socket drain must exclude live daemon-maintenance leases"
    );
    home.finish();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n38_both_early_runner_stops_fence_the_real_prestarted_cleanup_producer() {
    use crate::relay::daemon::{
        lifecycle_probe::{joined_within, SyncProbe},
        BoundSocket,
    };
    let Some(containment) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n38_both_early_runner_stops_fence_the_real_prestarted_cleanup_producer"
        ),
        Duration::from_secs(45),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&containment);
    for after_sync in [false, true] {
        let home = RetainedHome::new();
        let core = core(home.path());
        let (root, codex) = fixture(home.path(), &core);
        let producer = Probe::new(home.clone(), &core.store.path(), "codex-producer", true);
        let sql = Probe::new(home.clone(), &codex, "codex-cleanup", true);
        let observed = SyncProbe::new(&core.store.path());
        let watching_core = core.clone();
        let mut watching = tokio::spawn(async move {
            crate::relay::local_methods::watch(watching_core).await;
        });
        // Probe Drop releases the real callback on any unwind; its Arc keeps
        // fixture storage alive until that callback actually completes.
        let entered = within(Duration::from_secs(5), async {
            while producer.started() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let sync_guard = if after_sync {
            Some(core.spawn_node.lock().await)
        } else {
            None
        };
        if !after_sync {
            core.request_shutdown();
        }
        let bound = BoundSocket::bind(&core.config().paths).unwrap();
        let outer = InstanceLock::acquire(&core.config().paths).unwrap();
        let running = core.clone();
        let (tx, signals) = tokio::sync::mpsc::unbounded_channel();
        let effect_before_unlock = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let at_exit = effect_before_unlock.clone();
        let exit_root = root.clone();
        let exit_codex = codex.clone();
        let exit_paths = core.config().paths.clone();
        let mut runner = tokio::spawn(async move {
            let outcome =
                super::super::run_with_replies(running, bound, signals, None, false).await;
            at_exit.store(
                completed(&exit_root, &exit_codex, "codex-cleanup")
                    && InstanceLock::acquire(&exit_paths).is_err()
                    && outcome.is_ok(),
                std::sync::atomic::Ordering::Release,
            );
            drop(outer);
            outcome
        });
        let sync_entered = !after_sync
            || within(Duration::from_secs(5), async {
                while !observed.started() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_ok();
        core.request_shutdown();
        drop(sync_guard);
        let actual_pending = within(Duration::from_secs(5), async {
            while observed.producer_fence_pending().is_none() {
                if runner.is_finished() {
                    return false;
                }
                tokio::task::yield_now().await;
            }
            observed.producer_fence_pending() == Some(true)
        })
        .await
        .unwrap_or(false);
        let before_release = !runner.is_finished()
            && InstanceLock::acquire(&core.config().paths).is_err()
            && !completed(&root, &codex, "codex-cleanup");
        producer.release();
        let sql_entered = within(Duration::from_secs(5), async {
            while sql.started() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let actual_writer_pending = within(Duration::from_secs(5), async {
            while observed.runner_writer_pending().is_none() {
                if runner.is_finished() {
                    return false;
                }
                tokio::task::yield_now().await;
            }
            observed.runner_writer_pending() == Some(true)
        })
        .await
        .unwrap_or(false);
        let held_through_sql = sql_entered
            && actual_writer_pending
            && !runner.is_finished()
            && InstanceLock::acquire(&core.config().paths).is_err()
            && !completed(&root, &codex, "codex-cleanup");
        // Always release this separately held SQL closure before task joins.
        sql.release();
        let (watch_timely, mut watch) = joined_within(Duration::from_secs(5), &mut watching).await;
        if watch.is_err() {
            // Only Err means pending, never a consumed late Ready result.
            // This top-level read/maintenance supervisor is cancellable;
            // any nested producer/writer retains its separate Core permit.
            watching.abort();
            let (_, cleanup) = joined_within(Duration::from_secs(5), &mut watching).await;
            watch = cleanup;
        }
        let producers = within(
            Duration::from_secs(5),
            core.blocking_write_producers_stopped(),
        )
        .await;
        let (run_timely, mut result) = joined_within(Duration::from_secs(15), &mut runner).await;
        let written = within(Duration::from_secs(5), core.blocking_writes_stopped()).await;
        if result.is_err() {
            // Never abort the runner that owns the real outer lock. Keep it
            // through producer/writer drains, then join only if still pending.
            let (_, cleanup) = joined_within(Duration::from_secs(5), &mut runner).await;
            result = cleanup;
        }
        // A regression that still cannot settle fails inside the existing
        // exact-child supervisor: it cannot outlive that process or authorize
        // home reuse. The parent kills/reaps before cleaning its owned home.
        let cleanup_observed = watch.is_ok() && result.is_ok();
        let actual_cleanup = completed(&root, &codex, "codex-cleanup");
        let unlocked = InstanceLock::acquire(&core.config().paths).is_ok();
        drop(tx);
        assert!(
            cleanup_observed
                && watch_timely
                && matches!(watch, Ok(Ok(())))
                && run_timely
                && matches!(result, Ok(Ok(Ok(()))))
                && matches!(producers, Ok(true))
                && matches!(written, Ok(true)),
            "all actual owners settle before fixture cleanup: after_sync={after_sync}"
        );
        assert!(entered && sync_entered && actual_pending && before_release,
            "each real early runner waits at its producer fence before any cleanup write: after_sync={after_sync}");
        assert!(
            actual_cleanup
                && unlocked
                && held_through_sql
                && effect_before_unlock.load(std::sync::atomic::Ordering::Acquire),
            "actual SQL is held behind the writer fence, then observed before outer unlock"
        );
        home.finish();
    }
    crate::relay::op_sender::fifo_test_child::complete(&containment);
}
