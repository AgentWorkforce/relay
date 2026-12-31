//! The identity of this build: the stamped release, or a Git-identified
//! development build, and the Git revision it was built from (`stamp.rs`).
//!
//! This crate is rebuilt for every release and every commit, so only an
//! executable's own package depends on it. `agent-relay-node`'s library does
//! not: it is told the identity at start-up
//! (`agent_relay_node::build_info::stamp`), so its build output is reused
//! from one version to the next.

/// The stamped release (AGENT_RELAY_PROBE_VERSION), or a Git-identified
/// development build. The internal Cargo package version is never presented
/// as a separate product release.
pub const VERSION: &str = env!("RELAY_DESKTOP_VERSION");
/// The Git revision this build was made from.
pub const BUILD_REVISION: &str = env!("RELAY_DESKTOP_REVISION");

#[path = "../build_version.rs"]
mod build_version;
pub use build_version::development_version;
