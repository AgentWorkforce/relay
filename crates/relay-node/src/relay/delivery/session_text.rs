//! The text a delivery puts into a session.

mod deliver;
mod deliver_guard;
mod format;

#[cfg(test)]
use super::policy::injected_text;
use super::policy::Delivery;
#[cfg(test)]
use super::Retry;
use super::{DeliveryOutcome, DeliveryState};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::daemon::Core;
use crate::relay::spawn::drive::OwnerReply;
use crate::relay::store::{Registration, SessionKind};
use crate::relay::workspace::Secret;
#[cfg(test)]
use format::requester_native_input;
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

/// Bound agent-peer wakes into T3 at the receiving core, including peers
/// that omit or change their location hints. Human input bypasses it.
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

struct T3Sender {
    reported_location: Option<String>,
    counts_as_peer: bool,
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
    sender: Option<&str>,
    delivery: &Delivery,
    text: String,
) -> Result<String, crate::relay::inject::InjectOutcome> {
    let mut metadata = serde_json::json!({
        "creationSource": "mcp",
        "relayMessageId": delivery.message_id,
    });
    if let Some((environment, thread)) = sender.and_then(crate::relay::harness::t3::split_target) {
        metadata["senderReportedT3"] = serde_json::json!({
            "threadId": thread, "environmentId": environment, "provenance": "unverified"
        });
    }
    metadata["relaySenderId"] = serde_json::json!(delivery.sender_id);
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

impl Core {
    /// Bind roster hints to the immutable Relay sender. Agent-supplied T3
    /// location metadata is descriptive, never verified T3 provenance.
    async fn t3_sender(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Result<T3Sender, ()> {
        let name = delivery.sender.as_deref().ok_or(())?;
        let sender_id = delivery.sender_id.as_deref().ok_or(())?;
        let agent = if registration.gate.is_some() {
            let token = self
                .store
                .read(|store| store.token(&registration.name))
                .ok_or(())?;
            let http =
                crate::relay::sdk_gaps::http(&registration.base_url, &token).map_err(|_| ())?;
            crate::relay::sdk_gaps::list_agents(&http, "all")
                .await
                .map_err(|_| ())?
                .into_iter()
                .find(|agent| agent["id"].as_str() == Some(sender_id))
                .ok_or(())?
        } else {
            let key = self.key_for(registration).ok_or(())?;
            let workspace = crate::relay::workspace::workspace_route(
                &registration.base_url,
                &key,
                registration.control_url.as_deref(),
            );
            let http = crate::relay::sdk_gaps::route_http(&workspace).map_err(|_| ())?;
            crate::relay::sdk_gaps::get_agent(&http, name)
                .await
                .map_err(|_| ())?
                .ok_or(())?
        };
        if agent["id"].as_str() != Some(sender_id) {
            return Err(());
        }
        Ok(T3Sender {
            reported_location: t3_sender_target(&agent, sender_id).map(str::to_owned),
            counts_as_peer: agent["type"].as_str() != Some("human"),
        })
    }

    async fn t3_ui_delivery_text(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: String,
    ) -> Result<String, crate::relay::inject::InjectOutcome> {
        if delivery.sender_id.as_deref() == Some(&registration.agent_id) {
            return Err(t3_self_delivery());
        }
        let sender = if matches!(
            delivery.reason.as_deref(),
            Some("dm" | "mention" | "thread-reply" | "message")
        ) {
            if delivery.sender_id.is_none() {
                return Err(crate::relay::inject::InjectOutcome::Refused(
                    "The Relay delivery has no immutable sender identity.".into(),
                ));
            }
            Some(
                tokio::time::timeout(
                    Duration::from_secs(3),
                    self.t3_sender(registration, delivery),
                )
                .await
                .ok()
                .and_then(Result::ok)
                // The authenticated queue still proves the Relay sender ID.
                // Without a roster result, omit location hints and apply the
                // agent-peer cap conservatively; never bypass it or block the
                // ordered inbox merely to read optional location metadata.
                .unwrap_or(T3Sender {
                    reported_location: None,
                    counts_as_peer: true,
                }),
            )
        } else {
            None
        };
        let location = sender
            .as_ref()
            .and_then(|sender| sender.reported_location.as_deref());
        let text = t3_message_text(location, delivery, text)?;
        if let Some(sender_id) = delivery
            .sender_id
            .as_deref()
            .filter(|_| sender.as_ref().is_some_and(|sender| sender.counts_as_peer))
        {
            // Count by immutable Relay identity. Changing a claimed T3 thread
            // cannot reset a peer's budget or impersonate another peer's budget.
            if !self.receipt_state().t3_peer_turns.allow(
                &registration.target.id,
                sender_id,
                &delivery.message_id,
                Instant::now(),
            ) {
                return Err(crate::relay::inject::InjectOutcome::Refused(
                    "This Relay peer has sent too many messages to the T3 Code thread recently."
                        .into(),
                ));
            }
        }
        Ok(text)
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

    /// Records `delivery_id` as handed over by an earlier pass, as a
    /// provider's acknowledgment does, without asking for a queue read.
    #[cfg(test)]
    pub(crate) fn hold_handed_over_retry(&self, delivery_id: &str, agent: &str) {
        self.hold_delivery_retry(delivery_id, agent, Duration::from_secs(60));
        if let Some(retry) = self.receipt_state().retries.get_mut(delivery_id) {
            retry.handed_over = true;
        }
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

#[cfg(test)]
#[cfg(unix)]
#[path = "session_text/source_tests.rs"]
mod source_tests;
