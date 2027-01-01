//! The identity of this build: the stamped release, or a Git-identified
//! development build, and the Git revision it was built from (`stamp.rs`).
//!
//! The default `production-binaries` feature makes this crate a dependency
//! of the entire `agent-relay-node` package, including its library. Embedders
//! that disable that feature can reuse the library across version changes
//! by supplying their own identity at start-up via
//! `agent_relay_node::build_info::stamp`.

/// The stamped release (AGENT_RELAY_PROBE_VERSION), or a Git-identified
/// development build. The internal Cargo package version is never presented
/// as a separate product release.
pub const VERSION: &str = env!("RELAY_DESKTOP_VERSION");
/// The Git revision this build was made from.
pub const BUILD_REVISION: &str = env!("RELAY_DESKTOP_REVISION");

#[path = "../build_version.rs"]
mod build_version;
pub use build_version::development_version;
