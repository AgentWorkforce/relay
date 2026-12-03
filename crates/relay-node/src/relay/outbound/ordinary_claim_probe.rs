//! Tests only: a private Store-path scoped stop immediately before the real ordinary claim.
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
static WAITERS: Mutex<Vec<(PathBuf, bool, Arc<()>, Box<dyn FnOnce() + Send>)>> =
    Mutex::new(Vec::new());
pub(crate) struct Guard(PathBuf, bool, Arc<()>);
pub(crate) fn arm(path: &Path, action: impl FnOnce() + Send + 'static) -> Guard {
    arm_at(path, false, action)
}
pub(crate) fn arm_after_claim(path: &Path, action: impl FnOnce() + Send + 'static) -> Guard {
    arm_at(path, true, action)
}
fn arm_at(path: &Path, after: bool, action: impl FnOnce() + Send + 'static) -> Guard {
    let mut waiters = WAITERS.lock().unwrap();
    if waiters
        .iter()
        .any(|(p, stage, _, _)| p == path && *stage == after)
    {
        drop(waiters);
        panic!("duplicate ordinary claim probe");
    }
    let identity = Arc::new(());
    waiters.push((path.into(), after, identity.clone(), Box::new(action)));
    Guard(path.into(), after, identity)
}
pub(super) fn observe(path: &Path) {
    observe_at(path, false);
}
pub(super) fn observe_after_claim(path: &Path) {
    observe_at(path, true);
}
fn observe_at(path: &Path, after: bool) {
    let action = {
        let mut waiters = WAITERS.lock().unwrap();
        waiters
            .iter()
            .position(|(p, stage, _, _)| p == path && *stage == after)
            .map(|i| waiters.remove(i).3)
    };
    if let Some(action) = action {
        action();
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        let removed = {
            let mut waiters = WAITERS.lock().unwrap();
            waiters
                .iter()
                .position(|(p, stage, id, _)| {
                    p == &self.0 && *stage == self.1 && Arc::ptr_eq(id, &self.2)
                })
                .map(|i| waiters.remove(i))
        };
        drop(removed);
    }
}

#[test]
fn n10_consumed_guard_cannot_cancel_replacement_and_callbacks_drop_outside_registry() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("ordinary");
    let old = arm(&path, || {});
    observe(&path);
    let called = Arc::new(AtomicBool::new(false));
    let hit = called.clone();
    let new = arm(&path, move || {
        hit.store(true, Ordering::SeqCst);
    });
    drop(old);
    observe(&path);
    assert!(called.load(Ordering::SeqCst));
    drop(new);
    struct OnDrop(Arc<AtomicBool>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
            let unlocked = loop {
                if WAITERS.try_lock().is_ok() {
                    break true;
                }
                if std::time::Instant::now() >= until {
                    break false;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            };
            self.0.store(unlocked, Ordering::SeqCst);
        }
    }
    let outside = Arc::new(AtomicBool::new(false));
    let owned = OnDrop(outside.clone());
    let unused = arm(&path, move || drop(owned));
    drop(unused);
    assert!(
        outside.load(Ordering::SeqCst),
        "captured destructors run without WAITERS held"
    );
}
