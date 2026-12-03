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
    blocked: AtomicBool,
}
fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<State>>> {
    static V: OnceLock<Mutex<HashMap<PathBuf, Arc<State>>>> = OnceLock::new();
    V.get_or_init(Default::default)
}
pub(super) struct Probe(PathBuf, Arc<State>);
impl Probe {
    pub(super) fn new(path: &Path) -> Self {
        let s = Arc::new(State::default());
        assert!(registry()
            .lock()
            .unwrap()
            .insert(path.into(), s.clone())
            .is_none());
        Self(path.into(), s)
    }
    pub(super) fn active(&self) -> (usize, usize) {
        (
            self.1.writers.load(Ordering::Acquire),
            self.1.forwarders.load(Ordering::Acquire),
        )
    }
    pub(super) fn blocked(&self) -> bool {
        self.1.blocked.load(Ordering::Acquire)
    }
}
impl Drop for Probe {
    fn drop(&mut self) {
        registry().lock().unwrap().remove(&self.0);
    }
}
pub(super) struct Running(Option<Arc<State>>, &'static str);
pub(super) fn running(path: &Path, kind: &'static str) -> Running {
    let s = registry().lock().unwrap().get(path).cloned();
    if let Some(s) = &s {
        if kind == "writer" {
            s.writers.fetch_add(1, Ordering::AcqRel);
        } else {
            s.forwarders.fetch_add(1, Ordering::AcqRel);
        }
    }
    Running(s, kind)
}
impl Running {
    pub(super) fn blocked(&self) {
        if let Some(s) = &self.0 {
            s.blocked.store(true, Ordering::Release);
        }
    }
    pub(super) fn ready(&self) {
        if let Some(s) = &self.0 {
            s.blocked.store(false, Ordering::Release);
        }
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        if let Some(s) = &self.0 {
            if self.1 == "writer" {
                s.writers.fetch_sub(1, Ordering::AcqRel);
            } else {
                s.forwarders.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}
