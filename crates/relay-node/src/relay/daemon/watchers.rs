use super::Core;
use std::sync::Arc;
use tokio::task::JoinHandle;

/// Background session work has one shutdown boundary.
pub(super) struct Watchers(Vec<JoinHandle<()>>);

pub(super) fn start(core: &Arc<Core>) -> Watchers {
    Watchers(vec![
        tokio::spawn(crate::relay::local_methods::watch(core.clone())),
        tokio::spawn(crate::relay::files::store::sweeper_owned(core.clone())),
    ])
}

impl Watchers {
    /// Stop top-level producers before observing the Core writer count.
    /// Discovery's nested producer has its own pre-spawn lease: aborting the
    /// top wrapper cannot hide a child still polling toward a blocking write.
    pub(super) async fn stop(mut self) -> bool {
        let mut healthy = true;
        for task in &self.0 {
            task.abort();
        }
        for task in self.0.drain(..) {
            if let Err(error) = task.await {
                healthy &= error.is_cancelled();
                if error.is_panic() {
                    crate::relay::server::discard_panic_payload(error.into_panic());
                }
            }
        }
        healthy
    }
}

#[cfg(test)]
mod tests;

impl Drop for Watchers {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}
