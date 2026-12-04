//! Test-only, path-scoped observation/hold around real built-in writes.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::Duration,
};
pub(crate) struct RetainedHome {
    directory: Option<tempfile::TempDir>,
    successful: AtomicBool,
}
impl RetainedHome {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            directory: Some(tempfile::tempdir().unwrap()),
            successful: AtomicBool::new(false),
        })
    }
    pub(crate) fn path(&self) -> &Path {
        self.directory.as_ref().unwrap().path()
    }
    pub(crate) fn finish(&self) {
        self.successful.store(true, Ordering::Release);
    }
}
impl Drop for RetainedHome {
    fn drop(&mut self) {
        if !self.successful.load(Ordering::Acquire) {
            if let Some(directory) = self.directory.take() {
                eprintln!(
                    "retained incomplete watcher fixture: {}",
                    directory.keep().display()
                );
            }
        }
    }
}
struct State {
    started: AtomicUsize,
    finished: AtomicUsize,
    released: Mutex<bool>,
    changed: Condvar,
    armed: Mutex<Option<(tokio::time::Instant, tokio::time::Instant)>>,
    arms: AtomicUsize,
    // A failed assertion cannot remove files from underneath a held worker.
    _home: Arc<RetainedHome>,
}
type Key = (PathBuf, &'static str);
fn registry() -> &'static Mutex<HashMap<Key, Arc<State>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<Key, Arc<State>>>> = OnceLock::new();
    REGISTRY.get_or_init(Default::default)
}
// Duplicate registration must neither replace a live owner nor poison the
// registry mutex when the caller reports the failed arm.
fn insert_unique(values: &Mutex<HashMap<Key, Arc<State>>>, key: Key, state: Arc<State>) -> bool {
    let mut values = values.lock().unwrap();
    match values.entry(key) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(state);
            true
        }
        std::collections::hash_map::Entry::Occupied(_) => false,
    }
}
pub(crate) struct Probe {
    key: Key,
    state: Arc<State>,
}
impl Probe {
    pub(crate) fn new(
        home: Arc<RetainedHome>,
        path: &Path,
        kind: &'static str,
        hold: bool,
    ) -> Self {
        let key = (path.to_path_buf(), kind);
        let state = Arc::new(State {
            started: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
            released: Mutex::new(!hold),
            changed: Condvar::new(),
            armed: Mutex::new(None),
            arms: AtomicUsize::new(0),
            _home: home,
        });
        let inserted = insert_unique(registry(), key.clone(), state.clone());
        assert!(inserted, "duplicate exact-path watcher write probe");
        Self { key, state }
    }
    pub(crate) fn started(&self) -> usize {
        self.state.started.load(Ordering::Acquire)
    }
    pub(crate) fn finished(&self) -> usize {
        self.state.finished.load(Ordering::Acquire)
    }
    pub(crate) fn arm(&self) -> Option<(tokio::time::Instant, tokio::time::Instant)> {
        *self.state.armed.lock().unwrap()
    }
    pub(crate) fn arms(&self) -> usize {
        self.state.arms.load(Ordering::Acquire)
    }
    pub(crate) fn release(&self) {
        *self.state.released.lock().unwrap() = true;
        self.state.changed.notify_all();
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        self.release();
        let _ = registry().lock().unwrap().remove(&self.key);
    }
}
pub(crate) struct Finished(Arc<State>);
impl Drop for Finished {
    fn drop(&mut self) {
        self.0.finished.fetch_add(1, Ordering::Release);
    }
}
pub(crate) fn before(path: &Path, kind: &'static str) -> Option<Finished> {
    // Do not retain the registry mutex while blocked, or unrelated tests
    // could not release/remove their independent path-scoped observations.
    let state = registry()
        .lock()
        .unwrap()
        .get(&(path.to_path_buf(), kind))
        .cloned()?;
    state.started.fetch_add(1, Ordering::Release);
    let released = state.released.lock().unwrap();
    let (released, _) = state
        .changed
        .wait_timeout_while(released, Duration::from_secs(30), |released| !*released)
        .unwrap();
    let explicitly_released = *released;
    drop(released);
    assert!(
        explicitly_released,
        "test hold was not explicitly released before its safety deadline"
    );
    Some(Finished(state.clone()))
}

/// The producer records the EXACT deadline used by sleep_until/reset_at.
pub(crate) fn armed(path: &Path, kind: &'static str, next: tokio::time::Instant) {
    let state = registry()
        .lock()
        .unwrap()
        .get(&(path.to_path_buf(), kind))
        .cloned();
    if let Some(state) = state {
        *state.armed.lock().unwrap() = Some((tokio::time::Instant::now(), next));
        state.arms.fetch_add(1, Ordering::Release);
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;
    #[test]
    fn duplicate_arm_keeps_the_original_probe_and_registry_usable() {
        let home = RetainedHome::new();
        let key = (home.path().join("fixture"), "codex-cleanup");
        let state = || {
            Arc::new(State {
                started: AtomicUsize::new(0),
                finished: AtomicUsize::new(0),
                released: Mutex::new(false),
                changed: Condvar::new(),
                armed: Mutex::new(None),
                arms: AtomicUsize::new(0),
                _home: home.clone(),
            })
        };
        let original = state();
        let replacement = state();
        let local = Mutex::new(HashMap::new());
        assert!(insert_unique(&local, key.clone(), original.clone()));
        let rejected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert!(insert_unique(&local, key.clone(), replacement));
        }));
        assert!(rejected.is_err());
        assert!(
            !local.is_poisoned(),
            "duplicate rejection happens after releasing registry lock"
        );
        assert!(Arc::ptr_eq(
            local.lock().unwrap().get(&key).unwrap(),
            &original
        ));
        // An independent registration still works after duplicate rejection.
        let other = (key.0.with_extension("other"), key.1);
        assert!(insert_unique(&local, other, state()));
        home.finish();
    }
}
