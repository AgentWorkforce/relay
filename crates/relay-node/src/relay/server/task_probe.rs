//! Exact-Core-path test evidence of actual owned I/O task lifetimes.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
};
#[derive(Default)]
struct State {
    writers: AtomicUsize,
    forwarders: AtomicUsize,
    pending_writers: AtomicUsize,
    panic_next_event: AtomicBool,
    panic_next_line: AtomicBool,
    writer_panics: AtomicUsize,
    forwarder_panics: AtomicUsize,
    queued_ids: Mutex<std::collections::HashSet<u64>>,
    returned_tasks: Mutex<Option<(usize, usize)>>,
}
fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<State>>> {
    static V: OnceLock<Mutex<HashMap<PathBuf, Arc<State>>>> = OnceLock::new();
    V.get_or_init(Default::default)
}
pub(super) struct Probe(PathBuf, Arc<State>);
impl Probe {
    pub(super) fn new(path: &Path) -> Self {
        let s = Arc::new(State::default());
        let inserted = {
            let mut values = registry().lock().unwrap();
            match values.entry(path.into()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(s.clone());
                    true
                }
                std::collections::hash_map::Entry::Occupied(_) => false,
            }
        };
        assert!(inserted, "duplicate exact-path server task probe");
        Self(path.into(), s)
    }
    pub(super) fn queued(&self, id: u64) -> bool {
        self.1.queued_ids.lock().unwrap().contains(&id)
    }
    pub(super) fn active(&self) -> (usize, usize) {
        (
            self.1.writers.load(Ordering::Acquire),
            self.1.forwarders.load(Ordering::Acquire),
        )
    }
    pub(super) fn returned_tasks(&self) -> Option<(usize, usize)> {
        *self.1.returned_tasks.lock().unwrap()
    }
    pub(super) fn blocked(&self) -> bool {
        self.1.pending_writers.load(Ordering::Acquire) != 0
    }
    pub(super) fn panic_on_next_line(&self) {
        self.1.panic_next_line.store(true, Ordering::Release);
    }
    pub(super) fn writer_panics(&self) -> usize {
        self.1.writer_panics.load(Ordering::Acquire)
    }
    pub(super) fn arm_forwarder_panic(&self) {
        self.1.panic_next_event.store(true, Ordering::Release);
    }
    pub(super) fn forwarder_panics(&self) -> usize {
        self.1.forwarder_panics.load(Ordering::Acquire)
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        registry().lock().unwrap().remove(&self.0);
    }
}
pub(super) struct Running(Option<Arc<State>>, &'static str, AtomicBool);
pub(super) fn running(path: &Path, kind: &'static str) -> Running {
    let s = registry().lock().unwrap().get(path).cloned();
    if let Some(s) = &s {
        if kind == "writer" {
            s.writers.fetch_add(1, Ordering::AcqRel);
        } else {
            s.forwarders.fetch_add(1, Ordering::AcqRel);
        }
    }
    Running(s, kind, AtomicBool::new(false))
}
impl Running {
    pub(super) fn blocked(&self) {
        if let Some(s) = &self.0 {
            if self.1 == "writer" && !self.2.swap(true, Ordering::AcqRel) {
                s.pending_writers.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
    pub(super) fn ready(&self) {
        if let Some(s) = &self.0 {
            if self.2.swap(false, Ordering::AcqRel) {
                s.pending_writers.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.ready();
        if let Some(s) = &self.0 {
            if self.1 == "writer" {
                s.writers.fetch_sub(1, Ordering::AcqRel);
            } else {
                s.forwarders.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

// Called only after the actual forward_events child received a real Hub event.
// Drop the registry mutex before the controlled panic, so its cleanup probe
// and unrelated exact-Core fixtures are never poisoned by this injection.
pub(super) fn forwarder_event(path: &Path) {
    let state = registry().lock().unwrap().get(path).cloned();
    if let Some(state) = state {
        if state.panic_next_event.swap(false, Ordering::AcqRel) {
            state.forwarder_panics.fetch_add(1, Ordering::AcqRel);
            panic!("fixed test-only actual notification forwarder panic");
        }
    }
}

/// Runs only after the actual writer dequeues a line, without a held registry lock.
pub(super) fn writer_line(running: &Running) {
    if let Some(state) = &running.0 {
        if state.panic_next_line.swap(false, Ordering::AcqRel) {
            state.writer_panics.fetch_add(1, Ordering::AcqRel);
            panic!("fixed test-only actual writer panic");
        }
    }
}

#[test]
fn pending_writer_evidence_is_owned_per_writer_and_cleared_on_drop() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("store.json");
    let probe = Probe::new(&path);
    let a = running(&path, "writer");
    let b = running(&path, "writer");
    a.blocked();
    a.blocked(); // same Pending observation cannot double count
    b.ready(); // another connection's completed write cannot clear A
    assert!(probe.blocked());
    a.ready();
    assert!(!probe.blocked());
    a.blocked();
    b.blocked();
    drop(a);
    assert!(probe.blocked(), "B is still a real pending writer");
    drop(b);
    assert!(
        !probe.blocked(),
        "dropping a pending writer releases its evidence"
    );
    assert_eq!(probe.active(), (0, 0));
}

#[test]
fn duplicate_registration_preserves_the_original_server_probe_without_poisoning() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("duplicate-store");
    let probe = Probe::new(&path);
    let duplicate = std::panic::catch_unwind(|| Probe::new(&path));
    let poisoned = registry().is_poisoned();
    // On a broken implementation, retain diagnostics without allowing the
    // original guard's Drop to trigger a second panic while asserting failure.
    if poisoned {
        registry().clear_poison();
    }
    let writer = running(&path, "writer");
    let original_observed = probe.active();
    drop(writer);
    let original_settled = probe.active();
    drop(probe);
    let replacement = Probe::new(&path);
    let replacement_empty = replacement.active();
    drop(replacement);
    assert!(duplicate.is_err());
    assert!(
        !poisoned,
        "reporting a duplicate releases the registry guard first"
    );
    assert_eq!(
        original_observed,
        (1, 0),
        "the live original entry was never replaced"
    );
    assert_eq!(original_settled, (0, 0));
    assert_eq!(
        replacement_empty,
        (0, 0),
        "normal retirement still permits a fresh probe"
    );
}

/// Called after the actual Frames reader has committed a complete line to
/// read-ahead. Test evidence retains numeric IDs only, never request text.
pub(super) fn queued(path: &Path, line: &[u8]) {
    let state = registry().lock().unwrap().get(path).cloned();
    if let Some(state) = state {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) {
            if let Some(id) = value.get("id").and_then(serde_json::Value::as_u64) {
                state.queued_ids.lock().unwrap().insert(id);
            }
        }
    }
}

/// Snapshot inside the actual accept-loop owner after its connection drain.
/// A missing call is also observable; a later zero count cannot invent it.
pub(super) fn returned(path: &Path) {
    let state = registry().lock().unwrap().get(path).cloned();
    if let Some(state) = state {
        let counts = (
            state.writers.load(Ordering::Acquire),
            state.forwarders.load(Ordering::Acquire),
        );
        *state.returned_tasks.lock().unwrap() = Some(counts);
    }
}
