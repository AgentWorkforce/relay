//! Tests only: a private Store-path scoped stop immediately before the real ordinary claim.
use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};
static WAITERS: Mutex<Vec<(PathBuf, Box<dyn FnOnce() + Send>)>> = Mutex::new(Vec::new());
pub(crate) struct Guard(PathBuf);
pub(crate) fn arm(path: &Path, action: impl FnOnce() + Send + 'static) -> Guard {
    let mut waiters = WAITERS.lock().unwrap();
    assert!(
        !waiters.iter().any(|(p, _)| p == path),
        "duplicate ordinary claim probe"
    );
    waiters.push((path.into(), Box::new(action)));
    Guard(path.into())
}
pub(super) fn observe(path: &Path) {
    let action = {
        let mut waiters = WAITERS.lock().unwrap();
        waiters
            .iter()
            .position(|(p, _)| p == path)
            .map(|i| waiters.remove(i).1)
    };
    if let Some(action) = action {
        action();
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        WAITERS.lock().unwrap().retain(|(p, _)| p != &self.0);
    }
}
