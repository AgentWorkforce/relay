//! Self-hosted Control room seat acquisition and bearer adoption.

use super::OutboundError;
use crate::relay::connect::control::{
    self, ControlInvitation, ControlJoin, ControlRequest, ControlRoomSeat, ControlSeatRequest,
    CONTROL_TIMEOUT,
};
use crate::relay::connect::{join_request_hash_at, ConnectSession, ConnectTransport};
use crate::relay::daemon::Core;
use crate::relay::store::Target;
use crate::relay::workspace::Secret;
use serde_json::{json, Value};
use std::sync::Arc;

async fn call_control(
    client: &Arc<dyn crate::relay::connect::ConnectJoinClient>,
    connect_id: &str,
    request: ControlRequest,
) -> Result<Value, OutboundError> {
    let client = client.clone();
    tokio::task::spawn_blocking(move || client.control(request))
        .await
        .unwrap_or_else(|_| {
            Err(crate::relay::connect::connect_internal_error(
                "join", connect_id,
            ))
        })
}

fn control_status_request(
    invitation: &ControlInvitation,
    connect_id: &str,
    token: &Secret,
) -> ControlRequest {
    ControlRequest {
        method: "GET",
        url: control::control_url(&invitation.api_origin, connect_id, "status"),
        bearer: Some(token.clone()),
        body: None,
        timeout: CONTROL_TIMEOUT,
    }
}

/// The seat is the bearer's: a name must be a participant with the role the
/// room gives that bearer, and without one the only participant with that
/// role is it.
fn resolve_control_seat_name(
    name: Option<String>,
    roster: &[(String, String)],
    role: &str,
) -> Result<String, OutboundError> {
    let chosen = match name {
        Some(name) => roster
            .iter()
            .any(|(known, r)| *known == name && *r == role)
            .then_some(name),
        None => {
            let mut same_role = roster.iter().filter(|(_, r)| *r == role);
            match (same_role.next(), same_role.next()) {
                (Some((name, _)), None) => Some(name.clone()),
                _ => None,
            }
        }
    };
    chosen.ok_or_else(|| {
        OutboundError::new(
            502,
            "invalid_join_response",
            "Relay Connect did not list this seat in its room.",
        )
    })
}

fn map_control_join_error(error: OutboundError) -> OutboundError {
    match error.code.as_str() {
        "connect_timeout" => OutboundError::new(
            504,
            "connect_join_timeout",
            "Relay Connect join timed out. Retry the same join; it is safe to retry.",
        ),
        "connect_unreachable" => OutboundError::new(
            503,
            "connect_unreachable",
            "Relay Connect could not be reached. Retry the same join; it is safe to retry.",
        ),
        _ => error,
    }
}

/// A rotated bearer is the same seat: keep its delivery ledger. Its caller
/// ([`super::connect_join::Outbound::connect_join`]) holds the seat's
/// delivery lock from before the new bearer was checked through this save.
fn preserve_previous_control_seat(adopted: &mut ConnectSession, previous: &ConnectSession) {
    adopted.agent_id = previous.agent_id.clone();
    adopted.notice_sender_id = previous.notice_sender_id.clone();
    if let (Some(previous), ConnectTransport::ControlRoom(seat)) =
        (previous.control_seat(), &mut adopted.transport)
    {
        if seat.claim_secret.is_none() {
            seat.claim_secret = previous.claim_secret.clone();
            seat.claim_expires_at = previous.claim_expires_at.clone();
            seat.keep_link = previous.keep_link.clone();
        }
    }
}

impl Core {
    /// Joins, or adopts a host seat of, a self-hosted Control room
    /// (`control-room-v1`). A guest joins through the invitation's public
    /// join URL with a private idempotency key persisted before the call, so
    /// a retry after a lost answer recovers the same seat (Control rotates
    /// its bearer) instead of taking a second one. A host hands over the
    /// bearer `connect create` received; it is confirmed with the room's
    /// status instead of joining.
    ///
    /// A guest join sends the attempt key `ConnectState::begin_join_attempt`
    /// keeps for 15 minutes, so a retry inside that window gets the same seat
    /// back. A retry after it, when the first answer was lost, sends a new
    /// key: Control then sees the orphaned seat and answers 409
    /// (`connect_guest_seat_taken` or `connect_name_taken`). That is left as
    /// is; the person asks the host for a new link.
    pub(crate) async fn connect_join_control(
        &self,
        target: &Target,
        request: ControlSeatRequest<'_>,
        replacing: Option<ConnectSession>,
        rotation_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<Value, OutboundError> {
        let adopted = self
            .control_seat(target, request, replacing.as_ref())
            .await?;
        let result = adopted.join_public();
        self.save_connect_seat(adopted, rotation_guard)?;
        Ok(result)
    }

    /// The seat [`Self::connect_join_control`] joins or adopts, checked but
    /// not yet saved: a seat adopted from a site's notice
    /// (`connect::desktop_seat`) is saved by its caller once the notice's
    /// delivery consent is checked again.
    pub(crate) async fn control_seat(
        &self,
        target: &Target,
        request: ControlSeatRequest<'_>,
        replacing: Option<&ConnectSession>,
    ) -> Result<ConnectSession, OutboundError> {
        let ControlSeatRequest {
            site,
            connect_id,
            name,
            claim,
            seat_token,
            invitation,
        } = request;
        if claim.is_some() {
            return Err(OutboundError::new(
                400,
                "invalid_host_claim",
                "A self-hosted Relay Connect room has no host claim; connect create hands its host the seat.",
            ));
        }
        let client = self.plugins.connect_cloud.clone();
        let mut adopted = match seat_token {
            Some(token) => {
                self.adopt_control_seat(
                    target,
                    ControlSeatRequest {
                        site,
                        connect_id,
                        name,
                        claim: None,
                        seat_token: Some(token),
                        invitation,
                    },
                    &client,
                )
                .await?
            }
            None => {
                self.join_control_seat_as_guest(
                    target,
                    ControlSeatRequest {
                        site,
                        connect_id,
                        name,
                        claim: None,
                        seat_token: None,
                        invitation,
                    },
                    &client,
                )
                .await?
            }
        };
        if adopted.expired() {
            return Err(OutboundError::new(
                410,
                "connect_expired",
                "This Connect has expired.",
            ));
        }
        if let Some(previous) = replacing {
            preserve_previous_control_seat(&mut adopted, previous);
        }
        Ok(adopted)
    }

    async fn adopt_control_seat(
        &self,
        target: &Target,
        request: ControlSeatRequest<'_>,
        client: &Arc<dyn crate::relay::connect::ConnectJoinClient>,
    ) -> Result<ConnectSession, OutboundError> {
        let ControlSeatRequest {
            site,
            connect_id,
            name,
            seat_token,
            invitation,
            ..
        } = request;
        let Some(token) = seat_token else {
            return Err(OutboundError::new(
                400,
                "invalid_seat_token",
                "seat_token must be a non-empty string, without host_claim.",
            ));
        };
        let status = call_control(
            client,
            connect_id,
            control_status_request(&invitation, connect_id, &token),
        )
        .await?;
        let role = status["role"].as_str().unwrap_or_default().to_string();
        let roster = control::roster(&status);
        let agent_name = resolve_control_seat_name(name, &roster, &role)?;
        let seat = ControlRoomSeat {
            saved_by_default: status["saved"]
                .as_bool()
                .unwrap_or(invitation.saved_by_default),
            ..ControlRoomSeat::default()
        };
        ConnectSession::from_control(
            target.clone(),
            site,
            &invitation,
            ControlJoin {
                connect_id: connect_id.to_string(),
                role,
                agent_name,
                token,
                expires_at: invitation.expires_at.clone(),
                seat,
            },
            Some(&status),
        )
    }

    async fn join_control_seat_as_guest(
        &self,
        target: &Target,
        request: ControlSeatRequest<'_>,
        client: &Arc<dyn crate::relay::connect::ConnectJoinClient>,
    ) -> Result<ConnectSession, OutboundError> {
        let ControlSeatRequest {
            site,
            connect_id,
            name,
            invitation,
            ..
        } = request;
        let cloud_site = (site != crate::relay::links::built_in_site_url()).then_some(site);
        let request_hash = join_request_hash_at(cloud_site, connect_id, name.as_deref(), None);
        // `probe-v1-<uuid>`: 45 base64url characters, private to this
        // core's 0600 state, as Control requires (at least 32).
        let idempotency_key = self
            .connect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .begin_join_attempt(target, &request_hash)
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
                    "A previous join has an unknown outcome. Retry with the same link and name.",
                )
            })?;
        let mut body = json!({"idempotency_key": idempotency_key});
        if let Some(name) = &name {
            body["agent_name"] = json!(name);
        }
        let answer = call_control(
            client,
            connect_id,
            ControlRequest {
                method: "POST",
                url: invitation.join_url.clone(),
                bearer: None,
                body: Some(body),
                timeout: crate::relay::connect::CONNECT_JOIN_TIMEOUT,
            },
        )
        .await;
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                crate::relay::connect::log_connect_failure(
                    "join",
                    connect_id,
                    &error.code,
                    &format!("http_{}", error.status),
                );
                // Only a definite refusal frees the key; an unknown
                // outcome keeps it, so the retry recovers the seat.
                if error.status < 500 && error.status != 429 {
                    self.connect
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear_join_attempt(target, &idempotency_key);
                }
                return Err(map_control_join_error(error));
            }
        };
        let joined = ControlJoin::parse(&answer)?;
        if joined.connect_id != connect_id {
            return Err(OutboundError::new(
                502,
                "invalid_join_response",
                "Relay Connect returned a different Connect.",
            ));
        }
        crate::relay::request_log::mark_connect_credential(joined.token.expose());
        // The roster is best effort: the join already holds the seat.
        let status = call_control(
            client,
            connect_id,
            control_status_request(&invitation, connect_id, &joined.token),
        )
        .await
        .ok();
        ConnectSession::from_control(target.clone(), site, &invitation, joined, status.as_ref())
    }
}
