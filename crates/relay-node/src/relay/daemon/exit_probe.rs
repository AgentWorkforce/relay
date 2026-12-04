//! Test-only observation at the actual runner-return boundary, scoped by Store.
use super::Core;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
type Callback = Arc<dyn Fn(&Core, bool) + Send + Sync>;
static OBSERVERS: Mutex<Vec<(PathBuf, Callback)>> = Mutex::new(Vec::new());
pub(crate) struct ExitProbe(PathBuf, Callback);
impl ExitProbe {
    pub(crate) fn new(path: &Path, observe: impl Fn(&Core, bool) + Send + Sync + 'static) -> Self {
        let observe: Callback = Arc::new(observe);
        OBSERVERS
            .lock()
            .unwrap()
            .push((path.to_path_buf(), observe.clone()));
        Self(path.to_path_buf(), observe)
    }
}
impl Drop for ExitProbe {
    fn drop(&mut self) {
        OBSERVERS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(path, observe)| path != &self.0 || !Arc::ptr_eq(observe, &self.1));
    }
}
pub(super) fn exiting(core: &Core, success: bool) {
    let observers: Vec<_> = OBSERVERS
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path == &core.store.path())
        .map(|(_, observe)| observe.clone())
        .collect();
    for observe in observers {
        observe(core, success);
    }
}
