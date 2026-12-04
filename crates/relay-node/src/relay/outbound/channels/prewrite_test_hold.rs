//! Exact-Core, test-only pause after ordinary admission and before Writing.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};
struct Waiting {
    identity: Arc<()>,
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::watch::Receiver<bool>,
}
fn registry() -> &'static Mutex<HashMap<PathBuf, Waiting>> {
    static V: OnceLock<Mutex<HashMap<PathBuf, Waiting>>> = OnceLock::new();
    V.get_or_init(Default::default)
}
pub(crate) struct Hold {
    identity: Arc<()>,
    path: PathBuf,
    release: tokio::sync::watch::Sender<bool>,
}
impl Drop for Hold {
    fn drop(&mut self) {
        self.release.send_replace(true);
        let mut map = registry().lock().unwrap();
        if map
            .get(&self.path)
            .is_some_and(|entry| Arc::ptr_eq(&entry.identity, &self.identity))
        {
            map.remove(&self.path);
        }
    }
}
pub(crate) fn arm(path: &Path) -> (Hold, tokio::sync::oneshot::Receiver<()>) {
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, waiting) = tokio::sync::watch::channel(false);
    let identity = Arc::new(());
    let inserted = {
        let mut map = registry().lock().unwrap();
        match map.entry(path.into()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Waiting {
                    identity: identity.clone(),
                    entered,
                    release: waiting,
                });
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    };
    assert!(inserted, "duplicate channel prewrite hold");
    (
        Hold {
            identity,
            path: path.into(),
            release,
        },
        observed,
    )
}
pub(super) async fn wait(path: &Path) {
    let waiting = registry().lock().unwrap().remove(path);
    if let Some(mut waiting) = waiting {
        let _ = waiting.entered.send(());
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            drop(waiting.release.wait_for(|released| *released).await);
        })
        .await
        .expect("channel prewrite hold safety expired");
    }
}

#[tokio::test]
async fn n10_duplicate_hold_preserves_original_and_old_drop_keeps_replacement() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("channel");
    let (old, entered) = arm(&path);
    assert!(std::panic::catch_unwind(|| arm(&path)).is_err());
    let waiting = tokio::spawn({
        let path = path.clone();
        async move { wait(&path).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    let (new, entered) = arm(&path);
    drop(old);
    tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    let waiting = tokio::spawn({
        let path = path.clone();
        async move { wait(&path).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered)
        .await
        .unwrap()
        .unwrap();
    assert!(!waiting.is_finished());
    drop(new);
    tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
}
