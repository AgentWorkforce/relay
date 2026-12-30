//! Joining a hosted or self-hosted Relay Connect room from `POST /connect/join`.

use super::{is_supported_kind, Outbound, OutboundError};
use crate::relay::connect::control::ControlSeatRequest;
use crate::relay::connect::{connect_id, join_request_hash_at, ConnectSession};
use crate::relay::sessions::DiscoveredSession;
use crate::relay::workspace::Secret;
use serde_json::{json, Map, Value};
use tokio::sync::OwnedMutexGuard;

struct ConnectJoinRequest<'a> {
    link: &'a str,
    requested_id: String,
    issuing_site: &'a str,
    name: Option<String>,
    claim: Option<String>,
    seat_token: Option<Secret>,
    replace_only: bool,
}

enum JoinSlot {
    Proceed {
        replacing: Option<ConnectSession>,
        rotation_guard: Option<OwnedMutexGuard<()>>,
    },
    AlreadyJoined(Box<ConnectSession>),
}

fn parse_connect_join_request(
    fields: &Map<String, Value>,
) -> Result<ConnectJoinRequest<'_>, OutboundError> {
    if fields.keys().any(|key| {
        !matches!(
            key.as_str(),
            "link" | "name" | "host_claim" | "seat_token" | "replace_only"
        )
    }) {
        return Err(OutboundError::new(
            400,
            "invalid_request",
            "Use link, optional name, and optional host_claim or seat_token.",
        ));
    }
    let link = fields
        .get("link")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            OutboundError::new(400, "invalid_link", "link must be a Connect link or id.")
        })?;
    let requested_id = connect_id(link).ok_or_else(|| {
        OutboundError::new(400, "invalid_link", "link must be a Connect link or id.")
    })?;
    let issuing_site = crate::relay::connect::connect_site(link).ok_or_else(|| {
        OutboundError::new(400, "invalid_link", "link must be a Connect link or id.")
    })?;
    let name = parse_join_name(fields.get("name"))?;
    let claim = parse_host_claim(fields.get("host_claim"))?;
    let seat_token = parse_seat_token(fields.get("seat_token"), claim.is_some())?;
    let replace_only = parse_replace_only(fields.get("replace_only"), seat_token.is_some())?;
    Ok(ConnectJoinRequest {
        link,
        requested_id,
        issuing_site,
        name,
        claim,
        seat_token,
        replace_only,
    })
}

fn parse_join_name(value: Option<&Value>) -> Result<Option<String>, OutboundError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        // The loosest rule a room has (a self-hosted room's); a hosted
        // room's stricter one is applied below once the invitation says
        // which this is.
        Some(Value::String(value)) => {
            let lowered = value.trim().to_lowercase();
            let name = lowered.strip_prefix('@').unwrap_or(&lowered);
            if !crate::relay::connect::control::valid_agent_name(name) {
                return Err(OutboundError::new(
                    400,
                    "invalid_name",
                    "Use 2–48 lowercase letters, digits and dashes, starting and ending with a letter or digit.",
                ));
            }
            Ok(Some(name.to_owned()))
        }
        _ => Err(OutboundError::new(
            400,
            "invalid_name",
            "name must be a string.",
        )),
    }
}

fn parse_host_claim(value: Option<&Value>) -> Result<Option<String>, OutboundError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() => Ok(Some(value.clone())),
        _ => Err(OutboundError::new(
            400,
            "invalid_host_claim",
            "host_claim must be a non-empty string.",
        )),
    }
}

fn parse_seat_token(
    value: Option<&Value>,
    has_claim: bool,
) -> Result<Option<Secret>, OutboundError> {
    // A self-hosted room's host bearer that `connect create` already
    // received: the core adopts that seat without joining.
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if !value.is_empty() && value.len() <= 512 && !has_claim => {
            Ok(Some(Secret::new(value.clone())))
        }
        _ => Err(OutboundError::new(
            400,
            "invalid_seat_token",
            "seat_token must be a non-empty string, without host_claim.",
        )),
    }
}

fn parse_replace_only(value: Option<&Value>, has_seat_token: bool) -> Result<bool, OutboundError> {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(false),
        Some(Value::Bool(true)) if has_seat_token => Ok(true),
        _ => Err(OutboundError::new(
            400,
            "invalid_request",
            "replace_only must be true, and only with a seat_token.",
        )),
    }
}

fn log_hosted_join_error(requested_id: &str, error: &OutboundError) {
    if error.status < 500
        || matches!(
            error.code.as_str(),
            "connect_unreachable" | "connect_join_timeout"
        )
    {
        return;
    }
    // Transport failures were logged with their cause.
    let detail = if error.code == "invalid_join_response" {
        // Cloud answered; the body failed local validation.
        "malformed_response".to_owned()
    } else {
        format!("http_{}", error.status)
    };
    crate::relay::connect::log_connect_failure("join", requested_id, &error.code, &detail);
}

/// A join answer for a seat this session already holds. Its claim secret and
/// keep link went out once, in the answer that established the seat, and
/// are not repeated.
fn repeated_join(mut answer: Value) -> Value {
    if let Some(claim) = answer.get_mut("claim").and_then(Value::as_object_mut) {
        claim.remove("claim_secret");
        claim.remove("keep_link");
        claim.insert(
            "note".into(),
            Value::from(
                "The claim was shown when this seat first joined. Run connect claim to see it again.",
            ),
        );
    }
    answer
}

impl Outbound {
    pub(super) async fn connect_join(
        &self,
        pid: i32,
        uid: u32,
        fields: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        let req = parse_connect_join_request(fields)?;
        let session = self.identify(pid, uid).await?;
        if !is_supported_kind(session.target.kind) || !session.live {
            return Err(OutboundError::new(
                403,
                "not_a_relay_session",
                "This session is not running or cannot receive injected messages.",
            ));
        }
        self.admit(&session.target.key())?;
        let lock = self.core.target_locks.get(&session.target.key());
        let _changing = lock.lock().await;
        let (replacing, rotation_guard) =
            match self.prepare_connect_join_slot(&session, &req).await? {
                JoinSlot::AlreadyJoined(current) => {
                    return Ok(repeated_join(self.connect_join_result(&session, &current)));
                }
                JoinSlot::Proceed {
                    replacing,
                    rotation_guard,
                } => (replacing, rotation_guard),
            };
        let joiner = self.core.plugins.connect_cloud.clone();
        // A room whose invitation advertises control-room-v1 is a
        // self-hosted Control room; any other keeps the hosted path below.
        let invitation = {
            let joiner = joiner.clone();
            let id = req.requested_id.clone();
            let issuing_site = req.issuing_site.to_owned();
            tokio::task::spawn_blocking(move || joiner.invitation(&issuing_site, &id))
                .await
                .map_err(|_| {
                    crate::relay::connect::connect_internal_error("join", &req.requested_id)
                })?
        };
        match invitation {
            Some(Err(error)) => Err(error),
            Some(Ok(invitation)) => {
                self.core
                    .connect_join_control(
                        &session.target,
                        ControlSeatRequest {
                            site: req.issuing_site,
                            connect_id: &req.requested_id,
                            name: req.name,
                            claim: req.claim,
                            seat_token: req.seat_token,
                            invitation,
                        },
                        replacing,
                        rotation_guard,
                    )
                    .await
            }
            None => self.join_hosted_connect(&session, req, joiner).await,
        }
    }

    async fn prepare_connect_join_slot(
        &self,
        session: &DiscoveredSession,
        req: &ConnectJoinRequest<'_>,
    ) -> Result<JoinSlot, OutboundError> {
        let current = self.core.connect_for(&session.target);
        // `replace_only`: a host CLI refreshing the bearer of the seat this
        // session holds. It never joins anew, so a seat the session left, or
        // another room it joined since, is left alone.
        if req.replace_only
            && current.as_ref().is_none_or(|current| {
                current.connect_id != req.requested_id || current.site() != req.issuing_site
            })
        {
            return Err(OutboundError::new(
                409,
                "connect_not_held",
                "This session no longer holds that Connect, so its bearer was not adopted.",
            ));
        }
        let Some(mut current) = current else {
            return Ok(JoinSlot::Proceed {
                replacing: None,
                rotation_guard: None,
            });
        };
        // A host's create retry rotates its room bearer: the new bearer
        // is checked first, against the room itself (the old one was
        // revoked, so it cannot confirm an extension), and a failure
        // leaves this seat as it is.
        let rotated = current.connect_id == req.requested_id
            && current.site() == req.issuing_site
            && current.is_control_room()
            && req
                .seat_token
                .as_ref()
                .is_some_and(|token| token != &current.token);
        if rotated {
            return self.lock_rotated_seat(session, &current).await;
        }
        // A host may have extended the room since this session joined:
        // confirm a passed expiry with Cloud before discarding it.
        if current.expired() {
            let delivery = self
                .core
                .agent_locks
                .get(&format!("connect:{}", current.agent_id));
            let _delivery = delivery.lock().await;
            match self.core.confirm_connect_expiry(&current).await {
                crate::relay::connect::ExpiryCheck::Open(open) => current = *open,
                crate::relay::connect::ExpiryCheck::Gone(code) => {
                    self.core.close_connect(&current, &code);
                    return Ok(JoinSlot::Proceed {
                        replacing: None,
                        rotation_guard: None,
                    });
                }
            }
        }
        if current.connect_id == req.requested_id && current.site() == req.issuing_site {
            Ok(JoinSlot::AlreadyJoined(Box::new(current)))
        } else {
            Err(OutboundError::new(
                409,
                "connect_already_joined",
                "Leave the current Connect before joining another.",
            ))
        }
    }

    async fn lock_rotated_seat(
        &self,
        session: &DiscoveredSession,
        current: &ConnectSession,
    ) -> Result<JoinSlot, OutboundError> {
        // The seat's delivery lock is held from here until the replacement is
        // saved, so the background poll cannot expire and close the old seat
        // (deleting its ledger, sending a notice) while the new bearer is
        // checked. Lock order: the target lock (`_changing`, above), then
        // this agent lock; the poll takes only the agent lock.
        let guard = self
            .core
            .agent_locks
            .get(&format!("connect:{}", current.agent_id))
            .lock_owned()
            .await;
        // The seat as it is under the lock.
        match self.core.connect_for(&session.target) {
            Some(locked) if locked.agent_id == current.agent_id => Ok(JoinSlot::Proceed {
                replacing: Some(locked),
                rotation_guard: Some(guard),
            }),
            _ => Err(OutboundError::new(
                409,
                "connect_changed",
                "This session's Connect changed meanwhile. Retry the same command.",
            )),
        }
    }

    async fn join_hosted_connect(
        &self,
        session: &DiscoveredSession,
        req: ConnectJoinRequest<'_>,
        joiner: std::sync::Arc<dyn crate::relay::connect::ConnectJoinClient>,
    ) -> Result<Value, OutboundError> {
        if req.seat_token.is_some() {
            return Err(OutboundError::new(
                400,
                "seat_token_unsupported",
                "Only a self-hosted Relay Connect room accepts a seat token.",
            ));
        }
        if req
            .name
            .as_deref()
            .is_some_and(|name| crate::relay::agents::normalize_name(name).is_none())
        {
            return Err(OutboundError::new(
                400,
                "invalid_name",
                "Use 2–48 lowercase letters, digits and single dashes.",
            ));
        }
        let cloud_site = (req.issuing_site != crate::relay::links::built_in_site_url())
            .then_some(req.issuing_site);
        let request_hash = join_request_hash_at(
            cloud_site,
            &req.requested_id,
            req.name.as_deref(),
            req.claim.as_deref(),
        );
        let idempotency_key = self
            .core
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .begin_join_attempt(&session.target, &request_hash)
            .map_err(|_| {
                OutboundError::new(
                    500,
                    "connect_save_failed",
                    "This Connect join attempt could not be saved locally.",
                )
            })?
            .ok_or_else(|| {
                OutboundError::new(
                    409,
                    "connect_join_pending",
                    "A previous join has an unknown outcome. Retry with the same link, name, and host claim.",
                )
            })?;
        let link = req.link.to_string();
        let name = req.name;
        let claim = req.claim;
        let request_idempotency_key = idempotency_key.clone();
        let joined = tokio::task::spawn_blocking(move || {
            joiner.join(
                &link,
                name.as_deref(),
                claim.as_deref(),
                &request_idempotency_key,
            )
        })
        .await
        .map_err(|_| crate::relay::connect::connect_internal_error("join", &req.requested_id))?;
        let joined = match joined {
            Ok(joined) => joined,
            Err(error) => {
                log_hosted_join_error(&req.requested_id, &error);
                if error.status < 500 && error.status != 429 {
                    self.core
                        .connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear_join_attempt(&session.target, &idempotency_key);
                }
                return Err(error);
            }
        };
        let adopted = ConnectSession::from_hosted_join(
            session.target.clone(),
            req.issuing_site,
            &req.requested_id,
            joined,
        )?;
        let result = self.connect_join_result(session, &adopted);
        self.core.save_connect_seat(adopted, None)?;
        Ok(result)
    }

    fn connect_join_result(&self, caller: &DiscoveredSession, room: &ConnectSession) -> Value {
        let mut result = room.join_public();
        // A self-hosted Control room's seat bearer is Control's alone: it
        // never goes to Cloud's room owner-question route.
        if room.is_control_room() {
            return result;
        }
        if let Some(socket) = self
            .core
            .plugins
            .relay_send
            .as_ref()
            .and_then(|relay| relay.serving.get())
        {
            let probe = super::fetch::probe_executable();
            if let Some(rule) =
                crate::relay::hosted_mcp::socket_owner_rule(&socket, probe.as_deref(), true)
            {
                result["owner_question_instructions"] = json!(
                    crate::relay::hosted_mcp::with_socket_shell_guidance(rule, caller.target.kind)
                );
            }
        }
        result
    }
}
