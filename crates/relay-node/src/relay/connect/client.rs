use super::control::{self, ControlInvitation, ControlRequest};
use super::types::{
    access_blocked_error, join_transport_error, log_connect_failure, ConnectAvailability,
    JoinResponse,
};
use super::url::{
    cloud_invite_url, cloud_join_url, cloud_owner_question_url, cloud_roster_url, connect_id,
    connect_site, debug_join_override, PUBLIC_CONNECT_SITE,
};
use crate::relay::cloud_http;
use crate::relay::connect_presence::{read_cloud_expiry, read_cloud_roster, RosterEntry};
use crate::relay::outbound::OutboundError;
use crate::relay::workspace::Secret;
use serde_json::{json, Value};
use std::time::Duration;

pub(crate) const CONNECT_JOIN_TIMEOUT: Duration = Duration::from_secs(45);
/// Tells Cloud this desktop stops using a Connect credential while its
/// session is not running, so the credential's presence follows the session
/// and Cloud may report a recipient online as reachable.
pub(crate) const CONNECT_PRESENCE_HEADER: (&str, &str) =
    ("X-Agent-Relay-Connect-Presence", "session");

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

/// Posts a join to `url`, declaring that this desktop's Connect presence
/// follows its session.
pub(super) fn join_at(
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
        let debug_override = debug_join_override();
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
        let debug_override = debug_join_override();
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
        let debug_override = debug_join_override();
        let url = cloud_roster_url(site, connect_id, debug_override.as_deref());
        read_cloud_roster(&url, connect_id, token)
    }

    fn availability(
        &self,
        site: &str,
        connect_id: &str,
    ) -> Result<ConnectAvailability, OutboundError> {
        let debug_override = debug_join_override();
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
        parse_hosted_availability(connect_id, &answer)
    }

    fn expiry(
        &self,
        site: &str,
        connect_id: &str,
        token: &Secret,
    ) -> Result<Option<String>, OutboundError> {
        let debug_override = debug_join_override();
        let url = cloud_roster_url(site, connect_id, debug_override.as_deref());
        read_cloud_expiry(&url, connect_id, token)
    }

    fn control_availability(
        &self,
        site: &str,
        connect_id: &str,
    ) -> Result<ConnectAvailability, OutboundError> {
        let debug_override = debug_join_override();
        control_room_availability(site, connect_id, debug_override.as_deref())
    }

    fn invitation(
        &self,
        site: &str,
        connect_id: &str,
    ) -> Option<Result<ControlInvitation, OutboundError>> {
        let debug_override = debug_join_override();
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

fn parse_hosted_availability(
    connect_id: &str,
    answer: &cloud_http::Answer,
) -> Result<ConnectAvailability, OutboundError> {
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

/// Reads a site build's invitation answer. Only an explicit
/// control-room-v1 answer switches to the self-hosted contract, but an
/// invitation that could not be read is not a hosted room either: falling
/// back to the hosted join would reach Control's join without its
/// idempotency key and fail for good (`connect_invalid_request`). So an
/// unreachable site or a server error is a retryable 503, and a 404 means
/// the room does not exist. Any other answer keeps the hosted path.
pub(super) fn site_invitation(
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
pub(super) fn control_room_availability(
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
