//! Test-only, path-scoped evidence that actual delivery drain saw live work.
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

static PROBES: Mutex<Vec<(PathBuf, Arc<AtomicUsize>)>> = Mutex::new(Vec::new());

pub(crate) struct DeliveryDrainProbe(PathBuf, Arc<AtomicUsize>);
impl DeliveryDrainProbe {
    pub(crate) fn new(path: &Path) -> Self {
        let count = Arc::new(AtomicUsize::new(0));
        PROBES
            .lock()
            .unwrap()
            .push((path.to_path_buf(), count.clone()));
        Self(path.to_path_buf(), count)
    }
    pub(crate) fn observed_pending(&self) -> bool {
        self.1.load(Ordering::SeqCst) > 0
    }
}
impl Drop for DeliveryDrainProbe {
    fn drop(&mut self) {
        PROBES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(path, count)| path != &self.0 || !Arc::ptr_eq(count, &self.1));
    }
}
pub(super) fn observed_pending(path: &Path) {
    for (_, count) in PROBES.lock().unwrap().iter().filter(|(p, _)| p == path) {
        count.fetch_add(1, Ordering::SeqCst);
    }
}
