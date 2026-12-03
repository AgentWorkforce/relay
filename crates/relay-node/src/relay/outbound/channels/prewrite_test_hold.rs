//! Exact-Core, test-only pause after ordinary admission and before Writing.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
struct Waiting {
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::watch::Receiver<bool>,
}
fn registry() -> &'static Mutex<HashMap<PathBuf, Waiting>> {
    static V: OnceLock<Mutex<HashMap<PathBuf, Waiting>>> = OnceLock::new();
    V.get_or_init(Default::default)
}
pub(crate) struct Hold {
    path: PathBuf,
    release: tokio::sync::watch::Sender<bool>,
}
impl Drop for Hold {
    fn drop(&mut self) {
        self.release.send_replace(true);
        registry().lock().unwrap().remove(&self.path);
    }
}
pub(crate) fn arm(path: &Path) -> (Hold, tokio::sync::oneshot::Receiver<()>) {
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, waiting) = tokio::sync::watch::channel(false);
    assert!(registry()
        .lock()
        .unwrap()
        .insert(
            path.into(),
            Waiting {
                entered,
                release: waiting
            }
        )
        .is_none());
    (
        Hold {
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
