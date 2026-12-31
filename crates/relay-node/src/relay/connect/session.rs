use super::control::{self, ControlInvitation, ControlJoin, ControlRequest, ControlRoomSeat};
use super::types::{ConnectHost, JoinResponse, Participant};
use super::url::{connect_id, connect_site, PUBLIC_CONNECT_SITE};
use crate::relay::cloud_http;
use crate::relay::connect_presence::RosterEntry;
use crate::relay::outbound::OutboundError;
use crate::relay::store::{random_uuid, Target};
use crate::relay::workspace::Secret;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::Duration;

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

    pub(super) fn issued_by_for(mut self, site: &str, built_in: &str) -> Self {
        self.cloud_site = (site != built_in).then(|| site.into());
        self
    }

    /// The site to read this Connect's roster, availability and expiry from.
    pub fn site(&self) -> &str {
        self.site_for(crate::relay::links::built_in_site_url())
    }

    pub(super) fn site_for<'a>(&'a self, built_in: &'a str) -> &'a str {
        self.cloud_site.as_deref().unwrap_or(built_in)
    }

    pub fn expired(&self) -> bool {
        DateTime::parse_from_rfc3339(&self.expires_at)
            .is_ok_and(|at| at.with_timezone(&Utc) <= Utc::now())
    }

    pub(super) fn valid(&self) -> bool {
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
    pub(super) fn of(session: &ConnectSession) -> Option<SavedClaim> {
        let seat = session.control_seat()?;
        let claim_expires_at = seat.claim_expires_at.clone()?;
        Some(SavedClaim {
            connect_id: session.connect_id.clone(),
            claim_secret: seat.claim_secret.clone()?,
            claim_expires_at,
            keep_link: seat.keep_link.clone(),
        })
    }

    pub(super) fn live(&self, now_ms: i64) -> bool {
        crate::parse_iso_ms(&self.claim_expires_at).is_some_and(|at| at > now_ms)
    }
}

/// What a keyed send to a self-hosted room may do.
#[derive(Debug, PartialEq)]
pub(crate) enum ControlSendStart {
    /// First use of the key: send, then [`super::ConnectState::finish_control_send`].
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
