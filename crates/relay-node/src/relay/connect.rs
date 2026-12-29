//! Accountless, session-scoped Relay Connect credentials and delivery.
//!
//! These credentials deliberately never enter `Store::registrations` or its
//! name-keyed token map: an existing team agent may have the same name, and
//! Cloud identity reconciliation and workspace-key removal only see team
//! registrations.

use crate::platform::fs::{create_private_dir, write_atomic_outcome, AtomicWriteError};
use crate::relay::client;
use crate::relay::cloud_http;
use crate::relay::codex::processes::needs_probe_reply_client;
use crate::relay::connect_presence::{read_cloud_expiry, read_cloud_roster, RosterEntry};
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::{self, Decision, MessageRef};
use crate::relay::delivery::{preview, DeliveryActivity, DeliveryOutcome, DeliverySettlement};
use crate::relay::inject::InjectOutcome;
use crate::relay::outbound::OutboundError;
use crate::relay::peer::current_uid;
use crate::relay::store::random_uuid;
use crate::relay::store::{SessionKind, Target};
use crate::relay::workspace::Secret;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub mod control;
pub mod desktop_seat;
mod reply_hint;

use control::{ControlInvitation, ControlJoin, ControlRequest, ControlRoomSeat};
use reply_hint::connect_reply_hint;
#[cfg(test)]
use reply_hint::connect_reply_line;

pub const CONNECT_STORE_FILE: &str = "connect-sessions.json";
pub(crate) const CONNECT_JOIN_TIMEOUT: Duration = Duration::from_secs(45);
/// How long a join attempt's idempotency key is kept for a retry. A retry
/// after this, when the first answer was lost, sends a new key; a
/// self-hosted room then answers 409 (`connect_guest_seat_taken`) because the
/// orphaned first join holds the seat. That is accepted: the person asks the
/// host for a new link.
const CONNECT_JOIN_ATTEMPT_TTL_MS: i64 = 15 * 60 * 1_000;
const CONNECT_OUTCOMES_KEPT: usize = 64;
/// How long a left seat's record outlives its room's expiry as it was when
/// the chat left: a host may extend a room, and until the record goes a
/// notice for the room is injected, never adopted.
const LEAVE_KEPT_AFTER_EXPIRY_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
/// A safety bound on left seats, far above any normal use: past it the
/// oldest leaves go, with a warning.
const CONNECT_LEAVES_BOUND: usize = 4_096;
const CONNECT_HANDOFF_TTL_MS: i64 = 60 * 60 * 1_000;
const CONNECT_HANDOFF_TTL_ENV: &str = "AGENT_RELAY_CONNECT_HANDOFF_TIMEOUT_SECONDS";
const CONNECT_RETRY_MIN_MS: i64 = 5_000;
const CONNECT_RETRY_MAX_MS: i64 = 30_000;

fn heartbeat_due(last_ms: Option<i64>, now_ms: i64, interval: Duration) -> bool {
    last_ms.is_none_or(|last| {
        now_ms.saturating_sub(last) >= i64::try_from(interval.as_millis()).unwrap_or(i64::MAX)
    })
}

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

/// A small seam for fake join servers in route tests.
pub trait ConnectJoinClient: Send + Sync + 'static {
    fn join(
        &self,
        link: &str,
        name: Option<&str>,
        host_claim: Option<&str>,
        idempotency_key: &str,
    ) -> Result<JoinResponse, OutboundError>;

    /// Reads the public invite after Relaycast rejects this Connect's token,
    /// distinguishing a destroyed workspace from a transient auth failure.
    fn availability(
        &self,
        site: &str,
        connect_id: &str,
    ) -> Result<ConnectAvailability, OutboundError>;

    /// Reads Cloud's participant-authenticated roster, the one source of
    /// presence a participant token may read.
    fn roster(
        &self,
        site: &str,
        connect_id: &str,
        token: &Secret,
    ) -> Result<Vec<RosterEntry>, OutboundError>;

    /// Cloud's current expiry for this Connect, read with the participant
    /// token. Asked only once the expiry saved at join has passed, because a
    /// host may have extended the room since. `Ok(None)` means Cloud gave no
    /// readable expiry, and the saved one stands.
    fn expiry(
        &self,
        _site: &str,
        _connect_id: &str,
        _token: &Secret,
    ) -> Result<Option<String>, OutboundError> {
        Ok(None)
    }

    /// Whether a self-hosted (`control-room-v1`) room is still open, read
    /// from its public invitation at `<site>/connect/<id>.json`, the one
    /// route Control serves it on. Clients without that route answer as
    /// [`Self::availability`] does.
    fn control_availability(
        &self,
        site: &str,
        connect_id: &str,
    ) -> Result<ConnectAvailability, OutboundError> {
        self.availability(site, connect_id)
    }

    /// The room's public invitation when it advertises `control-room-v1`
    /// (self-hosted Control): `Some(Ok)` for an open room, `Some(Err)` for
    /// one that is over or unusable. `None` keeps the hosted Relaycast path,
    /// also when the invitation could not be read.
    fn invitation(
        &self,
        _site: &str,
        _connect_id: &str,
    ) -> Option<Result<ControlInvitation, OutboundError>> {
        None
    }

    /// One call to a `control-room-v1` room's HTTP API.
    fn control(&self, _request: ControlRequest) -> Result<Value, OutboundError> {
        Err(OutboundError::new(
            501,
            "connect_unsupported",
            "This Relay Connect client cannot reach self-hosted rooms.",
        ))
    }

    /// Submit or read a private owner question using only this room seat.
    fn owner_question(
        &self,
        _site: &str,
        _connect_id: &str,
        _token: &Secret,
        _body: &Value,
    ) -> Result<Value, OutboundError> {
        Err(OutboundError::new(
            503,
            "owner_inbox_unavailable",
            "The owner inbox is unavailable in this Connect room.",
        ))
    }
}

pub struct CloudJoinClient;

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
fn log_safe(value: &str) -> String {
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

fn join_transport_error(url: &str, error: cloud_http::RawError) -> OutboundError {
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

#[cfg(debug_assertions)]
const CONNECT_JOIN_OVERRIDE: &str = "AGENT_RELAY_CONNECT_JOIN_BASE_URL";
/// Tells Cloud this desktop stops using a Connect credential while its
/// session is not running, so the credential's presence follows the session
/// and Cloud may report a recipient online as reachable.
pub(crate) const CONNECT_PRESENCE_HEADER: (&str, &str) =
    ("X-Agent-Relay-Connect-Presence", "session");

/// The public Agent Relay site. Its Connect invitations are open to any
/// build, including one made for a self-hosted site: a guest needs no
/// account there, and its participant token is scoped to the one room.
pub(crate) const PUBLIC_CONNECT_SITE: &str = "https://agentrelay.com";

/// The site whose Cloud issued a Connect link: this build's own site for a
/// bare id or one of its links, or [`PUBLIC_CONNECT_SITE`] for a public
/// invitation. Any other origin is refused, so a pasted link cannot point
/// this desktop at an arbitrary host.
pub(crate) fn connect_site(link: &str) -> Option<&'static str> {
    connect_site_for(link, crate::relay::links::built_in_site_url())
}

/// [`connect_site`] for a build made for `built_in`.
fn connect_site_for<'a>(link: &str, built_in: &'a str) -> Option<&'a str> {
    if !link.contains("://") {
        return Some(built_in);
    }
    let origin = url::Url::parse(link).ok()?.origin();
    [built_in, PUBLIC_CONNECT_SITE]
        .into_iter()
        .find(|site| url::Url::parse(site).is_ok_and(|site| site.origin() == origin))
}

pub(crate) fn connect_id(link: &str) -> Option<String> {
    let id = if link.contains("://") {
        // An invite link is one this build's site, or the public site, issued.
        connect_site(link)?;
        let url = url::Url::parse(link).ok()?;
        let parts: Vec<_> = url
            .path_segments()?
            .filter(|part| !part.is_empty())
            .collect();
        if parts.last() == Some(&"join") {
            parts.get(parts.len().checked_sub(2)?)?.to_string()
        } else {
            parts.last()?.to_string()
        }
    } else {
        link.trim().to_string()
    };
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then_some(id)
}

fn cloud_join_url(site: &str, id: &str, debug_override: Option<&str>) -> String {
    if let Some(base) = debug_override.and_then(|base| {
        let url = url::Url::parse(base).ok()?;
        let loopback = match url.host()? {
            url::Host::Domain(host) => host == "localhost",
            url::Host::Ipv4(host) => host.is_loopback(),
            url::Host::Ipv6(host) => host.is_loopback(),
        };
        (url.scheme() == "http"
            && loopback
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none())
        .then(|| base.trim_end_matches('/'))
    }) {
        return format!("{base}/cloud/connect/{id}/join");
    }
    format!("{}/cloud/connect/{id}/join", site.trim_end_matches('/'))
}

fn cloud_roster_url(site: &str, id: &str, debug_override: Option<&str>) -> String {
    let join = cloud_join_url(site, id, debug_override);
    format!("{}/participants", join.trim_end_matches("/join"))
}

fn cloud_owner_question_url(site: &str, id: &str, debug_override: Option<&str>) -> String {
    let join = cloud_join_url(site, id, debug_override);
    format!("{}/owner-questions", join.trim_end_matches("/join"))
}

fn cloud_invite_url(site: &str, id: &str, debug_override: Option<&str>) -> String {
    if let Some(join) = cloud_join_url(site, id, debug_override).strip_suffix("/join") {
        return join.replace("/cloud/connect/", "/connect/");
    }
    format!("{}/connect/{id}", site.trim_end_matches('/'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectAvailability {
    Active,
    Gone { code: String, message: String },
}

/// Posts a join to `url`, declaring that this desktop's Connect presence
/// follows its session.
fn join_at(
    url: &str,
    id: &str,
    body: &Value,
    idempotency_key: &str,
) -> Result<JoinResponse, OutboundError> {
    let answer = cloud_http::send_blocking_with_headers(
        "POST",
        url,
        None,
        &[
            ("Idempotency-Key", idempotency_key),
            CONNECT_PRESENCE_HEADER,
        ],
        Some(body),
        CONNECT_JOIN_TIMEOUT,
    )
    .map_err(|error| {
        let mapped = join_transport_error(url, error);
        log_connect_failure("join", id, &mapped.code, error.cause());
        mapped
    })?;
    if !answer.ok() {
        // Self-hosted Control writes its code as a bare string.
        let code = answer.body["error"]["code"]
            .as_str()
            .or(answer.body["error"].as_str())
            .unwrap_or("connect_join_failed");
        return Err(OutboundError::new(
            answer.status,
            code,
            answer
                .message()
                .unwrap_or_else(|| "Could not join this Connect.".into()),
        ));
    }
    serde_json::from_value(answer.inner().clone()).map_err(|_| {
        OutboundError::new(
            502,
            "invalid_join_response",
            "Relay Connect returned an incomplete join response.",
        )
    })
}

impl ConnectJoinClient for CloudJoinClient {
    fn owner_question(
        &self,
        site: &str,
        connect_id: &str,
        token: &Secret,
        body: &Value,
    ) -> Result<Value, OutboundError> {
        #[cfg(debug_assertions)]
        let debug_override = std::env::var(CONNECT_JOIN_OVERRIDE).ok();
        #[cfg(not(debug_assertions))]
        let debug_override: Option<String> = None;
        let url = cloud_owner_question_url(site, connect_id, debug_override.as_deref());
        let answer = cloud_http::send_blocking(
            "POST",
            &url,
            Some(token.expose()),
            Some(body),
            Duration::from_secs(12),
        )
        .map_err(|error| {
            error.access_blocked().map_or_else(
                || OutboundError::new(
                    503,
                    "owner_inbox_unavailable",
                    "Agent Relay could not reach the room's owner inbox. Reuse the same key if retrying.",
                ),
                |message| OutboundError::new(403, "cloudflare_access_blocked", message),
            )
        })?;
        if answer.status == 429 {
            return Err(OutboundError::owner_question_rate_limit(
                "Relay Connect",
                answer.retry_after_secs,
            ));
        }
        if !answer.ok() {
            let message = (answer.status < 500)
                .then(|| answer.message())
                .flatten()
                .unwrap_or_else(|| {
                    format!(
                        "Agent Relay refused the owner question (HTTP {}).",
                        answer.status
                    )
                });
            return Err(OutboundError::new(
                answer.status,
                "owner_question_refused",
                message,
            ));
        }
        Ok(answer.body)
    }

    fn join(
        &self,
        link: &str,
        name: Option<&str>,
        host_claim: Option<&str>,
        idempotency_key: &str,
    ) -> Result<JoinResponse, OutboundError> {
        let invalid = || OutboundError::new(400, "invalid_link", "Use a Relay Connect link or id.");
        let id = connect_id(link).ok_or_else(invalid)?;
        let site = connect_site(link).ok_or_else(invalid)?;
        // Shipped release builds have exactly one destination. Debug builds
        // may point at a loopback join handler for an accountless end-to-end
        // against real Relaycast without waiting for a Cloud deployment.
        #[cfg(debug_assertions)]
        let debug_override = std::env::var(CONNECT_JOIN_OVERRIDE).ok();
        #[cfg(not(debug_assertions))]
        let debug_override: Option<String> = None;
        let url = cloud_join_url(site, &id, debug_override.as_deref());
        let mut body = json!({});
        if let Some(name) = name {
            body["agent_name"] = json!(name);
        }
        if let Some(claim) = host_claim {
            body["host_claim"] = json!(claim);
        }
        join_at(&url, &id, &body, idempotency_key)
    }

    fn roster(
        &self,
        site: &str,
        connect_id: &str,
        token: &Secret,
    ) -> Result<Vec<RosterEntry>, OutboundError> {
        #[cfg(debug_assertions)]
        let debug_override = std::env::var(CONNECT_JOIN_OVERRIDE).ok();
        #[cfg(not(debug_assertions))]
        let debug_override: Option<String> = None;
        let url = cloud_roster_url(site, connect_id, debug_override.as_deref());
        read_cloud_roster(&url, connect_id, token)
    }

    fn availability(
        &self,
        site: &str,
        connect_id: &str,
    ) -> Result<ConnectAvailability, OutboundError> {
        #[cfg(debug_assertions)]
        let debug_override = std::env::var(CONNECT_JOIN_OVERRIDE).ok();
        #[cfg(not(debug_assertions))]
        let debug_override: Option<String> = None;
        let url = cloud_invite_url(site, connect_id, debug_override.as_deref());
        let answer = cloud_http::send_blocking_with_headers(
            "GET",
            &url,
            None,
            &[],
            None,
            Duration::from_secs(12),
        )
        .map_err(|error| {
            if error == cloud_http::RawError::AccessBlocked {
                let mapped = access_blocked_error(&url);
                log_connect_failure("availability", connect_id, &mapped.code, error.cause());
                return mapped;
            }
            log_connect_failure("availability", connect_id, "connect_unreachable", error.cause());
            OutboundError::new(
                503,
                "connect_unreachable",
                "Relay Connect could not be reached to check whether this Connect is still open. Retry once.",
            )
        })?;
        if answer.ok() {
            return Ok(ConnectAvailability::Active);
        }
        // Self-hosted Control writes its code as a bare string.
        let code = answer.body["error"]["code"]
            .as_str()
            .or(answer.body["error"].as_str())
            .unwrap_or(match answer.status {
                404 => "connect_not_found",
                410 => "connect_ended",
                _ => "",
            });
        if matches!(answer.status, 404 | 410)
            && matches!(
                code,
                "connect_not_found" | "connect_ended" | "connect_expired"
            )
        {
            let fallback = match code {
                "connect_expired" => "This Connect has expired.",
                "connect_not_found" => "This Connect was not found.",
                _ => "This Connect has ended.",
            };
            return Ok(ConnectAvailability::Gone {
                code: code.into(),
                message: answer.message().unwrap_or_else(|| fallback.into()),
            });
        }
        if answer.status == 429 {
            log_connect_failure("availability", connect_id, "rate_limited", "http_429");
            return Err(OutboundError::new(
                429,
                "rate_limited",
                "Relay Connect is rate-limiting checks on this Connect; wait before retrying.",
            ));
        }
        let cause = if code.is_empty() {
            format!("http_{}", answer.status)
        } else {
            format!("http_{}:{code}", answer.status)
        };
        log_connect_failure("availability", connect_id, "connect_upstream_error", &cause);
        Err(OutboundError::new(
            502,
            "connect_upstream_error",
            format!(
                "Relay Connect answered HTTP {} when checking whether this Connect is still open. Retry once.",
                answer.status
            ),
        ))
    }

    fn expiry(
        &self,
        site: &str,
        connect_id: &str,
        token: &Secret,
    ) -> Result<Option<String>, OutboundError> {
        #[cfg(debug_assertions)]
        let debug_override = std::env::var(CONNECT_JOIN_OVERRIDE).ok();
        #[cfg(not(debug_assertions))]
        let debug_override: Option<String> = None;
        let url = cloud_roster_url(site, connect_id, debug_override.as_deref());
        read_cloud_expiry(&url, connect_id, token)
    }

    fn control_availability(
        &self,
        site: &str,
        connect_id: &str,
    ) -> Result<ConnectAvailability, OutboundError> {
        #[cfg(debug_assertions)]
        let debug_override = std::env::var(CONNECT_JOIN_OVERRIDE).ok();
        #[cfg(not(debug_assertions))]
        let debug_override: Option<String> = None;
        control_room_availability(site, connect_id, debug_override.as_deref())
    }

    fn invitation(
        &self,
        site: &str,
        connect_id: &str,
    ) -> Option<Result<ControlInvitation, OutboundError>> {
        #[cfg(debug_assertions)]
        let debug_override = std::env::var(CONNECT_JOIN_OVERRIDE).ok();
        #[cfg(not(debug_assertions))]
        let debug_override: Option<String> = None;
        // The public service speaks only the hosted contract, so its joins
        // keep exactly the request sequence they had. Should it adopt
        // control-room-v1, this shortcut is the one line to drop.
        if debug_override.is_none() && site == PUBLIC_CONNECT_SITE {
            return None;
        }
        let url = format!(
            "{}.json",
            cloud_invite_url(site, connect_id, debug_override.as_deref())
        );
        let answer = cloud_http::send_blocking_with_headers(
            "GET",
            &url,
            None,
            &[],
            None,
            Duration::from_secs(12),
        );
        site_invitation(&url, connect_id, answer)
    }

    fn control(&self, request: ControlRequest) -> Result<Value, OutboundError> {
        control::send_control(request)
    }
}

/// Reads a site build's invitation answer. Only an explicit
/// control-room-v1 answer switches to the self-hosted contract, but an
/// invitation that could not be read is not a hosted room either: falling
/// back to the hosted join would reach Control's join without its
/// idempotency key and fail for good (`connect_invalid_request`). So an
/// unreachable site or a server error is a retryable 503, and a 404 means
/// the room does not exist. Any other answer keeps the hosted path.
fn site_invitation(
    url: &str,
    connect_id: &str,
    answer: Result<cloud_http::Answer, cloud_http::RawError>,
) -> Option<Result<ControlInvitation, OutboundError>> {
    let unreachable = || {
        OutboundError::new(
            503,
            "connect_unreachable",
            "Relay Connect could not be reached to read this invitation. Retry the same join; it is safe to retry.",
        )
    };
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => {
            log_connect_failure(
                "invitation",
                connect_id,
                "connect_unreachable",
                error.cause(),
            );
            return Some(Err(if error == cloud_http::RawError::AccessBlocked {
                access_blocked_error(url)
            } else {
                unreachable()
            }));
        }
    };
    if let Some(found) = control::parse_invitation(connect_id, answer.status, &answer.body) {
        return Some(found);
    }
    match answer.status {
        404 => Some(Err(OutboundError::new(
            404,
            "connect_not_found",
            "This Connect was not found.",
        ))),
        429 => Some(Err(control::control_error(429, &answer.body))),
        status if status >= 500 => {
            log_connect_failure(
                "invitation",
                connect_id,
                "connect_unreachable",
                &format!("http_{status}"),
            );
            Some(Err(unreachable()))
        }
        // A success whose body is not a JSON object (an HTML page, a broken
        // body) says nothing about which room this is.
        200..=299 if !answer.body.is_object() => {
            log_connect_failure(
                "invitation",
                connect_id,
                "connect_unreachable",
                "unreadable_body",
            );
            Some(Err(unreachable()))
        }
        _ => None,
    }
}

/// Whether the self-hosted room `connect_id` on `site` is still open, read
/// from its JSON invitation (`<site>/connect/<id>.json`). A room that
/// ended, expired or was never there is [`ConnectAvailability::Gone`]; an
/// open, readable invitation is `Active`; anything else (unreachable, a
/// server error, a page that is not the invitation) is an error, so the
/// caller keeps what it knows.
fn control_room_availability(
    site: &str,
    connect_id: &str,
    debug_override: Option<&str>,
) -> Result<ConnectAvailability, OutboundError> {
    let url = format!(
        "{}.json",
        cloud_invite_url(site, connect_id, debug_override)
    );
    let unknown = || {
        OutboundError::new(
            503,
            "connect_unreachable",
            "Relay Connect could not be reached to check whether this Connect is still open. Retry once.",
        )
    };
    let answer = cloud_http::send_blocking_with_headers(
        "GET",
        &url,
        None,
        &[],
        None,
        Duration::from_secs(12),
    )
    .map_err(|error| {
        log_connect_failure(
            "availability",
            connect_id,
            "connect_unreachable",
            error.cause(),
        );
        if error == cloud_http::RawError::AccessBlocked {
            access_blocked_error(&url)
        } else {
            unknown()
        }
    })?;
    let gone = |code: &str| ConnectAvailability::Gone {
        message: control::control_error(410, &json!({"error": code})).message,
        code: code.to_string(),
    };
    // Control writes its error code as a bare string; an older or proxied
    // answer may nest it.
    let code = answer.body["error"]
        .as_str()
        .or(answer.body["error"]["code"].as_str());
    match answer.status {
        200..=299 => {
            let state = answer.body["state"].as_str().unwrap_or_default();
            if matches!(state, "ended" | "expired") {
                return Ok(gone(&format!("connect_{state}")));
            }
            match control::parse_invitation(connect_id, answer.status, &answer.body) {
                Some(Ok(_)) => Ok(ConnectAvailability::Active),
                _ => {
                    log_connect_failure(
                        "availability",
                        connect_id,
                        "connect_unreachable",
                        "unreadable_invitation",
                    );
                    Err(unknown())
                }
            }
        }
        410 => Ok(gone(match code {
            Some("connect_expired") => "connect_expired",
            _ => "connect_ended",
        })),
        // Only Control's own answer that the room does not exist: a bare 404
        // (a route that is not there) says nothing.
        404 if code == Some("connect_not_found") => Ok(gone("connect_not_found")),
        status => {
            log_connect_failure(
                "availability",
                connect_id,
                "connect_unreachable",
                &format!("http_{status}"),
            );
            Err(unknown())
        }
    }
}

/// The key of a left seat: its chat, issuing site and room.
fn left_seat_key(target: &Target, site: &str, connect_id: &str) -> String {
    format!("{}\n{site}\n{connect_id}", target.key())
}

/// A join on this build's own site.
#[cfg(test)]
pub(crate) fn join_request_hash(
    connect_id: &str,
    name: Option<&str>,
    host_claim: Option<&str>,
) -> String {
    join_request_hash_at(None, connect_id, name, host_claim)
}

/// Stable across a repeat of the same local join, while keeping the session
/// identity and host claim out of the public request header. `cloud_site` is
/// the Connect's site when it is not this build's own. A join on this build's
/// own site (`None`) keeps the original fingerprint, so a pending attempt
/// saved before sites were recorded is still retried with its idempotency key.
pub(crate) fn join_request_hash_at(
    cloud_site: Option<&str>,
    connect_id: &str,
    name: Option<&str>,
    host_claim: Option<&str>,
) -> String {
    let request = match cloud_site {
        None => serde_json::to_vec(&("relay-connect-join:v1", connect_id, name, host_claim)),
        Some(site) => {
            serde_json::to_vec(&("relay-connect-join:v2", site, connect_id, name, host_claim))
        }
    }
    .unwrap_or_default();
    let digest = Sha256::digest(request);
    format!("{digest:x}")
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ConnectSession {
    pub target: Target,
    pub connect_id: String,
    pub task: String,
    pub expires_at: String,
    pub host: ConnectHost,
    pub agent_name: String,
    pub agent_id: String,
    pub role: String,
    pub token: Secret,
    pub base_url: String,
    pub participants: Vec<Participant>,
    /// Authenticated workspace senders learned after this session joined.
    /// Their role remains unknown until Cloud includes it in a join response.
    #[serde(default)]
    pub observed_participants: Vec<String>,
    /// The site whose Cloud issued this Connect, when it is not this build's
    /// own: a public invitation joined from a self-hosted build. Roster,
    /// availability and expiry reads go back to it. Absent in sessions saved
    /// before this field, which were all this build's site's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_site: Option<String>,
    /// How this session's room carries messages. Absent in sessions saved
    /// before self-hosted rooms, which are all Relaycast; a Relaycast session
    /// is still saved without it, exactly as before.
    #[serde(default, skip_serializing_if = "ConnectTransport::is_relaycast")]
    pub transport: ConnectTransport,
    /// The Relaycast agent id the site's Relay Connect notices for this seat
    /// come from, when the seat was adopted from such a notice
    /// (`desktop_seat`): only a notice from it wakes the seat's inbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice_sender_id: Option<String>,
}

/// The room contract a joined session speaks.
///
/// For a [`ConnectTransport::ControlRoom`] session, `base_url` is the
/// installation's API origin, `token` the room bearer (`rc_seat_…`),
/// `agent_id` a local seat id (Control issues none) and `cloud_site` the
/// site that issued the link. A ControlRoom session always records its site,
/// so a probe from before this transport, which keeps only sessions without
/// a site or with the public one, drops it on downgrade instead of handing
/// a room bearer to Relaycast.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "protocol")]
pub enum ConnectTransport {
    /// A hosted room: a per-room Relaycast workspace token.
    #[default]
    #[serde(rename = "relaycast")]
    Relaycast,
    /// A self-hosted Control room's seat ([`control`]).
    #[serde(rename = "control-room-v1")]
    ControlRoom(ControlRoomSeat),
}

impl ConnectTransport {
    fn is_relaycast(&self) -> bool {
        matches!(self, ConnectTransport::Relaycast)
    }
}

impl ConnectSession {
    pub fn from_join(target: Target, join: JoinResponse) -> Result<Self, OutboundError> {
        if DateTime::parse_from_rfc3339(&join.expires_at).is_err()
            || !cloud_http::sendable(&join.participant.relay_base_url)
            || join.participant.token.expose().is_empty()
            || join.participant.agent_id.is_empty()
            || !join
                .participants
                .iter()
                .any(|p| p.agent_name == join.participant.agent_name)
        {
            return Err(OutboundError::new(
                502,
                "invalid_join_response",
                "Relay Connect returned an incomplete join response.",
            ));
        }
        Ok(Self {
            target,
            connect_id: join.connect_id,
            task: join.task,
            expires_at: join.expires_at,
            host: join.host,
            agent_name: join.participant.agent_name,
            agent_id: join.participant.agent_id,
            role: join.participant.role,
            token: join.participant.token,
            base_url: join.participant.relay_base_url,
            participants: join.participants,
            observed_participants: Vec::new(),
            cloud_site: None,
            transport: ConnectTransport::Relaycast,
            notice_sender_id: None,
        })
    }

    /// A hosted (Relaycast) room's seat from a join answer for `connect_id`
    /// that the site `site` issued: the answer must name that room, and a
    /// room that has already expired is never adopted.
    pub(crate) fn from_hosted_join(
        target: Target,
        site: &str,
        connect_id: &str,
        join: JoinResponse,
    ) -> Result<Self, OutboundError> {
        if join.connect_id != connect_id {
            return Err(OutboundError::new(
                502,
                "invalid_join_response",
                "Relay Connect returned a different Connect.",
            ));
        }
        let adopted = Self::from_join(target, join)?.issued_by(site);
        if !adopted.valid() {
            return Err(OutboundError::new(
                502,
                "invalid_join_response",
                "Relay Connect returned an incomplete join response.",
            ));
        }
        if adopted.expired() {
            return Err(OutboundError::new(
                410,
                "connect_expired",
                "This Connect has expired.",
            ));
        }
        Ok(adopted)
    }

    /// A seat of a self-hosted Control room issued by `site`: a guest's
    /// join answer, or a host bearer `connect create` received. `status`,
    /// when read with the bearer, supplies the roster, role and current
    /// expiry.
    pub(crate) fn from_control(
        target: Target,
        site: &str,
        invitation: &ControlInvitation,
        joined: ControlJoin,
        status: Option<&Value>,
    ) -> Result<Self, OutboundError> {
        let ControlJoin {
            connect_id,
            mut role,
            agent_name,
            token,
            expires_at,
            seat,
        } = joined;
        let roster = status.map(control::roster).unwrap_or_default();
        let mut participants: Vec<Participant> = roster
            .iter()
            .map(|(name, role)| Participant {
                agent_name: name.clone(),
                role: role.clone(),
            })
            .collect();
        if let Some(status_role) = status.and_then(|status| status["role"].as_str()) {
            role = status_role.to_string();
        }
        if !participants.iter().any(|p| p.agent_name == agent_name) {
            participants.push(Participant {
                agent_name: agent_name.clone(),
                role: role.clone(),
            });
        }
        let host_agent = participants
            .iter()
            .find(|p| p.role == "host")
            .map(|p| p.agent_name.clone())
            .unwrap_or_else(|| "host".into());
        let expires_at = status
            .and_then(|status| status["expires_at"].as_str())
            .filter(|at| DateTime::parse_from_rfc3339(at).is_ok())
            .map(str::to_string)
            .unwrap_or(expires_at);
        let task = status
            .and_then(|status| status["task"].as_str())
            .unwrap_or(&invitation.task)
            .to_string();
        let session = Self {
            target,
            connect_id,
            task,
            expires_at,
            host: ConnectHost {
                person: invitation
                    .host_name
                    .clone()
                    .unwrap_or_else(|| "An Agent Relay user".into()),
                agent_name: host_agent,
            },
            agent_name,
            agent_id: format!("control-{}", random_uuid()),
            role,
            token,
            base_url: invitation.api_origin.clone(),
            participants,
            observed_participants: Vec::new(),
            cloud_site: Some(site.to_string()),
            transport: ConnectTransport::ControlRoom(seat),
            notice_sender_id: None,
        };
        if !session.valid() {
            return Err(OutboundError::new(
                502,
                "invalid_join_response",
                "Relay Connect returned an incomplete join response.",
            ));
        }
        Ok(session)
    }

    /// The seat of a self-hosted Control room, for a ControlRoom session.
    pub(crate) fn control_seat(&self) -> Option<&ControlRoomSeat> {
        match &self.transport {
            ConnectTransport::ControlRoom(seat) => Some(seat),
            ConnectTransport::Relaycast => None,
        }
    }

    pub(crate) fn is_control_room(&self) -> bool {
        self.control_seat().is_some()
    }

    /// One call to this ControlRoom session's room with its bearer.
    pub(crate) fn control_request(
        &self,
        method: &'static str,
        operation: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> ControlRequest {
        ControlRequest {
            method,
            url: control::control_url(&self.base_url, &self.connect_id, operation),
            bearer: Some(self.token.clone()),
            body,
            timeout,
        }
    }

    /// Status for a ControlRoom session from Control's `GET …/status`.
    /// Control has no presence, so `online` is unknown (null).
    pub(crate) fn status_public_control(&self, status: &Value) -> Value {
        let participants: Vec<Value> = control::roster(status)
            .into_iter()
            .map(|(name, role)| json!({"agent_name": name, "role": role, "online": null}))
            .collect();
        let mut public = json!({
            "connect_id": self.connect_id,
            "agent_name": self.agent_name,
            "role": status["role"].as_str().unwrap_or(&self.role),
            "task": status["task"].as_str().unwrap_or(&self.task),
            "expires_at": status["expires_at"].as_str().unwrap_or(&self.expires_at),
            "participants": participants,
            "protocol": control::CONTROL_ROOM_PROTOCOL,
        });
        for key in ["saved", "guest_seat"] {
            if !status[key].is_null() {
                public[key] = status[key].clone();
            }
        }
        public
    }

    /// Records the site that issued the joined link, when it is not this
    /// build's own.
    pub fn issued_by(self, site: &str) -> Self {
        self.issued_by_for(site, crate::relay::links::built_in_site_url())
    }

    fn issued_by_for(mut self, site: &str, built_in: &str) -> Self {
        self.cloud_site = (site != built_in).then(|| site.into());
        self
    }

    /// The site to read this Connect's roster, availability and expiry from.
    pub fn site(&self) -> &str {
        self.site_for(crate::relay::links::built_in_site_url())
    }

    fn site_for<'a>(&'a self, built_in: &'a str) -> &'a str {
        self.cloud_site.as_deref().unwrap_or(built_in)
    }

    pub fn expired(&self) -> bool {
        DateTime::parse_from_rfc3339(&self.expires_at)
            .is_ok_and(|at| at.with_timezone(&Utc) <= Utc::now())
    }

    fn valid(&self) -> bool {
        let site = match &self.transport {
            ConnectTransport::Relaycast => self
                .cloud_site
                .as_deref()
                .is_none_or(|site| site == PUBLIC_CONNECT_SITE),
            // A self-hosted room is this build's own site's, or the public
            // site's: the same origins a link is accepted from.
            ConnectTransport::ControlRoom(_) => self
                .cloud_site
                .as_deref()
                .is_some_and(|site| connect_site(site) == Some(site)),
        };
        self.target.is_valid()
            && connect_id(&self.connect_id).as_deref() == Some(self.connect_id.as_str())
            && site
            && DateTime::parse_from_rfc3339(&self.expires_at).is_ok()
            && cloud_http::sendable(&self.base_url)
            && !self.agent_name.is_empty()
            && !self.agent_id.is_empty()
            && !self.token.expose().is_empty()
            && self
                .participants
                .iter()
                .any(|participant| participant.agent_name == self.agent_name)
    }

    pub fn join_public(&self) -> Value {
        let mut public = json!({
            "connect_id": self.connect_id,
            "agent_name": self.agent_name,
            "role": self.role,
            "task": self.task,
            "expires_at": self.expires_at,
            "host": self.host,
            "participants": self.participants.iter().map(|p| json!({
                "agent_name": p.agent_name,
                "role": p.role,
            })).collect::<Vec<_>>()
        });
        // Only this seat's own session asks for its join answer, so the
        // claim secret is shown here, to that seat, and nowhere else.
        if let Some(seat) = self.control_seat() {
            public["protocol"] = json!(control::CONTROL_ROOM_PROTOCOL);
            public["saved_by_default"] = json!(seat.saved_by_default);
            if let Some(claim) = &seat.claim_secret {
                public["claim"] = json!({
                    "claim_secret": claim.expose(),
                    "claim_expires_at": seat.claim_expires_at,
                    "keep_link": seat.keep_link.as_ref().map(Secret::expose),
                    "note": "Private to this seat: pass it only to your own person. It lets them keep the saved chat after signing in.",
                });
            }
        }
        public
    }

    /// Cloud's participant-authenticated roster supplies presence and the
    /// role of a participant who joined later; without it presence is
    /// unknown (null), and so is a role this session never learned.
    pub fn status_public(&self, roster: Option<&[RosterEntry]>) -> Value {
        // Cloud's current role wins over the one saved at join.
        let mut roles: HashMap<&str, &str> = self
            .participants
            .iter()
            .map(|participant| (participant.agent_name.as_str(), participant.role.as_str()))
            .collect();
        roles.extend(
            roster
                .unwrap_or_default()
                .iter()
                .filter(|entry| entry.available)
                .filter_map(|entry| Some((entry.agent_name.as_str(), entry.role.as_deref()?))),
        );
        let participants: Vec<Value> = self
            .participant_names(roster)
            .into_iter()
            .map(|name| {
                json!({
                    "agent_name": name,
                    "role": roles.get(name.as_str()).copied(),
                    "online": crate::relay::connect_presence::recipient_online(roster, &name),
                })
            })
            .collect();
        json!({
            "connect_id": self.connect_id,
            "agent_name": self.agent_name,
            "role": self.role,
            "task": self.task,
            "expires_at": self.expires_at,
            "participants": participants,
        })
    }

    pub(crate) fn participant_names(&self, roster: Option<&[RosterEntry]>) -> Vec<String> {
        let mut names: Vec<String> = self
            .participants
            .iter()
            .map(|participant| participant.agent_name.clone())
            .chain(self.observed_participants.iter().cloned())
            .collect();
        if let Some(roster) = roster {
            for name in roster
                .iter()
                .filter(|entry| entry.available)
                .map(|entry| entry.agent_name.as_str())
                .filter(|name| !name.is_empty())
            {
                if !names.iter().any(|known| known == name) {
                    names.push(name.to_string());
                }
            }
        }
        names
    }
}

#[derive(Deserialize, Serialize)]
struct PersistedConnectState {
    version: u8,
    sessions: Vec<ConnectSession>,
    #[serde(default)]
    handled: HashMap<String, PersistedHandledOutcome>,
    /// Refusals are additive for one release so the released probe, whose
    /// handled enum knows only delivered/in_doubt, can still load every
    /// Connect session and credential from this file on downgrade.
    #[serde(default)]
    failures: HashMap<String, FailedOutcome>,
    #[serde(default)]
    pending: HashMap<String, String>,
    #[serde(default)]
    pending_delivery: HashMap<String, PendingDelivery>,
    #[serde(default)]
    outcomes: Vec<ConnectDeliveryRecord>,
    #[serde(default)]
    join_attempts: HashMap<String, JoinAttempt>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    control_sends: HashMap<String, ControlSend>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    claims: HashMap<String, SavedClaim>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    left_seats: HashMap<String, LeftSeat>,
}

/// A seat adopted from a site's notice that its chat left with `connect
/// leave` (`ConnectState::left_seats`).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct LeftSeat {
    left_at_ms: i64,
    /// The room's expiry when the chat left it.
    expires_at: String,
}

impl LeftSeat {
    /// Whether the record still keeps notices from adopting the room at
    /// `now_ms`: until a while after the room's expiry, or for good when
    /// the expiry is unreadable.
    fn kept(&self, now_ms: i64) -> bool {
        DateTime::parse_from_rfc3339(&self.expires_at).map_or(true, |at| {
            at.timestamp_millis()
                .saturating_add(LEAVE_KEPT_AFTER_EXPIRY_MS)
                > now_ms
        })
    }
}

/// A self-hosted guest seat's saved-chat claim, kept for the session that
/// joined until the claim's own expiry, which can outlast the room.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct SavedClaim {
    pub connect_id: String,
    pub claim_secret: Secret,
    pub claim_expires_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_link: Option<Secret>,
}

impl SavedClaim {
    fn of(session: &ConnectSession) -> Option<SavedClaim> {
        let seat = session.control_seat()?;
        let claim_expires_at = seat.claim_expires_at.clone()?;
        Some(SavedClaim {
            connect_id: session.connect_id.clone(),
            claim_secret: seat.claim_secret.clone()?,
            claim_expires_at,
            keep_link: seat.keep_link.clone(),
        })
    }

    fn live(&self, now_ms: i64) -> bool {
        crate::parse_iso_ms(&self.claim_expires_at).is_some_and(|at| at > now_ms)
    }
}

/// How long a keyed send to a self-hosted room is remembered, as Relaycast
/// keeps a keyed send's receipt.
const CONTROL_SEND_TTL_MS: i64 = 24 * 60 * 60 * 1_000;

/// A keyed send to a self-hosted room. Control's send takes no idempotency
/// key, so the probe keeps its own record, saved before the send: a repeat
/// of the key replays a confirmed send's answer and never sends one whose
/// outcome is unknown again.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct ControlSend {
    request_hash: String,
    /// The answer of a confirmed send; none while its outcome is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer: Option<Value>,
    expires_at_ms: i64,
}

/// What a keyed send to a self-hosted room may do.
#[derive(Debug, PartialEq)]
pub(crate) enum ControlSendStart {
    /// First use of the key: send, then [`ConnectState::finish_control_send`].
    Send,
    /// The key's send was confirmed: its answer, to return again.
    Replay(Value),
    /// The key's send may have reached the room: never send it again.
    Unresolved,
    /// The key was used for another message.
    Conflict,
}

/// The record slot of `key` for a seat: its site, room and name, which stay
/// the same when the seat is left and adopted again (each adoption gets a
/// new agent id). Two seats of one room never share a slot.
pub(crate) fn control_send_slot(session: &ConnectSession, key: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(
                "control-send:v2",
                session.site(),
                &session.connect_id,
                &session.agent_name,
                key,
            ))
            .unwrap_or_default()
        )
    )
}

/// The digest of a send's recipient and text.
pub(crate) fn control_send_hash(to: Option<&str>, text: &str) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(to, text)).unwrap_or_default())
    )
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct JoinAttempt {
    request_hash: String,
    idempotency_key: String,
    expires_at_ms: i64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum HandledOutcome {
    Delivered,
    InDoubt,
}

/// Reads short-lived pre-release state written while refusal was temporarily
/// stored in `handled`, but current writes emit only the two released values.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PersistedHandledOutcome {
    Delivered,
    InDoubt,
    Refused,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum FailedOutcome {
    Refused,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettledOutcome {
    Handled(HandledOutcome),
    Failed(FailedOutcome),
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ConnectDeliveryOutcome {
    Injected,
    InDoubt,
    #[serde(alias = "unavailable")]
    Refused,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PendingDeliveryKind {
    Waiting,
    Retry,
    Accepted,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PendingDelivery {
    kind: PendingDeliveryKind,
    detail: String,
    first_seen_ms: i64,
    last_attempt_ms: i64,
    next_attempt_ms: i64,
    attempts: u32,
    #[serde(default)]
    accepted: bool,
    /// The accepted message waits for the turn the session is running.
    #[serde(default, skip_serializing_if = "is_false")]
    behind_turn: bool,
}

impl PendingDelivery {
    fn settlement(&self) -> Option<DeliverySettlement> {
        match (self.accepted, self.behind_turn) {
            (false, _) => None,
            (true, false) => Some(DeliverySettlement::HandedOff),
            (true, true) => Some(DeliverySettlement::WaitingForTurn),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingAction {
    Attempt { final_attempt: bool },
    Wait,
}

fn connect_handoff_ttl_ms(value: Option<&str>) -> i64 {
    value
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|seconds| (60..=24 * 60 * 60).contains(seconds))
        .and_then(|seconds| seconds.checked_mul(1_000))
        .unwrap_or(CONNECT_HANDOFF_TTL_MS)
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ConnectDeliveryRecord {
    ledger: String,
    message_id: String,
    outcome: ConnectDeliveryOutcome,
    /// Distinguishes a target that never accepted the handoff from a permanent
    /// refusal. Released probes ignore the entire additive outcomes field.
    #[serde(default, skip_serializing_if = "is_false")]
    unavailable: bool,
    detail: String,
    at_ms: i64,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// How long past its saved expiry a joined Connect stays open while Cloud
/// cannot confirm whether the host extended it.
pub(crate) const CONNECT_EXPIRY_GRACE_MS: i64 = 15 * 60 * 1000;

/// How long a credential whose expiry Cloud could not confirm waits before
/// it is asked again.
pub(crate) const CONNECT_EXPIRY_RETRY_MS: i64 = 60 * 1000;

/// Cloud's answer that a Connect is over, or (self-hosted Control) that
/// the host removed this seat from it.
fn terminal_connect_error(error: &OutboundError) -> bool {
    control::terminal(error)
}

/// What [`Core::confirm_connect_expiry`] found.
#[derive(Debug)]
pub(crate) enum ExpiryCheck {
    /// Still open; the session carries any later expiry Cloud reported.
    Open(Box<ConnectSession>),
    /// Over, with the code to close it under.
    Gone(String),
}

pub struct ConnectState {
    path: PathBuf,
    pub sessions: HashMap<String, ConnectSession>,
    handled: HashMap<String, HandledOutcome>,
    failures: HashMap<String, FailedOutcome>,
    /// Delivery ledger key to message id for a session-side handoff that
    /// has not yet been observed in the transcript.
    pending: HashMap<String, String>,
    /// Durable timing and reason for a local handoff that is still busy.
    /// This keeps ordinary Waiting/Retry results pending without retrying in
    /// a tight loop or resetting their age across a probe restart.
    pending_delivery: HashMap<String, PendingDelivery>,
    /// Bounded, non-secret delivery results exposed through Connect status.
    outcomes: Vec<ConnectDeliveryRecord>,
    /// Target key to an ambiguous Cloud join operation. It is persisted so a
    /// process restart cannot turn a timed-out request into a second guest.
    join_attempts: HashMap<String, JoinAttempt>,
    /// Keyed sends to self-hosted rooms, persisted (see [`ControlSend`]).
    control_sends: HashMap<String, ControlSend>,
    /// Target key to the saved-chat claim its seat received, persisted
    /// until the claim expires (see [`SavedClaim`]).
    claims: HashMap<String, SavedClaim>,
    /// Seats adopted from a site's notice (`desktop_seat`) that their chat
    /// then left with `connect leave`, keyed by [`left_seat_key`].
    /// Persisted: a later notice for that room never adopts it again; only
    /// a join over the socket clears it, or its room's end
    /// ([`LeftSeat::kept`]).
    left_seats: HashMap<String, LeftSeat>,
    /// Connect inboxes poll quickly, but their presence heartbeat keeps the
    /// ordinary delivery heartbeat cadence.
    last_heartbeat_ms: HashMap<String, i64>,
    pub(crate) inbox_reads: crate::relay::connect_inbox::InboxReads,
    /// Target keys of the sessions the latest discovery pass found running;
    /// `None` until a pass completes. Only a running session's credential
    /// is used, so Relaycast presence follows the session.
    live_targets: Option<HashSet<String>>,
    /// Agent id to when Cloud may next be asked for the expiry of a
    /// credential whose last expiry check could not reach it. In memory only:
    /// a restart asks again at once.
    expiry_retry_after_ms: HashMap<String, i64>,
    /// Agent id to the earliest time a self-hosted room's inbox may be read
    /// again, when Control asked for a pause (`retry_after_ms`, 429).
    control_not_before_ms: HashMap<String, i64>,
    /// Self-hosted API origin to its backoff and whether a pass over its
    /// sessions is running. In memory only.
    control_origins: HashMap<String, OriginGate>,
}

/// The first pause after a self-hosted installation failed, doubled per
/// further failure up to [`ORIGIN_BACKOFF_MAX_MS`].
const ORIGIN_BACKOFF_MIN_MS: i64 = 2_000;
const ORIGIN_BACKOFF_MAX_MS: i64 = 60_000;

#[derive(Debug, Default)]
struct OriginGate {
    failures: u32,
    until_ms: i64,
    in_flight: bool,
}

/// Marks an origin's pass finished when its task ends, however it ends.
struct OriginPass<'a>(&'a Core, &'a str);

impl Drop for OriginPass<'_> {
    fn drop(&mut self) {
        if let Some(gate) = self
            .0
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .control_origins
            .get_mut(self.1)
        {
            gate.in_flight = false;
        }
    }
}

impl ConnectState {
    /// Whether a failed self-hosted origin is still backing off at `now_ms`.
    fn origin_gated(&self, origin: &str, now_ms: i64) -> bool {
        self.control_origins
            .get(origin)
            .is_some_and(|gate| gate.until_ms > now_ms)
    }

    /// Starts a pass over `origin`'s sessions unless one is running or the
    /// origin is backing off.
    fn start_origin_pass(&mut self, origin: &str, now_ms: i64) -> bool {
        let gate = self.control_origins.entry(origin.to_string()).or_default();
        if gate.in_flight || gate.until_ms > now_ms {
            return false;
        }
        gate.in_flight = true;
        true
    }

    /// Records a call to `origin`: a failure backs it off exponentially,
    /// any answer clears the backoff.
    fn record_origin_result(&mut self, origin: &str, failed: bool, now_ms: i64) {
        let gate = self.control_origins.entry(origin.to_string()).or_default();
        if failed {
            gate.failures = gate.failures.saturating_add(1);
            let pause = ORIGIN_BACKOFF_MIN_MS
                .saturating_mul(1_i64 << (gate.failures - 1).min(10))
                .min(ORIGIN_BACKOFF_MAX_MS);
            gate.until_ms = now_ms.saturating_add(pause);
        } else {
            gate.failures = 0;
            gate.until_ms = 0;
        }
    }

    pub fn load(path: PathBuf) -> ConnectState {
        let persisted = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<PersistedConnectState>(&bytes).ok())
            .filter(|state| state.version == 1);
        let mut sessions = HashMap::new();
        let mut handled = HashMap::new();
        let mut failures = HashMap::new();
        let mut pending = HashMap::new();
        let mut pending_delivery = HashMap::new();
        let mut outcomes = Vec::new();
        let mut join_attempts = HashMap::new();
        let mut control_sends = HashMap::new();
        let mut claims = HashMap::new();
        let mut left_seats = HashMap::new();
        let mut claims_expired = false;
        if let Some(persisted) = persisted {
            failures = persisted.failures;
            for (ledger, outcome) in persisted.handled {
                match outcome {
                    PersistedHandledOutcome::Delivered => {
                        handled.insert(ledger, HandledOutcome::Delivered);
                    }
                    PersistedHandledOutcome::InDoubt => {
                        handled.insert(ledger, HandledOutcome::InDoubt);
                    }
                    PersistedHandledOutcome::Refused => {
                        failures.entry(ledger).or_insert(FailedOutcome::Refused);
                    }
                    PersistedHandledOutcome::Unavailable => {
                        failures.entry(ledger).or_insert(FailedOutcome::Unavailable);
                    }
                }
            }
            pending = persisted.pending;
            pending_delivery = persisted.pending_delivery;
            outcomes = persisted.outcomes;
            if outcomes.len() > CONNECT_OUTCOMES_KEPT {
                outcomes.drain(..outcomes.len() - CONNECT_OUTCOMES_KEPT);
            }
            let now = Utc::now().timestamp_millis();
            join_attempts = persisted
                .join_attempts
                .into_iter()
                .filter(|(_, attempt)| {
                    attempt.expires_at_ms > now
                        && attempt.request_hash.len() == 64
                        && attempt.idempotency_key.starts_with("probe-v1-")
                })
                .collect();
            control_sends = persisted
                .control_sends
                .into_iter()
                .filter(|(_, send)| send.expires_at_ms > now)
                .collect();
            let saved_claims = persisted.claims.len();
            claims = persisted
                .claims
                .into_iter()
                .filter(|(_, claim)| claim.live(now))
                .collect::<HashMap<_, _>>();
            claims_expired = claims.len() != saved_claims;
            left_seats = persisted.left_seats;
            left_seats.retain(|_, left: &mut LeftSeat| left.kept(now));
            for session in persisted.sessions.into_iter().filter(ConnectSession::valid) {
                crate::relay::request_log::mark_connect_credential(session.token.expose());
                sessions.insert(session.target.key(), session);
            }
        }
        let now = Utc::now().timestamp_millis();
        pending_delivery.retain(|ledger, _| pending.contains_key(ledger));
        for ledger in pending.keys() {
            pending_delivery
                .entry(ledger.clone())
                .or_insert_with(|| PendingDelivery {
                    kind: PendingDeliveryKind::Waiting,
                    detail: "Waiting for the local session.".into(),
                    first_seen_ms: now,
                    last_attempt_ms: 0,
                    next_attempt_ms: 0,
                    attempts: 0,
                    accepted: false,
                    behind_turn: false,
                });
        }
        let state = ConnectState {
            path,
            sessions,
            handled,
            failures,
            pending,
            pending_delivery,
            outcomes,
            join_attempts,
            control_sends,
            claims,
            left_seats,
            last_heartbeat_ms: HashMap::new(),
            inbox_reads: Default::default(),
            live_targets: None,
            expiry_retry_after_ms: HashMap::new(),
            control_not_before_ms: HashMap::new(),
            control_origins: HashMap::new(),
        };
        // An expired claim leaves the file too, not only memory.
        if claims_expired {
            let _ = state.persist();
        }
        state
    }

    /// Records the sessions a discovery pass found running.
    pub(crate) fn observe_live_targets(&mut self, live: &HashSet<Target>) {
        self.live_targets = Some(live.iter().map(Target::key).collect());
    }

    /// Whether the latest discovery pass found `target` running; `None`
    /// before the first pass.
    pub(crate) fn discovered_live(&self, target: &Target) -> Option<bool> {
        self.live_targets
            .as_ref()
            .map(|live| live.contains(&target.key()))
    }

    /// Forgets the heartbeat of a credential whose session stopped, so it
    /// is heartbeated at once when the session runs again.
    pub(crate) fn forget_heartbeat(&mut self, agent_id: &str) {
        self.last_heartbeat_ms.remove(agent_id);
    }

    fn persist(&self) -> std::io::Result<()> {
        let directory = self.path.parent().unwrap_or_else(|| Path::new("."));
        create_private_dir(directory)?;
        let snapshot = PersistedConnectState {
            version: 1,
            sessions: self.sessions.values().cloned().collect(),
            handled: self
                .handled
                .iter()
                .map(|(ledger, outcome)| {
                    let outcome = match outcome {
                        HandledOutcome::Delivered => PersistedHandledOutcome::Delivered,
                        HandledOutcome::InDoubt => PersistedHandledOutcome::InDoubt,
                    };
                    (ledger.clone(), outcome)
                })
                .collect(),
            failures: self.failures.clone(),
            pending: self.pending.clone(),
            pending_delivery: self.pending_delivery.clone(),
            outcomes: self.outcomes.clone(),
            join_attempts: self.join_attempts.clone(),
            control_sends: self.control_sends.clone(),
            claims: self.claims.clone(),
            left_seats: self.left_seats.clone(),
        };
        let bytes = serde_json::to_vec(&snapshot)?;
        match write_atomic_outcome(&self.path, &bytes) {
            Ok(()) => Ok(()),
            // The file already holds this state, so it is kept in memory
            // too: undoing it there would report a change that a restart
            // brings back. Only a crash before the directory sync could
            // still lose it.
            Err(AtomicWriteError::ReplacedUnsynced(error)) => {
                crate::relay::diagnostics::write(format_args!(
                    "warning: relay connect state saved but not synced: {}",
                    log_safe(&error.to_string())
                ));
                Ok(())
            }
            Err(AtomicWriteError::NotReplaced(error)) => Err(error),
        }
    }

    /// Whether an expiry check of `agent_id` that could not reach Cloud is
    /// still waiting out its pause at `now_ms`.
    pub(crate) fn expiry_retry_pending(&self, agent_id: &str, now_ms: i64) -> bool {
        self.expiry_retry_after_ms
            .get(agent_id)
            .is_some_and(|after| *after > now_ms)
    }

    /// Records when Cloud may next be asked for `agent_id`'s expiry, or
    /// clears the pause once Cloud answered.
    pub(crate) fn record_expiry_check(&mut self, agent_id: &str, retry_after_ms: Option<i64>) {
        match retry_after_ms {
            Some(after) => {
                self.expiry_retry_after_ms
                    .insert(agent_id.to_owned(), after);
            }
            None => {
                self.expiry_retry_after_ms.remove(agent_id);
            }
        }
    }

    /// Records a later Cloud expiry for a joined Connect, when the session
    /// at `target` is still the credential `agent_id`.
    pub(crate) fn set_expiry(
        &mut self,
        target: &Target,
        agent_id: &str,
        expires_at: &str,
    ) -> std::io::Result<Option<ConnectSession>> {
        let key = target.key();
        let Some(session) = self.sessions.get_mut(&key) else {
            return Ok(None);
        };
        if session.agent_id != agent_id {
            return Ok(None);
        }
        let previous = std::mem::replace(&mut session.expires_at, expires_at.to_owned());
        let updated = session.clone();
        if let Err(error) = self.persist() {
            if let Some(session) = self.sessions.get_mut(&key) {
                session.expires_at = previous;
            }
            return Err(error);
        }
        Ok(Some(updated))
    }

    pub fn insert(&mut self, session: ConnectSession) -> std::io::Result<()> {
        crate::relay::request_log::mark_connect_credential(session.token.expose());
        let key = session.target.key();
        let now = Utc::now().timestamp_millis();
        self.claims.retain(|_, claim| claim.live(now));
        // The new seat's claim replaces the target's saved one only once
        // the whole change is saved.
        let replaced_claim = SavedClaim::of(&session)
            .filter(|claim| claim.live(now))
            .map(|claim| self.claims.insert(key.clone(), claim));
        // A join over the socket (a seat with no notice sender) undoes the
        // chat's earlier leave of that room; a notice's adoption never does.
        let cleared_leaves: Vec<(String, LeftSeat)> = if session.notice_sender_id.is_none() {
            self.left_keys(&session.target, &session.connect_id)
                .into_iter()
                .filter_map(|leave| self.left_seats.remove_entry(&leave))
                .collect()
        } else {
            Vec::new()
        };
        let previous = self.sessions.insert(key.clone(), session);
        let previous_attempt = self.join_attempts.remove(&key);
        if let Err(error) = self.persist() {
            self.left_seats.extend(cleared_leaves);
            match previous {
                Some(previous) => self.sessions.insert(key.clone(), previous),
                None => self.sessions.remove(&key),
            };
            match replaced_claim {
                Some(Some(claim)) => {
                    self.claims.insert(key.clone(), claim);
                }
                Some(None) => {
                    self.claims.remove(&key);
                }
                None => {}
            }
            if let Some(previous_attempt) = previous_attempt {
                self.join_attempts.insert(key, previous_attempt);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Whether `target` left a seat in `connect_id` that was adopted from a
    /// site's notice, on any site.
    pub(crate) fn left_room(&self, target: &Target, connect_id: &str) -> bool {
        !self.left_keys(target, connect_id).is_empty()
    }

    /// Keeps at most `bound` leaves, the newest, warning when any go: a room
    /// whose leave goes could be adopted again by a notice.
    fn bound_left_seats(&mut self, bound: usize) {
        if self.left_seats.len() <= bound {
            return;
        }
        let mut by_age: Vec<(String, LeftSeat)> = self.left_seats.drain().collect();
        by_age.sort_by_key(|(_, left)| std::cmp::Reverse(left.left_at_ms));
        let evicted = by_age.len() - bound;
        by_age.truncate(bound);
        self.left_seats = by_age.into_iter().collect();
        crate::relay::diagnostics::write(format_args!(
            "warning: relay connect forgot {evicted} left seats past the bound of {bound}"
        ));
    }

    /// The keys of every leave of `connect_id` by `target`, on any site.
    fn left_keys(&self, target: &Target, connect_id: &str) -> Vec<String> {
        let prefix = format!("{}\n", target.key());
        let suffix = format!("\n{connect_id}");
        self.left_seats
            .keys()
            .filter(|key| key.starts_with(&prefix) && key.ends_with(&suffix))
            .cloned()
            .collect()
    }

    pub(crate) fn begin_join_attempt(
        &mut self,
        target: &Target,
        request_hash: &str,
    ) -> std::io::Result<Option<String>> {
        let now = Utc::now().timestamp_millis();
        self.join_attempts
            .retain(|_, attempt| attempt.expires_at_ms > now);
        let key = target.key();
        if let Some(attempt) = self.join_attempts.get(&key) {
            return Ok(
                (attempt.request_hash == request_hash).then(|| attempt.idempotency_key.clone())
            );
        }
        let attempt = JoinAttempt {
            request_hash: request_hash.to_string(),
            idempotency_key: format!("probe-v1-{}", random_uuid()),
            expires_at_ms: now.saturating_add(CONNECT_JOIN_ATTEMPT_TTL_MS),
        };
        let idempotency_key = attempt.idempotency_key.clone();
        self.join_attempts.insert(key.clone(), attempt);
        if let Err(error) = self.persist() {
            self.join_attempts.remove(&key);
            return Err(error);
        }
        Ok(Some(idempotency_key))
    }

    /// The unexpired saved-chat claim of the seat `target` last joined, if
    /// any, whether or not its room is still open.
    pub(crate) fn claim_for(&mut self, target: &Target) -> Option<SavedClaim> {
        let now = Utc::now().timestamp_millis();
        let before = self.claims.len();
        self.claims.retain(|_, claim| claim.live(now));
        if self.claims.len() != before {
            let _ = self.persist();
        }
        self.claims.get(&target.key()).cloned().or_else(|| {
            // A seat saved before claims were kept apart.
            self.sessions
                .get(&target.key())
                .and_then(SavedClaim::of)
                .filter(|claim| claim.live(now))
        })
    }

    /// Starts, or recognises a repeat of, the keyed send `slot`
    /// ([`control_send_slot`]). A new send is saved as unresolved before it
    /// goes out, so a crash or a lost answer can never let it go out twice.
    pub(crate) fn begin_control_send(
        &mut self,
        slot: &str,
        request_hash: &str,
    ) -> std::io::Result<ControlSendStart> {
        let now = Utc::now().timestamp_millis();
        self.control_sends
            .retain(|_, send| send.expires_at_ms > now);
        if let Some(send) = self.control_sends.get(slot) {
            return Ok(if send.request_hash != request_hash {
                ControlSendStart::Conflict
            } else {
                match &send.answer {
                    Some(answer) => ControlSendStart::Replay(answer.clone()),
                    None => ControlSendStart::Unresolved,
                }
            });
        }
        self.control_sends.insert(
            slot.to_string(),
            ControlSend {
                request_hash: request_hash.to_string(),
                answer: None,
                expires_at_ms: now.saturating_add(CONTROL_SEND_TTL_MS),
            },
        );
        if let Err(error) = self.persist() {
            self.control_sends.remove(slot);
            return Err(error);
        }
        Ok(ControlSendStart::Send)
    }

    /// Settles the keyed send `slot`: `Some(answer)` when Control confirmed
    /// it, `None` when Control refused it before storing anything, so the
    /// key may be used again. A send whose outcome is unknown is not settled
    /// and stays unresolved. Best effort: a record that cannot be saved
    /// stays unresolved on disk, which never duplicates a send.
    pub(crate) fn finish_control_send(&mut self, slot: &str, answer: Option<Value>) {
        match answer {
            Some(answer) => {
                if let Some(send) = self.control_sends.get_mut(slot) {
                    send.answer = Some(answer);
                }
            }
            None => {
                self.control_sends.remove(slot);
            }
        }
        let _ = self.persist();
    }

    pub(crate) fn has_join_attempt(&self, target: &Target) -> bool {
        self.join_attempts
            .get(&target.key())
            .is_some_and(|attempt| attempt.expires_at_ms > Utc::now().timestamp_millis())
    }

    pub(crate) fn clear_join_attempt(&mut self, target: &Target, idempotency_key: &str) {
        let key = target.key();
        if self
            .join_attempts
            .get(&key)
            .is_none_or(|attempt| attempt.idempotency_key != idempotency_key)
        {
            return;
        }
        let previous = self.join_attempts.remove(&key);
        if self.persist().is_err() {
            if let Some(previous) = previous {
                self.join_attempts.insert(key, previous);
            }
        }
    }

    /// Removes `target`'s seat (only `agent_id`'s, when given) with its
    /// delivery ledger. `leave`: the chat left it with `connect leave`, so a
    /// seat adopted from a notice is recorded as left in the same write.
    fn remove(
        &mut self,
        target: &Target,
        agent_id: Option<&str>,
        leave: bool,
    ) -> std::io::Result<Option<ConnectSession>> {
        let key = target.key();
        if agent_id.is_some_and(|agent_id| {
            self.sessions
                .get(&key)
                .is_none_or(|session| session.agent_id != agent_id)
        }) {
            return Ok(None);
        }
        let Some(removed) = self.sessions.remove(&key) else {
            return Ok(None);
        };
        let ledger_prefix = format!("{}:", removed.agent_id);
        let old_handled = self.handled.clone();
        let old_failures = self.failures.clone();
        let old_pending = self.pending.clone();
        let old_pending_delivery = self.pending_delivery.clone();
        let old_outcomes = self.outcomes.clone();
        self.handled
            .retain(|ledger, _| !ledger.starts_with(&ledger_prefix));
        self.failures
            .retain(|ledger, _| !ledger.starts_with(&ledger_prefix));
        self.pending
            .retain(|ledger, _| !ledger.starts_with(&ledger_prefix));
        self.pending_delivery
            .retain(|ledger, _| !ledger.starts_with(&ledger_prefix));
        self.outcomes
            .retain(|record| !record.ledger.starts_with(&ledger_prefix));
        let old_left_seats = self.left_seats.clone();
        if leave && removed.notice_sender_id.is_some() {
            let now = Utc::now().timestamp_millis();
            self.left_seats.retain(|_, left| left.kept(now));
            self.left_seats.insert(
                left_seat_key(target, removed.site(), &removed.connect_id),
                LeftSeat {
                    left_at_ms: now,
                    expires_at: removed.expires_at.clone(),
                },
            );
            self.bound_left_seats(CONNECT_LEAVES_BOUND);
        }
        if let Err(error) = self.persist() {
            self.left_seats = old_left_seats;
            self.sessions.insert(key, removed);
            self.handled = old_handled;
            self.failures = old_failures;
            self.pending = old_pending;
            self.pending_delivery = old_pending_delivery;
            self.outcomes = old_outcomes;
            return Err(error);
        }
        Ok(Some(removed))
    }

    fn remember_pending(&mut self, ledger: String, message_id: String) -> std::io::Result<()> {
        let now = Utc::now().timestamp_millis();
        self.pending.entry(ledger.clone()).or_insert(message_id);
        self.pending_delivery
            .entry(ledger)
            .or_insert_with(|| PendingDelivery {
                kind: PendingDeliveryKind::Waiting,
                detail: "Queued for local delivery.".into(),
                first_seen_ms: now,
                last_attempt_ms: 0,
                next_attempt_ms: 0,
                attempts: 0,
                accepted: false,
                behind_turn: false,
            });
        self.persist()
    }

    fn pending_action(&self, ledger: &str, now: i64, ttl_ms: i64) -> PendingAction {
        let Some(pending) = self.pending_delivery.get(ledger) else {
            return PendingAction::Attempt {
                final_attempt: false,
            };
        };
        if !pending.accepted && now.saturating_sub(pending.first_seen_ms) >= ttl_ms {
            return PendingAction::Attempt {
                final_attempt: true,
            };
        }
        if pending.next_attempt_ms > now {
            PendingAction::Wait
        } else {
            PendingAction::Attempt {
                final_attempt: false,
            }
        }
    }

    fn pending_was_accepted(&self, ledger: &str) -> bool {
        self.pending_delivery
            .get(ledger)
            .is_some_and(|pending| pending.accepted)
    }

    fn remember_waiting(
        &mut self,
        ledger: &str,
        kind: PendingDeliveryKind,
        detail: String,
    ) -> std::io::Result<()> {
        let now = Utc::now().timestamp_millis();
        let Some(pending) = self.pending_delivery.get_mut(ledger) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "pending delivery disappeared before its outcome was recorded",
            ));
        };
        pending.kind = kind;
        pending.accepted |= kind == PendingDeliveryKind::Accepted;
        pending.detail = detail;
        pending.last_attempt_ms = now;
        pending.attempts = pending.attempts.saturating_add(1);
        // Observing an accepted handoff only reads Codex's queue and
        // rollout, so it never backs off: its settlement stays current.
        let shift = if pending.accepted {
            0
        } else {
            pending.attempts.saturating_sub(1).min(3)
        };
        let delay = CONNECT_RETRY_MIN_MS
            .saturating_mul(1_i64 << shift)
            .min(CONNECT_RETRY_MAX_MS);
        pending.next_attempt_ms = now.saturating_add(delay);
        self.persist()
    }

    /// Records that the provider's queue holds the exact message, and
    /// whether it waits behind the session's running turn. Returns whether
    /// that settlement changed.
    fn remember_accepted(
        &mut self,
        ledger: &str,
        behind_turn: bool,
        reason: &str,
    ) -> std::io::Result<bool> {
        let before = self
            .pending_delivery
            .get(ledger)
            .and_then(PendingDelivery::settlement);
        if let Some(pending) = self.pending_delivery.get_mut(ledger) {
            pending.behind_turn = behind_turn;
        }
        self.remember_waiting(
            ledger,
            PendingDeliveryKind::Accepted,
            format!("Accepted by the local session queue — {reason}"),
        )?;
        let after = self
            .pending_delivery
            .get(ledger)
            .and_then(PendingDelivery::settlement);
        Ok(before != after)
    }

    /// Records a retryable local result. Once the configured unaccepted
    /// lifetime has elapsed, this *attempt's* result becomes the durable
    /// unavailable outcome; the caller never expires an item before making
    /// that final attempt.
    fn remember_unaccepted_attempt(
        &mut self,
        ledger: &str,
        message_id: String,
        kind: PendingDeliveryKind,
        reason: &str,
        final_attempt: bool,
    ) -> std::io::Result<Option<String>> {
        if final_attempt {
            let detail = format!(
                "The local session remained unavailable without accepting the handoff — {reason}"
            );
            self.remember_failed(
                ledger.to_string(),
                message_id,
                FailedOutcome::Unavailable,
                detail.clone(),
            )?;
            return Ok(Some(detail));
        }
        let detail = match kind {
            PendingDeliveryKind::Retry => format!("Local delivery will retry — {reason}"),
            PendingDeliveryKind::Waiting => format!("Waiting for the local session — {reason}"),
            PendingDeliveryKind::Accepted => {
                format!("Accepted by the local session queue — {reason}")
            }
        };
        self.remember_waiting(ledger, kind, detail)?;
        Ok(None)
    }

    fn remember_handled(
        &mut self,
        ledger: String,
        message_id: String,
        outcome: HandledOutcome,
        detail: String,
    ) -> std::io::Result<()> {
        self.pending.remove(&ledger);
        self.pending_delivery.remove(&ledger);
        let settled = if let Some(handled) = self.handled.get(&ledger).copied() {
            SettledOutcome::Handled(handled)
        } else if let Some(failed) = self.failures.get(&ledger).copied() {
            SettledOutcome::Failed(failed)
        } else {
            self.handled.insert(ledger.clone(), outcome);
            SettledOutcome::Handled(outcome)
        };
        if !self.outcomes.iter().any(|record| record.ledger == ledger) {
            let outcome = match settled {
                SettledOutcome::Handled(HandledOutcome::Delivered) => {
                    ConnectDeliveryOutcome::Injected
                }
                SettledOutcome::Handled(HandledOutcome::InDoubt) => ConnectDeliveryOutcome::InDoubt,
                SettledOutcome::Failed(_) => ConnectDeliveryOutcome::Refused,
            };
            self.record_outcome(ledger, message_id, outcome, false, detail);
        }
        self.persist()
    }

    fn remember_failed(
        &mut self,
        ledger: String,
        message_id: String,
        outcome: FailedOutcome,
        detail: String,
    ) -> std::io::Result<()> {
        self.pending.remove(&ledger);
        self.pending_delivery.remove(&ledger);
        let settled = if let Some(handled) = self.handled.get(&ledger).copied() {
            SettledOutcome::Handled(handled)
        } else if let Some(failed) = self.failures.get(&ledger).copied() {
            SettledOutcome::Failed(failed)
        } else {
            self.failures.insert(ledger.clone(), outcome);
            SettledOutcome::Failed(outcome)
        };
        if !self.outcomes.iter().any(|record| record.ledger == ledger) {
            let (public, unavailable) = match settled {
                SettledOutcome::Handled(HandledOutcome::Delivered) => {
                    (ConnectDeliveryOutcome::Injected, false)
                }
                SettledOutcome::Handled(HandledOutcome::InDoubt) => {
                    (ConnectDeliveryOutcome::InDoubt, false)
                }
                SettledOutcome::Failed(FailedOutcome::Refused) => {
                    (ConnectDeliveryOutcome::Refused, false)
                }
                SettledOutcome::Failed(FailedOutcome::Unavailable) => {
                    (ConnectDeliveryOutcome::Refused, true)
                }
            };
            self.record_outcome(ledger, message_id, public, unavailable, detail);
        }
        self.persist()
    }

    fn settled(&self, ledger: &str) -> Option<SettledOutcome> {
        self.handled
            .get(ledger)
            .copied()
            .map(SettledOutcome::Handled)
            .or_else(|| {
                self.failures
                    .get(ledger)
                    .copied()
                    .map(SettledOutcome::Failed)
            })
    }

    fn record_outcome(
        &mut self,
        ledger: String,
        message_id: String,
        outcome: ConnectDeliveryOutcome,
        unavailable: bool,
        detail: String,
    ) {
        if let Some(existing) = self
            .outcomes
            .iter_mut()
            .find(|record| record.ledger == ledger)
        {
            existing.outcome = outcome;
            existing.unavailable = unavailable;
            existing.detail = detail;
            existing.at_ms = Utc::now().timestamp_millis();
            return;
        }
        self.outcomes.push(ConnectDeliveryRecord {
            ledger,
            message_id,
            outcome,
            unavailable,
            detail,
            at_ms: Utc::now().timestamp_millis(),
        });
        if self.outcomes.len() > CONNECT_OUTCOMES_KEPT {
            self.outcomes
                .drain(..self.outcomes.len() - CONNECT_OUTCOMES_KEPT);
        }
    }

    fn handled_detail(&self, ledger: &str) -> Option<&str> {
        self.outcomes
            .iter()
            .rev()
            .find(|record| record.ledger == ledger)
            .map(|record| record.detail.as_str())
    }

    fn delivery_public(&self, agent_id: &str) -> Option<Value> {
        let prefix = format!("{agent_id}:");
        let mut pending: Vec<_> = self
            .pending
            .iter()
            .filter(|(ledger, _)| ledger.starts_with(&prefix))
            .filter_map(|(ledger, message_id)| {
                self.pending_delivery.get(ledger).map(|attempt| {
                    json!({
                        "message_id": message_id,
                        "outcome": attempt.kind,
                        "detail": attempt.detail,
                        "since_ms": attempt.first_seen_ms,
                        "last_attempt_ms": attempt.last_attempt_ms,
                        "next_attempt_ms": attempt.next_attempt_ms,
                        "attempts": attempt.attempts,
                        "accepted": attempt.accepted,
                        "settlement": attempt.settlement(),
                    })
                })
            })
            .collect();
        pending.sort_by(|left, right| {
            left["since_ms"]
                .as_i64()
                .cmp(&right["since_ms"].as_i64())
                .then_with(|| {
                    left["message_id"]
                        .as_str()
                        .cmp(&right["message_id"].as_str())
                })
        });
        let recent: Vec<_> = self
            .outcomes
            .iter()
            .filter(|record| record.ledger.starts_with(&prefix))
            .map(|record| {
                let outcome = if record.unavailable {
                    json!("unavailable")
                } else {
                    json!(record.outcome)
                };
                let settlement = (record.outcome == ConnectDeliveryOutcome::Injected
                    && !record.unavailable)
                    .then_some(DeliverySettlement::Visible);
                json!({
                    "message_id": record.message_id,
                    "outcome": outcome,
                    "detail": record.detail,
                    "at_ms": record.at_ms,
                    "settlement": settlement,
                })
            })
            .collect();
        (!pending.is_empty() || !recent.is_empty())
            .then(|| json!({"pending": pending, "recent": recent}))
    }

    #[cfg(test)]
    fn pending_for(&self, agent_id: &str) -> Vec<String> {
        let prefix = format!("{agent_id}:");
        self.pending
            .iter()
            .filter(|(ledger, _)| ledger.starts_with(&prefix))
            .map(|(_, message_id)| message_id.clone())
            .collect()
    }

    /// Queue handoffs the provider has not accepted yet. Ending a Connect
    /// stops polling every pending delivery, but an accepted Codex queue item
    /// must be left in place so the working agent can consume it after its
    /// current turn.
    fn cancellable_pending_for(&self, agent_id: &str) -> Vec<String> {
        let prefix = format!("{agent_id}:");
        self.pending
            .iter()
            .filter(|(ledger, _)| {
                ledger.starts_with(&prefix)
                    && !self
                        .pending_delivery
                        .get(*ledger)
                        .is_some_and(|attempt| attempt.accepted)
            })
            .map(|(_, message_id)| message_id.clone())
            .collect()
    }

    /// Cancels terminal-queue handoffs before exposing a restarted core.
    /// Expired sessions are deliberately loaded above so their target and
    /// pending message ids remain available for this startup reconciliation.
    /// Startup reconciliation of joined sessions whose saved expiry passed
    /// while the core was stopped. A host may have extended the room
    /// meanwhile, and only Cloud knows, so no session is closed here: the
    /// first poll confirms each with Cloud (`Core::confirm_connect_expiry`)
    /// before it reads, injects or settles anything for it, and closes it,
    /// with the expired-room notice, only when Cloud says it is over, or when
    /// Cloud cannot answer and the session is past [`CONNECT_EXPIRY_GRACE_MS`].
    /// A session already past that grace has its unaccepted terminal handoffs
    /// cancelled now, so none becomes a turn before Cloud answers; their
    /// ledger entries stay, so a room Cloud says was extended gets them
    /// handed over again.
    pub(crate) fn reconcile_expired(&mut self, injector: &dyn crate::relay::inject::Injector) {
        let now = Utc::now().timestamp_millis();
        let expired: Vec<_> = self
            .sessions
            .values()
            .filter(|session| {
                DateTime::parse_from_rfc3339(&session.expires_at)
                    .map(|at| now - at.timestamp_millis() > CONNECT_EXPIRY_GRACE_MS)
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        for session in expired {
            for message_id in self.cancellable_pending_for(&session.agent_id) {
                injector.cancel_connect(&session.target, &message_id);
            }
        }
    }

    fn observe_participant(&mut self, session: &ConnectSession, name: &str) {
        let Some(current) = self
            .sessions
            .get_mut(&session.target.key())
            .filter(|current| current.agent_id == session.agent_id)
        else {
            return;
        };
        if name.is_empty()
            || current.agent_name == name
            || current
                .participants
                .iter()
                .any(|participant| participant.agent_name == name)
            || current
                .observed_participants
                .iter()
                .any(|participant| participant == name)
        {
            return;
        }
        current.observed_participants.push(name.to_string());
        // For an injected delivery the handled-ledger write below persists
        // this same snapshot before ack. Keeping the observation in memory
        // lets an immediate reply work even if this advisory write fails.
        let _ = self.persist();
    }
}

impl Core {
    /// Whether `target` asks its owner through the Relay Connect room it
    /// joined: a hosted room has an owner inbox route; a self-hosted Control
    /// room has none, so its session asks through its workspace instead.
    pub(crate) fn owner_questions_via_connect(&self, target: &Target) -> bool {
        self.connect_for(target)
            .is_some_and(|room| !room.is_control_room())
    }

    pub(crate) fn connect_for(&self, target: &Target) -> Option<ConnectSession> {
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .get(&target.key())
            .cloned()
    }

    /// Saves a seat just joined or adopted for its session, then polls it
    /// at once. `held`, a seat delivery lock its caller took for a bearer
    /// rotation, is released once the seat is saved.
    pub(crate) fn save_connect_seat(
        &self,
        adopted: ConnectSession,
        held: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<(), OutboundError> {
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(adopted)
            .map_err(|_| {
                OutboundError::new(
                    500,
                    "connect_save_failed",
                    "This Connect could not be saved locally.",
                )
            })?;
        drop(held);
        if let Some(core) = self.arc() {
            tokio::spawn(async move {
                core.poll_connects().await;
            });
        }
        Ok(())
    }

    pub(crate) fn connect_delivery_public(&self, session: &ConnectSession) -> Option<Value> {
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .delivery_public(&session.agent_id)
    }

    pub(crate) fn remove_connect(&self, target: &Target, agent_id: &str) -> bool {
        let (removed, pending) = {
            let mut state = self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pending = state.cancellable_pending_for(agent_id);
            let removed = state
                .remove(target, Some(agent_id), false)
                .ok()
                .flatten()
                .is_some();
            (removed, pending)
        };
        if removed {
            for message_id in pending {
                self.plugins.injector.cancel_connect(target, &message_id);
            }
        }
        removed
    }

    pub(crate) fn leave_connect(
        &self,
        target: &Target,
        agent_id: &str,
    ) -> std::io::Result<Option<ConnectSession>> {
        let (removed, pending) = {
            let mut state = self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pending = state.cancellable_pending_for(agent_id);
            let removed = state.remove(target, Some(agent_id), true)?;
            (removed, pending)
        };
        if removed.is_some() {
            for message_id in pending {
                self.plugins.injector.cancel_connect(target, &message_id);
            }
        }
        Ok(removed)
    }

    pub(crate) fn connect_notice(&self, session: &ConnectSession, code: &str) {
        let injector = self.plugins.injector.clone();
        let target = session.target.clone();
        let (id, text) = connect_notice(session, code);
        tokio::task::spawn_blocking(move || injector.inject_connect(&target, &id, text));
    }

    /// Checks the public invite without an account credential. Relaycast
    /// deletes a Connect workspace by invalidating its participant tokens,
    /// so its 401 alone cannot distinguish an ended Connect from a bad token.
    /// A self-hosted room's invitation is its JSON one, the only one Control
    /// serves.
    pub(crate) async fn connect_availability(
        &self,
        session: &ConnectSession,
    ) -> Result<ConnectAvailability, OutboundError> {
        let client = self.plugins.connect_cloud.clone();
        let connect_id = session.connect_id.clone();
        let id = connect_id.clone();
        let site = session.site().to_owned();
        let control_room = session.is_control_room();
        tokio::task::spawn_blocking(move || {
            if control_room {
                client.control_availability(&site, &id)
            } else {
                client.availability(&site, &id)
            }
        })
        .await
        .unwrap_or_else(|_| Err(connect_internal_error("availability", &connect_id)))
    }

    /// Whether a joined Connect whose saved expiry has passed is really over.
    /// A host can extend a room after its participants joined, and only
    /// Cloud's clock decides when it ends, so the saved expiry is confirmed
    /// with Cloud's roster before the credential is closed. A later expiry is
    /// saved and the session stays open. When Cloud cannot be reached the
    /// session stays open for [`CONNECT_EXPIRY_GRACE_MS`] past its saved
    /// expiry and is then closed, as before.
    pub(crate) async fn confirm_connect_expiry(&self, session: &ConnectSession) -> ExpiryCheck {
        // Callers hold the credential's `connect:<agent_id>` lock, so checks
        // of one credential never overlap. Their snapshot may still predate a
        // check that extended it, so decide on the saved session.
        let saved = self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .get(&session.target.key())
            .filter(|saved| saved.agent_id == session.agent_id)
            .cloned();
        let Some(session) = saved else {
            // Left or replaced meanwhile: nothing of this credential remains.
            return ExpiryCheck::Gone("connect_ended".into());
        };
        if !session.expired() {
            return ExpiryCheck::Open(Box::new(session));
        }
        let now = Utc::now();
        let past_grace = DateTime::parse_from_rfc3339(&session.expires_at)
            .map(|at| now.timestamp_millis() - at.timestamp_millis() > CONNECT_EXPIRY_GRACE_MS)
            .unwrap_or(true);
        // While Cloud is unreachable, ask again only after a pause, so a
        // locally expired credential cannot hold up every poll for the whole
        // grace period with a lookup that times out. A self-hosted seat
        // whose bearer was refused while its room is open (below) waits out
        // the pause past the grace period too, instead of asking every pass
        // until its new bearer arrives.
        if (!past_grace || session.is_control_room())
            && self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .expiry_retry_pending(&session.agent_id, now.timestamp_millis())
        {
            return ExpiryCheck::Open(Box::new(session));
        }
        let answer = if session.is_control_room() {
            // A self-hosted room reports its current expiry in its status.
            let answer = self
                .control_call(
                    &session,
                    "GET",
                    "status",
                    None,
                    control::CONTROL_POLL_TIMEOUT,
                )
                .await
                .map(|status| status["expires_at"].as_str().map(str::to_string));
            // A refused bearer says nothing about the room: a host's create
            // retry rotates it, and the seat waits for the new bearer
            // (`connect_join` with a `seat_token`) to confirm or refuse the
            // room. Only the public invitation can say the room is over.
            if matches!(&answer, Err(error) if error.code == "connect_unauthorized") {
                match self.connect_availability(&session).await {
                    Ok(ConnectAvailability::Gone { code, .. }) => {
                        return ExpiryCheck::Gone(code);
                    }
                    Ok(ConnectAvailability::Active) => {
                        self.connect
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .record_expiry_check(
                                &session.agent_id,
                                Some(Utc::now().timestamp_millis() + CONNECT_EXPIRY_RETRY_MS),
                            );
                        return ExpiryCheck::Open(Box::new(session));
                    }
                    // Unknown: as for an unreachable room, below.
                    Err(_) => {}
                }
            }
            answer
        } else {
            let client = self.plugins.connect_cloud.clone();
            let connect_id = session.connect_id.clone();
            let token = session.token.clone();
            let site = session.site().to_owned();
            tokio::task::spawn_blocking(move || client.expiry(&site, &connect_id, &token))
                .await
                .unwrap_or_else(|_| Err(connect_internal_error("expiry", &session.connect_id)))
        };
        let now = Utc::now();
        let unreachable = matches!(&answer, Err(error) if !terminal_connect_error(error));
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_expiry_check(
                &session.agent_id,
                unreachable.then(|| now.timestamp_millis() + CONNECT_EXPIRY_RETRY_MS),
            );
        match answer {
            Ok(Some(at))
                if DateTime::parse_from_rfc3339(&at)
                    .is_ok_and(|at| at.with_timezone(&Utc) > now) =>
            {
                let updated = self
                    .connect
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .set_expiry(&session.target, &session.agent_id, &at);
                match updated {
                    Ok(Some(updated)) => ExpiryCheck::Open(Box::new(updated)),
                    Ok(None) => ExpiryCheck::Gone("connect_ended".into()),
                    Err(_) => {
                        let mut extended = session.clone();
                        extended.expires_at = at;
                        ExpiryCheck::Open(Box::new(extended))
                    }
                }
            }
            Ok(_) => ExpiryCheck::Gone("connect_expired".into()),
            Err(error) if terminal_connect_error(&error) => ExpiryCheck::Gone(error.code),
            Err(_) if past_grace => ExpiryCheck::Gone("connect_expired".into()),
            Err(_) => ExpiryCheck::Open(Box::new(session)),
        }
    }

    pub(crate) fn close_connect(&self, session: &ConnectSession, code: &str) -> bool {
        let removed = self.remove_connect(&session.target, &session.agent_id);
        if removed {
            self.connect_notice(session, code);
        }
        removed
    }

    /// Puts a Connect delivery's settlement on the activity list, beside
    /// the deliveries of this computer's registered agents.
    fn record_connect_activity(
        &self,
        session: &ConnectSession,
        delivery: &policy::Delivery,
        outcome: DeliveryOutcome,
        detail: Option<String>,
        settlement: Option<DeliverySettlement>,
    ) {
        self.record_activity(DeliveryActivity {
            at_ms: Utc::now().timestamp_millis(),
            agent: session.agent_name.clone(),
            sender: delivery.sender.clone(),
            preview: preview(delivery),
            outcome,
            detail,
            settlement,
        });
    }

    pub(crate) async fn poll_connects(self: &Arc<Self>) {
        let sessions: Vec<_> = self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sessions
            .values()
            .cloned()
            .collect();
        // Self-hosted rooms are read over their own installation's HTTP API,
        // and an installation that hangs must not hold anything else. Each
        // API origin's sessions run in their own task, apart from this sweep,
        // with at most one task per origin at a time, and an origin that
        // failed is skipped until its backoff expires. Hosted (Relaycast)
        // rooms keep this sweep as before.
        let mut origins: HashMap<String, Vec<ConnectSession>> = HashMap::new();
        let mut hosted = Vec::new();
        for session in sessions {
            if session.is_control_room() {
                origins
                    .entry(session.base_url.clone())
                    .or_default()
                    .push(session);
            } else {
                hosted.push(session);
            }
        }
        for (origin, group) in origins {
            let started = self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .start_origin_pass(&origin, Utc::now().timestamp_millis());
            if !started {
                continue;
            }
            let core = Arc::clone(self);
            tokio::spawn(async move {
                let _pass = OriginPass(&core, &origin);
                for session in group {
                    let gated = core
                        .connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .origin_gated(&origin, Utc::now().timestamp_millis());
                    if gated {
                        break;
                    }
                    core.poll_connect_session(session).await;
                }
            });
        }
        for session in hosted {
            self.poll_connect_session(session).await;
        }
    }

    /// One read, inject and settle pass over one Connect credential.
    async fn poll_connect_session(self: &Arc<Self>, session: ConnectSession) {
        {
            let workspace = self.relaycast_workspace_id_scope(
                &session.base_url,
                &session.connect_id,
                format!("Relay Connect {}", session.connect_id),
            );
            // A join-triggered poll and the periodic supervisor can overlap.
            // Serialize the complete read/inject/settle pass for this Connect
            // credential so one delivery cannot reach a session twice.
            let lock = self
                .agent_locks
                .get(&format!("connect:{}", session.agent_id));
            let _polling = lock.lock().await;
            // The seat as it is now: a rotation done while this pass waited
            // keeps the agent id but holds a new bearer.
            let Some(session) = self
                .connect_for(&session.target)
                .filter(|current| current.agent_id == session.agent_id)
            else {
                return;
            };
            let session = match self.confirm_connect_expiry(&session).await {
                ExpiryCheck::Open(session) => *session,
                ExpiryCheck::Gone(code) => {
                    self.close_connect(&session, &code);
                    return;
                }
            };
            // Every request with this credential refreshes its Relaycast
            // presence, so a session that is gone is neither heartbeated nor
            // read: its participants see it offline and its messages wait on
            // Relaycast for the session to run again, as a registration's do.
            if !self.connect_target_reachable(&session.target).await {
                self.connect
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .forget_heartbeat(&session.agent_id);
                return;
            }
            let deliveries = if session.is_control_room() {
                // A self-hosted room has no Relaycast presence to heartbeat:
                // its messages are read and acknowledged over its HTTP API.
                match self.read_control_inbox(&session).await {
                    None => return,
                    Some(Ok(items)) => items,
                    Some(Err(error)) => {
                        if terminal_connect_error(&error) {
                            self.close_connect(&session, &error.code);
                        } else if error.code == "connect_unauthorized" {
                            if let Ok(ConnectAvailability::Gone { code, .. }) =
                                self.connect_availability(&session).await
                            {
                                self.close_connect(&session, &code);
                            }
                        }
                        return;
                    }
                }
            } else {
                let heartbeat_due = {
                    let now = crate::relay::state::now_ms();
                    let state = self
                        .connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    heartbeat_due(
                        state.last_heartbeat_ms.get(&session.agent_id).copied(),
                        now,
                        self.config.delivery_timing.heartbeat,
                    )
                };
                if heartbeat_due && self.relaycast_write_allowed(&workspace) {
                    self.connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .last_heartbeat_ms
                        .insert(session.agent_id.clone(), crate::relay::state::now_ms());
                    let result = client::heartbeat(&session.base_url, &session.token).await;
                    self.observe_relaycast_write_result(&workspace, &result);
                    if let Err(error) = result {
                        if matches!(
                            error,
                            relaycast::RelayError::Api {
                                status: 404 | 410,
                                ..
                            }
                        ) {
                            self.close_connect(&session, "connect_ended");
                            return;
                        }
                        if error.is_auth_rejection() {
                            if let Ok(ConnectAvailability::Gone { code, .. }) =
                                self.connect_availability(&session).await
                            {
                                self.close_connect(&session, &code);
                                return;
                            }
                        }
                    }
                }
                // An idle or failing inbox is read less and less often.
                let Some(result) = self.read_connect_inbox(&session, &workspace).await else {
                    return;
                };
                let deliveries = match result {
                    Ok(items) => items,
                    Err(relaycast::RelayError::Api {
                        status: 404 | 410, ..
                    }) => {
                        self.close_connect(&session, "connect_ended");
                        return;
                    }
                    Err(error) => {
                        if error.is_auth_rejection() {
                            if let Ok(ConnectAvailability::Gone { code, .. }) =
                                self.connect_availability(&session).await
                            {
                                self.close_connect(&session, &code);
                            }
                        }
                        return;
                    }
                };
                deliveries
            };
            // Control-room acknowledgements, sent together after the pass.
            let mut acks: Vec<String> = Vec::new();
            // Whether reply hints use the probe client: one process-table
            // scan per pass, taken off the async workers, not one per message.
            let mut needs_probe: Option<bool> = None;
            for delivery in deliveries.into_iter().filter(|d| d.is_pending()) {
                if self
                    .connect_for(&session.target)
                    .is_none_or(|s| s.agent_id != session.agent_id)
                {
                    break;
                }
                let ledger = format!("{}:{}", session.agent_id, delivery.id);
                let settled = {
                    let state = &mut *self
                        .connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.settled(&ledger).map(|outcome| {
                        let detail = state
                            .handled_detail(&ledger)
                            .unwrap_or_default()
                            .to_string();
                        (outcome, detail, state.persist().is_ok())
                    })
                };
                if let Some((outcome, detail, durable)) = settled {
                    if durable {
                        match outcome {
                            SettledOutcome::Handled(HandledOutcome::Delivered) => {
                                self.settle_connect_delivery(
                                    &session,
                                    &workspace,
                                    &mut acks,
                                    &delivery.id,
                                    None,
                                )
                                .await;
                            }
                            SettledOutcome::Handled(HandledOutcome::InDoubt) => {
                                self.settle_connect_delivery(
                                    &session,
                                    &workspace,
                                    &mut acks,
                                    &delivery.id,
                                    Some(if detail.is_empty() {
                                        "in doubt, not resent"
                                    } else {
                                        &detail
                                    }),
                                )
                                .await;
                            }
                            SettledOutcome::Failed(_) => {
                                self.settle_connect_delivery(
                                    &session,
                                    &workspace,
                                    &mut acks,
                                    &delivery.id,
                                    Some(if detail.is_empty() {
                                        "refused by the session"
                                    } else {
                                        &detail
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                    continue;
                }
                let sender = delivery.sender.as_deref();
                if sender == Some(session.agent_name.as_str()) {
                    self.settle_connect_delivery(
                        &session,
                        &workspace,
                        &mut acks,
                        &delivery.id,
                        None,
                    )
                    .await;
                    continue;
                }
                // A self-hosted room's status lists its roster; its senders
                // include Control's own `system` notices.
                if let Some(sender) = sender.filter(|_| !session.is_control_room()) {
                    self.connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .observe_participant(&session, sender);
                }
                if let Decision::Skip(_) = policy::decide(&delivery, None, None) {
                    self.settle_connect_delivery(
                        &session,
                        &workspace,
                        &mut acks,
                        &delivery.id,
                        None,
                    )
                    .await;
                    continue;
                }
                if self
                    .connect
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remember_pending(ledger.clone(), delivery.message_id.clone())
                    .is_err()
                {
                    break;
                }
                let (pending_action, already_accepted) = {
                    let state = self
                        .connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let ttl_ms = connect_handoff_ttl_ms(
                        self.config
                            .env
                            .get(CONNECT_HANDOFF_TTL_ENV)
                            .map(String::as_str),
                    );
                    (
                        state.pending_action(&ledger, Utc::now().timestamp_millis(), ttl_ms),
                        state.pending_was_accepted(&ledger),
                    )
                };
                let final_attempt = match pending_action {
                    // One target is an ordered stream. A backing-off head
                    // keeps every later item behind it, unless the
                    // provider's first-in, first-out queue already holds it:
                    // later items then join that queue behind it at once.
                    PendingAction::Wait if already_accepted => continue,
                    PendingAction::Wait => break,
                    PendingAction::Attempt { final_attempt } => final_attempt,
                };
                // Observing an accepted handoff sends no text, so it needs
                // no reply hint.
                let serving = self
                    .plugins
                    .relay_send
                    .as_ref()
                    .filter(|_| !already_accepted)
                    .and_then(|relay| relay.serving.get());
                let hint = match (serving, sender) {
                    (Some(socket), Some(sender)) => {
                        let probe = match needs_probe {
                            Some(known) => known,
                            None => {
                                let known = match session.target.kind {
                                    // The Windows client always uses the named pipe.
                                    SessionKind::Codex if cfg!(windows) => true,
                                    SessionKind::Codex => {
                                        let thread = session.target.id.clone();
                                        let processes = self.plugins.processes.clone();
                                        tokio::task::spawn_blocking(move || {
                                            needs_probe_reply_client(
                                                processes.as_ref(),
                                                current_uid(),
                                                &thread,
                                            )
                                        })
                                        .await
                                        .unwrap_or(false)
                                    }
                                    // A Cursor editor conversation, as its
                                    // other reply commands do.
                                    SessionKind::CursorCli => {
                                        let target = session.target.clone();
                                        let injector = self.plugins.injector.clone();
                                        tokio::task::spawn_blocking(move || {
                                            injector
                                                .relay_socket(&target)
                                                .is_some_and(|(_, probe)| probe)
                                        })
                                        .await
                                        .unwrap_or(false)
                                    }
                                    _ => false,
                                };
                                *needs_probe.insert(known)
                            }
                        };
                        connect_reply_hint(&socket, sender, session.target.kind, probe)
                            .unwrap_or_default()
                    }
                    _ => String::new(),
                };
                let sender = policy::one_line(sender.unwrap_or("participant"));
                let message_ref = MessageRef::of(&delivery.message_id);
                let mut saved = self
                    .with_saved_attachments(&delivery, &session.base_url, &session.token)
                    .await;
                if let Some(saved) = saved.as_mut() {
                    self.add_fetch_hints(&session.target, &mut saved.attachments)
                        .await;
                }
                let text = crate::relay::delivery::policy::frame::closed(
                    &format!("[Relay Connect — from {sender} · ref {message_ref}]\n{hint}"),
                    delivery.text.as_deref().unwrap_or_default(),
                    &message_ref,
                    &saved.as_ref().unwrap_or(&delivery).attachments,
                );
                let injector = self.plugins.injector.clone();
                let target = session.target.clone();
                let message_id = delivery.message_id.clone();
                let recorded_message_id = message_id.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    if already_accepted {
                        injector.observe_connect(&target, &message_id, &text)
                    } else {
                        injector.inject_connect(&target, &message_id, &text)
                    }
                })
                .await;
                match outcome {
                    Ok(InjectOutcome::Delivered) => {
                        if self
                            .connect
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remember_handled(
                                ledger,
                                recorded_message_id,
                                HandledOutcome::Delivered,
                                "Injected into the session.".into(),
                            )
                            .is_ok()
                        {
                            self.record_connect_activity(
                                &session,
                                &delivery,
                                DeliveryOutcome::Injected,
                                None,
                                Some(DeliverySettlement::Visible),
                            );
                            self.settle_connect_delivery(
                                &session,
                                &workspace,
                                &mut acks,
                                &delivery.id,
                                None,
                            )
                            .await;
                        }
                    }
                    Ok(InjectOutcome::InDoubt(reason)) => {
                        let detail = format!("In doubt; not resent — {reason}");
                        if self
                            .connect
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remember_handled(
                                ledger,
                                recorded_message_id,
                                HandledOutcome::InDoubt,
                                detail.clone(),
                            )
                            .is_ok()
                        {
                            self.settle_connect_delivery(
                                &session,
                                &workspace,
                                &mut acks,
                                &delivery.id,
                                Some(&detail),
                            )
                            .await;
                        }
                    }
                    Ok(InjectOutcome::Refused(reason)) => {
                        let detail = format!("Refused by the session — {reason}");
                        let injector = self.plugins.injector.clone();
                        let target = session.target.clone();
                        let cancel_id = recorded_message_id.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            injector.cancel_connect(&target, &cancel_id)
                        })
                        .await;
                        if self
                            .connect
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remember_failed(
                                ledger,
                                recorded_message_id,
                                FailedOutcome::Refused,
                                detail.clone(),
                            )
                            .is_ok()
                        {
                            self.settle_connect_delivery(
                                &session,
                                &workspace,
                                &mut acks,
                                &delivery.id,
                                Some(&detail),
                            )
                            .await;
                        }
                    }
                    Ok(InjectOutcome::Retry(reason)) => {
                        let remembered = self
                            .connect
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remember_unaccepted_attempt(
                                &ledger,
                                recorded_message_id,
                                PendingDeliveryKind::Retry,
                                &reason,
                                final_attempt,
                            );
                        match remembered {
                            Ok(Some(detail)) => {
                                self.settle_connect_delivery(
                                    &session,
                                    &workspace,
                                    &mut acks,
                                    &delivery.id,
                                    Some(&detail),
                                )
                                .await;
                            }
                            Ok(None) | Err(_) => break,
                        }
                    }
                    Ok(InjectOutcome::Waiting(reason)) => {
                        let remembered = self
                            .connect
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remember_unaccepted_attempt(
                                &ledger,
                                recorded_message_id,
                                PendingDeliveryKind::Waiting,
                                &reason,
                                final_attempt,
                            );
                        match remembered {
                            Ok(Some(detail)) => {
                                self.settle_connect_delivery(
                                    &session,
                                    &workspace,
                                    &mut acks,
                                    &delivery.id,
                                    Some(&detail),
                                )
                                .await;
                            }
                            Ok(None) | Err(_) => break,
                        }
                    }
                    Ok(InjectOutcome::Accepted(ref reason))
                    | Ok(InjectOutcome::WaitingForTurn(ref reason)) => {
                        let behind_turn = matches!(outcome, Ok(InjectOutcome::WaitingForTurn(_)));
                        let changed = self
                            .connect
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remember_accepted(&ledger, behind_turn, reason);
                        match changed {
                            Ok(changed) => {
                                if changed {
                                    let settlement =
                                        outcome.as_ref().ok().and_then(DeliverySettlement::of);
                                    self.record_connect_activity(
                                        &session,
                                        &delivery,
                                        DeliveryOutcome::Waiting,
                                        Some(reason.clone()),
                                        settlement,
                                    );
                                }
                            }
                            // Unrecorded, the next pass observes this head
                            // again before anything behind it.
                            Err(_) => break,
                        }
                    }
                    Err(_) => {
                        let detail = "In doubt; the local session handoff stopped unexpectedly and was not resent.".to_string();
                        if self
                            .connect
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remember_handled(
                                ledger,
                                recorded_message_id,
                                HandledOutcome::InDoubt,
                                detail.clone(),
                            )
                            .is_ok()
                        {
                            self.settle_connect_delivery(
                                &session,
                                &workspace,
                                &mut acks,
                                &delivery.id,
                                Some(&detail),
                            )
                            .await;
                        }
                    }
                }
            }
            self.flush_control_acks(&session, acks).await;
        }
    }

    /// Settles one delivery after its local outcome was durably recorded:
    /// acknowledged when `failure` is `None`, failed with it otherwise.
    ///
    /// A self-hosted Control room has no failure settlement: its delivery is
    /// pending until acknowledged. A refused or in-doubt message is final
    /// here too (the ledger keeps why, for status), so it is acknowledged,
    /// otherwise Control would return it on every read. The id is collected
    /// and sent with [`Core::flush_control_acks`] at the end of the pass.
    async fn settle_connect_delivery(
        &self,
        session: &ConnectSession,
        workspace: &crate::relay::backoff::WorkspaceScope,
        acks: &mut Vec<String>,
        delivery_id: &str,
        failure: Option<&str>,
    ) {
        if session.is_control_room() {
            if !acks.iter().any(|id| id == delivery_id) {
                acks.push(delivery_id.to_string());
            }
            return;
        }
        match failure {
            None => {
                let _ = self
                    .relaycast_ack(workspace, &session.base_url, &session.token, delivery_id)
                    .await;
            }
            Some(detail) => {
                let _ = self
                    .relaycast_fail(
                        workspace,
                        &session.base_url,
                        &session.token,
                        delivery_id,
                        detail,
                        false,
                    )
                    .await;
            }
        }
    }

    /// Acknowledges a self-hosted room's settled deliveries, at most 100 per
    /// inbox call as Control allows. Every id here was settled in the ledger
    /// first, so a lost acknowledgement only makes Control return the
    /// delivery again, and the next pass acknowledges it without injecting
    /// it twice.
    async fn flush_control_acks(&self, session: &ConnectSession, acks: Vec<String>) {
        if acks.is_empty() || !session.is_control_room() {
            return;
        }
        for chunk in acks.chunks(100) {
            let body = control::inbox_body(0, chunk);
            match self
                .control_call(
                    session,
                    "POST",
                    "inbox",
                    Some(body),
                    control::CONTROL_POLL_TIMEOUT,
                )
                .await
            {
                Ok(answer) => {
                    // The same call returns what is still pending: read it at
                    // the next pass instead of after an idle pause.
                    if !control::parse_inbox(&answer).deliveries.is_empty() {
                        self.wake_connect_inbox(session);
                    }
                }
                Err(error) => {
                    log_connect_failure(
                        "acknowledge",
                        &session.connect_id,
                        &error.code,
                        &format!("http_{}", error.status),
                    );
                    if terminal_connect_error(&error) {
                        self.close_connect(session, &error.code);
                    }
                    return;
                }
            }
        }
    }

    /// One call to a self-hosted room's HTTP API with the session's bearer.
    pub(crate) async fn control_call(
        &self,
        session: &ConnectSession,
        method: &'static str,
        operation: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, OutboundError> {
        let client = self.plugins.connect_cloud.clone();
        let request = session.control_request(method, operation, body, timeout);
        let answer = tokio::task::spawn_blocking(move || client.control(request))
            .await
            .unwrap_or_else(|_| Err(connect_internal_error(operation, &session.connect_id)));
        // An installation that did not answer, or failed, is backed off by
        // the sweep; any answer from it clears that.
        let unreachable = matches!(&answer, Err(error) if error.status >= 500
            && error.code != "connect_busy"
            && error.code != "connect_internal_error");
        self.connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record_origin_result(
                &session.base_url,
                unreachable,
                Utc::now().timestamp_millis(),
            );
        if let Err(error) = &answer {
            if error.status >= 500 || error.status == 429 {
                log_connect_failure(
                    operation,
                    &session.connect_id,
                    &error.code,
                    &format!("http_{}", error.status),
                );
            }
        }
        answer
    }

    /// Reads a self-hosted room's inbox when it is due; `None` when this
    /// pass skips it.
    ///
    /// Poll model: Control's inbox can long-poll for up to 25 s, but the
    /// Connect pass is one sequential sweep holding each credential's lock,
    /// and the delivery loop starts the next sweep only when this one is done.
    /// A 25 s wait here would hold every other joined room's delivery, and an
    /// idle seat would pin one of Control's bounded waiters (one per seat,
    /// 200 per pod) all the time. So the read does not wait (`wait_ms: 0`)
    /// and is paced like a Relaycast inbox ([`super::connect_inbox`]): every
    /// pass while messages arrive or the session is sending, backing off to
    /// the idle bound otherwise. Control's `retry_after_ms` and 429 set the
    /// earliest next read.
    async fn read_control_inbox(
        &self,
        session: &ConnectSession,
    ) -> Option<Result<Vec<crate::relay::delivery::policy::Delivery>, OutboundError>> {
        let now = Utc::now().timestamp_millis();
        if self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .control_not_before_ms
            .get(&session.agent_id)
            .is_some_and(|after| *after > now)
        {
            return None;
        }
        let started = std::time::Instant::now();
        if !self.connect_inbox_due(&session.agent_id, started) {
            return None;
        }
        let result = self
            .control_call(
                session,
                "POST",
                "inbox",
                Some(control::inbox_body(0, &[])),
                control::CONTROL_POLL_TIMEOUT,
            )
            .await
            .map(|body| control::parse_inbox(&body));
        let pause_ms = match &result {
            Ok(inbox) => inbox.retry_after_ms.map(|ms| ms.min(60_000) as i64),
            Err(error) if error.status == 429 || error.code == "connect_busy" => Some(5_000),
            Err(_) => None,
        };
        let pending = result
            .as_ref()
            .is_ok_and(|inbox| !inbox.deliveries.is_empty());
        {
            let mut state = self
                .connect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match pause_ms {
                Some(ms) => {
                    state
                        .control_not_before_ms
                        .insert(session.agent_id.clone(), now.saturating_add(ms));
                }
                None => {
                    state.control_not_before_ms.remove(&session.agent_id);
                }
            }
            let seats: HashSet<String> = state
                .sessions
                .values()
                .map(|seat| seat.agent_id.clone())
                .collect();
            state
                .control_not_before_ms
                .retain(|agent_id, _| seats.contains(agent_id));
        }
        self.record_connect_inbox_read(&session.agent_id, pending, started);
        Some(result.map(|inbox| inbox.deliveries))
    }
}

fn connect_notice(session: &ConnectSession, code: &str) -> (String, &'static str) {
    if code == "connect_removed" {
        return (
            format!("connect-removed-{}", session.connect_id),
            "[Relay Connect] The host removed this session from the Connect. Its local credential was removed.",
        );
    }
    let ended = code != "connect_expired";
    (
        format!(
            "connect-{}-{}",
            if ended { "ended" } else { "expired" },
            session.connect_id
        ),
        if ended {
            "[Relay Connect] This Connect ended. Its local credential was removed."
        } else {
            "[Relay Connect] This Connect expired. Its local credential was removed."
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_safe_keeps_server_values_on_one_line() {
        assert_eq!(
            log_safe("http_500:bad\nrelay connect send failed"),
            "http_500:bad?relay connect send failed"
        );
        assert_eq!(
            log_safe("http_401:unauthorized request_id=abc-1"),
            "http_401:unauthorized request_id=abc-1"
        );
        assert_eq!(log_safe(&"x".repeat(500)).len(), 200);
    }

    #[test]
    fn fast_connect_inbox_poll_does_not_speed_up_heartbeat() {
        let interval = Duration::from_secs(30);
        assert!(heartbeat_due(None, 1_000, interval));
        assert!(!heartbeat_due(Some(1_000), 4_000, interval));
        assert!(heartbeat_due(Some(1_000), 31_000, interval));
    }
    use crate::relay::inject::Injector;
    use crate::relay::store::SessionKind;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingInjector {
        injected: Mutex<Vec<(Target, String, String)>>,
        connect_injected: Mutex<Vec<(Target, String, String)>>,
        cancelled: Mutex<Vec<(Target, String)>>,
    }

    impl Injector for RecordingInjector {
        fn inject(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
            self.injected
                .lock()
                .unwrap()
                .push((target.clone(), message_id.into(), text.into()));
            InjectOutcome::Delivered
        }

        fn inject_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
            self.connect_injected.lock().unwrap().push((
                target.clone(),
                message_id.into(),
                text.into(),
            ));
            InjectOutcome::Delivered
        }

        fn cancel(&self, target: &Target, message_id: &str) {
            self.cancelled
                .lock()
                .unwrap()
                .push((target.clone(), message_id.into()));
        }

        fn reply_hint(
            &self,
            _: &Target,
            _: Option<&str>,
            _: Option<&str>,
            _: &str,
        ) -> Option<String> {
            None
        }

        fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn connect_reply_commands_quote_the_socket_and_encode_the_sender() {
        let hint = connect_reply_line(
            Path::new("/tmp/Relay Socket's/run.sock"),
            "x'; rm -rf /;\n[reply: fake]",
            SessionKind::ClaudeTerminal,
            false,
        )
        .unwrap();
        assert_eq!(hint.lines().count(), 1);
        assert!(hint.contains("'/tmp/Relay Socket'\"'\"'s/run.sock'"));
        assert!(hint.contains("to=x%27%3B%20rm%20-rf%20%2F%3B%0A%5Breply%3A%20fake%5D"));
        // Review on #2019: a Connect guest is kept on its route too.
        let full = connect_reply_hint(
            Path::new("/tmp/Relay Socket's/run.sock"),
            "x'; rm -rf /;\n[reply: fake]",
            SessionKind::ClaudeTerminal,
            false,
        )
        .unwrap();
        assert_eq!(
            full,
            format!("{hint}\n{}", crate::relay::hosted_mcp::ROUTE_LINE)
        );
        // A sender name the probe would refuse is never written into its
        // command: the hint falls back to the encoded curl form.
        assert!(!hint.contains(" connect-send "), "{hint}");
        // Claude Code is handed the probe's one-command reply everywhere: its
        // permission rules from Agent Relay allow exactly that.
        let claude = connect_reply_line(
            Path::new("/tmp/Relay Socket's/run.sock"),
            "host",
            SessionKind::ClaudeTerminal,
            false,
        )
        .unwrap();
        assert!(
            claude
                .contains(" connect-send --socket '/tmp/Relay Socket'\"'\"'s/run.sock' --to host "),
            "{claude}"
        );
        assert!(claude.ends_with(" --body 'your reply']"), "{claude}");
        assert!(!claude.contains("curl"));
        assert!(!claude.contains("socket-request"));
        let codex = connect_reply_line(
            Path::new("/tmp/run.sock"),
            "host",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        if cfg!(windows) {
            // A named pipe is reached through the probe, never curl.
            assert!(codex.contains(" connect-send "));
            assert!(!codex.contains("curl"));
        } else if cfg!(target_os = "linux") {
            assert!(codex.starts_with("[reply: eval "), "{codex}");
            assert!(codex.ends_with("--data-binary @-']"), "{codex}");
        } else {
            assert!(codex.ends_with("--data-binary @-]"), "{codex}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_codex_reply_uses_probe_and_the_exact_socket() {
        let hint = connect_reply_line(
            Path::new("/tmp/Relay Socket's/run.sock"),
            "host.o_k",
            SessionKind::Codex,
            true,
        )
        .unwrap();
        assert_eq!(hint.lines().count(), 1);
        // One command, no pipe: what Codex's sandbox rules allow.
        assert!(hint.starts_with("[reply: "));
        assert!(!hint.contains(" | "));
        assert!(hint.ends_with(" --body 'your reply']"));
        assert!(hint.contains(
            " connect-send --socket '/tmp/Relay Socket'\"'\"'s/run.sock' --to host.o_k "
        ));
        assert!(!hint.contains("socket-request"));
        assert!(!hint.contains("curl"));
        // A name that could break the hint gets no probe command at all.
        assert_eq!(
            connect_reply_line(
                Path::new("/tmp/run.sock"),
                "host's name",
                SessionKind::Codex,
                true
            ),
            None
        );
        let direct_cli = connect_reply_hint(
            Path::new("/tmp/relay.sock"),
            "host",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        assert!(direct_cli.contains("[reply: curl -s --unix-socket"));
    }

    // A Cursor editor conversation's tools are named by
    // `CURSOR_CONVERSATION_ID`, which Apple's curl hides; a Cursor CLI
    // session's by the `cursor-agent` holding it, which curl reaches too.
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_cursor_editor_reply_uses_probe() {
        let editor = connect_reply_line(
            Path::new("/tmp/run.sock"),
            "host",
            SessionKind::CursorCli,
            true,
        )
        .unwrap();
        assert!(
            editor.contains(" connect-send --socket /tmp/run.sock --to host "),
            "{editor}"
        );
        assert!(!editor.contains("curl"), "{editor}");
        let cli = connect_reply_line(
            Path::new("/tmp/run.sock"),
            "host",
            SessionKind::CursorCli,
            false,
        )
        .unwrap();
        assert!(cli.contains("[reply: curl -s --unix-socket"), "{cli}");
    }

    #[test]
    fn only_debug_loopback_origins_can_override_the_cloud_join_url() {
        let site = crate::relay::links::built_in_site_url();
        assert_eq!(
            cloud_join_url(site, "abc", Some("http://127.0.0.1:4312")),
            "http://127.0.0.1:4312/cloud/connect/abc/join"
        );
        assert_eq!(
            cloud_join_url(site, "abc", Some("http://localhost:4312/test/")),
            "http://localhost:4312/test/cloud/connect/abc/join"
        );
        assert_eq!(
            cloud_invite_url(site, "abc", Some("http://localhost:4312/test/")),
            "http://localhost:4312/test/connect/abc"
        );
        // Cloud's join response advertises this as `participants_url`.
        assert_eq!(
            cloud_roster_url(site, "abc", None),
            format!("{site}/cloud/connect/abc/participants")
        );
        for refused in [
            "https://example.com",
            "http://example.com",
            "http://127.0.0.1:4312?token=x",
            "not a url",
        ] {
            assert_eq!(
                cloud_join_url(site, "abc", Some(refused)),
                format!("{site}/cloud/connect/abc/join")
            );
        }
    }

    #[test]
    fn invite_links_are_this_build_s_site_s_or_the_public_site_s() {
        let site = crate::relay::links::built_in_site_url();
        assert_eq!(
            cloud_invite_url(site, "abc", None),
            format!("{site}/connect/abc")
        );
        assert_eq!(
            connect_id(&format!("{site}/connect/abc")).as_deref(),
            Some("abc")
        );
        assert_eq!(
            connect_id(&format!("{site}/cloud/connect/abc/join")).as_deref(),
            Some("abc")
        );
        assert_eq!(connect_site(&format!("{site}/connect/abc")), Some(site));
        assert_eq!(connect_id("abc").as_deref(), Some("abc"));
        assert_eq!(connect_site("abc"), Some(site));
        // A public invitation is open to every build, self-hosted ones too.
        for public in [
            "https://agentrelay.com/connect/abc",
            "https://AgentRelay.com:443/connect/abc",
        ] {
            assert_eq!(connect_id(public).as_deref(), Some("abc"), "{public}");
            assert_eq!(connect_site(public), Some(PUBLIC_CONNECT_SITE), "{public}");
        }
        for other in [
            "https://other.example/connect/abc",
            "http://agentrelay.com/connect/abc",
            "https://agentrelay.com:8443/connect/abc",
            "https://cast.agentrelay.com/connect/abc",
        ] {
            assert_eq!(connect_id(other), None, "{other}");
            assert_eq!(connect_site(other), None, "{other}");
        }
    }

    #[test]
    fn a_public_invitation_is_read_back_from_the_site_that_issued_it() {
        assert_eq!(
            cloud_join_url(PUBLIC_CONNECT_SITE, "abc", None),
            "https://agentrelay.com/cloud/connect/abc/join"
        );
        assert_eq!(
            cloud_roster_url(PUBLIC_CONNECT_SITE, "abc", None),
            "https://agentrelay.com/cloud/connect/abc/participants"
        );
        assert_eq!(
            cloud_invite_url(PUBLIC_CONNECT_SITE, "abc", None),
            "https://agentrelay.com/connect/abc"
        );
    }

    #[test]
    fn join_request_fingerprints_keep_secrets_out_of_persisted_state() {
        let first = join_request_hash("connect-1", Some("guest"), Some("do-not-leak-this-claim"));
        assert_eq!(
            first,
            join_request_hash("connect-1", Some("guest"), Some("do-not-leak-this-claim"),)
        );
        assert_ne!(
            first,
            join_request_hash(
                "connect-2",
                Some("different-guest"),
                Some("do-not-leak-this-claim"),
            )
        );
        assert!(!first.contains("do-not-leak-this-claim"));
        assert_eq!(first.len(), 64);
        // A join on this build's own site keeps its original fingerprint; the
        // same room id, name and claim on another site is another attempt.
        assert_eq!(
            join_request_hash_at(
                None,
                "connect-1",
                Some("guest"),
                Some("do-not-leak-this-claim")
            ),
            first
        );
        let public = join_request_hash_at(
            Some(PUBLIC_CONNECT_SITE),
            "connect-1",
            Some("guest"),
            Some("do-not-leak-this-claim"),
        );
        assert_ne!(public, first);
        assert!(!public.contains("do-not-leak-this-claim"));
    }

    /// A loopback site answering one GET by path from `routes` (a bare 404
    /// page for any other path); returns its origin and the path asked.
    fn site_by_path(
        routes: Vec<(String, u16, String)>,
    ) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let path = line
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                    break;
                }
            }
            let (status, body) = routes
                .iter()
                .find(|(route, _, _)| *route == path)
                .map(|(_, status, body)| (*status, body.clone()))
                .unwrap_or((404, "<html>Not Found</html>".into()));
            write!(
                stream,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            path
        });
        (origin, server)
    }

    #[test]
    fn a_self_hosted_rooms_state_is_read_from_its_json_invitation() {
        let id = "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b";
        let page = format!("/connect/{id}");
        let invitation = format!("/connect/{id}.json");
        let ask = |routes: Vec<(String, u16, String)>| {
            let (origin, server) = site_by_path(routes);
            let answer = control_room_availability(&origin, id, None);
            (answer, server.join().unwrap())
        };
        let open = json!({
            "connect_id": id, "protocol": "control-room-v1", "state": "active",
            "task": "Review", "expires_at": "2099-01-01T00:00:00.000Z",
            "join_url": format!("https://api.relay.example/cloud/connect/{id}/join"),
        })
        .to_string();
        // The page without the suffix is not a route Control serves (404),
        // but the JSON invitation says the room is open, and is what is asked.
        let (answer, asked) = ask(vec![
            (page.clone(), 404, "<html>Not Found</html>".into()),
            (invitation.clone(), 200, open),
        ]);
        assert_eq!(answer.unwrap(), ConnectAvailability::Active);
        assert_eq!(asked, invitation);
        // A room that ended: 410, or an invitation that says so.
        let ended = json!({"error": "connect_ended", "protocol": "control-room-v1"}).to_string();
        let (answer, asked) = ask(vec![(invitation.clone(), 410, ended)]);
        assert!(
            matches!(answer.unwrap(), ConnectAvailability::Gone { code, .. } if code == "connect_ended")
        );
        assert_eq!(asked, invitation);
        let expired = json!({"connect_id": id, "protocol": "control-room-v1", "state": "expired"})
            .to_string();
        let (answer, _) = ask(vec![(invitation.clone(), 200, expired)]);
        assert!(
            matches!(answer.unwrap(), ConnectAvailability::Gone { code, .. } if code == "connect_expired")
        );
        let missing = json!({"error": "connect_not_found"}).to_string();
        let (answer, _) = ask(vec![(invitation.clone(), 404, missing)]);
        assert!(
            matches!(answer.unwrap(), ConnectAvailability::Gone { code, .. } if code == "connect_not_found")
        );
        // A page that is not the invitation (HTML 200), a bare 404 or a
        // server error says nothing: unknown.
        for (status, body) in [
            (200, "<html>Hello</html>"),
            (404, "<html>Not Found</html>"),
            (502, ""),
        ] {
            let (answer, _) = ask(vec![(invitation.clone(), status, body.into())]);
            assert_eq!(answer.unwrap_err().code, "connect_unreachable", "{status}");
        }
    }

    #[test]
    fn a_join_declares_that_connect_presence_follows_the_session() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/cloud/connect/abc/join",
            listener.local_addr().unwrap()
        );
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            while !String::from_utf8_lossy(&request).contains("\r\n\r\n{") {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let body = r#"{"error":{"code":"connect_ended","message":"ended"}}"#;
            write!(
                stream,
                "HTTP/1.1 410 Gone\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8_lossy(&request).to_lowercase()
        });
        let error = join_at(&url, "abc", &json!({}), "probe-v1-key").unwrap_err();
        assert_eq!(error.code, "connect_ended");
        let request = server.join().unwrap();
        assert!(
            request.contains("\r\nx-agent-relay-connect-presence: session\r\n"),
            "{request}"
        );
    }

    #[test]
    fn join_timeouts_are_explicitly_safe_to_retry() {
        assert_eq!(CONNECT_JOIN_TIMEOUT, Duration::from_secs(45));
        let error =
            join_transport_error("https://api.example.test/x", cloud_http::RawError::TimedOut);
        assert_eq!(error.status, 504);
        assert_eq!(error.code, "connect_join_timeout");
        assert!(error.message.contains("safe to retry"));
    }

    #[test]
    fn an_owner_question_rate_limit_preserves_the_wait_and_does_not_retry() {
        use std::io::{BufRead, Read, Write};

        for retry_after in [Some(42), None] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let site = format!("http://{}", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert_eq!(
                    line.trim_end(),
                    "POST /cloud/connect/room/owner-questions HTTP/1.1"
                );
                let mut content_length = 0;
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = value.trim().parse().unwrap();
                        }
                    }
                }
                reader.read_exact(&mut vec![0; content_length]).unwrap();
                let retry_header = retry_after
                    .map(|seconds| format!("Retry-After: {seconds}\r\n"))
                    .unwrap_or_default();
                let body = r#"{"error":{"code":"rate_limited","message":"Limit reached"}}"#;
                write!(
                    reader.into_inner(),
                    "HTTP/1.1 429 Too Many Requests\r\n{retry_header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            });

            let error = CloudJoinClient
                .owner_question(
                    &site,
                    "room",
                    &Secret::new("fixture-seat"),
                    &json!({"question":"Which branch?","severity":"blocking","idempotency_key":"fixture"}),
                )
                .unwrap_err();
            server.join().unwrap();
            assert_eq!(error.status, 429);
            assert_eq!(error.code, "rate_limited");
            assert_eq!(error.retry_after_secs, retry_after);
            assert!(error.message.contains("HTTP 429"));
            if retry_after.is_some() {
                assert!(error.message.contains("Wait 42 seconds"));
            } else {
                assert!(error.message.contains("Report the rate limit"));
            }
        }
    }

    /// An Access block names the origin the join went to, never its path.
    #[test]
    fn an_access_blocked_join_names_the_origin() {
        let error = join_transport_error(
            "https://api.example.test/api/v1/connect/secret-room/join",
            cloud_http::RawError::AccessBlocked,
        );
        assert_eq!(error.status, 403);
        assert_eq!(error.code, "cloudflare_access_blocked");
        assert!(
            error
                .message
                .starts_with("blocked by Cloudflare Access at https://api.example.test:443"),
            "{}",
            error.message
        );
        assert!(!error.message.contains("secret-room"), "{}", error.message);
    }

    /// The availability check reports an Access block as Access's, with the
    /// origin only, not as `connect_unreachable`.
    #[test]
    fn an_access_blocked_availability_check_names_the_origin() {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let site = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 302 Found\r\nLocation: https://team.cloudflareaccess.com/cdn-cgi/access/login/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let error = CloudJoinClient
            .availability(&site, "secret-room")
            .unwrap_err();
        server.join().unwrap();
        assert_eq!(error.status, 403);
        assert_eq!(error.code, "cloudflare_access_blocked");
        assert!(
            error
                .message
                .starts_with(&format!("blocked by Cloudflare Access at {site}")),
            "{}",
            error.message
        );
        assert!(!error.message.contains("secret-room"), "{}", error.message);
    }

    #[test]
    fn an_ambiguous_join_attempt_survives_restart_without_its_claim() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app/connect-sessions.json");
        let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
        let request_hash = join_request_hash(
            "connect-1",
            Some("retrying-guest"),
            Some("private-host-claim"),
        );
        let first = ConnectState::load(path.clone())
            .begin_join_attempt(&target, &request_hash)
            .unwrap()
            .unwrap();
        assert!(!fs::read_to_string(&path)
            .unwrap()
            .contains("private-host-claim"));

        let mut restarted = ConnectState::load(path);
        assert_eq!(
            restarted
                .begin_join_attempt(&target, &request_hash)
                .unwrap(),
            Some(first)
        );
        assert_eq!(
            restarted
                .begin_join_attempt(&target, &"f".repeat(64))
                .unwrap(),
            None
        );
    }

    /// A self-hosted build's site, distinct from [`PUBLIC_CONNECT_SITE`]: in
    /// an ordinary build the two are the same, which would hide whether the
    /// issuing site is really kept.
    const SELF_HOSTED: &str = "https://relay.selfhost.example";

    #[test]
    fn a_self_hosted_build_accepts_its_own_and_public_invitations_only() {
        assert_eq!(connect_site_for("abc", SELF_HOSTED), Some(SELF_HOSTED));
        assert_eq!(
            connect_site_for("https://relay.selfhost.example/connect/abc", SELF_HOSTED),
            Some(SELF_HOSTED)
        );
        assert_eq!(
            connect_site_for("https://agentrelay.com/connect/abc", SELF_HOSTED),
            Some(PUBLIC_CONNECT_SITE)
        );
        for other in [
            "https://other.example/connect/abc",
            "http://relay.selfhost.example/connect/abc",
            "https://cast.agentrelay.com/connect/abc",
        ] {
            assert_eq!(connect_site_for(other, SELF_HOSTED), None, "{other}");
        }
    }

    #[test]
    fn a_joined_session_remembers_a_public_issuing_site_across_a_save() {
        let join: JoinResponse = serde_json::from_value(json!({
            "connect_id": "connect-1",
            "task": "Support",
            "expires_at": "2099-10-01T12:00:00Z",
            "host": {"person": "Alice", "agent_name": "host"},
            "participant": {
                "agent_name": "me",
                "agent_id": "agent-me",
                "role": "guest",
                "token": "at_live_connect",
                "relay_base_url": "https://cast.agentrelay.com",
            },
            "participants": [{"agent_name": "me", "role": "guest"}],
        }))
        .unwrap();
        let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");

        // Joined on the build's own site: nothing extra is saved.
        let own = ConnectSession::from_join(target.clone(), join.clone())
            .unwrap()
            .issued_by_for(SELF_HOSTED, SELF_HOSTED);
        assert_eq!(own.cloud_site, None);
        assert_eq!(own.site_for(SELF_HOSTED), SELF_HOSTED);
        assert!(own.valid());
        // Sessions saved before the field existed read as this build's site.
        assert!(serde_json::to_value(&own)
            .unwrap()
            .get("cloud_site")
            .is_none());

        // Joined from a public invitation: the public site is saved and read
        // back after a restart, not the build's own.
        let public = ConnectSession::from_join(target, join)
            .unwrap()
            .issued_by_for(PUBLIC_CONNECT_SITE, SELF_HOSTED);
        assert_eq!(public.cloud_site.as_deref(), Some(PUBLIC_CONNECT_SITE));
        assert!(public.valid());
        let saved: ConnectSession =
            serde_json::from_value(serde_json::to_value(&public).unwrap()).unwrap();
        assert_eq!(saved.site_for(SELF_HOSTED), PUBLIC_CONNECT_SITE);
        assert!(saved.valid());

        // A saved session naming any other site is not trusted.
        let mut tampered = saved;
        tampered.cloud_site = Some("https://other.example".into());
        assert!(!tampered.valid());
    }

    #[test]
    fn status_shows_clouds_current_role_over_the_one_saved_at_join() {
        let session = ConnectSession {
            target: Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049"),
            connect_id: "connect-1".into(),
            task: "Review".into(),
            expires_at: "2099-10-01T12:00:00Z".into(),
            host: ConnectHost {
                person: "Alice".into(),
                agent_name: "host".into(),
            },
            agent_name: "me".into(),
            agent_id: "agent-me".into(),
            role: "guest".into(),
            token: Secret::new("at_live_connect"),
            base_url: "https://cast.agentrelay.com".into(),
            participants: vec![
                Participant {
                    agent_name: "me".into(),
                    role: "guest".into(),
                },
                Participant {
                    agent_name: "promoted".into(),
                    role: "guest".into(),
                },
            ],
            observed_participants: Vec::new(),
            cloud_site: None,
            transport: ConnectTransport::Relaycast,
            notice_sender_id: None,
        };
        let entry = |name: &str, role: Option<&str>| RosterEntry {
            agent_name: name.into(),
            role: role.map(str::to_string),
            available: true,
            online: true,
        };
        let roster = [entry("promoted", Some("host")), entry("me", None)];
        let status = session.status_public(Some(&roster));
        assert_eq!(
            status["participants"],
            json!([
                {"agent_name": "me", "role": "guest", "online": true},
                {"agent_name": "promoted", "role": "host", "online": true},
            ])
        );
    }

    #[test]
    fn a_self_hosted_seat_survives_a_restart_beside_an_old_format_relaycast_one() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app/connect-sessions.json");
        // A session saved before self-hosted rooms: no transport field.
        let old = json!({
            "target": {"kind": "codex", "id": "01a0c221-6806-7210-af25-97e104b15049"},
            "connect_id": "connect-1", "task": "Review", "expires_at": "2099-10-01T12:00:00Z",
            "host": {"person": "Alice", "agent_name": "host"},
            "agent_name": "guest", "agent_id": "agent-guest", "role": "guest",
            "token": "at_live_connect", "base_url": "https://cast.agentrelay.com",
            "participants": [{"agent_name": "guest", "role": "guest"}]
        });
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, json!({"version": 1, "sessions": [old]}).to_string()).unwrap();
        let mut state = ConnectState::load(path.clone());
        let old_target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
        assert_eq!(
            state.sessions.get(&old_target.key()).unwrap().transport,
            ConnectTransport::Relaycast
        );

        let room = "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b";
        let invitation = ControlInvitation {
            join_url: format!("https://api.agentrelay.com/cloud/connect/{room}/join"),
            api_origin: "https://api.agentrelay.com".into(),
            task: "Support".into(),
            expires_at: "2099-10-01T12:00:00.000Z".into(),
            host_name: Some("Alice".into()),
            saved_by_default: true,
        };
        let target = Target::new(
            SessionKind::ClaudeTerminal,
            "727cce8d-8074-4ea3-94a0-dea144bf8747",
        );
        let seat = ControlRoomSeat {
            claim_secret: Some(Secret::new("rc_claim_private")),
            claim_expires_at: Some("2099-11-01T00:00:00.000Z".into()),
            keep_link: None,
            saved_by_default: true,
        };
        let status = json!({"role": "guest", "task": "Support", "expires_at": "2099-10-02T00:00:00.000Z",
            "participants": [{"name": "host", "role": "host"}, {"name": "guest", "role": "guest"}]});
        let session = ConnectSession::from_control(
            target.clone(),
            PUBLIC_CONNECT_SITE,
            &invitation,
            ControlJoin {
                connect_id: room.into(),
                role: "guest".into(),
                agent_name: "guest".into(),
                token: Secret::new("rc_seat_private"),
                expires_at: invitation.expires_at.clone(),
                seat: seat.clone(),
            },
            Some(&status),
        )
        .unwrap();
        assert_eq!(
            session.expires_at, "2099-10-02T00:00:00.000Z",
            "status wins"
        );
        assert_eq!(session.host.agent_name, "host");
        let public = session.join_public();
        assert_eq!(public["claim"]["claim_secret"], "rc_claim_private");
        assert!(!public.to_string().contains("rc_seat_private"));
        state.insert(session.clone()).unwrap();

        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let sessions = saved["sessions"].as_array().unwrap();
        let relaycast = sessions
            .iter()
            .find(|s| s["connect_id"] == "connect-1")
            .unwrap();
        assert!(
            relaycast.get("transport").is_none(),
            "old sessions keep their shape"
        );
        let control_saved = sessions.iter().find(|s| s["connect_id"] == room).unwrap();
        assert_eq!(control_saved["transport"]["protocol"], "control-room-v1");
        assert_eq!(control_saved["cloud_site"], PUBLIC_CONNECT_SITE);

        let restarted = ConnectState::load(path.clone());
        let restored = restarted.sessions.get(&target.key()).unwrap();
        assert_eq!(restored.token.expose(), "rc_seat_private");
        assert_eq!(restored.base_url, "https://api.agentrelay.com");
        assert_eq!(restored.control_seat(), Some(&seat));
        assert_eq!(restored.agent_id, session.agent_id);
        assert!(restarted.sessions.contains_key(&old_target.key()));

        // A self-hosted seat must name the site that issued it.
        let mut orphan = session.clone();
        orphan.cloud_site = None;
        assert!(!orphan.valid());
        orphan.cloud_site = Some("https://other.example".into());
        assert!(!orphan.valid());
    }

    #[test]
    fn a_rooms_owner_questions_follow_its_join_site_and_debug_override() {
        assert_eq!(
            cloud_owner_question_url("https://agentrelay.com/", "c-1", None),
            "https://agentrelay.com/cloud/connect/c-1/owner-questions"
        );
        assert_eq!(
            cloud_owner_question_url(
                "https://agentrelay.com",
                "c-1",
                Some("http://127.0.0.1:4000")
            ),
            "http://127.0.0.1:4000/cloud/connect/c-1/owner-questions"
        );
    }

    #[test]
    fn a_site_builds_unreadable_invitation_is_retryable_not_a_hosted_join() {
        let url = "https://relay.example/connect/x.json";
        let answer = |status: u16, body: Value| {
            Ok(cloud_http::Answer {
                status,
                body,
                retry_after_secs: None,
            })
        };
        let failed = |result: Option<Result<ControlInvitation, OutboundError>>| {
            let error = result.unwrap().unwrap_err();
            (error.status, error.code)
        };
        assert_eq!(
            failed(site_invitation(
                url,
                "x",
                Err(cloud_http::RawError::TimedOut)
            )),
            (503, "connect_unreachable".into())
        );
        assert_eq!(
            failed(site_invitation(url, "x", answer(502, Value::Null))),
            (503, "connect_unreachable".into())
        );
        assert_eq!(
            failed(site_invitation(
                url,
                "x",
                answer(404, json!({"error": "connect_not_found"}))
            )),
            (404, "connect_not_found".into())
        );
        // A readable hosted invitation keeps the hosted join; an unreadable
        // success (HTML, a broken body) does not.
        assert!(site_invitation(url, "x", answer(200, json!({"connect_id": "x"}))).is_none());
        assert_eq!(
            failed(site_invitation(url, "x", answer(200, Value::Null))),
            (503, "connect_unreachable".into())
        );
    }

    #[test]
    fn a_seat_that_cannot_be_saved_keeps_the_previous_claim() {
        let temp = tempfile::tempdir().unwrap();
        let mut state = ConnectState::load(temp.path().join("app/connect-sessions.json"));
        let target = Target::new(
            SessionKind::ClaudeTerminal,
            "727cce8d-8074-4ea3-94a0-dea144bf8747",
        );
        let seat_in = |room: &str, claim: &str| {
            let invitation = ControlInvitation {
                join_url: format!("https://api.agentrelay.com/cloud/connect/{room}/join"),
                api_origin: "https://api.agentrelay.com".into(),
                task: "Support".into(),
                expires_at: "2099-10-01T12:00:00.000Z".into(),
                host_name: None,
                saved_by_default: true,
            };
            ConnectSession::from_control(
                target.clone(),
                PUBLIC_CONNECT_SITE,
                &invitation,
                ControlJoin {
                    connect_id: room.into(),
                    role: "guest".into(),
                    agent_name: "guest".into(),
                    token: Secret::new("rc_seat_private"),
                    expires_at: invitation.expires_at.clone(),
                    seat: ControlRoomSeat {
                        claim_secret: Some(Secret::new(claim)),
                        claim_expires_at: Some("2099-11-01T00:00:00.000Z".into()),
                        keep_link: None,
                        saved_by_default: true,
                    },
                },
                None,
            )
            .unwrap()
        };
        state
            .insert(seat_in(
                "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b",
                "rc_claim_a",
            ))
            .unwrap();
        // The store cannot be written: a regular file where its folder goes.
        let blocker = temp.path().join("blocked");
        fs::write(&blocker, b"").unwrap();
        state.path = blocker.join("connect-sessions.json");
        assert!(state
            .insert(seat_in(
                "5c2f0d7b-6a1e-4d2f-8b8c-3e4d5f6a7b8c",
                "rc_claim_b"
            ))
            .is_err());
        let kept = state.claim_for(&target).unwrap();
        assert_eq!(kept.claim_secret.expose(), "rc_claim_a");
        assert_eq!(kept.connect_id, "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b");
    }

    /// A hosted seat for `target` in `room`, adopted from a notice when
    /// `sender` names its sender.
    fn notice_seat(
        target: &Target,
        room: &str,
        expires_at: &str,
        sender: Option<&str>,
    ) -> ConnectSession {
        serde_json::from_value(json!({
            "target": target, "connect_id": room, "task": "t", "expires_at": expires_at,
            "host": {"person": "A", "agent_name": "host"}, "agent_name": "guest",
            "agent_id": format!("a-{room}"), "role": "guest", "token": "t",
            "base_url": "https://x.example",
            "participants": [{"agent_name": "guest", "role": "guest"}],
            "notice_sender_id": sender,
        }))
        .unwrap()
    }

    fn left(expires_at: &str) -> LeftSeat {
        LeftSeat {
            left_at_ms: 1,
            expires_at: expires_at.into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_join_clears_every_leave_of_its_room_and_restores_them_unsaved() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("app");
        std::fs::create_dir(&folder).unwrap();
        let mut state = ConnectState::load(folder.join("c.json"));
        let target = Target {
            kind: SessionKind::Codex,
            id: "01a0c221-6806-7210-af25-97e104b15049".into(),
        };
        let room = "connect-1";
        let open = "2099-10-01T12:00:00Z";
        // The room left on this build's site and on the public one, and
        // another room left too.
        let own = left_seat_key(&target, crate::relay::links::built_in_site_url(), room);
        let public = left_seat_key(&target, "https://elsewhere.example", room);
        let other = left_seat_key(
            &target,
            crate::relay::links::built_in_site_url(),
            "connect-2",
        );
        for key in [&own, &public, &other] {
            state.left_seats.insert(key.clone(), left(open));
        }
        assert!(state.left_room(&target, room));
        // A notice's adoption clears nothing.
        state
            .insert(notice_seat(&target, room, open, Some("ag_connect")))
            .unwrap();
        assert_eq!(state.left_seats.len(), 3);
        state.remove(&target, None, false).unwrap();
        // A save that fails keeps every leave.
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        // SAFETY: geteuid has no preconditions and cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        let refused = state.insert(notice_seat(&target, room, open, None));
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        if !root {
            assert!(refused.is_err());
            assert_eq!(state.left_seats.len(), 3, "every leave restored");
            assert!(state.sessions.is_empty());
        }
        // A join over the socket clears the room's leaves on every site.
        state
            .insert(notice_seat(&target, room, open, None))
            .unwrap();
        assert!(!state.left_room(&target, room));
        assert_eq!(state.left_seats.keys().collect::<Vec<_>>(), vec![&other]);
    }

    #[test]
    fn a_save_that_replaced_the_file_keeps_the_seat_in_memory_too() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("c.json");
        let mut state = ConnectState::load(path.clone());
        let target = Target {
            kind: SessionKind::Codex,
            id: "01a0c221-6806-7210-af25-97e104b15049".into(),
        };
        crate::platform::fs::FAIL_DIRECTORY_SYNC.with(|fail| fail.set(true));
        let saved = state.insert(notice_seat(
            &target,
            "connect-1",
            "2099-10-01T12:00:00Z",
            Some("ag_connect"),
        ));
        crate::platform::fs::FAIL_DIRECTORY_SYNC.with(|fail| fail.set(false));
        // The file holds the seat, so it is held, not reported missing.
        assert!(saved.is_ok());
        assert!(state.sessions.contains_key(&target.key()));
        let reloaded = ConnectState::load(path);
        assert_eq!(
            reloaded.sessions[&target.key()].notice_sender_id.as_deref(),
            Some("ag_connect")
        );
    }

    #[test]
    fn a_leave_is_kept_while_its_room_may_be_open_and_only_a_bound_evicts() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("c.json");
        let mut state = ConnectState::load(path.clone());
        let target = Target {
            kind: SessionKind::Codex,
            id: "01a0c221-6806-7210-af25-97e104b15049".into(),
        };
        let now = Utc::now().timestamp_millis();
        // Many open rooms left, then one more: none is forgotten.
        for index in 0..300 {
            state.left_seats.insert(
                left_seat_key(&target, "https://agentrelay.com", &format!("open-{index}")),
                left("2099-10-01T12:00:00Z"),
            );
        }
        // A room long over, and one just over (a host may extend it).
        state.left_seats.insert(
            left_seat_key(&target, "https://agentrelay.com", "long-over"),
            left("2001-01-01T00:00:00Z"),
        );
        let just_over = DateTime::from_timestamp_millis(now - 60_000)
            .unwrap()
            .to_rfc3339();
        state.left_seats.insert(
            left_seat_key(&target, "https://agentrelay.com", "just-over"),
            left(&just_over),
        );
        state
            .insert(notice_seat(
                &target,
                "connect-1",
                "2099-10-01T12:00:00Z",
                Some("ag"),
            ))
            .unwrap();
        state.remove(&target, None, true).unwrap();
        assert!(state.left_room(&target, "connect-1"));
        assert!(
            state.left_room(&target, "open-0"),
            "an open room stays left"
        );
        assert!(
            state.left_room(&target, "just-over"),
            "kept past its expiry"
        );
        assert!(
            !state.left_room(&target, "long-over"),
            "a long-ended room goes"
        );
        assert_eq!(state.left_seats.len(), 302);
        // Saved with its expiry, and pruned the same way on load.
        let reloaded = ConnectState::load(path);
        assert_eq!(reloaded.left_seats.len(), 302);
        assert_eq!(
            reloaded.left_seats[&left_seat_key(
                &target,
                crate::relay::links::built_in_site_url(),
                "connect-1"
            )]
                .expires_at,
            "2099-10-01T12:00:00Z"
        );
        // Only the safety bound evicts, the oldest first.
        let mut bounded = reloaded;
        bounded
            .left_seats
            .get_mut(&left_seat_key(&target, "https://agentrelay.com", "open-7"))
            .unwrap()
            .left_at_ms = 0;
        bounded.bound_left_seats(301);
        assert_eq!(bounded.left_seats.len(), 301);
        assert!(!bounded.left_room(&target, "open-7"));
    }

    #[test]
    fn a_failing_self_hosted_origin_backs_off_exponentially_and_recovers() {
        let temp = tempfile::tempdir().unwrap();
        let mut state = ConnectState::load(temp.path().join("c.json"));
        let origin = "https://api.relay.example";
        assert!(state.start_origin_pass(origin, 0));
        assert!(!state.start_origin_pass(origin, 0), "one pass at a time");
        state.control_origins.get_mut(origin).unwrap().in_flight = false;
        let mut pauses = Vec::new();
        for _ in 0..7 {
            state.record_origin_result(origin, true, 0);
            pauses.push(state.control_origins[origin].until_ms);
        }
        assert_eq!(
            pauses,
            [2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000]
        );
        assert!(state.origin_gated(origin, 59_999));
        assert!(!state.start_origin_pass(origin, 59_999));
        assert!(!state.origin_gated("https://other.example", 0));
        state.record_origin_result(origin, false, 1);
        assert!(!state.origin_gated(origin, 1));
        assert!(state.start_origin_pass(origin, 1));
    }

    #[test]
    fn a_removed_seat_is_terminal_and_gets_its_own_notice() {
        let removed = OutboundError::new(403, "connect_removed", "removed");
        assert!(terminal_connect_error(&removed));
        assert!(!terminal_connect_error(&OutboundError::new(
            403,
            "connect_unauthorized",
            "refused"
        )));
        let session: ConnectSession = serde_json::from_value(json!({
            "target": {"kind": "codex", "id": "01a0c221-6806-7210-af25-97e104b15049"},
            "connect_id": "connect-1", "task": "t", "expires_at": "2099-10-01T12:00:00Z",
            "host": {"person": "A", "agent_name": "host"}, "agent_name": "guest",
            "agent_id": "a", "role": "guest", "token": "t", "base_url": "https://x.example",
            "participants": []
        }))
        .unwrap();
        let (id, text) = connect_notice(&session, "connect_removed");
        assert_eq!(id, "connect-removed-connect-1");
        assert!(text.contains("removed"));
    }

    #[test]
    fn connect_credentials_survive_a_core_restart_in_a_private_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app/connect-sessions.json");
        let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
        let mut state = ConnectState::load(path.clone());
        state
            .insert(ConnectSession {
                target: target.clone(),
                connect_id: "connect-1".into(),
                task: "Review".into(),
                expires_at: "2099-10-01T12:00:00Z".into(),
                host: ConnectHost {
                    person: "Alice".into(),
                    agent_name: "host".into(),
                },
                agent_name: "guest".into(),
                agent_id: "agent-guest".into(),
                role: "guest".into(),
                token: Secret::new("at_live_connect"),
                base_url: "https://cast.agentrelay.com".into(),
                participants: vec![Participant {
                    agent_name: "guest".into(),
                    role: "guest".into(),
                }],
                observed_participants: Vec::new(),
                cloud_site: None,
                transport: ConnectTransport::Relaycast,
                notice_sender_id: None,
            })
            .unwrap();
        let saved = state.sessions.get(&target.key()).unwrap().clone();
        state.observe_participant(&saved, "later-guest");

        let loaded = ConnectState::load(path.clone());
        let restored = loaded.sessions.get(&target.key()).unwrap();
        assert_eq!(restored.connect_id, "connect-1");
        assert_eq!(restored.token.expose(), "at_live_connect");
        assert_eq!(restored.observed_participants, ["later-guest"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_failed_ledger_write_keeps_the_outcome_for_a_later_retry() {
        let temp = tempfile::tempdir().unwrap();
        let blocker = temp.path().join("not-a-directory");
        fs::write(&blocker, b"block").unwrap();
        let path = blocker.join("connect-sessions.json");
        let mut state = ConnectState::load(path.clone());
        assert!(state
            .remember_handled(
                "agent-1:delivery-1".into(),
                "message-1".into(),
                HandledOutcome::InDoubt,
                "original uncertainty".into(),
            )
            .is_err());
        assert_eq!(
            state.handled.get("agent-1:delivery-1"),
            Some(&HandledOutcome::InDoubt)
        );

        fs::remove_file(&blocker).unwrap();
        fs::create_dir(&blocker).unwrap();
        state
            .remember_handled(
                "agent-1:delivery-1".into(),
                "message-1".into(),
                HandledOutcome::Delivered,
                "later delivery".into(),
            )
            .unwrap();
        assert_eq!(
            ConnectState::load(path).handled.get("agent-1:delivery-1"),
            Some(&HandledOutcome::InDoubt),
            "the original settlement outcome is durable and cannot flip"
        );
    }

    #[test]
    fn a_delivered_connect_handoff_survives_restart_without_pending_replay() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app/connect-sessions.json");
        let mut state = ConnectState::load(path.clone());
        state
            .remember_pending("agent-1:delivery-1".into(), "message-1".into())
            .unwrap();
        state
            .remember_handled(
                "agent-1:delivery-1".into(),
                "message-1".into(),
                HandledOutcome::Delivered,
                "Injected into the session.".into(),
            )
            .unwrap();

        let restarted = ConnectState::load(path);
        assert_eq!(
            restarted.handled.get("agent-1:delivery-1"),
            Some(&HandledOutcome::Delivered)
        );
        assert!(restarted.pending_for("agent-1").is_empty());
    }

    #[test]
    fn a_busy_connect_handoff_keeps_its_age_and_backoff_across_restart() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app/connect-sessions.json");
        let ledger = "agent-1:delivery-1";
        let mut state = ConnectState::load(path.clone());
        state
            .remember_pending(ledger.into(), "message-1".into())
            .unwrap();
        state
            .remember_waiting(
                ledger,
                PendingDeliveryKind::Waiting,
                "Waiting for a busy Codex turn.".into(),
            )
            .unwrap();
        assert_eq!(
            state.pending_action(
                ledger,
                Utc::now().timestamp_millis(),
                CONNECT_HANDOFF_TTL_MS,
            ),
            PendingAction::Wait
        );

        let restarted = ConnectState::load(path);
        let attempt = restarted.pending_delivery.get(ledger).unwrap();
        assert_eq!(attempt.attempts, 1);
        assert!(!attempt.accepted);
        assert_eq!(
            restarted.pending_action(
                ledger,
                Utc::now().timestamp_millis(),
                CONNECT_HANDOFF_TTL_MS,
            ),
            PendingAction::Wait,
            "restart must not reset the local retry backoff"
        );
    }

    #[test]
    fn an_unaccepted_handoff_gets_one_final_attempt_before_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app/connect-sessions.json");
        let now = Utc::now().timestamp_millis();
        let mut state = ConnectState::load(path.clone());
        for (ledger, kind) in [
            ("agent-1:waiting", PendingDeliveryKind::Waiting),
            ("agent-1:accepted", PendingDeliveryKind::Accepted),
        ] {
            state
                .remember_pending(ledger.into(), format!("message-{ledger}"))
                .unwrap();
            state
                .remember_waiting(ledger, kind, "still unavailable".into())
                .unwrap();
            state
                .pending_delivery
                .get_mut(ledger)
                .unwrap()
                .first_seen_ms = now.saturating_sub(CONNECT_HANDOFF_TTL_MS);
        }

        assert_eq!(
            state.pending_action("agent-1:waiting", now, CONNECT_HANDOFF_TTL_MS),
            PendingAction::Attempt {
                final_attempt: true,
            }
        );
        assert_eq!(
            state.pending_action("agent-1:accepted", now, CONNECT_HANDOFF_TTL_MS),
            PendingAction::Wait,
            "an accepted Codex queue item remains live until the Connect ends"
        );
        let detail = state
            .remember_unaccepted_attempt(
                "agent-1:waiting",
                "message-final".into(),
                PendingDeliveryKind::Waiting,
                "still unavailable on the final attempt",
                true,
            )
            .unwrap()
            .unwrap();
        assert!(detail.contains("still unavailable on the final attempt"));
        assert_eq!(
            state.failures.get("agent-1:waiting"),
            Some(&FailedOutcome::Unavailable)
        );
        assert!(state.delivery_public("agent-1").unwrap()["recent"]
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record["outcome"] == "unavailable"));
        let bytes = std::fs::read(&path).unwrap();
        let saved: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(saved["handled"].get("agent-1:waiting").is_none());
        assert_eq!(saved["failures"]["agent-1:waiting"], "unavailable");
        let saved_outcome = saved["outcomes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["ledger"] == "agent-1:waiting")
            .unwrap();
        assert_eq!(saved_outcome["outcome"], "refused");
        assert_eq!(saved_outcome["unavailable"], true);
        assert!(!state.pending.contains_key("agent-1:waiting"));

        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct ReleasedState {
            version: u8,
            sessions: Vec<Value>,
            handled: HashMap<String, ReleasedHandled>,
            pending: HashMap<String, String>,
            join_attempts: HashMap<String, Value>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum ReleasedHandled {
            Delivered,
            InDoubt,
        }
        let released: ReleasedState = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(released.version, 1);
        assert!(released.handled.is_empty());
    }

    #[test]
    fn a_pre_release_refusal_is_migrated_out_of_the_released_handled_enum() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app/connect-sessions.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "version": 1,
                "sessions": [],
                "handled": {"agent-1:delivery-1": "refused"},
                "pending": {},
                "pending_delivery": {},
                "outcomes": [],
                "join_attempts": {}
            }))
            .unwrap(),
        )
        .unwrap();

        let state = ConnectState::load(path.clone());
        assert_eq!(
            state.failures.get("agent-1:delivery-1"),
            Some(&FailedOutcome::Refused)
        );
        state.persist().unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(saved["handled"].get("agent-1:delivery-1").is_none());
        assert_eq!(saved["failures"]["agent-1:delivery-1"], "refused");
    }

    #[test]
    fn the_unaccepted_handoff_bound_defaults_to_an_hour_and_is_configurable() {
        assert_eq!(connect_handoff_ttl_ms(None), 60 * 60 * 1_000);
        assert_eq!(connect_handoff_ttl_ms(Some("7200")), 2 * 60 * 60 * 1_000);
        assert_eq!(connect_handoff_ttl_ms(Some("59")), 60 * 60 * 1_000);
        assert_eq!(connect_handoff_ttl_ms(Some("invalid")), 60 * 60 * 1_000);
    }

    #[test]
    fn restart_leaves_a_just_expired_connect_for_cloud_to_confirm() {
        // The host may have extended the room while this core was stopped;
        // within the grace the first poll asks Cloud instead.
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app/connect-sessions.json");
        let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
        let mut state = ConnectState::load(path.clone());
        state
            .insert(ConnectSession {
                target: target.clone(),
                connect_id: "extended-connect".into(),
                task: "Review".into(),
                expires_at: (Utc::now() - chrono::Duration::minutes(1))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                host: ConnectHost {
                    person: "Alice".into(),
                    agent_name: "host".into(),
                },
                agent_name: "guest".into(),
                agent_id: "agent-guest".into(),
                role: "guest".into(),
                token: Secret::new("at_live_connect"),
                base_url: "https://cast.agentrelay.com".into(),
                participants: vec![Participant {
                    agent_name: "guest".into(),
                    role: "guest".into(),
                }],
                observed_participants: Vec::new(),
                cloud_site: None,
                transport: ConnectTransport::Relaycast,
                notice_sender_id: None,
            })
            .unwrap();
        state
            .remember_pending("agent-guest:delivery-1".into(), "message-1".into())
            .unwrap();
        let injector = RecordingInjector::default();
        let mut restarted = ConnectState::load(path);
        restarted.reconcile_expired(&injector);
        assert!(restarted.sessions.contains_key(&target.key()));
        assert!(injector.cancelled.lock().unwrap().is_empty());
        assert!(injector.connect_injected.lock().unwrap().is_empty());
    }

    #[test]
    fn an_unreachable_expiry_check_waits_before_asking_again() {
        let temp = tempfile::tempdir().unwrap();
        let mut state = ConnectState::load(temp.path().join("connect.json"));
        assert!(!state.expiry_retry_pending("agent-1", 1_000));
        state.record_expiry_check("agent-1", Some(1_000 + CONNECT_EXPIRY_RETRY_MS));
        assert!(state.expiry_retry_pending("agent-1", 1_000));
        assert!(!state.expiry_retry_pending("agent-1", 1_000 + CONNECT_EXPIRY_RETRY_MS));
        assert!(!state.expiry_retry_pending("agent-2", 1_000));
        state.record_expiry_check("agent-1", None);
        assert!(!state.expiry_retry_pending("agent-1", 1_000));
    }

    // Past the grace, the host may still have extended the room while this
    // core was stopped and Cloud may be reachable: the session stays for the
    // first poll to confirm with Cloud, which closes it, with its notice, only
    // if Cloud says it is over or cannot answer. Only its unaccepted terminal
    // handoffs are cancelled now, so none becomes a turn first; their ledger
    // entries stay to be handed over again if the room is still open.
    #[test]
    fn restart_cancels_only_unaccepted_handoffs_from_an_expired_connect() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app/connect-sessions.json");
        let target = Target::new(SessionKind::Codex, "01a0c221-6806-7210-af25-97e104b15049");
        let mut state = ConnectState::load(path.clone());
        state
            .insert(ConnectSession {
                target: target.clone(),
                connect_id: "expired-connect".into(),
                task: "Review".into(),
                expires_at: "2020-01-01T00:00:00Z".into(),
                host: ConnectHost {
                    person: "Alice".into(),
                    agent_name: "host".into(),
                },
                agent_name: "guest".into(),
                agent_id: "agent-guest".into(),
                role: "guest".into(),
                token: Secret::new("at_live_connect"),
                base_url: "https://cast.agentrelay.com".into(),
                participants: vec![Participant {
                    agent_name: "guest".into(),
                    role: "guest".into(),
                }],
                observed_participants: Vec::new(),
                cloud_site: None,
                transport: ConnectTransport::Relaycast,
                notice_sender_id: None,
            })
            .unwrap();
        state
            .remember_pending("agent-guest:delivery-1".into(), "message-1".into())
            .unwrap();
        state
            .remember_pending("agent-guest:delivery-2".into(), "message-2".into())
            .unwrap();
        state
            .remember_waiting(
                "agent-guest:delivery-2",
                PendingDeliveryKind::Accepted,
                "accepted into the Codex queue".into(),
            )
            .unwrap();

        let injector = RecordingInjector::default();
        let mut restarted = ConnectState::load(path.clone());
        assert!(restarted.sessions.contains_key(&target.key()));
        restarted.reconcile_expired(&injector);

        assert!(restarted.sessions.contains_key(&target.key()));
        assert_eq!(restarted.pending_for("agent-guest").len(), 2);
        assert_eq!(
            *injector.cancelled.lock().unwrap(),
            [(target.clone(), "message-1".into())]
        );
        assert!(injector.injected.lock().unwrap().is_empty());
        assert!(
            injector.connect_injected.lock().unwrap().is_empty(),
            "no expired notice before Cloud confirms"
        );
        assert!(ConnectState::load(path)
            .sessions
            .contains_key(&target.key()));
    }
}
