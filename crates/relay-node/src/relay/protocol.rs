//! The bridge wire format: JSON-RPC 2.0, one object per line (NDJSON).
//!
//! See `docs/relay-core.md` for the method and event catalogue. Everything a
//! client can observe is here: request and response envelopes, the event
//! notification, and the error model. Error messages are fixed, user-safe
//! sentences; provider bodies, keys and tokens never reach them. The one
//! exception is Relaycast's own 403 passed through to a node-scoped
//! credential, whose code and redacted, bounded message are shown
//! ([`RpcError::from_relaycast_for`]).

use crate::relay::contract::plan::PlanLimitExceeded;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The contract version. A client sends the version it speaks in `hello`;
/// the daemon refuses any other with `bridge_version_mismatch`.
pub const BRIDGE_VERSION: u32 = 2;

/// The longest request line a client may send.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Replies may contain bounded session/transcript pages larger than requests.
pub const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

/// The notification method every event travels under.
pub const EVENT_METHOD: &str = "event";

/// One request line from a client. Its `id` is read from the raw object,
/// where `null` and absent differ: absent makes the request a notification,
/// which the daemon executes without replying.
#[derive(Debug, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// One response line. Exactly one of `result` and `error` is present.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: Value, result: Value) -> Response {
        Response {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, error: RpcError) -> Response {
        Response {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// An event pushed to a subscribed client:
/// `{"jsonrpc":"2.0","method":"event","params":{"topic":…,"seq":…,"data":…}}`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub topic: Topic,
    /// Increases by one per event across all topics, per daemon process; a
    /// client sees gaps for topics it is not subscribed to.
    pub seq: u64,
    pub data: Value,
}

impl Event {
    pub fn notification(&self) -> Value {
        serde_json::json!({"jsonrpc": "2.0", "method": EVENT_METHOD, "params": self})
    }
}

/// Event topics a client subscribes to; `contract::EVENTS` gives each its
/// payload.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    /// The full status snapshot, sent on subscribe and after every change.
    Status,
    /// Append-only activity lines for the UI's log.
    Activity,
    /// The daemon is stopping; the connection closes after this event.
    Shutdown,
    /// A collection changed: `{"what": "agents"|"roster"|…}`; re-fetch it.
    Invalidated,
    /// A notification for the UI to show: `{"title","body","link"}`.
    Notify,
    /// Sign-in progress: the account state, and the link to open.
    SignIn,
}

/// A JSON-RPC error object. `data.kind` is the stable, machine-readable code
/// clients branch on; `message` is safe to show a person.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: ErrorData,
    /// How long the upstream service asked callers to wait (its
    /// `Retry-After`, in seconds). Local only: never sent over JSON-RPC, so
    /// the core contract is unchanged; the outbound HTTP API repeats it as
    /// its own `Retry-After`.
    #[serde(skip)]
    #[schemars(skip)]
    pub retry_after_secs: Option<u64>,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "RPC error {}", self.code)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for RpcError {}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct ErrorData {
    pub kind: ErrorKind,
    /// Whether repeating the same request later can succeed.
    pub retryable: bool,
    /// With `plan_limit_exceeded`: which cap was reached and how full it
    /// is, when Relaycast's refusal said. Absent on every other kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_limit: Option<PlanLimitExceeded>,
    /// With `refused`: why, when the refusal has a typed reason. Absent on
    /// every other kind and on refusals without one, so a client that does
    /// not know the field reads the error as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RefusalReason>,
}

/// Why a native spawn control refused its caller. `kind` stays `refused`;
/// this only says which rule refused it. None of them is retryable.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "other"))]
pub enum RefusalReason {
    /// No such caller, or its secret does not match; the two read alike so
    /// a name cannot be probed.
    ServiceUnknown,
    /// The caller is turned off.
    ServiceDisabled,
    /// The caller's credential expired; rotate it.
    ServiceExpired,
    /// The caller belongs to another workspace than the active one, or the
    /// active one has no workspace id.
    WorkspaceMismatch,
    /// The invocation or agent was not started by this caller.
    NotOwner,
    /// The harness or folder is outside the caller's limits.
    OutsideScope,
    /// A management call from a spawned or session process tree, or from a
    /// client whose process could not be read.
    ManagementPeer,
    /// A reason this build does not know.
    #[serde(other)]
    Other,
}

/// Every error a method can return.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "internal"))]
pub enum ErrorKind {
    ParseError,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
    /// A method other than `hello` arrived before the handshake.
    HandshakeRequired,
    BridgeVersionMismatch,
    /// No workspace key is known.
    NotSignedIn,
    /// A value the daemon refuses on principle (for example a non-https origin).
    Refused,
    /// Relaycast could not be reached, failed on its side (5xx), or
    /// Cloudflare Access in front of the site turned the request away (its
    /// login redirect or block page). All are retryable; an Access block's
    /// message names the service-token setting or policy to fix.
    RelaycastUnreachable,
    /// Relaycast refused the request as made (a 4xx other than those below);
    /// repeating it unchanged cannot succeed.
    RelaycastRefused,
    /// Relaycast rejected the credential.
    Unauthorized,
    /// The workspace's plan cap (devices, agents or humans) is reached;
    /// repeating the request cannot succeed until the plan changes.
    /// `data.plan_limit` carries the counters when Relaycast sent them.
    PlanLimitExceeded,
    RateLimited,
    /// Relaycast, or this computer, has no such resource.
    NotFound,
    Conflict,
    ShuttingDown,
    /// Another change to the same agent or session is still running.
    Busy,
    /// The agent store could not be saved; nothing was changed.
    StoreFailed,
    /// Agent Relay Cloud could not be reached or failed; worth retrying.
    CloudFailed,
    /// Agent Relay Cloud refused the request; repeating it will not help.
    CloudRefused,
    /// Whether this computer's relay already manages a session could not
    /// be read, so it is not given a second identity now.
    FleetUnavailable,
    Internal,
}

impl ErrorKind {
    /// The JSON-RPC numeric code: the reserved range for protocol errors,
    /// `-32000` for everything the daemon itself decides.
    pub fn code(self) -> i64 {
        match self {
            ErrorKind::ParseError => -32700,
            ErrorKind::InvalidRequest => -32600,
            ErrorKind::MethodNotFound => -32601,
            ErrorKind::InvalidParams => -32602,
            ErrorKind::Internal => -32603,
            _ => -32000,
        }
    }

    pub fn retryable(self) -> bool {
        matches!(
            self,
            ErrorKind::RelaycastUnreachable
                | ErrorKind::RateLimited
                | ErrorKind::ShuttingDown
                | ErrorKind::Busy
                | ErrorKind::CloudFailed
                | ErrorKind::FleetUnavailable
        )
    }
}

impl RpcError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> RpcError {
        RpcError {
            code: kind.code(),
            message: message.into(),
            data: ErrorData {
                kind,
                retryable: kind.retryable(),
                plan_limit: None,
                reason: None,
            },
            retry_after_secs: None,
        }
    }

    /// A refusal with a typed reason (`data.reason`); `kind` stays
    /// `refused`, so clients that do not know the reason read it as before.
    pub fn refused_because(reason: RefusalReason, message: impl Into<String>) -> RpcError {
        let mut error = RpcError::new(ErrorKind::Refused, message);
        error.data.reason = Some(reason);
        error
    }

    /// A plan cap reached, with Relaycast's counters when it sent them.
    pub fn plan_limit(details: Option<PlanLimitExceeded>) -> RpcError {
        let message = match &details {
            Some(details) => details.message(),
            None => "This Agent Relay workspace has reached its plan limit. Upgrade its plan or wait for the quota to reset, then try again.".to_string(),
        };
        let mut error = RpcError::new(ErrorKind::PlanLimitExceeded, message);
        error.data.plan_limit = details;
        error
    }

    /// A settings extension's refusal.
    pub fn setting_refused(message: String) -> RpcError {
        RpcError::new(ErrorKind::Refused, message)
    }

    pub fn invalid_params(message: impl Into<String>) -> RpcError {
        RpcError::new(ErrorKind::InvalidParams, message)
    }

    pub fn store(error: &crate::relay::store::StoreError) -> RpcError {
        RpcError::new(ErrorKind::StoreFailed, error.to_string())
    }

    pub fn cloud(error: &crate::relay::cloud_session::CloudError) -> RpcError {
        use crate::relay::cloud_session::CloudError;
        let kind = match error {
            CloudError::SignedOut | CloudError::Rejected => ErrorKind::NotSignedIn,
            CloudError::GateOnly { .. } => ErrorKind::CloudRefused,
            CloudError::Status { status, .. } if (400..500).contains(status) && *status != 429 => {
                ErrorKind::CloudRefused
            }
            CloudError::Status { .. } | CloudError::Unreachable => ErrorKind::CloudFailed,
            // The operator can fix the service token, so this is retryable:
            // cleanup keeps what it could not remove.
            CloudError::AccessBlocked(_) => ErrorKind::CloudFailed,
        };
        RpcError::new(kind, error.to_string())
    }

    /// [`RpcError::from_relaycast`] for a call made with a workspace
    /// credential of `kind`. A workspace key maps exactly as there. A
    /// node-scoped credential is not rejected by a 403 other than the
    /// broker's own (`scope_denied`, `node_mismatch`): such a 403 is
    /// Relaycast's, passed through (a suspended workspace, a node another
    /// owner holds), and leaves the workspace `Pending`, so its answer is
    /// shown rather than "rejected the workspace credential".
    pub fn from_relaycast_for(
        kind: crate::relay::workspace::KeyKind,
        error: &relaycast::RelayError,
    ) -> RpcError {
        use crate::relay::node_credential::{is_node_mismatch, is_scope_denied};
        if let Some(message) = crate::relay::cf_access::relay_error_block(error) {
            return RpcError::new(ErrorKind::RelaycastUnreachable, message);
        }
        match error {
            relaycast::RelayError::Api {
                code,
                message,
                status: 403,
                ..
            } if kind == crate::relay::workspace::KeyKind::NodeScoped
                && !is_scope_denied(error)
                && !is_node_mismatch(error) =>
            {
                RpcError::new(
                    ErrorKind::RelaycastRefused,
                    relaycast_answer(403, code, message),
                )
            }
            error => RpcError::from_relaycast(error),
        }
    }

    /// Maps an SDK failure to a safe error. The SDK's own message can carry a
    /// response body, so it is never forwarded.
    pub fn from_relaycast(error: &relaycast::RelayError) -> RpcError {
        // Cloudflare Access in front of the site: say which variables to set.
        // Retryable, not a refusal: the operator can fix the service token,
        // so cleanup keeps the registration (`integration_cleanup_refused`).
        if let Some(message) = crate::relay::cf_access::relay_error_block(error) {
            return RpcError::new(ErrorKind::RelaycastUnreachable, message);
        }
        match error {
            // A billing-period quota is also HTTP 429, but immediate retries
            // cannot recover it like a short-lived request-rate limit.
            relaycast::RelayError::Api { code, .. } if code == "plan_limit_exceeded" => {
                RpcError::plan_limit(PlanLimitExceeded::from_relaycast(error))
            }
            // A call outside a node credential's scope is unavailable, and a
            // node credential bound to another node name is refused; neither
            // rejects the credential itself.
            error if crate::relay::node_credential::is_scope_denied(error) => RpcError::new(
                ErrorKind::Refused,
                crate::relay::node_credential::UNAVAILABLE,
            ),
            error if crate::relay::node_credential::is_node_mismatch(error) => RpcError::new(
                ErrorKind::Refused,
                "The node credential belongs to another node name.",
            ),
            error if error.is_auth_rejection() => RpcError::new(
                ErrorKind::Unauthorized,
                "Agent Relay rejected the workspace credential.",
            ),
            error if error.is_rate_limited() => RpcError::new(
                ErrorKind::RateLimited,
                "Agent Relay is rate limiting requests.",
            ),
            error if error.is_not_found() => {
                RpcError::new(ErrorKind::NotFound, "Agent Relay has no such resource.")
            }
            error if error.is_conflict() => RpcError::new(
                ErrorKind::Conflict,
                "Agent Relay reported a conflicting change.",
            ),
            relaycast::RelayError::Api { status, .. } if (400..500).contains(status) => {
                RpcError::new(
                    ErrorKind::RelaycastRefused,
                    "Agent Relay refused the request.",
                )
            }
            relaycast::RelayError::Api { .. } => RpcError::new(
                ErrorKind::RelaycastUnreachable,
                "Agent Relay could not complete the request.",
            ),
            relaycast::RelayError::Http(_)
            | relaycast::RelayError::WebSocket(_)
            | relaycast::RelayError::NotConnected => RpcError::new(
                ErrorKind::RelaycastUnreachable,
                "Agent Relay could not be reached.",
            ),
            // The SDK's own node socket turned the registration down. The
            // core registers over its own socket (sdk_gaps), so this is not
            // expected here; it follows the SDK's verdict on retrying.
            relaycast::RelayError::RegistrationRejected {
                retryable: true, ..
            } => RpcError::new(
                ErrorKind::RelaycastUnreachable,
                "Agent Relay could not complete the node registration.",
            ),
            relaycast::RelayError::RegistrationRejected { .. } => RpcError::new(
                ErrorKind::RelaycastRefused,
                "Agent Relay refused the node registration.",
            ),
            // A response the SDK could not read, or an origin it could not
            // parse, does not change on retry.
            relaycast::RelayError::Json(_)
            | relaycast::RelayError::InvalidResponse(_)
            | relaycast::RelayError::Url(_) => RpcError::new(
                ErrorKind::Internal,
                "Agent Relay sent a response this core could not read.",
            ),
        }
    }
}

/// Relaycast's answer, passed through Control's broker to a node-scoped
/// credential: its status, its code and its message. The code is kept to a
/// bounded single-line token; the message is redacted of anything shaped
/// like a credential, URL or secret field and bounded, and is left out when
/// it quotes a body the SDK could not read (`invalid_response_body`).
fn relaycast_answer(status: u16, code: &str, message: &str) -> String {
    let code: String = code
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '?'
            }
        })
        .collect();
    let message = if code == "invalid_response_body" {
        String::new()
    } else {
        let redacted = crate::relay::harness::diagnostics::redact(message);
        let bounded: String = redacted.chars().take(200).collect();
        let trimmed = bounded.trim().trim_end_matches('.');
        if trimmed.is_empty() {
            String::new()
        } else {
            format!(": {trimmed}")
        }
    };
    format!("Agent Relay answered {status} {code}{message}. The node credential is not rejected; Agent Relay checks again.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::contract::plan::PlanLimitKind;
    use serde_json::json;

    #[test]
    fn errors_carry_a_stable_kind_and_json_rpc_code() {
        let error = RpcError::new(ErrorKind::MethodNotFound, "No such method.");
        let value = serde_json::to_value(Response::err(json!(7), error)).unwrap();
        assert_eq!(
            value,
            json!({"jsonrpc":"2.0","id":7,"error":{"code":-32601,"message":"No such method.","data":{"kind":"method_not_found","retryable":false}}})
        );
    }

    #[test]
    fn events_are_json_rpc_notifications() {
        let event = Event {
            topic: Topic::Status,
            seq: 3,
            data: json!({"revision": 1}),
        };
        assert_eq!(
            event.notification(),
            json!({"jsonrpc":"2.0","method":"event","params":{"topic":"status","seq":3,"data":{"revision":1}}})
        );
    }

    #[test]
    fn only_cloud_failures_that_can_pass_are_retryable() {
        use crate::relay::cloud_session::CloudError;
        let refused = RpcError::cloud(&CloudError::Status {
            status: 403,
            message: None,
            code: None,
        });
        assert_eq!(refused.data.kind, ErrorKind::CloudRefused);
        assert!(!refused.data.retryable);
        let busy = RpcError::cloud(&CloudError::Status {
            status: 503,
            message: None,
            code: None,
        });
        assert!(busy.data.retryable);
        assert!(
            RpcError::cloud(&CloudError::Status {
                status: 429,
                message: None,
                code: None,
            })
            .data
            .retryable
        );
        assert_eq!(
            RpcError::cloud(&CloudError::Rejected).data.kind,
            ErrorKind::NotSignedIn
        );
    }

    #[test]
    fn relaycast_failures_never_forward_the_provider_message() {
        let error = relaycast::RelayError::api("bad_key", "key rk_live_secret is revoked", 401);
        let mapped = RpcError::from_relaycast(&error);
        assert_eq!(mapped.data.kind, ErrorKind::Unauthorized);
        assert!(!mapped.message.contains("rk_live_"));
        let server = relaycast::RelayError::api("oops", "stack trace", 503);
        assert!(RpcError::from_relaycast(&server).data.retryable);
    }

    #[test]
    fn broker_refusals_of_a_node_credential_do_not_reject_it() {
        let scope = relaycast::RelayError::api("scope_denied", "sh_wk_secret out of scope", 403);
        let mapped = RpcError::from_relaycast(&scope);
        assert_eq!(mapped.data.kind, ErrorKind::Refused);
        assert!(!mapped.message.contains("sh_wk_"));
        let mismatch = relaycast::RelayError::api("node_mismatch", "other node", 403);
        assert_eq!(
            RpcError::from_relaycast(&mismatch).data.kind,
            ErrorKind::Refused
        );
        let invalid = relaycast::RelayError::api("token_invalid", "revoked", 401);
        assert_eq!(
            RpcError::from_relaycast(&invalid).data.kind,
            ErrorKind::Unauthorized
        );
        let outage = relaycast::RelayError::api("relaycast_unavailable", "down", 502);
        assert!(RpcError::from_relaycast(&outage).data.retryable);
    }

    /// A 403 Relaycast passed through to a node credential (a suspended
    /// workspace) leaves it `Pending`, so it reads as Relaycast's answer,
    /// never as a rejected credential; a workspace key maps as before.
    #[test]
    fn a_passed_through_403_shows_relaycasts_answer_to_a_node_credential() {
        use crate::relay::workspace::KeyKind;
        let suspended = relaycast::RelayError::api(
            "workspace_suspended",
            "Workspace is suspended. key=sh_wk_secret",
            403,
        );
        let mapped = RpcError::from_relaycast_for(KeyKind::NodeScoped, &suspended);
        assert_eq!(mapped.data.kind, ErrorKind::RelaycastRefused);
        assert!(!mapped.data.retryable);
        assert!(
            mapped.message.starts_with(
                "Agent Relay answered 403 workspace_suspended: Workspace is suspended."
            ),
            "{}",
            mapped.message
        );
        assert!(
            !mapped.message.contains("rejected the"),
            "{}",
            mapped.message
        );
        assert!(!mapped.message.contains("sh_wk_"), "{}", mapped.message);

        // The broker's own 403s and a 401 map as from_relaycast does.
        for (code, status) in [
            ("scope_denied", 403),
            ("node_mismatch", 403),
            ("token_invalid", 401),
        ] {
            let error = relaycast::RelayError::api(code, "synthetic", status);
            let node = RpcError::from_relaycast_for(KeyKind::NodeScoped, &error);
            let plain = RpcError::from_relaycast(&error);
            assert_eq!(
                (node.data.kind, node.message),
                (plain.data.kind, plain.message)
            );
        }

        // A workspace key: unchanged.
        let workspace = RpcError::from_relaycast_for(KeyKind::Workspace, &suspended);
        let plain = RpcError::from_relaycast(&suspended);
        assert_eq!(workspace.data.kind, ErrorKind::Unauthorized);
        assert_eq!(
            workspace.message,
            "Agent Relay rejected the workspace credential."
        );
        assert_eq!(workspace.message, plain.message);

        // A body the SDK could not read is not quoted.
        let unreadable = relaycast::RelayError::api(
            "invalid_response_body",
            "unexpected; body: <html>secret</html>",
            403,
        );
        let mapped = RpcError::from_relaycast_for(KeyKind::NodeScoped, &unreadable);
        assert!(!mapped.message.contains("html"), "{}", mapped.message);
    }

    #[test]
    fn plan_quota_is_actionable_and_not_transient_throttling() {
        let error =
            relaycast::RelayError::api("plan_limit_exceeded", "private body rk_live_secret", 429);
        let mapped = RpcError::from_relaycast(&error);
        assert_eq!(mapped.data.kind, ErrorKind::PlanLimitExceeded);
        assert!(!mapped.data.retryable);
        assert_eq!(
            mapped.data.plan_limit, None,
            "a body without counters is not typed"
        );
        assert_eq!(mapped.message, "This Agent Relay workspace has reached its plan limit. Upgrade its plan or wait for the quota to reset, then try again.");
        assert!(!mapped.message.contains("rk_live_secret"));
        let wire = serde_json::to_value(&mapped).unwrap();
        assert!(wire["data"].get("plan_limit").is_none(), "{wire}");

        let structured = relaycast::RelayError::Api {
            code: "plan_limit_exceeded".into(),
            message: "private body rk_live_secret".into(),
            status: 429,
            request_id: None,
            attempts: 1,
            retry_after_ms: None,
            details: Some(
                json!({"ok": false, "error": {"code": "plan_limit_exceeded", "message": "rk_live_secret", "limit": "agents", "max": 15, "current": 15, "plan": "intro"}}),
            ),
        };
        let mapped = RpcError::from_relaycast(&structured);
        assert_eq!(mapped.data.kind, ErrorKind::PlanLimitExceeded);
        assert!(!mapped.data.retryable);
        let details = mapped.data.plan_limit.clone().unwrap();
        assert_eq!(
            (
                details.limit,
                details.max,
                details.current,
                details.plan.as_str()
            ),
            (PlanLimitKind::Agents, 15, 15, "intro")
        );
        assert_eq!(mapped.message, "This workspace is using 15 of 15 agents on the Intro plan. Upgrade the plan to add more.");
        let wire = serde_json::to_value(&mapped).unwrap();
        assert_eq!(
            wire["data"]["plan_limit"],
            json!({"limit": "agents", "max": 15, "current": 15, "plan": "intro"})
        );
        assert!(!wire.to_string().contains("rk_live_secret"));
        // A client of an older contract reads the data without the field.
        let older: ErrorData =
            serde_json::from_value(json!({"kind": "plan_limit_exceeded", "retryable": false}))
                .unwrap();
        assert_eq!(older.plan_limit, None);

        let transient = RpcError::from_relaycast(&relaycast::RelayError::api(
            "rate_limit_exceeded",
            "private body",
            429,
        ));
        assert_eq!(transient.data.kind, ErrorKind::RateLimited);
        assert!(transient.data.retryable);
    }

    #[test]
    fn a_request_relaycast_refuses_is_not_retryable() {
        for status in [400, 422] {
            let error = relaycast::RelayError::api("invalid", "bad metadata", status);
            let mapped = RpcError::from_relaycast(&error);
            assert_eq!(mapped.data.kind, ErrorKind::RelaycastRefused, "{status}");
            assert!(!mapped.data.retryable, "{status}");
        }
        let unreadable = relaycast::RelayError::InvalidResponse("<html>".into());
        let mapped = RpcError::from_relaycast(&unreadable);
        assert_eq!(mapped.data.kind, ErrorKind::Internal);
        assert!(!mapped.data.retryable);
    }

    /// The operator can fix a refused service token, so an Access block is
    /// retryable and agent removal keeps the integration for its retry.
    #[test]
    fn an_access_block_is_retryable() {
        let blocked = relaycast::RelayError::Api {
            code: "invalid_response_body".into(),
            message: "Server returned a non-JSON 403 response: expected value; body: <!DOCTYPE html><html><head><title>Forbidden | Cloudflare Access</title>".into(),
            status: 403,
            request_id: None,
            attempts: 1,
            retry_after_ms: None,
            details: None,
        };
        for mapped in [
            RpcError::from_relaycast(&blocked),
            RpcError::from_relaycast_for(crate::relay::workspace::KeyKind::NodeScoped, &blocked),
        ] {
            assert_eq!(mapped.data.kind, ErrorKind::RelaycastUnreachable);
            assert!(mapped.data.retryable);
            assert!(mapped.message.starts_with("blocked by Cloudflare Access"));
        }
    }
}
