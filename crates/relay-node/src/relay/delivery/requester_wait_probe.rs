//! Tests only: one Core Store path, immediately before its requester Gate wait.
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
struct State {
    entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}
static NEXT: Mutex<Vec<(PathBuf, Arc<State>)>> = Mutex::new(Vec::new());
pub(crate) struct Guard(PathBuf, Arc<State>);
pub(crate) fn arm(path: &Path) -> (Guard, tokio::sync::oneshot::Receiver<()>) {
    let (entered, observed) = tokio::sync::oneshot::channel();
    let state = Arc::new(State {
        entered: Mutex::new(Some(entered)),
    });
    let duplicate = {
        let mut next = NEXT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if next.iter().any(|(p, _)| p == path) {
            true
        } else {
            next.push((path.into(), state.clone()));
            false
        }
    };
    assert!(!duplicate, "duplicate requester Gate wait probe");
    (Guard(path.into(), state), observed)
}
pub(super) fn observe(path: &Path) {
    let state = {
        let mut next = NEXT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        next.iter()
            .position(|(p, _)| p == path)
            .map(|i| next.remove(i).1)
    };
    if let Some(state) = state {
        let entered = state
            .entered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(entered) = entered {
            let _ = entered.send(());
        }
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        let removed = {
            let mut next = NEXT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            next.iter()
                .position(|(p, state)| p == &self.0 && Arc::ptr_eq(state, &self.1))
                .map(|i| next.remove(i))
        };
        drop(removed); // sender/waker destruction is outside the registry lock
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn duplicate_and_old_guard_cannot_replace_or_remove_another_waiter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private-store");
        let (old, mut first) = arm(&path);
        assert!(std::panic::catch_unwind(|| arm(&path)).is_err());
        observe(&path);
        assert!(first.try_recv().is_ok());
        let (current, mut second) = arm(&path);
        drop(old);
        assert!(matches!(
            second.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        observe(&path);
        assert!(second.try_recv().is_ok());
        drop(current);
    }
}
