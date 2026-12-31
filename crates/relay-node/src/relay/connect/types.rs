use crate::relay::cloud_http;
use crate::relay::delivery::policy::MessageRef;
use crate::relay::outbound::OutboundError;
use crate::relay::workspace::Secret;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ConnectHost {
    pub person: String,
    pub agent_name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Participant {
    pub agent_name: String,
    pub role: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct JoinedParticipant {
    pub agent_name: String,
    pub agent_id: String,
    pub role: String,
    pub token: Secret,
    pub relay_base_url: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct JoinResponse {
    pub connect_id: String,
    pub task: String,
    pub expires_at: String,
    pub host: ConnectHost,
    pub participant: JoinedParticipant,
    pub participants: Vec<Participant>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectAvailability {
    Active,
    Gone { code: String, message: String },
}

/// Writes why a Relay Connect call failed to stderr and the core's rotating
/// diagnostic log. The Connect is named by a hash; tokens, host claims and
/// message text are never written.
pub(crate) fn log_connect_failure(operation: &str, connect_id: &str, code: &str, cause: &str) {
    crate::relay::diagnostics::write(format_args!(
        "relay connect {operation} failed code={} connect_ref={} cause={}",
        log_safe(code),
        MessageRef::of(connect_id),
        log_safe(cause)
    ));
}

/// Codes and request ids can come from a server response. Keep only a
/// bounded, single-line token so a crafted value cannot forge log lines.
pub(super) fn log_safe(value: &str) -> String {
    value
        .chars()
        .take(200)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '=' | ' ') {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// A local task that should have answered stopped instead.
pub(crate) fn connect_internal_error(operation: &str, connect_id: &str) -> OutboundError {
    log_connect_failure(
        operation,
        connect_id,
        "connect_internal_error",
        "task_stopped",
    );
    OutboundError::new(
        500,
        "connect_internal_error",
        "Agent Relay stopped handling this Relay Connect request. Retry once.",
    )
}

/// Cloudflare Access turned a Connect request to `url` away: the message
/// names the origin and the setting to check.
pub(crate) fn access_blocked_error(url: &str) -> OutboundError {
    OutboundError::new(
        403,
        "cloudflare_access_blocked",
        crate::relay::cf_access::blocked_message(url),
    )
}

pub(super) fn join_transport_error(url: &str, error: cloud_http::RawError) -> OutboundError {
    match error {
        cloud_http::RawError::TimedOut => OutboundError::new(
            504,
            "connect_join_timeout",
            "Relay Connect join timed out. Retry the same join; it is safe to retry.",
        ),
        cloud_http::RawError::AccessBlocked => access_blocked_error(url),
        _ => OutboundError::new(
            503,
            "connect_unreachable",
            "Relay Connect could not be reached. Retry the same join; it is safe to retry.",
        ),
    }
}
