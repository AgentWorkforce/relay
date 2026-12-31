//! Reconcile the node once a deferred Codex executable becomes available.

use super::CodexConfig;
use crate::relay::daemon::Core;
use std::sync::Arc;

pub(crate) fn attach(config: &CodexConfig, core: &Arc<Core>) {
    let Some(probe) = config.startup_executable.clone() else {
        return;
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let core = Arc::downgrade(core);
    // wait() also observes a publication that raced with attachment. No strong
    // Core reference is held while an uninterruptible filesystem probe waits.
    let _ = std::thread::Builder::new()
        .name("codex-spawn-ready".into())
        .spawn(move || {
            if probe.wait().is_some() {
                runtime.spawn(async move {
                    if let Some(core) = core.upgrade() {
                        core.sync_spawn_node().await;
                    }
                });
            }
        });
}

#[cfg(all(test, unix))]
mod tests;
