//! Accountless, session-scoped Relay Connect credentials and delivery.
//!
//! These credentials deliberately never enter `Store::registrations` or its
//! name-keyed token map: an existing team agent may have the same name, and
//! Cloud identity reconciliation and workspace-key removal only see team
//! registrations.

mod client;
pub mod control;
pub mod desktop_seat;
mod ledger;
mod lifecycle;
mod poll;
mod poll_delivery;
mod reply_hint;
mod session;
mod state;
mod state_records;
#[cfg(test)]
mod tests;
mod types;
mod url;

pub(crate) use client::CONNECT_JOIN_TIMEOUT;
pub use client::{CloudJoinClient, ConnectJoinClient};
pub(crate) use lifecycle::ExpiryCheck;
pub(crate) use session::{control_send_hash, control_send_slot, ControlSendStart};
pub use session::{ConnectSession, ConnectTransport};
pub use state::ConnectState;
pub(crate) use types::{access_blocked_error, connect_internal_error, log_connect_failure};
pub use types::{ConnectAvailability, ConnectHost, JoinResponse, JoinedParticipant, Participant};
pub(crate) use url::{connect_id, connect_site, join_request_hash_at};

pub const CONNECT_STORE_FILE: &str = "connect-sessions.json";
