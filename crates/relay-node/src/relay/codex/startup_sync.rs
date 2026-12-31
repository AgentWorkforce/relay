//! Reconcile the node once a deferred Codex executable becomes available.

use super::CodexConfig;
use crate::relay::daemon::Core;
use std::sync::Arc;

pub(crate) fn attach(config: &CodexConfig, core: &Arc<Core>) {
    let Some(probe) = config.startup_executable.clone() else {
        return;
    };
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        core.hub.activity(
            crate::relay::state::Level::Warning,
            "Deferred Codex discovery cannot refresh spawning without an async runtime.",
        );
        return;
    };
    let watcher = Arc::downgrade(core);
    // wait() also observes a publication that raced with attachment. No strong
    // Core reference is held while an uninterruptible filesystem probe waits.
    let started = std::thread::Builder::new()
        .name("codex-spawn-ready".into())
        .spawn(move || {
            if probe.wait().is_some() {
                runtime.spawn(async move {
                    if let Some(core) = watcher.upgrade() {
                        core.sync_spawn_node().await;
                    }
                });
            }
        });
    if started.is_err() {
        core.hub.activity(
            crate::relay::state::Level::Warning,
            "Could not watch deferred Codex discovery to refresh spawning.",
        );
    }
}

#[cfg(all(test, unix))]
mod tests;
