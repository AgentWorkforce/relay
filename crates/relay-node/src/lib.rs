//! The Agent Relay core: the messaging runtime (`relay`) and Relay Connect
//! rooms. `agent-relay-node` (src/cli) is its binary.
pub mod build_info;

/// The version this build reports: the release or Git-identified development
/// build its executable stamped at start-up (`build_info::stamp`). The
/// internal Cargo package version is never presented as a product release.
pub fn version() -> &'static str {
    build_info::get().version
}

/// The Git revision this build was made from, as its executable stamped it.
pub fn build_revision() -> &'static str {
    build_info::get().revision
}

/// The build-time check of `AGENT_RELAY_SITE_URL` and `AGENT_RELAY_URL_SCHEME`
/// (`build.rs`), tested here.
#[cfg(test)]
#[path = "../build_site.rs"]
mod build_site;

pub mod cli;
pub mod platform;
pub mod relay;
pub fn parse_iso_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
}
