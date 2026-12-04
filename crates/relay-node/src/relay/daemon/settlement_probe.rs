//! Test-only, path-scoped witness of the actual daemon grace deadline.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::time::Instant;

type Deadline = Arc<Mutex<Option<(Instant, Instant)>>>;
static PROBES: Mutex<Vec<(PathBuf, Deadline)>> = Mutex::new(Vec::new());

pub(crate) struct SettlementProbe(PathBuf, Deadline);
impl SettlementProbe {
    pub(crate) fn new(path: &Path) -> Self {
        let deadline = Arc::new(Mutex::new(None));
        PROBES
            .lock()
            .unwrap()
            .push((path.to_path_buf(), deadline.clone()));
        Self(path.to_path_buf(), deadline)
    }
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.1.lock().unwrap().map(|(_, deadline)| deadline)
    }
    pub(crate) fn timing(&self) -> Option<(Instant, Instant)> {
        *self.1.lock().unwrap()
    }
}
impl Drop for SettlementProbe {
    fn drop(&mut self) {
        PROBES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(path, deadline)| path != &self.0 || !Arc::ptr_eq(deadline, &self.1));
    }
}
pub(super) fn armed(path: &Path, started: Instant, deadline: Instant) {
    for (_, observed) in PROBES.lock().unwrap().iter().filter(|(p, _)| p == path) {
        *observed.lock().unwrap() = Some((started, deadline));
    }
}
