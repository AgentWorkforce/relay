//! Detects Codex installations with app-server daemon support.

use std::path::{Path, PathBuf};

/// Whether Codex can host a spawned thread here: a spawned thread runs on
/// Codex's app-server daemon, and `codex app-server daemon start` only works
/// for a Codex that manages its daemon (`packages/app-server-daemon`), for
/// the standalone install (`packages/standalone`), or when a daemon was
/// already set up (its control socket). A Codex installed only through npm
/// or a version manager has none, so Codex is not offered there. Files only:
/// whether a daemon happens to be running must not change what the node
/// offers. The package's own binary starts it ([`managed_daemon_executable`]);
/// an older command-line install cannot start the app-server package.
/// On Windows the same packages hold `codex.exe`.
pub fn codex_daemon_possible(home: &Path) -> bool {
    // A daemon already set up, or a managed binary the starter would run:
    // the same predicate as `managed_daemon_executable`, so a dangling link
    // or a file that is not executable is not offered.
    std::fs::symlink_metadata(home.join("app-server-control/app-server-control.sock")).is_ok()
        || managed_daemon_executable(home).is_some()
}

/// The managed packages' binaries under Codex home, the app-server package
/// before the older standalone installer; on Windows, their `codex.exe`
/// first. [`codex_daemon_possible`] and [`managed_daemon_executable`] both
/// read this one list, so the offer and the starter cannot disagree.
fn managed_binaries() -> impl Iterator<Item = &'static str> {
    const UNIX: [&str; 2] = [
        "packages/app-server-daemon/current/bin/codex",
        "packages/standalone/current/codex",
    ];
    const WINDOWS: [&str; 2] = [
        "packages/app-server-daemon/current/bin/codex.exe",
        "packages/standalone/current/codex.exe",
    ];
    let windows: &[&str] = if cfg!(windows) { &WINDOWS } else { &[] };
    windows.iter().chain(UNIX.iter()).copied()
}

/// The managed package's own `codex`. `daemon start` from an older
/// command-line install looks only for `packages/standalone` and exits
/// with "managed standalone Codex install not found" when the home has
/// `packages/app-server-daemon` instead, so the proxy then closes before
/// a thread exists. The app-server package is preferred over the older
/// standalone installer when both are present.
pub fn managed_daemon_executable(home: &Path) -> Option<PathBuf> {
    managed_binaries()
        .map(|path| home.join(path))
        .find(|path| crate::platform::exe::is_executable(path))
}
