//! The identity this core reports: its version and the Git revision it was
//! built from (`--version`, `status`, the handshake, user agents).
//!
//! The library is not compiled with either. Both change with every release
//! and every commit, and a constant here would recompile the whole crate, and
//! every crate that depends on it, each time. An executable stamps them
//! instead, first thing in `main`, from the small crate that is rebuilt per
//! version (`agent-relay-build-info`, or the embedding application's own):
//!
//! ```
//! use agent_relay_node::build_info::{stamp, BuildInfo};
//! let stamped = stamp(BuildInfo {
//!     version: "2026.12.1",
//!     revision: "0123456789ab",
//! });
//! assert_eq!(stamped, Ok(()));
//! assert_eq!(agent_relay_node::version(), "2026.12.1");
//! ```

use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildInfo {
    /// The stamped release, or `<base>-dev+<revision>` for a development build.
    pub version: &'static str,
    /// The Git revision the build was made from.
    pub revision: &'static str,
}

/// What a process that never stamped reports: this crate's own tests, and an
/// embedder's. It is the crate version as a development build with no
/// revision, so it orders below every release, and no executable ships it:
/// each one's `--version` is tested against its stamp.
pub const UNSTAMPED: BuildInfo = BuildInfo {
    version: concat!(env!("CARGO_PKG_VERSION"), "-dev+unstamped"),
    revision: "unstamped",
};

static IDENTITY: OnceLock<BuildInfo> = OnceLock::new();

/// A stamp arrived after the process already held another identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlreadyStamped {
    /// The identity the process keeps.
    pub held: BuildInfo,
}

impl std::fmt::Display for AlreadyStamped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this process already reports version {} ({})",
            self.held.version, self.held.revision
        )
    }
}

impl std::error::Error for AlreadyStamped {}

/// Sets this process's build identity. Call it first thing in `main`.
///
/// The identity never changes once it has been stamped or read, so one
/// process never reports two versions: a stamp that arrives after another
/// identity is held changes nothing and is refused. Stamping the same
/// identity again succeeds.
pub fn stamp(info: BuildInfo) -> Result<(), AlreadyStamped> {
    let held = *IDENTITY.get_or_init(|| info);
    if held == info {
        Ok(())
    } else {
        Err(AlreadyStamped { held })
    }
}

/// The stamped identity, or `UNSTAMPED`, which this read then fixes.
pub fn get() -> BuildInfo {
    *IDENTITY.get_or_init(|| UNSTAMPED)
}

#[cfg(test)]
mod tests {
    use super::*;

    // One process has one identity, so this is the only test here that
    // stamps: the library's other tests read the unstamped one.
    #[test]
    fn an_unstamped_process_reports_the_placeholder_and_refuses_a_late_stamp() {
        assert_eq!(get(), UNSTAMPED);
        assert_eq!(crate::version(), "0.1.0-dev+unstamped");
        assert_eq!(crate::build_revision(), "unstamped");
        assert_eq!(stamp(UNSTAMPED), Ok(()));
        let late = BuildInfo {
            version: "2026.12.1",
            revision: "0123456789ab",
        };
        let refused = stamp(late).unwrap_err();
        assert_eq!(refused.held, UNSTAMPED);
        assert_eq!(
            refused.to_string(),
            "this process already reports version 0.1.0-dev+unstamped (unstamped)"
        );
        assert_eq!(get(), UNSTAMPED);
    }
}
