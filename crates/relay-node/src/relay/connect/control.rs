//! Self-hosted Control's Relay Connect room contract, `control-room-v1`.
//!
//! A hosted (agentrelay.com) room hands each participant a Relaycast
//! workspace token, and messages travel through Relaycast. A room on a
//! self-hosted Control installation instead gives each seat an opaque room
//! bearer (`rc_seat_…`) that is valid only for that room's HTTP API:
//!
//! - `POST /cloud/connect/<id>/join` admits a guest (no account) and returns
//!   its bearer, plus a claim secret for the saved chat;
//! - `POST …/send`, `POST …/inbox` (poll and acknowledge), `GET …/status`,
//!   `POST …/leave` (guest) and `POST …/end` (host) act with that bearer.
//!
//! A room advertises this contract in its public invitation,
//! `GET <site>/connect/<id>.json` (`"protocol": "control-room-v1"`, on the
//! active 200 answer and on the ended or expired 410). Rooms without it keep
//! the hosted Relaycast path. Control answers errors as
//! `{"error": "<code>"}`, not the hosted `{"error": {"code": …}}`.

use crate::relay::cloud_http;
use crate::relay::delivery::policy::Delivery;
use crate::relay::outbound::OutboundError;
use crate::relay::workspace::Secret;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

/// The invitation's `protocol` value for this contract.
pub const CONTROL_ROOM_PROTOCOL: &str = "control-room-v1";

/// One room call that does not wait for messages.
pub(crate) const CONTROL_TIMEOUT: Duration = Duration::from_secs(20);

/// A call the background sweep makes (an inbox read that does not wait, an
/// acknowledgement flush, an expiry check): short, so a slow installation is
/// noticed and backed off quickly.
/// Control's participant-name rule: `^[a-z0-9][a-z0-9-]{0,46}[a-z0-9]$`.
pub(crate) fn valid_agent_name(name: &str) -> bool {
    let edge = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let bytes = name.as_bytes();
    (2..=48).contains(&bytes.len())
        && edge(bytes[0])
        && edge(bytes[bytes.len() - 1])
        && bytes.iter().all(|&c| edge(c) || c == b'-')
}

pub(crate) const CONTROL_POLL_TIMEOUT: Duration = Duration::from_secs(5);

/// What a ControlRoom session keeps besides its room bearer (the session's
/// `token`) and API origin (its `base_url`).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ControlRoomSeat {
    /// The guest's one-time claim secret for the saved chat. Shown only to
    /// this seat in its join answer; never logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_secret: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_expires_at: Option<String>,
    /// The dashboard link that claims the saved chat. It embeds the claim
    /// secret, so it is kept and shown like one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_link: Option<Secret>,
    #[serde(default)]
    pub saved_by_default: bool,
}

/// The room's public invitation, when it advertises `control-room-v1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlInvitation {
    /// The public join endpoint. Its origin is the installation's API
    /// origin, which may differ from the link's dashboard origin.
    pub join_url: String,
    pub api_origin: String,
    pub task: String,
    pub expires_at: String,
    pub host_name: Option<String>,
    pub saved_by_default: bool,
}

/// One call to a room's HTTP API.
#[derive(Clone, Debug)]
pub struct ControlRequest {
    pub method: &'static str,
    pub url: String,
    pub bearer: Option<Secret>,
    pub body: Option<Value>,
    pub timeout: Duration,
}

/// The URL of one room operation on the installation's API origin.
pub fn control_url(api_origin: &str, connect_id: &str, operation: &str) -> String {
    format!(
        "{}/cloud/connect/{connect_id}/{operation}",
        api_origin.trim_end_matches('/')
    )
}

fn gone_message(code: &str) -> &'static str {
    match code {
        "connect_expired" => "This Connect has expired.",
        "connect_not_found" => "This Connect was not found.",
        "connect_removed" => "The host removed this session from the Connect.",
        _ => "This Connect has ended.",
    }
}

/// The code a Control error answer carries: Control writes it as a bare
/// string; the hosted service's object form is read too.
fn error_code(body: &Value) -> Option<&str> {
    body["error"]
        .as_str()
        .or_else(|| body["error"]["code"].as_str())
        .filter(|code| {
            code.len() <= 80
                && code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// A Control failure as an [`OutboundError`] with Control's own code. The
/// message is ours, never the server's body.
pub fn control_error(status: u16, body: &Value) -> OutboundError {
    let code = error_code(body).unwrap_or(match status {
        404 => "connect_not_found",
        410 => "connect_ended",
        429 => "connect_rate_limited",
        _ => "connect_upstream_error",
    });
    let message: String = match code {
        "connect_not_found" | "connect_ended" | "connect_expired" | "connect_removed" => {
            gone_message(code).into()
        }
        "connect_unread" => format!(
            "{} message(s) in this Connect are still unread. End it with force to discard them.",
            body["count"].as_u64().unwrap_or(0)
        ),
        "connect_unauthorized" => "This Connect refused this session's room credential.".into(),
        "connect_guest_seat_taken" => {
            "This Connect already has a guest. Ask its host for a new link.".into()
        }
        "connect_link_closed" => {
            "The host closed this link: nobody can join with it again. Ask for a new link.".into()
        }
        "connect_name_taken" => {
            "Another participant in this Connect has that name. Join with a different name.".into()
        }
        "connect_recipient_not_found" => "That participant is not in this Connect.".into(),
        "connect_rate_limited" => "This Connect is rate-limiting requests; wait and retry.".into(),
        "connect_busy" => "This Connect is busy; retry in a moment.".into(),
        "connect_message_limit" => "This Connect has reached its message limit.".into(),
        "connect_create_conflict" => {
            "This create request was already used for a different room. Start a new create.".into()
        }
        _ => format!("Relay Connect answered HTTP {status} ({code})."),
    };
    let status = if status == 0 { 502 } else { status };
    OutboundError::new(status, code, message)
}

/// Whether a Control error means the seat can never be used again.
pub fn terminal(error: &OutboundError) -> bool {
    (matches!(error.status, 404 | 410)
        && matches!(
            error.code.as_str(),
            "connect_not_found" | "connect_ended" | "connect_expired"
        ))
        || (error.status == 403 && error.code == "connect_removed")
}

/// Sends one room call. Requests never follow a redirect, so the bearer
/// stays with the origin it was issued for ([`cloud_http`]).
pub fn send_control(request: ControlRequest) -> Result<Value, OutboundError> {
    let answer = cloud_http::send_blocking_with_headers(
        request.method,
        &request.url,
        request.bearer.as_ref().map(Secret::expose),
        &[],
        request.body.as_ref(),
        request.timeout,
    )
    .map_err(|error| match error {
        cloud_http::RawError::TimedOut => OutboundError::new(
            504,
            "connect_timeout",
            "Relay Connect did not answer in time.",
        ),
        cloud_http::RawError::AccessBlocked => super::access_blocked_error(&request.url),
        _ => OutboundError::new(
            503,
            "connect_unreachable",
            "Relay Connect could not be reached.",
        ),
    })?;
    if !answer.ok() {
        return Err(control_error(answer.status, &answer.body));
    }
    Ok(answer.body)
}

/// Reads a `.json` invitation answer. `None` when it does not advertise
/// `control-room-v1` (the hosted contract, or any other answer); an error
/// when it does but the room is over or the answer is unusable.
pub fn parse_invitation(
    connect_id: &str,
    status: u16,
    body: &Value,
) -> Option<Result<ControlInvitation, OutboundError>> {
    if body["protocol"].as_str() != Some(CONTROL_ROOM_PROTOCOL) {
        return None;
    }
    if !(200..300).contains(&status) {
        return Some(Err(control_error(status, body)));
    }
    let invalid = || {
        OutboundError::new(
            502,
            "invalid_invitation",
            "Relay Connect returned an unusable invitation.",
        )
    };
    let join_url = body["join_url"].as_str().unwrap_or_default();
    let Some(api_origin) = join_origin(join_url, connect_id) else {
        return Some(Err(invalid()));
    };
    let expires_at = body["expires_at"].as_str().unwrap_or_default();
    if DateTime::parse_from_rfc3339(expires_at).is_err()
        || body["connect_id"]
            .as_str()
            .is_some_and(|id| id != connect_id)
    {
        return Some(Err(invalid()));
    }
    Some(Ok(ControlInvitation {
        join_url: join_url.to_string(),
        api_origin,
        task: body["task"].as_str().unwrap_or_default().to_string(),
        expires_at: expires_at.to_string(),
        host_name: body["host_name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        saved_by_default: body["saved_by_default"].as_bool().unwrap_or(true),
    }))
}

/// The API origin of an invitation's join URL, when it is exactly this
/// room's public join endpoint on an origin a bearer may be sent to.
fn join_origin(join_url: &str, connect_id: &str) -> Option<String> {
    let url = url::Url::parse(join_url).ok()?;
    let expected = format!("/cloud/connect/{connect_id}/join");
    (cloud_http::sendable(join_url)
        && url.path() == expected
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.origin().ascii_serialization())
    .filter(|origin| origin != "null")
}

/// The seat `Core::control_seat` joins, or with `seat_token` adopts, in the
/// room `connect_id` that `site` issued.
pub(crate) struct ControlSeatRequest<'a> {
    pub site: &'a str,
    pub connect_id: &'a str,
    pub name: Option<String>,
    pub claim: Option<String>,
    pub seat_token: Option<Secret>,
    pub invitation: ControlInvitation,
}

/// A guest's join answer, or the same facts of an adopted host bearer.
#[derive(Clone, Debug)]
pub struct ControlJoin {
    pub connect_id: String,
    pub role: String,
    pub agent_name: String,
    pub token: Secret,
    pub expires_at: String,
    pub seat: ControlRoomSeat,
}

impl ControlJoin {
    pub fn parse(body: &Value) -> Result<ControlJoin, OutboundError> {
        let invalid = || {
            OutboundError::new(
                502,
                "invalid_join_response",
                "Relay Connect returned an incomplete join response.",
            )
        };
        let text = |key: &str| {
            body[key]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let expires_at = text("expires_at").ok_or_else(invalid)?;
        if DateTime::parse_from_rfc3339(&expires_at).is_err() {
            return Err(invalid());
        }
        Ok(ControlJoin {
            connect_id: text("connect_id").ok_or_else(invalid)?,
            role: text("role").ok_or_else(invalid)?,
            agent_name: text("agent_name").ok_or_else(invalid)?,
            // A replay after the room ended recovers only the claim secret:
            // with no live bearer there is nothing to join.
            token: Secret::new(text("token").ok_or_else(|| {
                OutboundError::new(410, "connect_ended", gone_message("connect_ended"))
            })?),
            expires_at,
            seat: ControlRoomSeat {
                claim_secret: text("claim_secret").map(Secret::new),
                claim_expires_at: text("claim_expires_at"),
                keep_link: text("keep_link").map(Secret::new),
                saved_by_default: body["saved_by_default"].as_bool().unwrap_or(true),
            },
        })
    }
}

/// The roster of a `GET …/status` answer as (name, role) pairs.
pub fn roster(status: &Value) -> Vec<(String, String)> {
    status["participants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|participant| {
            let name = participant["name"]
                .as_str()
                .or(participant["agent_name"].as_str())?;
            let role = participant["role"]
                .as_str()
                .or(participant["side"].as_str())
                .unwrap_or_default();
            (!name.is_empty()).then(|| (name.to_string(), role.to_string()))
        })
        .collect()
}

/// What one inbox read returned.
#[derive(Debug, Default)]
pub struct ControlInbox {
    pub deliveries: Vec<Delivery>,
    /// Control's hint for the earliest next read, when it was at capacity.
    pub retry_after_ms: Option<u64>,
}

/// Reads an inbox answer. Each message becomes a pending direct delivery,
/// so the shared inject-and-settle pass treats it like a Relaycast one; its
/// `id` is Control's delivery id, which is what an acknowledgement names.
pub fn parse_inbox(body: &Value) -> ControlInbox {
    let deliveries = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| {
            let id = message["delivery_id"].as_str()?.to_string();
            let message_id = message["message_id"].as_str()?.to_string();
            if id.is_empty() || message_id.is_empty() {
                return None;
            }
            Some(Delivery {
                id,
                message_id,
                status: "queued".into(),
                reason: Some("dm".into()),
                sender: message["sender"].as_str().map(str::to_string),
                text: message["text"].as_str().map(str::to_string),
                created_at_ms: message["created_at"]
                    .as_str()
                    .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                    .map(|at| at.timestamp_millis()),
                ..Delivery::default()
            })
        })
        .collect();
    ControlInbox {
        deliveries,
        retry_after_ms: body["retry_after_ms"].as_u64(),
    }
}

/// The body of an inbox call: `wait_ms` and at most 100 acknowledgements.
pub fn inbox_body(wait_ms: u64, acknowledge: &[String]) -> Value {
    json!({"wait_ms": wait_ms.min(25_000), "acknowledge": acknowledge})
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b";

    #[test]
    fn agent_names_follow_controls_rule() {
        let longest = format!("a{}b", "-".repeat(46));
        for name in ["ab", "host", "guest-2", "a--b", longest.as_str()] {
            assert!(valid_agent_name(name), "{name}");
        }
        let too_long = format!("a{}b", "c".repeat(47));
        for name in [
            "a",
            "",
            "-ab",
            "ab-",
            "Host",
            "a_b",
            "a b",
            too_long.as_str(),
        ] {
            assert!(!valid_agent_name(name), "{name}");
        }
    }

    fn invitation(join_url: &str) -> Value {
        json!({
            "connect_id": ID, "task": "Review", "expires_at": "2099-01-01T00:00:00.000Z",
            "saved_by_default": true, "guest_seat": "open", "host_name": "Alice",
            "protocol": "control-room-v1", "link": format!("https://relay.example/connect/{ID}"),
            "join_url": join_url,
        })
    }

    #[test]
    fn only_a_control_room_invitation_selects_the_room_contract() {
        // The hosted service's invitation and error shapes keep its path.
        assert!(parse_invitation(ID, 200, &json!({"connect_id": ID, "task": "t"})).is_none());
        assert!(parse_invitation(
            ID,
            404,
            &json!({"error": {"code": "connect_not_found", "status": 404}})
        )
        .is_none());
        assert!(parse_invitation(ID, 404, &json!({"error": "connect_not_found"})).is_none());

        let api = format!("https://api.relay.example/cloud/connect/{ID}/join");
        let found = parse_invitation(ID, 200, &invitation(&api))
            .unwrap()
            .unwrap();
        assert_eq!(found.api_origin, "https://api.relay.example");
        assert_eq!(found.join_url, api);
        assert_eq!(found.host_name.as_deref(), Some("Alice"));

        let ended = parse_invitation(
            ID,
            410,
            &json!({"error": "connect_expired", "protocol": "control-room-v1"}),
        )
        .unwrap()
        .unwrap_err();
        assert_eq!(
            (ended.status, ended.code.as_str()),
            (410, "connect_expired")
        );
    }

    #[test]
    fn an_invitation_join_url_must_be_this_rooms_endpoint_on_a_sendable_origin() {
        for bad in [
            format!("http://api.relay.example/cloud/connect/{ID}/join"),
            format!("https://api.relay.example/cloud/connect/{ID}/join?x=1"),
            "https://api.relay.example/cloud/connect/other/join".to_string(),
            format!("https://user@api.relay.example/cloud/connect/{ID}/join"),
            "not a url".to_string(),
        ] {
            let parsed = parse_invitation(ID, 200, &invitation(&bad)).unwrap();
            assert_eq!(parsed.unwrap_err().code, "invalid_invitation", "{bad}");
        }
        // Loopback http is sendable for local tests.
        let local = format!("http://127.0.0.1:9/cloud/connect/{ID}/join");
        assert_eq!(
            parse_invitation(ID, 200, &invitation(&local))
                .unwrap()
                .unwrap()
                .api_origin,
            "http://127.0.0.1:9"
        );
    }

    #[test]
    fn control_errors_keep_the_server_code_but_never_its_text() {
        let unread = control_error(409, &json!({"error": "connect_unread", "count": 3}));
        assert_eq!(unread.code, "connect_unread");
        assert!(unread.message.contains('3'));
        let removed = control_error(403, &json!({"error": "connect_removed"}));
        assert!(terminal(&removed));
        assert!(!terminal(&control_error(
            403,
            &json!({"error": "connect_unauthorized"})
        )));
        assert!(!terminal(&control_error(
            404,
            &json!({"error": "connect_recipient_not_found"})
        )));
        assert!(terminal(&control_error(410, &Value::Null)));
        let forged = control_error(500, &json!({"error": "Bearer rc_seat_secret\nforged"}));
        assert_eq!(forged.code, "connect_upstream_error");
        assert!(!forged.message.contains("rc_seat_"));
    }

    #[test]
    fn a_join_answer_keeps_the_bearer_and_claim_as_secrets() {
        let join = ControlJoin::parse(&json!({
            "connect_id": ID, "role": "guest", "agent_name": "guest", "token": "rc_seat_x",
            "claim_secret": "rc_claim_y", "claim_expires_at": "2099-02-01T00:00:00.000Z",
            "expires_at": "2099-01-01T00:00:00.000Z", "saved_by_default": true,
            "replay": false, "poll_required": true,
            "keep_link": "https://relay.example/#/connect/x/keep/rc_claim_y",
        }))
        .unwrap();
        assert_eq!(join.token.expose(), "rc_seat_x");
        assert!(!format!("{join:?}").contains("rc_claim_y"));
        assert_eq!(
            join.seat.claim_secret.as_ref().map(Secret::expose),
            Some("rc_claim_y")
        );
        // A replay after the room ended carries no bearer.
        let ended = ControlJoin::parse(&json!({
            "connect_id": ID, "role": "guest", "agent_name": "guest",
            "expires_at": "2099-01-01T00:00:00.000Z",
        }))
        .unwrap_err();
        assert_eq!(ended.code, "connect_ended");
    }

    #[test]
    fn inbox_messages_become_pending_direct_deliveries() {
        let inbox = parse_inbox(&json!({"messages": [
            {"delivery_id": "d1", "message_id": "m1", "seq": 1, "text": "hi",
             "sender": "host", "created_at": "2099-01-01T00:00:00.000Z"},
            {"delivery_id": "", "message_id": "m2", "text": "dropped"}
        ], "retry_after_ms": 1000}));
        assert_eq!(inbox.retry_after_ms, Some(1000));
        assert_eq!(inbox.deliveries.len(), 1);
        let delivery = &inbox.deliveries[0];
        assert!(delivery.is_pending());
        assert_eq!(delivery.id, "d1");
        assert_eq!(delivery.sender.as_deref(), Some("host"));
        assert_eq!(delivery.reason.as_deref(), Some("dm"));
        assert_eq!(
            inbox_body(90_000, &["d1".into()]),
            json!({"wait_ms": 25_000, "acknowledge": ["d1"]})
        );
        assert_eq!(
            roster(&json!({"participants": [
                {"name": "host", "role": "host", "side": "host"},
                {"name": "guest", "role": "guest"}
            ]})),
            vec![
                ("host".into(), "host".into()),
                ("guest".into(), "guest".into())
            ]
        );
    }
}
