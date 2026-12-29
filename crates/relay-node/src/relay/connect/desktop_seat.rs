//! Relay Connect seats a chat holds through the remote MCP tools.
//!
//! A chat that created or joined a room with `create_connect` or
//! `join_connect` holds its seat on the site, not here. The site tells the
//! chat's synced Desktop identity with a content-free notice DM from its
//! Relay Connect system sender, naming only the room. The text proves
//! nothing: any workspace member can send it, and register an agent with any
//! name or metadata. What counts is the sender's immutable Relaycast agent
//! id, which the site names when it grants the seat.
//!
//! For a chat without that room the core asks the app that embeds it for
//! the chat's seat ([`ConnectSeats`](crate::relay::daemon::ConnectSeats)):
//! the core speaks only messaging, and claiming a seat with the person's
//! account is the app's. A grant whose notice sender is the notice's own
//! sender is held for the chat as a room the chat created or joined over the
//! socket is: polled, with each message injected with its text, and the
//! sender id kept with the seat. A later notice from that same sender for
//! the room only wakes its inbox. Either way the notice itself is then
//! acknowledged, not injected.
//!
//! Anything else (another sender, a chat that holds another room, no grant,
//! a grant that does not check out, no answer in time) leaves the notice to
//! be injected as before, and the chat reads the room with `connect_inbox`.
//!
//! Consent: a notice is a direct message like any other, so the chat's
//! delivery consent (Claude Code's Ask first and known senders, an
//! organization's hold) decides it first. Only a notice that consent lets
//! through, at once or once the person approves it, adopts or wakes a room;
//! a held notice waits and a dismissed one adopts nothing. The room's own
//! messages then follow the rule of a room the chat joined over the socket:
//! Connect deliveries are not put to that consent, because the chat chose
//! the room (here by creating or joining it through the MCP tools).
//!
//! A chat that leaves an adopted seat with `connect leave` keeps it left: the
//! leave is saved with the seat's removal, and a later notice for that room
//! is injected, never adopted, until the chat joins it over the socket. A
//! notice the core answered is marked handled before it is acknowledged, so
//! one Relaycast offers again after a lost acknowledgement is only
//! acknowledged.

use super::control::{valid_agent_name, ControlSeatRequest};
use super::{connect_id, connect_site, log_connect_failure, ConnectSession, JoinResponse};
use crate::relay::claude_delivery_policy::Decision;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::Delivery;
use crate::relay::spawn::drive::ONE_TO_ONE_DM_CHANNEL;
use crate::relay::store::{Registration, Target};
use crate::relay::workspace::Secret;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// The Relay Connect sender's name. Self-hosted Control may add a gate-only
/// prefix or a hash suffix to it (`src/connect/sender.ts` there).
const NOTICE_SENDER: &str = "agent-relay-connect";
/// Words every seat notice carries, self-hosted or hosted.
const NOTICE_MARK: &str = "Relay Connect";
/// What precedes the room id in every seat notice.
const ROOM_MARK: &str = "room ";
/// A notice is one short sentence; anything longer is a message.
const NOTICE_MAX_BYTES: usize = 512;
/// The longest room id: a self-hosted room's UUID, or Cloud's opaque id.
const ROOM_MAX_BYTES: usize = 128;
/// How long a notice may hold its chat's deliveries while the seat is
/// granted and adopted. Past it the notice is injected as before.
const GRANT_BUDGET: Duration = Duration::from_secs(10);

/// A Relay Connect seat notice that reached a chat, as the core hands it to
/// [`ConnectSeats::connect_notice`](crate::relay::daemon::ConnectSeats).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectNotice {
    /// The chat the notice was addressed to.
    pub chat: Target,
    /// The chat's direct Relay address (`name@<prefix>-<agent id>`): the one
    /// Desktop identity sync uploads, which the site's seat is bound to.
    pub chat_address: String,
    /// The room the notice names, as it names it.
    pub connect_id: String,
    /// This installation's identity-sync source id
    /// (`desktop_sync_source_id`), when it has one.
    pub source_id: Option<String>,
}

/// A seat the embedding app claimed for a chat. The core holds it only when
/// `notice_sender_id` is the notice's own sender, its link is one this build
/// accepts and names the notice's room, and the room's own invitation agrees
/// on its kind.
#[derive(Clone, Debug)]
pub enum ConnectSeatGrant {
    /// A self-hosted Control room's (`control-room-v1`) seat bearer. The
    /// room's status, read with the bearer, must list `agent_name` with the
    /// role the room gives that bearer.
    ControlRoom {
        /// The room's invite link, as the site names it.
        link: String,
        connect_id: String,
        agent_name: String,
        /// The seat bearer (`rc_seat_…`).
        seat_token: Secret,
        /// The Relaycast agent id the chat's workspace's Relay Connect
        /// notices come from, as the site names it.
        notice_sender_id: Option<String>,
    },
    /// A hosted (Relaycast) room's seat, in the public join answer's shape.
    Hosted {
        /// The room's invite link, as the site names it.
        link: String,
        join: JoinResponse,
        /// As for [`ConnectSeatGrant::ControlRoom`].
        notice_sender_id: Option<String>,
    },
}

impl ConnectSeatGrant {
    /// The grant a site's `POST /cloud/api/v1/connect/desktop-seats` answer
    /// carries: `{"protocol":"control-room-v1", "link", "connect_id",
    /// "agent_name", "seat_token", "notice_sender_id", …}` from self-hosted
    /// Control, or `{"protocol":"relaycast", "link", "notice_sender_id",
    /// …the public join answer}` from Cloud. `None` for any other answer.
    /// It only reads the answer; the core checks the grant again before
    /// holding it.
    pub fn from_site_answer(answer: &Value) -> Option<ConnectSeatGrant> {
        let text = |key: &str| {
            answer[key]
                .as_str()
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let link = text("link")?;
        let notice_sender_id = text("notice_sender_id");
        match answer["protocol"].as_str()? {
            "control-room-v1" => Some(ConnectSeatGrant::ControlRoom {
                link,
                connect_id: text("connect_id")?,
                agent_name: text("agent_name")?,
                seat_token: Secret::new(text("seat_token").filter(|token| token.len() <= 512)?),
                notice_sender_id,
            }),
            "relaycast" => Some(ConnectSeatGrant::Hosted {
                link,
                join: serde_json::from_value(answer.clone()).ok()?,
                notice_sender_id,
            }),
            _ => None,
        }
    }

    fn link(&self) -> &str {
        match self {
            ConnectSeatGrant::ControlRoom { link, .. } | ConnectSeatGrant::Hosted { link, .. } => {
                link
            }
        }
    }

    fn connect_id(&self) -> &str {
        match self {
            ConnectSeatGrant::ControlRoom { connect_id, .. } => connect_id,
            ConnectSeatGrant::Hosted { join, .. } => &join.connect_id,
        }
    }

    fn notice_sender_id(&self) -> Option<&str> {
        match self {
            ConnectSeatGrant::ControlRoom {
                notice_sender_id, ..
            }
            | ConnectSeatGrant::Hosted {
                notice_sender_id, ..
            } => notice_sender_id.as_deref(),
        }
    }
}

/// The room a message that looks like a Relay Connect seat notice names: a
/// direct message (not a channel post or thread reply) from a sender named
/// like the Relay Connect sender, with no files, whose short text says
/// "Relay Connect" and "room " once, followed by one room id (up to 128
/// letters, digits, `-` and `_`) that ends at a period or a space. It proves
/// nothing about the sender: [`Core::take_seat_notice`] checks the sender's
/// agent id.
pub(crate) fn notice_room(delivery: &Delivery) -> Option<String> {
    let sender = delivery.sender.as_deref()?.to_ascii_lowercase();
    let in_dm_channel = delivery
        .channel_id
        .as_deref()
        .is_some_and(|channel| channel.starts_with(ONE_TO_ONE_DM_CHANNEL));
    let direct = delivery.reason.as_deref() == Some("dm")
        && (delivery.channel_id.is_none() || in_dm_channel);
    let text = delivery.text.as_deref()?;
    if !sender.contains(NOTICE_SENDER)
        || !direct
        || delivery.thread_id.is_some()
        || !delivery.attachments.is_empty()
        || text.len() > NOTICE_MAX_BYTES
        || !text.contains(NOTICE_MARK)
        || text.matches(ROOM_MARK).count() != 1
    {
        return None;
    }
    let (_, after) = text.split_once(ROOM_MARK)?;
    let end = after.find(['.', ' '])?;
    let room = &after[..end];
    (!room.is_empty()
        && room.len() <= ROOM_MAX_BYTES
        && room
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then(|| room.to_owned())
}

/// What the core did with a seat notice.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SeatNotice {
    /// The chat already holds that room: its inbox is read now.
    Woken,
    /// A seat was granted for the chat and is held here from now on.
    Adopted,
    /// Nothing was done, for this reason: inject the notice as before.
    Declined(String),
    /// The chat's delivery consent no longer delivers the notice (an
    /// organization hold or Ask first began while its seat was claimed):
    /// nothing was adopted or woken, and the notice takes this decision's
    /// path, as if consent had said so at first.
    ConsentChanged(Decision),
}

impl SeatNotice {
    /// Activity detail for a notice the core answered itself.
    pub(crate) fn taken_detail(&self) -> Option<&'static str> {
        match self {
            SeatNotice::Woken => Some(
                "Relay Connect notice: this chat already holds the room, so its messages are read now.",
            ),
            SeatNotice::Adopted => Some(
                "Relay Connect notice: this chat's room seat is now held here, and each room message is delivered with its text.",
            ),
            SeatNotice::Declined(_) | SeatNotice::ConsentChanged(_) => None,
        }
    }
}

impl Core {
    /// Answers a seat notice naming `room` that reached `registration`'s
    /// chat. For a chat that holds the room, it wakes the room's inbox when
    /// the notice comes from the sender the seat was adopted from. For a
    /// chat without a room, it asks the app for the chat's seat and adopts a
    /// grant whose notice sender is this notice's sender. A chat that holds
    /// another room keeps it: one Connect per chat, and a notice never
    /// evicts one.
    ///
    /// The caller holds the chat's delivery (agent) lock. The global order
    /// is the target lock first, so it is only tried here, never awaited: a
    /// chat whose session is changing gets the notice injected instead.
    pub(crate) async fn take_seat_notice(
        self: &Arc<Self>,
        registration: &Registration,
        delivery: &Delivery,
        room: &str,
    ) -> SeatNotice {
        let Some(sender_id) = delivery.sender_id.as_deref().filter(|id| !id.is_empty()) else {
            return SeatNotice::Declined("no_sender_id".into());
        };
        let target = &registration.target;
        let lock = self.target_locks.get(&target.key());
        let Ok(_changing) = lock.try_lock() else {
            return SeatNotice::Declined("session_changing".into());
        };
        if let Some(current) = self.connect_for(target) {
            if current.connect_id != room {
                return SeatNotice::Declined("other_connect_held".into());
            }
            if current.notice_sender_id.as_deref() != Some(sender_id) {
                return SeatNotice::Declined("unverified_sender".into());
            }
            {
                // As before a seat is saved (below): the hold setter's lock.
                let _consent = self.delivery_state();
                if let Some(changed) = self.notice_consent_changed(registration, delivery) {
                    return changed;
                }
                self.wake_connect_inbox(&current);
            }
            let core = Arc::clone(self);
            tokio::spawn(async move { core.poll_connects().await });
            return SeatNotice::Woken;
        }
        {
            let state = self.connect.lock().expect("connect lock holder panicked");
            if state.has_join_attempt(target) {
                return SeatNotice::Declined("join_pending".into());
            }
            // The chat left this room: only a join over the socket brings
            // it back.
            if state.left_room(target, room) {
                return SeatNotice::Declined("left_locally".into());
            }
        }
        let notice = self.store.read(|store| ConnectNotice {
            chat: target.clone(),
            chat_address: store.link_address_for(registration, &self.machine_prefix),
            connect_id: room.to_owned(),
            source_id: store.desktop_sync_source_id.clone(),
        });
        let seats = self.plugins.connect_seats.clone();
        let adopted = tokio::time::timeout(GRANT_BUDGET, async {
            let grant = seats
                .connect_notice(&notice)
                .await
                .ok_or_else(|| "no_grant".to_string())?;
            if grant.notice_sender_id() != Some(sender_id) {
                return Err("unverified_sender".to_string());
            }
            self.granted_seat(target, room, grant).await
        })
        .await
        .unwrap_or_else(|_| Err("grant_timeout".into()))
        .and_then(|mut seat| {
            seat.notice_sender_id = Some(sender_id.to_owned());
            // The final consent check, in one step with the save under the
            // delivery lock the hold setter also takes
            // (`Core::set_organization_hold`), as a channel batch is checked
            // with its pin: a hold that began while the seat was claimed
            // keeps the seat, and its room's messages, out; one that begins
            // after waits for the save.
            let _consent = self.delivery_state();
            if let Some(changed) = self.notice_consent_changed(registration, delivery) {
                return Ok(Some(changed));
            }
            self.save_connect_seat(seat, None)
                .map(|()| None)
                .map_err(|error| error.code)
        });
        match adopted {
            Ok(None) => SeatNotice::Adopted,
            Ok(Some(changed)) => changed,
            Err(code) => {
                if code != "no_grant" {
                    log_connect_failure("seat_notice", room, &code, "notice_injected");
                }
                SeatNotice::Declined(code)
            }
        }
    }

    /// [`SeatNotice::ConsentChanged`] when the chat's delivery consent no
    /// longer delivers `delivery`, read now.
    fn notice_consent_changed(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<SeatNotice> {
        match self.claude_delivery.decide(registration, delivery) {
            Decision::Deliver => None,
            changed => Some(SeatNotice::ConsentChanged(changed)),
        }
    }

    /// The seat `grant` gives `target`, checked as `connect_join` checks a
    /// room bearer or a hosted join answer, but not yet saved: it names
    /// `room`, its link is one this build accepts for that room, and the
    /// room's invitation, read as a socket join reads it, says the same
    /// kind of room. Errors are short codes for the diagnostics log.
    async fn granted_seat(
        &self,
        target: &Target,
        room: &str,
        grant: ConnectSeatGrant,
    ) -> Result<ConnectSession, String> {
        let link = grant.link();
        let site = connect_site(link)
            .filter(|_| grant.connect_id() == room && connect_id(link).as_deref() == Some(room))
            .ok_or("grant_for_another_room")?;
        let invitation = {
            let client = self.plugins.connect_cloud.clone();
            let room = room.to_owned();
            tokio::task::spawn_blocking(move || client.invitation(site, &room))
                .await
                .map_err(|_| "invitation_failed")?
        };
        match (grant, invitation) {
            (
                ConnectSeatGrant::ControlRoom {
                    agent_name,
                    seat_token,
                    ..
                },
                Some(Ok(invitation)),
            ) => {
                crate::relay::request_log::mark_connect_credential(seat_token.expose());
                if !valid_agent_name(&agent_name) {
                    return Err("invalid_grant".into());
                }
                self.control_seat(
                    target,
                    ControlSeatRequest {
                        site,
                        connect_id: room,
                        name: Some(agent_name),
                        claim: None,
                        seat_token: Some(seat_token),
                        invitation,
                    },
                    None,
                )
                .await
                .map_err(|error| error.code)
            }
            (ConnectSeatGrant::Hosted { join, .. }, None) => {
                crate::relay::request_log::mark_connect_credential(join.participant.token.expose());
                ConnectSession::from_hosted_join(target.clone(), site, room, join)
                    .map_err(|error| error.code)
            }
            (_, Some(Err(error))) => Err(error.code),
            _ => Err("room_kind_mismatch".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ROOM: &str = "4b1e9c6a-5f0d-4c1e-9a7b-2d3c4e5f6a7b";
    /// A hosted room's opaque id.
    const OPAQUE: &str = "cn_01HZX8Q4M2Z7K9Y3V5T6R1P0AB";

    fn notice(sender: &str, text: &str) -> Delivery {
        Delivery {
            id: "d-1".into(),
            message_id: "m-1".into(),
            reason: Some("dm".into()),
            sender: Some(sender.into()),
            sender_id: Some("agent-1".into()),
            text: Some(text.into()),
            ..Delivery::default()
        }
    }

    #[test]
    fn both_sites_notices_name_their_room() {
        for sender in [
            "agent-relay-connect",
            "agent-relay-connect-1a2b3c",
            "control-agent-relay-connect",
            "control-agent-relay-connect-0123456789ab",
        ] {
            let control = format!("New Relay Connect message in room {ROOM}. Call connect_inbox.");
            assert_eq!(
                notice_room(&notice(sender, &control)).as_deref(),
                Some(ROOM)
            );
            for room in [ROOM, OPAQUE] {
                let cloud = format!(
                    "Relay Connect room {room} has a seat for this chat. Call connect_inbox."
                );
                assert_eq!(notice_room(&notice(sender, &cloud)).as_deref(), Some(room));
            }
        }
        let upper = format!(
            "Relay Connect room {}. Call connect_inbox.",
            OPAQUE.to_uppercase()
        );
        assert_eq!(
            notice_room(&notice("agent-relay-connect", &upper)),
            Some(OPAQUE.to_uppercase()),
            "a room id is kept as it is written"
        );
        let in_dm_channel = Delivery {
            channel_id: Some("dmch_pair".into()),
            ..notice(
                "agent-relay-connect",
                &format!("Relay Connect room {ROOM}."),
            )
        };
        assert_eq!(notice_room(&in_dm_channel).as_deref(), Some(ROOM));
    }

    #[test]
    fn anything_else_is_an_ordinary_message() {
        let text = format!("Relay Connect room {ROOM} has a seat for this chat.");
        let cases = [
            notice("alice", &text),
            notice("agent-relay", &text),
            notice(
                "agent-relay-connect",
                &format!("New message in room {ROOM}."),
            ),
            notice(
                "agent-relay-connect",
                "Relay Connect room . Call connect_inbox.",
            ),
            notice(
                "agent-relay-connect",
                &format!("Relay Connect room {ROOM} and room {OPAQUE}."),
            ),
            notice("agent-relay-connect", &format!("Relay Connect room {ROOM}")),
            notice(
                "agent-relay-connect",
                &format!("Relay Connect room {ROOM}/x has a seat."),
            ),
            notice(
                "agent-relay-connect",
                &format!("Relay Connect room {}.", "a".repeat(129)),
            ),
            notice(
                "agent-relay-connect",
                &format!("Relay Connect room {ROOM}. {}", "x".repeat(600)),
            ),
            Delivery {
                reason: Some("mention".into()),
                channel_id: Some("general".into()),
                ..notice("agent-relay-connect", &text)
            },
            Delivery {
                channel_id: Some("general".into()),
                ..notice("agent-relay-connect", &text)
            },
            Delivery {
                thread_id: Some("thread-1".into()),
                ..notice("agent-relay-connect", &text)
            },
            Delivery {
                attachments: vec![crate::relay::delivery::policy::Attachment::default()],
                ..notice("agent-relay-connect", &text)
            },
            Delivery {
                sender: None,
                ..notice("agent-relay-connect", &text)
            },
        ];
        for case in cases {
            assert_eq!(notice_room(&case), None, "{case:?}");
        }
    }

    #[test]
    fn a_sites_claim_answer_reads_as_a_grant() {
        let control = ConnectSeatGrant::from_site_answer(&json!({
            "protocol": "control-room-v1", "connect_id": ROOM, "role": "host",
            "agent_name": "host", "seat_token": "rc_seat_x",
            "expires_at": "2099-10-01T12:00:00.000Z", "notice_sender_id": "ag_connect",
            "link": format!("https://agentrelay.com/connect/{ROOM}"),
        }))
        .unwrap();
        assert_eq!(control.notice_sender_id(), Some("ag_connect"));
        match control {
            ConnectSeatGrant::ControlRoom {
                connect_id,
                agent_name,
                seat_token,
                ..
            } => {
                assert_eq!(connect_id, ROOM);
                assert_eq!(agent_name, "host");
                assert_eq!(seat_token.expose(), "rc_seat_x");
            }
            other => panic!("{other:?}"),
        }
        let hosted = ConnectSeatGrant::from_site_answer(&json!({
            "protocol": "relaycast", "link": format!("https://agentrelay.com/connect/{OPAQUE}"),
            "connect_id": OPAQUE, "task": "Review", "expires_at": "2099-10-01T12:00:00Z",
            "host": {"person": "Alice", "agent_name": "host"},
            "participant": {"agent_name": "guest", "agent_id": "a-9", "role": "guest",
                "token": "rk_x", "relay_base_url": "https://relay.example"},
            "participants": [{"agent_name": "host", "role": "host"}],
        }))
        .unwrap();
        assert_eq!(hosted.connect_id(), OPAQUE);
        assert_eq!(hosted.notice_sender_id(), None, "an older site names none");
        for answer in [
            json!({"protocol": "control-room-v1", "connect_id": ROOM, "agent_name": "host",
                "link": "https://agentrelay.com/connect/x"}),
            json!({"protocol": "relaycast", "link": "https://agentrelay.com/connect/x",
                "connect_id": ROOM}),
            json!({"protocol": "other", "link": "https://agentrelay.com/connect/x"}),
            json!({"connect_id": ROOM}),
        ] {
            assert!(
                ConnectSeatGrant::from_site_answer(&answer).is_none(),
                "{answer}"
            );
        }
    }
}
