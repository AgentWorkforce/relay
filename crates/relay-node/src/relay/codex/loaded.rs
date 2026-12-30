//! Loaded-thread discovery through the shared app-server proxy.

use super::{app_server, processes, CodexConfig, CodexRunner, ProcessTable, SystemRunner};
use std::collections::BTreeSet;

/// The threads the shared app-server has loaded now; none when no trusted
/// Codex runs.
pub fn app_server_loaded(
    config: &CodexConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> BTreeSet<String> {
    loaded_threads(config, table, uid, &SystemRunner)
}

/// The threads the shared app-server has loaded, through a live Codex's
/// proxy; none when no Codex runs.
fn loaded_threads(
    config: &CodexConfig,
    table: &dyn ProcessTable,
    uid: u32,
    runner: &dyn CodexRunner,
) -> BTreeSet<String> {
    try_loaded_threads(config, table, uid, runner).unwrap_or_default()
}

/// `loaded_threads`, or why the app-server could not be asked.
pub(super) fn try_loaded_threads(
    config: &CodexConfig,
    table: &dyn ProcessTable,
    uid: u32,
    runner: &dyn CodexRunner,
) -> Result<BTreeSet<String>, String> {
    let executable = processes::running_executable(table, uid)
        .ok_or_else(|| "no trusted Codex is running".to_string())?;
    let mut stream = runner
        .proxy_in_home(&executable, &config.home, &config.sqlite_home)
        .map_err(|error| format!("its proxy did not start: {:?}", error.kind()))?;
    app_server::try_loaded_threads(stream.as_mut(), app_server::LOADED_TIMEOUT)
        .map(|loaded| loaded.into_iter().map(|id| id.to_lowercase()).collect())
        .map_err(|error| format!("it did not answer: {:?}", error.kind()))
}
