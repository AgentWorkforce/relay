//! The text a delivery puts into a session.

use super::policy::{
    injected_text, with_attachments, with_leader_line, with_owner_authority_line, with_owner_line,
    Delivery,
};
#[cfg(test)]
use super::Retry;
use super::{DeliveryOutcome, DeliveryState};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::daemon::Core;
use crate::relay::spawn::drive::OwnerReply;
use crate::relay::store::{Registration, SessionKind};
use crate::relay::workspace::Secret;
use std::collections::VecDeque;
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const T3_PAIR_WINDOW: Duration = Duration::from_secs(10 * 60);
const T3_PAIR_TURNS: usize = 20;
const T3_RECENT_TURNS: usize = 4096;

struct T3PeerTurn {
    pair: (String, String),
    message_id: String,
    at: Instant,
}

/// Bound T3-to-T3 wakes at the receiving core, including peers that do not
/// enforce their own limit. Human input and regular Relay routes bypass it.
#[derive(Default)]
pub(super) struct T3PeerTurns(VecDeque<T3PeerTurn>);

impl T3PeerTurns {
    fn allow(&mut self, a: &str, b: &str, message_id: &str, now: Instant) -> bool {
        while self
            .0
            .front()
            .is_some_and(|turn| now.duration_since(turn.at) >= T3_PAIR_WINDOW)
        {
            self.0.pop_front();
        }
        let pair = if a <= b { (a, b) } else { (b, a) };
        let mut recent = 0;
        for turn in self
            .0
            .iter()
            .filter(|turn| (turn.pair.0.as_str(), turn.pair.1.as_str()) == pair)
        {
            if turn.message_id == message_id {
                return true;
            }
            recent += 1;
        }
        if recent >= T3_PAIR_TURNS || self.0.len() >= T3_RECENT_TURNS {
            return false;
        }
        self.0.push_back(T3PeerTurn {
            pair: (pair.0.into(), pair.1.into()),
            message_id: message_id.into(),
            at: now,
        });
        true
    }
}

fn t3_sender_target<'a>(agent: &'a serde_json::Value, sender_id: &str) -> Option<&'a str> {
    let metadata = &agent["metadata"];
    if agent["id"].as_str() != Some(sender_id)
        || metadata["source"].as_str() != Some("relay-desktop")
        || metadata["session_kind"].as_str() != Some(SessionKind::T3.as_str())
    {
        return None;
    }
    metadata["session_id"]
        .as_str()
        .filter(|id| crate::relay::harness::t3::is_target_id(id))
}

fn t3_self_delivery() -> crate::relay::inject::InjectOutcome {
    crate::relay::inject::InjectOutcome::Refused(
        "A Relay message cannot be handed back to its originating T3 Code thread.".into(),
    )
}

fn t3_message_text(
    recipient: &str,
    sender: Option<&str>,
    delivery: &Delivery,
    text: String,
) -> Result<String, crate::relay::inject::InjectOutcome> {
    if sender == Some(recipient) {
        return Err(t3_self_delivery());
    }
    let mut metadata = serde_json::json!({
        "creationSource": "mcp",
        "relayMessageId": delivery.message_id,
    });
    if let Some((environment, thread)) = sender.and_then(crate::relay::harness::t3::split_target) {
        metadata["senderThreadId"] = serde_json::json!(thread);
        metadata["senderEnvironmentId"] = serde_json::json!(environment);
    }
    if let Some(address) = &delivery.sender_address {
        metadata["senderAddress"] = serde_json::json!(address);
    }
    Ok(format!("{text}\n\n[Agent Relay delivery {metadata}]"))
}

/// What became of a delivery that may be a Relay Connect seat notice
/// (`Core::took_connect_notice`).
pub(super) enum NoticeTaken {
    /// Not a notice the core answered: deliver it as any message.
    Not,
    /// Answered (a room woken or a seat adopted) and settled.
    Taken,
    /// The chat's delivery consent changed to this decision while the
    /// notice's seat was claimed: nothing was adopted, and the notice takes
    /// the decision's path.
    Reconsent(crate::relay::claude_delivery_policy::Decision),
}

/// Why a delivery admitted before the organization's hold began waits.
pub(crate) const HELD_SINCE: &str =
    "Your organization started holding messages from senders who are not its admins; this one waits for your approval.";

/// Native transport does not itself convey the human owner's authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InputSource {
    Peer,
    /// Verified owner/owner-bot input, or a durable native selection whose
    /// authority must be reverified before any new hand-over.
    Owner,
    /// Verification is incomplete; nothing may be submitted or peer-framed.
    OwnerWaiting,
    /// A definitive authenticated owner-input denial; never a peer verdict.
    OwnerRefused(&'static str),
    Requester,
    /// A teammate's direct message, started as a user turn by the
    /// session's own Claude plugin under the owner's binding
    /// (`teammate_native_input`), or a workspace leader's taken that way by
    /// a session the person started.
    Teammate,
    /// A workspace leader's direct message (`relay::leaders`) to a spawned
    /// agent, native input through the spawn's harness while
    /// `spawn_native_input` is on. Never an approval.
    Leader,
}

impl InputSource {
    /// Whether the session's Claude plugin submits the text as a user turn.
    fn mobile_turn(self) -> bool {
        matches!(self, InputSource::Owner | InputSource::Teammate)
    }
}

fn requester_native_input(enabled: bool, registration: &Registration, delivery: &Delivery) -> bool {
    enabled && crate::relay::spawn::from_requester(registration, delivery)
}

impl Core {
    /// Allows `message_id` as a reply parent before the prompt is handed
    /// over. Injection can return only after the session has already read
    /// the command, and `/send` rejects a parent that is not recorded yet.
    /// Allows a DM's reply before its prompt is handed over, and for a DM
    /// from the agent that spawned the session also queues the automatic
    /// answer now: a socket DM the session sends while injection is still
    /// running must find it to claim it, or the requester gets two answers.
    pub(super) fn authorize_dm_reply(&self, registration: &Registration, delivery: &Delivery) {
        let prefix = self.machine_prefix.clone();
        let _ = self.store.remember(|store| {
            let owner = store.reply_owner(registration).clone();
            if crate::relay::spawn::from_requester(&owner, delivery) {
                store.record_reply_opportunity(delivery, &owner, true, &prefix);
            } else {
                store.record_reply_route_for(&owner.agent_id, delivery);
            }
        });
    }

    pub(super) fn authorize_reply_parent(&self, registration: &Registration, message_id: &str) {
        let _ = self.store.remember(|store| {
            let owner = store.reply_owner(registration).agent_id.clone();
            store.record_channel_reply_route(&owner, message_id);
        });
    }

    /// A prompt that certainly never arrived must not stay replyable.
    pub(super) fn revoke_reply_parent(&self, registration: &Registration, message_id: &str) {
        let _ = self.store.remember(|store| {
            let owner = store.reply_owner(registration).agent_id.clone();
            store.forget_reply_route(&owner, message_id);
            // Nor may an automatic answer queued for it before injection.
            if let Some(replies) = store.replies.as_mut() {
                replies.retain(|r| {
                    r.agent_id != owner || r.message_id != message_id || r.claimed.is_some()
                });
            }
        });
    }

    /// The hand-over gate: `Waiting` when an organization hold that began
    /// after this delivery was admitted now holds it, so it stays queued and
    /// the next pass holds it for the person's approval like any held
    /// message. Called at each real hand-over point, with no await between
    /// it and the hand-over: the ordinary route's and native continuation's
    /// blocking closures, right before the route is called, and right before
    /// the mobile journal takes the turn.
    pub(crate) fn hand_over_held(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<crate::relay::inject::InjectOutcome> {
        self.organization_now_holds(registration, delivery)
            .then(|| crate::relay::inject::InjectOutcome::Waiting(HELD_SINCE.into()))
    }

    /// Whether an organization hold that began after this delivery was
    /// admitted now holds it.
    pub(crate) fn organization_now_holds(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        self.claude_delivery.organization_holds()
            && matches!(
                self.claude_delivery.decide(registration, delivery),
                crate::relay::claude_delivery_policy::Decision::Hold
                    | crate::relay::claude_delivery_policy::Decision::ReadQueue
            )
    }

    pub(crate) async fn deliver_session_text(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
        source: InputSource,
    ) -> crate::relay::inject::InjectOutcome {
        use crate::relay::inject::{DeliveryRoute, InjectOutcome};
        let blocked = if let Some(reason) =
            super::policy::sent_before_clear(registration.cleared, delivery)
        {
            Some(InjectOutcome::Refused(reason))
        } else if self.organization_now_holds(registration, delivery) {
            Some(InjectOutcome::Waiting(HELD_SINCE.into()))
        } else {
            match source {
                InputSource::OwnerWaiting => Some(InjectOutcome::Waiting(
                    "Waiting to verify native input authority.".into(),
                )),
                InputSource::OwnerRefused(reason) => Some(InjectOutcome::Refused(reason.into())),
                _ => None,
            }
        };
        if let Some(reservation) = self.native_settlement_reservation(registration, &delivery.id) {
            if !reservation.ready_to_submit {
                return InjectOutcome::Waiting("Waiting for the native turn receipt.".into());
            }
            let opted_out = !self
                .store
                .read(|store| store.mobile_native_continuation_on());
            if opted_out || matches!(blocked, Some(InjectOutcome::Refused(_))) {
                return if self.remove_unsubmitted_native_reservation(&reservation) {
                    match blocked {
                        Some(outcome @ InjectOutcome::Refused(_)) => outcome,
                        _ => InjectOutcome::Refused(
                            "Native continuation was turned off before submission.".into(),
                        ),
                    }
                } else {
                    InjectOutcome::Waiting("Waiting to save the native cancellation.".into())
                };
            }
            if let Some(outcome) = blocked {
                return outcome;
            }
            if source != InputSource::Owner {
                return InjectOutcome::Waiting("Waiting for the pinned native owner route.".into());
            }
            return self
                .deliver_native_continuation(registration, delivery, text)
                .await;
        }
        if registration.target.kind == crate::relay::store::SessionKind::Devin
            && registration
                .spawn
                .as_ref()
                .is_some_and(|spawn| spawn.taken_over_at.is_none())
            && (source == InputSource::Owner || blocked.is_some())
        {
            let spawner = self.plugins.spawner.clone();
            let (target, message_id) = (registration.target.clone(), delivery.message_id.clone());
            if let Ok(Some(outcome)) = tokio::task::spawn_blocking(move || {
                spawner.observe_native_receipt(&target, &message_id)
            })
            .await
            {
                return outcome;
            }
        }
        #[cfg(unix)]
        let mobile_claimed = match self
            .observe_managed_headless(
                registration,
                delivery,
                &text,
                !matches!(
                    source,
                    InputSource::Owner | InputSource::OwnerWaiting | InputSource::OwnerRefused(_)
                ),
            )
            .await
        {
            crate::relay::managed_native::Observation::Outcome(outcome) => return outcome,
            crate::relay::managed_native::Observation::MobileClaimed => true,
            crate::relay::managed_native::Observation::Absent => false,
        };
        if let Some(reason) = blocked {
            let revoke = matches!(reason, InjectOutcome::Refused(_));
            return self
                .observe_mobile_delivery(registration, delivery, revoke)
                .unwrap_or(reason);
        }
        if let Some(outcome) = self
            .previous_mobile_delivery(registration, delivery, source.mobile_turn())
            .await
        {
            // Its pointer is already queued; keeping the text again on each
            // retry keeps `read` working however long the turn waits.
            if source == InputSource::Teammate && matches!(outcome, InjectOutcome::Waiting(_)) {
                let _ = self.native_turn_text(registration, delivery, text).await;
            }
            return outcome;
        }
        #[cfg(unix)]
        if mobile_claimed
            && (source != InputSource::Owner || !self.mobile_handoff_enabled(registration))
        {
            return InjectOutcome::Waiting("Waiting for the pinned Claude mobile route.".into());
        }
        #[cfg(unix)]
        if source == InputSource::Owner {
            if let Some(outcome) = self
                .deliver_managed_headless(registration, delivery, &text)
                .await
            {
                return outcome;
            }
        }
        // Existing receipts above are observations, not new submissions.
        // Only a fresh hand-over needs a current sender verdict.
        if self.native_input_retired(registration, delivery) {
            return InjectOutcome::Refused(
                "This native delivery or recipient has been retired.".into(),
            );
        }
        if source == InputSource::Owner {
            if let Some(outcome) = self.native_fence_outcome(registration, delivery) {
                return outcome;
            }
        }
        let authority = if source == InputSource::Owner {
            match self
                .native_input_authority_checked(registration, delivery)
                .await
            {
                Ok(authority) => Some(authority),
                Err(failure) => return failure.outcome(),
            }
        } else {
            None
        };
        if source == InputSource::Owner && !self.pin_native_input(registration, delivery) {
            if self.store.read(|store| {
                store
                    .owner_input_intents
                    .as_ref()
                    .is_some_and(|pins| pins.len() >= crate::relay::store::REMEMBERED_DELIVERIES)
            }) {
                return InjectOutcome::Refused(
                    "The unresolved native input journal is full; no peer fallback is permitted."
                        .into(),
                );
            }
            return InjectOutcome::Waiting(
                "Waiting to save the exact native input binding.".into(),
            );
        }
        if source.mobile_turn() && self.mobile_handoff_enabled(registration) {
            // A teammate's turn shows the same pointer a peer message does;
            // the person's own message is theirs, and shows whole.
            let text = if source == InputSource::Owner {
                text
            } else {
                self.native_turn_text(registration, delivery, text).await
            };
            return self
                .deliver_mobile_turn(registration, delivery, &text, source == InputSource::Owner)
                .await;
        }
        if source == InputSource::Owner
            && crate::relay::native_continuation::active_managed_spawn(registration)
        {
            return self
                .deliver_managed_spawn_owner(registration, delivery, text)
                .await;
        }
        if source == InputSource::Owner && crate::relay::native_continuation::eligible(registration)
        {
            return self
                .deliver_native_continuation(registration, delivery, text)
                .await;
        }
        if source == InputSource::Owner
            && (!registration
                .spawn
                .as_ref()
                .is_some_and(|spawn| spawn.taken_over_at.is_none())
                || !self.plugins.spawner.native_input(&registration.target))
        {
            return if self
                .plugins
                .spawner
                .owner_native_supported(&registration.target)
                && registration
                    .spawn
                    .as_ref()
                    .is_some_and(|s| s.taken_over_at.is_none())
            {
                InjectOutcome::Waiting(
                    "Waiting for the spawned session's native owner route.".into(),
                )
            } else {
                InjectOutcome::Refused("Native owner input is unsupported for this session.".into())
            };
        }
        // The provider already owns an accepted peer inbox handoff. A later
        // native route cannot reclassify it or block its completion check.
        let accepted_peer_handoff = registration.target.kind
            == crate::relay::store::SessionKind::Codex
            && registration.spawn.is_none()
            && self.peer_handoff_selected(delivery);
        if matches!(source, InputSource::Peer | InputSource::Leader) && !accepted_peer_handoff {
            if let Some(outcome) = self
                .native_continuation_peer_guard(registration, delivery)
                .await
            {
                return outcome;
            }
        }
        let injector = self.plugins.injector.clone();
        let spawner = self.plugins.spawner.clone();
        let Some(registered) = self.store.read(|store| {
            crate::relay::copilot::delivery_registration(store, registration)
                .and_then(|r| crate::relay::antigravity::delivery_registration(store, &r))
        }) else {
            return InjectOutcome::InDoubt(
                "The Copilot registration changed before delivery.".into(),
            );
        };
        let Some(core) = self.arc() else {
            return InjectOutcome::Waiting("Agent Relay is stopping.".into());
        };
        let routed = delivery.clone();
        let held = registration.clone();
        // A leader's turn that lost its plugin goes the peer way, so its
        // text drops the leader framing that only a native turn carries.
        let text = match source {
            InputSource::Teammate => super::policy::without_leader_line(&text),
            _ => text,
        };
        let text = if held.target.kind == SessionKind::T3 && held.spawn.is_none() {
            match self.t3_ui_delivery_text(&held, &routed, text).await {
                Ok(text) => text,
                Err(outcome) => return outcome,
            }
        } else {
            text
        };
        tokio::task::spawn_blocking(move || {
            if let Some(authority) = &authority {
                if let Err(failure) = authority.check(&core, &held) {
                    return failure.outcome();
                }
            }
            // The hand-over gate, on the thread that hands it over: a hold
            // that began while this waited for a blocking thread holds it.
            if let Some(waiting) = core.hand_over_held(&held, &routed) {
                return waiting;
            }
            // A teammate's turn that lost its plugin between classification
            // and delivery goes the peer way, as its text already says.
            let native = matches!(
                source,
                InputSource::Owner | InputSource::Requester | InputSource::Leader
            );
            let route = if source == InputSource::Owner {
                DeliveryRoute::of(&routed).require_native()
            } else {
                DeliveryRoute::of(&routed).native(native)
            };
            let outcome = if let Some(authority) = &authority {
                let admit = crate::relay::inject::CheckedAdmission(|| {
                    authority
                        .check(&core, &held)
                        .map_err(|failure| failure.outcome())
                });
                spawner.deliver_registered_checked(&*injector, &registered, &route, &text, &admit)
            } else {
                spawner.deliver_registered(&*injector, &registered, &route, &text)
            };
            core.record_devin_offer(&held, &routed, &text, &outcome);
            outcome
        })
        .await
        .unwrap_or_else(|_| InjectOutcome::InDoubt("the injection stopped unexpectedly".into()))
    }

    /// T3 Code assigns native message provenance from the authenticated MCP
    /// caller. An external Relay client can't assert a T3 sender in the tool
    /// schema, so give the receiving chat the verified Relay sender in its
    /// prompt.
    async fn t3_ui_delivery_text(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
    ) -> Result<String, crate::relay::inject::InjectOutcome> {
        let sender_thread = async {
            let name = delivery.sender.as_deref()?;
            let key = self.key_for(registration)?;
            let workspace = crate::relay::workspace::workspace_route(
                &registration.base_url,
                &key,
                registration.control_url.as_deref(),
            );
            let http = crate::relay::sdk_gaps::route_http(&workspace).ok()?;
            let agent = crate::relay::sdk_gaps::get_agent(&http, name)
                .await
                .ok()??;
            t3_sender_target(&agent, delivery.sender_id.as_deref()?).map(str::to_owned)
        };
        if delivery.sender_id.as_deref() == Some(&registration.agent_id) {
            return Err(t3_self_delivery());
        }
        let sender = if matches!(
            delivery.reason.as_deref(),
            Some("dm" | "mention" | "thread-reply")
        ) {
            tokio::time::timeout(Duration::from_secs(3), sender_thread)
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let text = t3_message_text(&registration.target.id, sender.as_deref(), delivery, text)?;
        if let Some(sender) = sender {
            if !self.receipt_state().t3_peer_turns.allow(
                &registration.target.id,
                &sender,
                &delivery.message_id,
                Instant::now(),
            ) {
                return Err(crate::relay::inject::InjectOutcome::Refused(
                    "These T3 Code threads have exchanged too many Relay messages recently.".into(),
                ));
            }
        }
        Ok(text)
    }

    /// The pointer a native turn shows for relayed `text`, with the text
    /// kept for `read` (`Injector::native_pointer`), else `text`.
    async fn native_turn_text(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
    ) -> String {
        let injector = self.plugins.injector.clone();
        let (target, id) = (registration.target.clone(), delivery.message_id.clone());
        let whole = text.clone();
        tokio::task::spawn_blocking(move || injector.native_pointer(&target, &id, &whole))
            .await
            .ok()
            .flatten()
            .unwrap_or(text)
    }

    /// Whether `delivery` was an answer to an escalated question, the
    /// owner's reply to a pending Codex or Claude
    /// request, or a message to a spawned Claude that has ended, settled
    /// (acknowledged and recorded) or left for the next pass when its record
    /// could not be saved.
    pub(super) async fn took_owner_reply(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        (workspace, base, token): (&WorkspaceScope, &str, &Secret),
    ) -> bool {
        // An answer to an escalated question first: its sender may also be
        // the owner, whose `answer` is not an approval reply.
        let mut reply = self
            .question_reply(registration, delivery, (base, token))
            .await;
        if matches!(reply, OwnerReply::NotOne) {
            reply = self.owner_reply(registration, delivery).await;
        }
        if matches!(reply, OwnerReply::NotOne) {
            reply = self.ended_claude(registration, delivery).await;
        }
        let detail = match reply {
            OwnerReply::NotOne => return false,
            OwnerReply::Unsaved => return true,
            OwnerReply::Settled(detail) => detail,
        };
        let _ = self
            .relaycast_ack(workspace, base, token, &delivery.id)
            .await;
        self.record(
            registration,
            delivery,
            DeliveryOutcome::Skipped,
            Some(detail),
        );
        true
    }

    /// Whether `delivery` was a Relay Connect seat notice that the core
    /// answered itself (`connect::desktop_seat`): from the room's verified
    /// notice sender, it woke the chat's room inbox or adopted a seat the
    /// app granted, so the room's own messages reach the
    /// chat with their text. Such a notice is marked handled, acknowledged
    /// and recorded as skipped, never injected. Any other message, or a
    /// notice the core could not answer, goes on to be injected as before.
    pub(super) async fn took_connect_notice(
        self: &Arc<Self>,
        registration: &Registration,
        delivery: &Delivery,
        (workspace, base, token): (&WorkspaceScope, &str, &Secret),
    ) -> NoticeTaken {
        use crate::relay::connect::desktop_seat::SeatNotice;
        let Some(room) = crate::relay::connect::desktop_seat::notice_room(delivery) else {
            return NoticeTaken::Not;
        };
        let taken = self.take_seat_notice(registration, delivery, &room).await;
        if let SeatNotice::ConsentChanged(decision) = taken {
            return NoticeTaken::Reconsent(decision);
        }
        let Some(detail) = taken.taken_detail() else {
            return NoticeTaken::Not;
        };
        // The notice is settled for good before it is acknowledged: a lost
        // acknowledgement brings it back to the handled check in `handle`,
        // which acknowledges it again, never to adoption. A record that
        // cannot be saved leaves it unacknowledged for the next pass.
        if self
            .store
            .remember(|store| store.record_injected(&delivery.id))
            .is_err()
        {
            return NoticeTaken::Taken;
        }
        let _ = self
            .relaycast_ack(workspace, base, token, &delivery.id)
            .await;
        // A notice the person approved is settled like any approved message.
        self.claude_delivery.finish(&delivery.id);
        self.record(
            registration,
            delivery,
            DeliveryOutcome::Skipped,
            Some(detail.into()),
        );
        NoticeTaken::Taken
    }

    /// Whether `delivery` is a teammate's direct message that the session's
    /// Claude plugin starts as a user turn: the setting is on unless turned
    /// off, the sender is identified, the session's plugin has polled
    /// recently (installed files alone prove nothing about a session opened
    /// before them, whose message would otherwise wait out a lease and be
    /// refused instead of reaching the peer inbox), and the session has a
    /// verified owner whose binding carries the turn. The owner's own
    /// messages are classified before this; a channel post or mention is
    /// never one. It never conveys the owner's permission authority.
    async fn teammate_native_turn(&self, registration: &Registration, delivery: &Delivery) -> bool {
        self.store.read(|store| store.teammate_native_input_on())
            && crate::relay::spawn::drive::direct_from(delivery, delivery.sender_id.as_deref())
            && self.claude_turn_route(registration).await
    }

    /// Whether the session's Claude plugin can start a relayed message as a
    /// user turn: it has polled recently and the session has a verified
    /// owner whose binding carries the turn (`teammate_native_turn`).
    async fn claude_turn_route(&self, registration: &Registration) -> bool {
        self.mobile_claude_plugins.plugin_seen(&registration.target)
            && self.mobile_handoff_binding(registration).await.is_some()
    }

    /// The workspace leader that sent `delivery`, when it is a direct
    /// message to the session from a leader's agent id (`relay::leaders`).
    /// A channel or group message is not one.
    async fn leader_sent(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<crate::relay::contract::agents::WorkspaceLeader> {
        let sender_id = delivery.sender_id.as_deref()?;
        if !crate::relay::spawn::drive::direct_from(delivery, Some(sender_id)) {
            return None;
        }
        self.workspace_leader(registration, sender_id).await
    }

    /// How a workspace leader's direct message reaches the session, when
    /// it does as a leader's: a spawned agent (not taken over) takes it as
    /// native input through its harness while `spawn_native_input` is on; a
    /// session the person started takes it as a Claude user turn while
    /// `teammate_native_input` is on and its plugin can start one. `None`
    /// otherwise: it is then a peer's message, like anyone else's.
    async fn leader_route(&self, registration: &Registration) -> Option<InputSource> {
        let spawned = registration
            .spawn
            .as_ref()
            .is_some_and(|spawn| spawn.taken_over_at.is_none());
        if spawned {
            let on = self
                .store
                .read(|store| store.extras.spawn_native_input != Some(false));
            return (on && self.plugins.spawner.native_input(&registration.target))
                .then_some(InputSource::Leader);
        }
        let on = self.store.read(|store| store.teammate_native_input_on());
        (on && self.claude_turn_route(registration).await).then_some(InputSource::Teammate)
    }

    /// Whether the agent that spawned `registration` directs it with the
    /// person's authority (`policy::OWNER_AUTHORITY_LINE`): native input
    /// from the spawning agent is on, as it is unless turned off, and this
    /// computer's ownership is verified (`owned_here`). Without both, the
    /// requester keeps the limited owner line. It changes what the session
    /// is told, never who may answer its permission requests
    /// (`spawn_requester_approvals`).
    pub(crate) fn requester_has_owner_authority(&self, registration: &Registration) -> bool {
        self.store
            .read(|store| store.extras.spawn_native_input != Some(false))
            && self.owned_here(registration)
    }

    /// Requester input is on unless turned off; whether it carries the
    /// person's authority is `requester_has_owner_authority`.
    fn spawner_native_turn(&self, registration: &Registration, delivery: &Delivery) -> bool {
        requester_native_input(
            self.store
                .read(|store| store.extras.spawn_native_input != Some(false)),
            registration,
            delivery,
        ) && self.plugins.spawner.native_input(&registration.target)
    }

    /// The text for `delivery` (as `saved`, with its attachments saved,
    /// when they were), the reply hint in it, and whether it is a native
    /// turn (`DeliveryRoute::native`). The verified owner's
    /// message (and platform-attested owner-bot input) is plain native user
    /// input as written. A missing native route never changes that selection
    /// to peer input. Everyone else's, the spawn's requester unless opted in,
    /// keeps the attribution, the reply hint and the host's note. Opted-in
    /// requester input retains reply context, as does a teammate's direct
    /// message that the session's
    /// Claude plugin starts as a user turn. Every direct message from the
    /// requester (`spawn::from_requester`), native input or not, carries
    /// `policy::OWNER_LINE` under its attribution, or
    /// `policy::OWNER_AUTHORITY_LINE` when the requester directs the session
    /// with the person's authority (`requester_has_owner_authority`). A
    /// workspace leader's
    /// direct message (`relay::leaders`, `leader_route`) to a spawned agent
    /// with `spawn_native_input` on, or to a person's Claude session with
    /// `teammate_native_input` on, is native input carrying
    /// `policy::leader_line` under its attribution; the spawn's own
    /// requester keeps its requester framing even when it is a leader.
    /// Everyone else's is a peer's.
    pub(crate) async fn session_text(
        &self,
        registration: &Registration,
        (delivery, saved): (&Delivery, Option<&Delivery>),
        via_webhook: bool,
        via_integration: bool,
    ) -> (String, Option<String>, InputSource) {
        // A spawned agent's requests are relayed from its first delivery on.
        self.watch_spawned(registration);
        let owner = match self.owner_native_selection(registration, delivery).await {
            Ok(owner) => owner,
            Err(crate::relay::owner_input::Failure::Refused(reason)) => {
                return (String::new(), None, InputSource::OwnerRefused(reason));
            }
            Err(_) => return (String::new(), None, InputSource::OwnerWaiting),
        };
        // Select durably before any further async lookup can fail.
        if owner == crate::relay::owner_input::NativeSelection::Verified {
            let _ = self.pin_native_input(registration, delivery);
        }
        self.format_session_text(
            registration,
            (delivery, saved),
            via_webhook,
            via_integration,
            owner != crate::relay::owner_input::NativeSelection::Peer,
        )
        .await
    }

    pub(super) async fn format_session_text(
        &self,
        registration: &Registration,
        (delivery, saved): (&Delivery, Option<&Delivery>),
        via_webhook: bool,
        via_integration: bool,
        owner: bool,
    ) -> (String, Option<String>, InputSource) {
        let message = saved.unwrap_or(delivery);
        if owner {
            let text = with_attachments(
                message.text.clone().unwrap_or_default(),
                &message.attachments,
            );
            // These harnesses answer through the session socket, without
            // an automatic transcript answer. Keep native reply commands,
            // never peer attribution or a peer authority disclaimer.
            let hint = if registration
                .spawn
                .as_ref()
                .is_some_and(|s| s.taken_over_at.is_none())
                && !matches!(
                    registration.target.kind,
                    crate::relay::store::SessionKind::Codex
                        | crate::relay::store::SessionKind::ClaudeTerminal
                        | crate::relay::store::SessionKind::OpenCode
                ) {
                self.dm_reply_lines(registration, delivery).await
            } else {
                None
            };
            let text = match hint.as_deref() {
                Some(hint) => format!("{text}\n\n{hint}"),
                None => text,
            };
            return (text, hint, InputSource::Owner);
        }
        let hint = if via_webhook || via_integration {
            None
        } else {
            self.dm_reply_lines(registration, delivery).await
        };
        // The app the session runs in may not show relayed messages to the
        // person; its note follows the reply hint, outside the sender's text.
        let (target, injector) = (registration.target.clone(), self.plugins.injector.clone());
        let note = tokio::task::spawn_blocking(move || injector.host_note(&target))
            .await
            .ok()
            .flatten();
        // Only the reply hint means the session answers by itself; the note
        // is not one, so it leaves the automatic answer on.
        let lines = match (hint.as_deref(), note) {
            (Some(hint), Some(note)) => Some(format!("{hint}\n{note}")),
            (hint, note) => hint.map(str::to_string).or(note),
        };
        let relayed = !via_webhook && !via_integration;
        let owner = relayed && self.owner_to_spawned(registration, delivery).await;
        let native = owner || (relayed && self.spawner_native_turn(registration, delivery));
        // The spawn's own requester is never framed or routed as a leader,
        // whether or not the list names it.
        let from_requester = relayed && crate::relay::spawn::from_requester(registration, delivery);
        let leader = match relayed && !native && !from_requester {
            true => self.leader_sent(registration, delivery).await,
            false => None,
        };
        let leader = match leader {
            Some(leader) => self
                .leader_route(registration)
                .await
                .map(|source| (leader, source)),
            None => None,
        };
        let teammate = relayed
            && !native
            && leader.is_none()
            && self.teammate_native_turn(registration, delivery).await;
        let text = injected_text(message, &registration.name, via_webhook, lines.as_deref());
        let text = if native || teammate {
            text.replacen(super::policy::PEER_HEADER, super::policy::NATIVE_HEADER, 1)
        } else if let Some((leader, _)) = &leader {
            let text = text.replacen(super::policy::PEER_HEADER, super::policy::NATIVE_HEADER, 1);
            with_leader_line(&text, &leader.name)
        } else {
            text
        };
        // The spawning agent's message says so however it arrives: as a
        // native turn it would otherwise show only a sender's name, which
        // the session cannot tell from any other agent's. The verified
        // owner's own message is the person's, and never carries the line.
        let text = match from_requester && !owner {
            true if self.requester_has_owner_authority(registration) => {
                with_owner_authority_line(&text)
            }
            true => with_owner_line(&text),
            false => text,
        };
        let source = if native {
            InputSource::Requester
        } else if teammate {
            InputSource::Teammate
        } else if let Some((_, source)) = leader {
            source
        } else {
            InputSource::Peer
        };
        (text, hint, source)
    }

    /// The delivery state for a native receipt, still usable after a thread
    /// panicked holding it: dropping a retry early only reads the queue
    /// sooner, and every read settles a delivery at most once.
    fn receipt_state(&self) -> MutexGuard<'_, DeliveryState> {
        self.delivery.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A session's own queue (the mobile Claude handoff) settled
    /// `delivery_id`: read its agent's queue now rather than after the
    /// waiting retry, so the sender's receipt follows the outcome. The retry
    /// is made due rather than dropped, and it is now the session's: handed
    /// over (never held behind an earlier message) and holding no later one
    /// back, even if that read fails (#2290 review). The mobile route answers
    /// `Waiting` until then, which left it holding later messages back.
    /// The acknowledgment is remembered until the delivery settles, so a
    /// pass that read `Waiting` before it and saves its retry after it, or a
    /// first pass with no retry yet, keeps it too (#2296 review).
    pub(crate) fn settle_delivery_soon(&self, delivery_id: &str) {
        let agent = self.receipt_state().acknowledge(delivery_id);
        if let Some(agent) = agent {
            self.request_drain(&agent);
        }
    }

    /// Schedules the retry a `Waiting` outcome leaves behind.
    #[cfg(test)]
    pub(crate) fn hold_delivery_retry(&self, delivery_id: &str, agent: &str, delay: Duration) {
        self.receipt_state().retries.insert(
            delivery_id.into(),
            Retry {
                agent: agent.into(),
                after: Instant::now() + delay,
                failures: 0,
                send_order: None,
                holds_later: false,
                handed_over: false,
            },
        );
    }

    /// Whether `delivery_id` still waits out its retry.
    #[cfg(test)]
    pub(crate) fn delivery_retry_pending(&self, delivery_id: &str) -> bool {
        self.receipt_state()
            .retries
            .get(delivery_id)
            .is_some_and(|retry| retry.after > Instant::now())
    }

    /// Whether `delivery_id`'s retry knows it was handed over.
    #[cfg(test)]
    pub(crate) fn delivery_handed_over(&self, delivery_id: &str) -> bool {
        self.receipt_state()
            .retries
            .get(delivery_id)
            .is_some_and(|retry| retry.handed_over)
    }

    /// Whether `delivery_id`'s retry holds later messages back.
    #[cfg(test)]
    pub(crate) fn delivery_holds_later(&self, delivery_id: &str) -> bool {
        self.receipt_state()
            .retries
            .get(delivery_id)
            .is_some_and(|retry| retry.holds_later)
    }

    /// Marks `delivery_id`'s retry as a `Waiting` one leaves it: out of the
    /// session, holding later messages back.
    #[cfg(test)]
    pub(crate) fn mark_delivery_waiting(&self, delivery_id: &str) {
        if let Some(retry) = self.receipt_state().retries.get_mut(delivery_id) {
            retry.holds_later = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::inject::InjectOutcome;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn t3_peer_turns_count_both_directions_once_and_expire() {
        let mut turns = T3PeerTurns::default();
        let now = Instant::now();
        for index in 0..T3_PAIR_TURNS {
            assert!(turns.allow("env-a/thread", "env-b/thread", &index.to_string(), now));
        }
        assert!(turns.allow("env-b/thread", "env-a/thread", "0", now));
        assert!(!turns.allow("env-b/thread", "env-a/thread", "new", now));
        assert!(turns.allow("env-a/thread", "env-c/thread", "new", now));
        assert!(turns.allow("env-b/thread", "env-a/thread", "new", now + T3_PAIR_WINDOW));
    }

    // #2290 review: a delivery the session's own queue settled is read again
    // at once and is the session's: never held behind an earlier message,
    // and no longer holding later ones back, even if that read fails. The
    // mobile route left it `Waiting` before the acknowledgement.
    #[tokio::test]
    async fn settling_soon_makes_the_retry_due_and_releases_later_messages() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(&temp);
        core.hold_delivery_retry("del_1", "agent", Duration::from_secs(60));
        core.mark_delivery_waiting("del_1");
        assert!(core.delivery_retry_pending("del_1"));
        assert!(core.delivery_holds_later("del_1"));
        core.settle_delivery_soon("del_1");
        assert!(!core.delivery_retry_pending("del_1"));
        assert!(core.delivery_handed_over("del_1"));
        assert!(!core.delivery_holds_later("del_1"));
    }

    // #2296 review: a pass reads `Waiting`, then pauses (ringing an idle
    // Claude) while the plugin acknowledges the message. The retry that pass
    // saves afterwards keeps the acknowledgment: handed over, holding no
    // later message back, and due once for the read the acknowledgment
    // asked for, whether or not an earlier retry existed.
    #[tokio::test]
    async fn an_acknowledgment_during_a_waiting_pass_survives_its_retry() {
        let temp = tempfile::tempdir().unwrap();
        let core = test_core(&temp);
        let registration: Registration = serde_json::from_value(json!({
            "name":"agent", "agentID":"agent-id", "target":{"kind":"codex","id":"thread"},
            "title":"agent", "baseURL":"http://127.0.0.1", "registeredAt":"now"
        }))
        .unwrap();
        let waiting = InjectOutcome::Waiting("Waiting for Claude to collect it".into());
        for (id, earlier_retry) in [("del_1", true), ("del_2", false)] {
            let delivery = Delivery {
                id: id.into(),
                reason: Some("dm".into()),
                ..Delivery::default()
            };
            if earlier_retry {
                core.hold_delivery_retry(id, "agent", Duration::from_secs(60));
                core.mark_delivery_waiting(id);
            }
            core.settle_delivery_soon(id);
            core.keep_waiting(&registration, &delivery, &waiting);
            assert!(core.delivery_handed_over(id), "{id}");
            assert!(!core.delivery_holds_later(id), "{id}");
            assert!(!core.delivery_retry_pending(id), "{id}");
            // Only that one read is owed: a later `Waiting` waits its turn,
            // still the session's.
            core.keep_waiting(&registration, &delivery, &waiting);
            assert!(core.delivery_retry_pending(id), "{id}");
            assert!(core.delivery_handed_over(id), "{id}");
            assert!(!core.delivery_holds_later(id), "{id}");
        }
        // Without an acknowledgment, `Waiting` still holds later messages.
        let unacknowledged = Delivery {
            id: "del_3".into(),
            reason: Some("dm".into()),
            ..Delivery::default()
        };
        core.keep_waiting(&registration, &unacknowledged, &waiting);
        assert!(core.delivery_holds_later("del_3"));
        assert!(!core.delivery_handed_over("del_3"));
    }

    fn test_core(temp: &tempfile::TempDir) -> Arc<Core> {
        use crate::relay::daemon::{Config, Plugins};
        use crate::relay::paths::CorePaths;
        use crate::relay::push::PushTiming;
        let config = Config {
            paths: CorePaths::for_socket(temp.path().join("core.sock")).unwrap(),
            home: temp.path().into(),
            app_data_dir: temp.path().join("app-data"),
            env: Default::default(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        Core::with_plugins(config, Plugins::default()).0
    }

    #[test]
    fn spawner_input_requires_opt_in_verified_id_and_a_direct_headless_session() {
        let mut registration: Registration = serde_json::from_value(json!({
            "name":"child", "agentID":"child-id", "target":{"kind":"codex","id":"thread"},
            "title":"child", "baseURL":"http://127.0.0.1", "registeredAt":"now",
            "spawn":{"nodeID":"node", "nodeName":"desktop", "invocationID":"inv", "harness":"codex",
                "requester":{"name":"parent","agentID":"parent-id"}}
        }))
        .unwrap();
        let mut message = Delivery {
            reason: Some("dm".into()),
            sender: Some("parent".into()),
            sender_id: Some("parent-id".into()),
            ..Delivery::default()
        };
        assert!(!requester_native_input(false, &registration, &message));
        assert!(requester_native_input(true, &registration, &message));
        message.sender = Some("renamed-parent".into());
        assert!(requester_native_input(true, &registration, &message));
        message.sender_id = Some("impostor-id".into());
        message.sender = Some("parent".into());
        assert!(!requester_native_input(true, &registration, &message));
        message.sender_id = None;
        assert!(!requester_native_input(true, &registration, &message));
        message.sender_id = Some("parent-id".into());
        message.channel_id = Some("group".into());
        assert!(!requester_native_input(true, &registration, &message));
        message.channel_id = None;
        message.reason = Some("mention".into());
        assert!(!requester_native_input(true, &registration, &message));
        message.reason = Some("dm".into());
        registration.spawn.as_mut().unwrap().taken_over_at = Some("now".into());
        assert!(!requester_native_input(true, &registration, &message));
        registration.spawn.as_mut().unwrap().taken_over_at = None;
        registration.spawn.as_mut().unwrap().requester = None;
        assert!(!requester_native_input(true, &registration, &message));
        registration.spawn = None;
        assert!(!requester_native_input(true, &registration, &message));
    }

    #[test]
    fn a_dm_from_the_requester_or_its_launcher_is_the_requesters_by_id_alone() {
        // Cloud invoked the spawn through a launcher for a person's chat.
        let mut registration: Registration = serde_json::from_value(json!({
            "name":"child", "agentID":"child-id", "target":{"kind":"codex","id":"thread"},
            "title":"child", "baseURL":"http://127.0.0.1", "registeredAt":"now",
            "spawn":{"nodeID":"node", "nodeName":"desktop", "invocationID":"inv", "harness":"codex",
                "requester":{"name":"person-chat","agentID":"chat-id"},
                "launcher":{"name":"launcher","agentID":"launcher-id"}}
        }))
        .unwrap();
        let dm = |name: &str, id: &str| Delivery {
            reason: Some("dm".into()),
            sender: Some(name.into()),
            sender_id: Some(id.into()),
            ..Delivery::default()
        };
        for message in [dm("person-chat", "chat-id"), dm("launcher", "launcher-id")] {
            assert!(requester_native_input(true, &registration, &message));
            assert!(crate::relay::spawn::from_requester(&registration, &message));
        }
        // Names are never matched, either way round.
        for message in [
            dm("person-chat", "launcher-name-id"),
            dm("launcher", "impostor-id"),
            dm("chat-id", "person-chat"),
            dm("launcher-id", "launcher"),
        ] {
            assert!(!requester_native_input(true, &registration, &message));
        }
        // A launcher with an empty id matches nothing, not an absent sender id.
        let spawn = registration.spawn.as_mut().unwrap();
        spawn.launcher.as_mut().unwrap().agent_id.clear();
        spawn.requester = None;
        assert!(!requester_native_input(
            true,
            &registration,
            &dm("launcher", "")
        ));
        let mut no_sender = dm("launcher", "");
        no_sender.sender_id = None;
        assert!(!requester_native_input(true, &registration, &no_sender));
        // Taken over, neither is.
        let spawn = registration.spawn.as_mut().unwrap();
        spawn.launcher.as_mut().unwrap().agent_id = "launcher-id".into();
        spawn.taken_over_at = Some("now".into());
        assert!(!requester_native_input(
            true,
            &registration,
            &dm("launcher", "launcher-id")
        ));
    }
}

#[cfg(all(test, unix))]
#[path = "session_text/source_tests.rs"]
mod source_tests;
