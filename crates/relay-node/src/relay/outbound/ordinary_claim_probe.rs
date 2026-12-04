//! Tests only: a private Store-path scoped stop immediately before the real ordinary claim.
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
static WAITERS: Mutex<Vec<(PathBuf, u8, Arc<()>, Box<dyn FnOnce() + Send>)>> =
    Mutex::new(Vec::new());
pub(crate) struct Guard(PathBuf, u8, Arc<()>);
pub(crate) fn arm(path: &Path, action: impl FnOnce() + Send + 'static) -> Guard {
    arm_at(path, 0, action)
}
pub(crate) fn arm_after_claim(path: &Path, action: impl FnOnce() + Send + 'static) -> Guard {
    arm_at(path, 1, action)
}
pub(crate) fn arm_store_wait(path: &Path, action: impl FnOnce() + Send + 'static) -> Guard {
    arm_at(path, 2, action)
}
// Enables only this fixture's listener after the actual connect-refused branch.
// The callback never manufactures a transport result or changes its retry key.
pub(crate) fn arm_after_connect_refusal(
    path: &Path,
    action: impl FnOnce() + Send + 'static,
) -> Guard {
    arm_at(path, 3, action)
}

thread_local! {
    static CLAIM_LOCK: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn within_claim<T>(path: &Path, body: impl FnOnce() -> T) -> T {
    struct Restore(Option<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CLAIM_LOCK.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let previous = CLAIM_LOCK.with(|slot| slot.replace(Some(lock_path.into())));
    let _restore = Restore(previous);
    body()
}

// Only the real ordinary-claim thread and its exact Store lock can emit this
// stage. Other Store producers, paths and task entry never count as contention.
pub(crate) fn try_store_lock(file: &std::fs::File, path: &Path) -> Option<std::io::Result<()>> {
    use fs2::FileExt;
    if !CLAIM_LOCK.with(|slot| slot.borrow().as_deref() == Some(path)) {
        return None;
    }
    match file.try_lock_exclusive() {
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            // Preserve the original exact Path rather than reconstructing it
            // from a potentially lossy string representation.
            CLAIM_LOCK.with(|_| {
                let action = {
                    let mut waiters = WAITERS.lock().unwrap();
                    waiters
                        .iter()
                        .position(|(p, stage, _, _)| {
                            let mut expected = p.as_os_str().to_os_string();
                            expected.push(".lock");
                            *stage == 2 && Path::new(&expected) == path
                        })
                        .map(|i| waiters.remove(i).3)
                };
                if let Some(action) = action {
                    action();
                }
            });
            None // continue into the unchanged real blocking acquisition loop
        }
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => None,
        result => Some(result),
    }
}

fn arm_at(path: &Path, after: u8, action: impl FnOnce() + Send + 'static) -> Guard {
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
    observe_at(path, 0);
}
pub(super) fn observe_after_claim(path: &Path) {
    observe_at(path, 1);
}
pub(super) fn observe_after_connect_refusal(path: &Path) {
    observe_at(path, 3);
}
fn observe_at(path: &Path, after: u8) {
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
