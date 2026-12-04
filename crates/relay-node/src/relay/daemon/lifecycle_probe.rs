//! Test-only startup observation and cancellable REAL-wall watchdog.
use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};
#[derive(Default)]
struct State {
    started: AtomicBool,
    outbound_started: AtomicBool,
    outbound_draining: AtomicBool,
    outbound_writers_draining: AtomicBool,
    refresh_stop_after_workspace: AtomicBool,
    refresh_completed: AtomicUsize,
    refresh_maintenance: AtomicUsize,
    ended_gate_waits: AtomicUsize,
    refresh_submissions: Mutex<Vec<tokio::time::Instant>>,
    outbound: Mutex<Option<bool>>,
    notice_at_stop: Mutex<Option<bool>>,
    retained: AtomicUsize,
    producer_fence_pending: Mutex<Option<bool>>,
    runner_writer_pending: Mutex<Option<bool>>,
    refresh_join_pending: Mutex<Option<bool>>,
}
fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<State>>> {
    static VALUES: OnceLock<Mutex<HashMap<PathBuf, Arc<State>>>> = OnceLock::new();
    VALUES.get_or_init(Default::default)
}
// Reject duplicates without replacing a live observer or poisoning its mutex.
fn insert_unique<T>(values: &Mutex<HashMap<PathBuf, Arc<T>>>, path: &Path, state: Arc<T>) {
    let inserted = {
        let mut values = values.lock().unwrap();
        match values.entry(path.into()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(state);
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    };
    assert!(inserted, "duplicate exact-path lifecycle probe");
}
pub(crate) struct SyncProbe(PathBuf, Arc<State>);
impl SyncProbe {
    pub(crate) fn new(path: &Path) -> Self {
        let flag = Arc::new(State::default());
        insert_unique(registry(), path, flag.clone());
        Self(path.into(), flag)
    }
    pub(crate) fn started(&self) -> bool {
        self.1.started.load(Ordering::Acquire)
    }
    pub(crate) fn outbound_started(&self) -> bool {
        self.1.outbound_started.load(Ordering::Acquire)
    }
    /// The actual session-socket accept loop stopped admitting connections.
    pub(crate) fn outbound_draining(&self) -> bool {
        self.1.outbound_draining.load(Ordering::Acquire)
    }
    /// Connections have settled; the actual socket stop is entering its writer fence.
    pub(crate) fn outbound_writers_draining(&self) -> bool {
        self.1.outbound_writers_draining.load(Ordering::Acquire)
    }
    pub(crate) fn stop_after_workspace_refresh(&self) {
        self.1
            .refresh_stop_after_workspace
            .store(true, Ordering::Release);
    }
    pub(crate) fn refresh_completed(&self) -> usize {
        self.1.refresh_completed.load(Ordering::Acquire)
    }
    pub(crate) fn refresh_maintenance(&self) -> usize {
        self.1.refresh_maintenance.load(Ordering::Acquire)
    }
    pub(crate) fn ended_gate_waits(&self) -> usize {
        self.1.ended_gate_waits.load(Ordering::Acquire)
    }
    pub(crate) fn refresh_submissions(&self) -> Vec<tokio::time::Instant> {
        self.1.refresh_submissions.lock().unwrap().clone()
    }
    pub(crate) fn outbound(&self) -> Option<bool> {
        *self.1.outbound.lock().unwrap()
    }
    pub(crate) fn shutdown_notice_at_stop(&self) -> Option<bool> {
        *self.1.notice_at_stop.lock().unwrap()
    }
    pub(crate) fn retained_drains(&self) -> usize {
        self.1.retained.load(Ordering::Acquire)
    }
    pub(crate) fn runner_writer_pending(&self) -> Option<bool> {
        *self.1.runner_writer_pending.lock().unwrap()
    }
    pub(crate) fn refresh_join_pending(&self) -> Option<bool> {
        *self.1.refresh_join_pending.lock().unwrap()
    }
    pub(crate) fn producer_fence_pending(&self) -> Option<bool> {
        *self.1.producer_fence_pending.lock().unwrap()
    }
}
impl Drop for SyncProbe {
    fn drop(&mut self) {
        registry().lock().unwrap().remove(&self.0);
    }
}
pub(crate) fn shutdown_stop_boundary(path: &Path, notice_published: bool) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        let mut first = state.notice_at_stop.lock().unwrap();
        if first.is_none() {
            *first = Some(notice_published);
        }
    }
}
pub(crate) fn producer_fence(path: &Path, pending: bool) {
    let state = registry().lock().unwrap().get(path).cloned();
    if let Some(state) = state {
        let mut first = state.producer_fence_pending.lock().unwrap();
        if first.is_none() {
            *first = Some(pending);
        }
    }
}
pub(crate) fn runner_writer_fence(path: &Path, pending: bool) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        let mut first = state.runner_writer_pending.lock().unwrap();
        if first.is_none() {
            *first = Some(pending);
        }
    }
}
pub(crate) fn refresh_join(path: &Path, pending: bool) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        let mut first = state.refresh_join_pending.lock().unwrap();
        if first.is_none() {
            *first = Some(pending);
        }
    }
}
pub(crate) fn sync_started(path: &Path) {
    if let Some(flag) = registry().lock().unwrap().get(path).cloned() {
        flag.started.store(true, Ordering::Release);
    }
}
struct WallTimer {
    cancel: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Drop for WallTimer {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// The timer does not depend on paused Tokio time or its blocking pool.
/// It cancels+joins its private thread when the watched future finishes/drops.
/// This bounds the test await; it cannot cancel a running blocking callback.
pub(crate) async fn within<F: Future>(
    duration: Duration,
    future: F,
) -> Result<F::Output, &'static str> {
    let wall_deadline = std::time::Instant::now()
        .checked_add(duration)
        .ok_or("real wall-clock watchdog expired")?;
    let (cancel, waiting) = std::sync::mpsc::channel();
    let (expired, deadline) = tokio::sync::oneshot::channel();
    let thread = std::thread::spawn(move || {
        if matches!(
            waiting
                .recv_timeout(wall_deadline.saturating_duration_since(std::time::Instant::now())),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ) {
            let _ = expired.send(());
        }
    });
    let _timer = WallTimer {
        cancel: Some(cancel),
        thread: Some(thread),
    };
    tokio::pin!(future);
    tokio::select! {biased;
        value=&mut future=>if std::time::Instant::now()<wall_deadline {Ok(value)} else {Err("real wall-clock watchdog expired")},
        _=deadline=>Err("real wall-clock watchdog expired")
    }
}

/// Preserve a consumed join result even when its observation was late.
/// An error means this helper did not consume the join result, so the caller
/// may join again; the task may have finished since its last pending poll.
/// A consumed-but-late result is retained with `false` health and must not be repolled.
pub(crate) async fn joined_within<T>(
    duration: Duration,
    task: &mut tokio::task::JoinHandle<T>,
) -> (
    bool,
    Result<Result<T, tokio::task::JoinError>, &'static str>,
) {
    let mut joined = None;
    let on_time = within(duration, async {
        joined = Some(task.await);
    })
    .await
    .is_ok();
    (
        on_time,
        joined.ok_or("wall-clock watchdog expired before the task completed"),
    )
}

#[tokio::test]
async fn late_join_observation_retains_the_result_and_pending_observation_can_retry() {
    let mut ready = tokio::spawn(async { 17 });
    while !ready.is_finished() {
        tokio::task::yield_now().await;
    }
    let (on_time, result) = joined_within(Duration::ZERO, &mut ready).await;
    assert!(!on_time);
    assert!(
        matches!(result, Ok(Ok(17))),
        "late completion remains consumed exactly once"
    );
    let (release, held) = tokio::sync::oneshot::channel();
    let mut pending = tokio::spawn(async { held.await.unwrap() });
    let (on_time, result) = joined_within(Duration::ZERO, &mut pending).await;
    assert!(
        !on_time && result.is_err(),
        "only pending work has no consumed result"
    );
    release.send(23).unwrap();
    let (on_time, result) = joined_within(Duration::from_secs(2), &mut pending).await;
    assert!(on_time && matches!(result, Ok(Ok(23))));
}

// Actual ended-Gate helper intake, after observation's fresh scope fence
// and before its real Gate mutex wait. Existing exact-path probe registry.
pub(crate) fn ended_gate_waiting(path: &Path) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        state.ended_gate_waits.fetch_add(1, Ordering::Release);
    }
}

// The refresh task records admission BEFORE submitting blocking work.
// Callback execution time cannot distinguish early submission from pool delay.
pub(crate) fn refresh_submitted(path: &Path) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        state
            .refresh_submissions
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
    }
}

pub(crate) fn refresh_workspace_finished(path: &Path) -> bool {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        state.refresh_completed.fetch_add(1, Ordering::AcqRel);
        return state.refresh_stop_after_workspace.load(Ordering::Acquire);
    }
    false
}
pub(crate) fn refresh_maintenance_started(path: &Path) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        state.refresh_maintenance.fetch_add(1, Ordering::AcqRel);
    }
}
pub(crate) fn outbound_started(path: &Path) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        state.outbound_started.store(true, Ordering::Release);
    }
}
pub(crate) fn outbound_settled(path: &Path, healthy: bool) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        *state.outbound.lock().unwrap() = Some(healthy);
    }
}
pub(crate) fn core(
    home: &Path,
    plugins: super::Plugins,
) -> (
    Arc<super::Core>,
    tokio::sync::mpsc::UnboundedReceiver<crate::relay::push::PushSignal>,
) {
    let config = super::Config {
        paths: crate::relay::paths::CorePaths::for_socket(home.join("core.sock")).unwrap(),
        home: home.into(),
        app_data_dir: home.join("app-data"),
        env: Default::default(),
        version: "test".into(),
        host_name: "Fixture".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: Default::default(),
        delivery_timing: Default::default(),
    };
    super::Core::with_plugins(config, plugins)
}

pub(crate) fn retained_drain(path: &Path) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        state.retained.fetch_add(1, Ordering::Release);
    }
}

// Exact-private-directory, test-only hold at the real channel admission
// callback. Its guard marks completion only after hook::admit returned.
#[derive(Default)]
struct ChannelAdmissionState {
    entered: AtomicBool,
    released: Mutex<bool>,
    wake: std::sync::Condvar,
    finished: AtomicBool,
}
fn channel_registry() -> &'static Mutex<HashMap<PathBuf, Arc<ChannelAdmissionState>>> {
    static VALUES: OnceLock<Mutex<HashMap<PathBuf, Arc<ChannelAdmissionState>>>> = OnceLock::new();
    VALUES.get_or_init(Default::default)
}
pub(crate) struct ChannelAdmissionHold(PathBuf, Arc<ChannelAdmissionState>);
impl ChannelAdmissionHold {
    pub(crate) fn new(dir: &Path) -> Self {
        let state = Arc::new(ChannelAdmissionState::default());
        insert_unique(channel_registry(), dir, state.clone());
        Self(dir.into(), state)
    }
    pub(crate) fn entered(&self) -> bool {
        self.1.entered.load(Ordering::Acquire)
    }
    pub(crate) fn finished(&self) -> bool {
        self.1.finished.load(Ordering::Acquire)
    }
    pub(crate) fn holding(&self) -> bool {
        self.entered() && !self.finished() && !*self.1.released.lock().unwrap()
    }
    pub(crate) fn release(&self) {
        *self.1.released.lock().unwrap() = true;
        self.1.wake.notify_all();
    }
}
impl Drop for ChannelAdmissionHold {
    fn drop(&mut self) {
        self.release();
        channel_registry().lock().unwrap().remove(&self.0);
    }
}
pub(crate) struct ChannelAdmissionCompletion(Option<Arc<ChannelAdmissionState>>);
impl Drop for ChannelAdmissionCompletion {
    fn drop(&mut self) {
        if let Some(state) = &self.0 {
            state.finished.store(true, Ordering::Release);
        }
    }
}
pub(crate) fn channel_admission(dir: &Path) -> ChannelAdmissionCompletion {
    let state = channel_registry().lock().unwrap().get(dir).cloned();
    if let Some(state) = &state {
        state.entered.store(true, Ordering::Release);
        let lock = state.released.lock().unwrap();
        let (lock, _) = state
            .wake
            .wait_timeout_while(lock, Duration::from_secs(30), |released| !*released)
            .unwrap();
        let released = *lock;
        drop(lock);
        assert!(
            released,
            "channel admission hold safety expired before explicit release"
        );
    }
    ChannelAdmissionCompletion(state)
}

// Exact-Core test injection in the actual push consumer's wake callback.
// The registry mutex is released before a controlled panic.
#[derive(Default)]
struct PumpFailure {
    armed: AtomicBool,
    hits: AtomicUsize,
    wakes: AtomicUsize,
}
fn pump_failures() -> &'static Mutex<HashMap<PathBuf, Arc<PumpFailure>>> {
    static V: OnceLock<Mutex<HashMap<PathBuf, Arc<PumpFailure>>>> = OnceLock::new();
    V.get_or_init(Default::default)
}
pub(crate) struct PumpPanic(PathBuf, Arc<PumpFailure>);
impl PumpPanic {
    pub(crate) fn new(path: &Path) -> Self {
        let state = Arc::new(PumpFailure::default());
        insert_unique(pump_failures(), path, state.clone());
        Self(path.into(), state)
    }
    pub(crate) fn arm(&self) {
        self.1.armed.store(true, Ordering::Release);
    }
    pub(crate) fn hits(&self) -> usize {
        self.1.hits.load(Ordering::Acquire)
    }
    pub(crate) fn wakes(&self) -> usize {
        self.1.wakes.load(Ordering::Acquire)
    }
}
impl Drop for PumpPanic {
    fn drop(&mut self) {
        pump_failures().lock().unwrap().remove(&self.0);
    }
}
pub(crate) fn pump_wake(path: &Path) {
    let state = pump_failures().lock().unwrap().get(path).cloned();
    if let Some(state) = state {
        state.wakes.fetch_add(1, Ordering::AcqRel);
        if state.armed.swap(false, Ordering::AcqRel) {
            state.hits.fetch_add(1, Ordering::AcqRel);
            panic!("fixed test-only actual push-consumer wake panic");
        }
    }
}

#[test]
fn duplicate_lifecycle_probes_keep_the_original_and_leave_registries_usable() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("store.json");
    let sync = SyncProbe::new(&path);
    assert!(std::panic::catch_unwind(|| SyncProbe::new(&path)).is_err());
    sync_started(&path);
    outbound_started(&path);
    assert!(sync.started() && sync.outbound_started());
    drop(sync);
    drop(SyncProbe::new(&path));

    let channel = ChannelAdmissionHold::new(&path);
    assert!(std::panic::catch_unwind(|| ChannelAdmissionHold::new(&path)).is_err());
    channel.release();
    let completed = channel_admission(&path);
    assert!(channel.entered());
    drop(completed);
    assert!(channel.finished());
    drop(channel);
    drop(ChannelAdmissionHold::new(&path));

    let pump = PumpPanic::new(&path);
    assert!(std::panic::catch_unwind(|| PumpPanic::new(&path)).is_err());
    pump.arm();
    assert!(std::panic::catch_unwind(|| pump_wake(&path)).is_err());
    assert_eq!(pump.hits(), 1);
    drop(pump);
    drop(PumpPanic::new(&path));
}

/// Exact-Core/store-path witness from inside the actual session accept loop,
/// after listener drop and before joining its admitted connections.
pub(crate) fn outbound_draining(path: &Path) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        state.outbound_draining.store(true, Ordering::Release);
    }
}

/// Actual session-socket stop after joining connections, immediately before
/// waiting for every retained Core-owned writer.
pub(crate) fn outbound_writers_draining(path: &Path) {
    if let Some(state) = registry().lock().unwrap().get(path).cloned() {
        state
            .outbound_writers_draining
            .store(true, Ordering::Release);
    }
}

#[tokio::test(start_paused = true)]
async fn real_watchdog_rejects_ready_results_observed_after_its_deadline() {
    let delayed = std::future::poll_fn(|_| {
        std::thread::sleep(Duration::from_millis(60));
        std::task::Poll::Ready(7)
    });
    assert!(within(Duration::from_millis(10), delayed).await.is_err());
    assert_eq!(within(Duration::from_secs(1), async { 9 }).await, Ok(9));
    assert!(
        within(Duration::from_millis(10), std::future::pending::<()>())
            .await
            .is_err()
    );
}
