use super::{Registration, SessionKind, Store, REMEMBERED_REPLIES};
use crate::relay::delivery::policy::{Delivery, MessageRef};
use crate::relay::links::Endpoint;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Where an automatic final answer goes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Destination {
    /// Replies persisted by earlier versions, to a sender's name.
    Dm(Payload),
    /// An exact sender endpoint.
    Address(Payload),
    /// Beneath a message: the answer threads under the question.
    Thread(Payload),
}

/// The single associated value, as Swift's `Codable` encodes enum payloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payload {
    #[serde(rename = "_0")]
    pub value: String,
}

impl Destination {
    pub fn thread(parent: &str) -> Destination {
        Destination::Thread(Payload {
            value: parent.into(),
        })
    }
}

/// Automatic-answer work, created only for a message that reached (or may
/// have reached) a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    #[serde(rename = "agentID")]
    pub agent_id: String,
    #[serde(rename = "messageID")]
    pub message_id: String,
    pub destination: Destination,
    /// Set before anything is sent, so a concurrent transcript read or an
    /// uncertain network result cannot produce a second answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed: Option<bool>,
    #[serde(
        rename = "senderName",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub sender_name: Option<String>,
    #[serde(
        rename = "senderAddress",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub sender_address: Option<String>,
    /// The channel the question arrived in.
    #[serde(rename = "channelID", default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// Present on replies whose parent route was validated when they were
    /// created; earlier ones are eligible for the legacy cleanup.
    #[serde(
        rename = "routingVersion",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub routing_version: Option<u32>,
}

impl Reply {
    /// The answer a delivery may get, or `None`: only people and agents get
    /// automatic answers. A provider event in the agent's integration
    /// channel, or anything a webhook posted, is not a question, and an
    /// automatic thread reply there would be written back to the provider.
    pub fn for_delivery(
        delivery: &Delivery,
        registration: &Registration,
        prefix: &str,
    ) -> Option<Reply> {
        if !registration.final_answers_on() || registration.target.kind == SessionKind::ClaudeCloud
        {
            return None;
        }
        let from_self = match delivery.sender_address.as_deref().filter(|a| !a.is_empty()) {
            Some(address) => {
                address == registration.direct_address(prefix)
                    || address == format!("{}@direct", registration.name)
            }
            None => delivery.sender.as_deref() == Some(registration.name.as_str()),
        };
        if from_self {
            return None;
        }
        if registration.integration_channel_id.is_some()
            && delivery.channel_id == registration.integration_channel_id
        {
            return None;
        }
        if delivery.sender.as_deref() == Some("__relay_webhook__") {
            return None;
        }
        let destination = match delivery.thread_id.as_deref().filter(|t| !t.is_empty()) {
            Some(thread) => Destination::thread(thread),
            None => {
                if registration
                    .webhook
                    .as_ref()
                    .is_some_and(|hook| Some(&hook.channel_id) == delivery.channel_id.as_ref())
                {
                    return None;
                }
                if delivery.reason.as_deref() == Some("dm") || delivery.channel_id.is_some() {
                    Destination::thread(&delivery.message_id)
                } else {
                    return None;
                }
            }
        };
        Some(Reply {
            agent_id: registration.agent_id.clone(),
            message_id: delivery.message_id.clone(),
            destination,
            claimed: None,
            sender_name: delivery.sender.clone(),
            sender_address: delivery.sender_address.clone(),
            channel_id: delivery.channel_id.clone(),
            routing_version: Some(1),
        })
    }

    /// The twelve-hex reference the injected text carried.
    pub fn message_ref(&self) -> String {
        MessageRef::of(&self.message_id)
    }

    /// Whether this answer would land in the agent's integration channel,
    /// where a thread reply is written back to the provider.
    pub fn targets_integration(&self, registration: &Registration) -> bool {
        registration
            .integration_channel_id
            .as_ref()
            .is_some_and(|channel| self.channel_id.as_ref() == Some(channel))
    }

    /// A thread reply queued by 2026.09.8 or earlier: its channel is
    /// unknown, so it could be an answer to a provider event.
    pub fn is_unattributed_legacy_thread_reply(&self) -> bool {
        self.routing_version.is_none()
            && self.channel_id.is_none()
            && self.claimed != Some(true)
            && matches!(self.destination, Destination::Thread(_))
    }
}

/// A parent exposed in an injected reply command, which the session may
/// answer through the relay-send socket. Kept apart from automatic-answer
/// work so turning automatic answers on later cannot answer messages that
/// arrived while they were off.
///
/// The parent's own destination is kept with it when known, so a socket
/// send naming a recipient can be checked against where `reply_to` really
/// goes (relay#2331). Routes saved before that carry none: a named reply
/// beneath one is refused, since its destination cannot be established.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReplyRoute {
    #[serde(rename = "agentID")]
    pub agent_id: String,
    #[serde(rename = "messageID")]
    pub message_id: String,
    /// The parent's sender name, as the injected reply command named it.
    #[serde(rename = "peerName", default, skip_serializing_if = "Option::is_none")]
    pub peer_name: Option<String>,
    /// The parent's sender exact address, when Relaycast published one.
    #[serde(
        rename = "peerAddress",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub peer_address: Option<String>,
    /// The parent's sender immutable Relaycast agent id.
    #[serde(rename = "peerID", default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    /// The delivery reason (`dm`, `mention`, `thread-reply`, `message`), or
    /// `channel` for a channel thread root answered with `thread_id`. `dm`
    /// covers group conversations too.
    #[serde(rename = "kind", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The conversation or channel the parent is in (`dmch_<key>` for a DM).
    #[serde(rename = "channelID", default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
}

/// Where a socket send's `reply_to` goes, judged against its recipient.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplyBinding {
    /// The parent came from the requested recipient in a DM conversation.
    /// Direct only once Relaycast confirms that conversation has exactly the
    /// session and this peer (`Core::pair_conversation_in`), before sending.
    DirectCandidate { peer_id: String, channel: String },
    /// The parent came from the requested recipient in a channel thread
    /// (mention, thread reply). The reply goes to that thread, which others
    /// read: allowed as a thread reply, never reported as direct.
    Thread,
    /// The parent came from the requested exact address, in a channel thread
    /// that others read: refused, however the address was learned. An exact
    /// address asks for one agent, and the reply would reach them all.
    SharedThread,
    /// No sender was recorded (a parent saved before destinations were
    /// kept, or a delivery that named none): refused, fail closed.
    Unrecorded,
    /// The parent came from someone else, or is a channel thread root.
    Mismatched,
    /// The recipient's exact address or direct conversation cannot be
    /// established from what was recorded.
    Unverifiable,
}

impl ReplyRoute {
    /// Fills the fields `later` knows and this route lacks, unless the two
    /// disagree on any field both know (relay#2332 review).
    fn complete_from(&mut self, later: &ReplyRoute) {
        fn differ(a: &Option<String>, b: &Option<String>) -> bool {
            matches!((a, b), (Some(a), Some(b)) if a != b)
        }
        let known = |kind: &Option<String>| kind.as_deref().is_some_and(|k| k != "unknown");
        if differ(&self.peer_name, &later.peer_name)
            || differ(&self.peer_address, &later.peer_address)
            || differ(&self.peer_id, &later.peer_id)
            || differ(&self.channel_id, &later.channel_id)
            || (known(&self.kind) && known(&later.kind) && self.kind != later.kind)
        {
            return;
        }
        for (mine, theirs) in [
            (&mut self.peer_name, &later.peer_name),
            (&mut self.peer_address, &later.peer_address),
            (&mut self.peer_id, &later.peer_id),
            (&mut self.channel_id, &later.channel_id),
        ] {
            if mine.is_none() {
                *mine = theirs.clone();
            }
        }
        if !known(&self.kind) && later.kind.is_some() {
            self.kind = later.kind.clone();
        }
    }

    /// The DM conversation channel, when the parent is in one.
    pub(crate) fn dm_channel(&self) -> Option<&str> {
        self.channel_id
            .as_deref()
            .filter(|c| c.starts_with(crate::relay::spawn::drive::ONE_TO_ONE_DM_CHANNEL))
    }

    /// Where a reply beneath this parent goes, before any check. A thread
    /// reply stays in its parent's conversation, which may be a DM or a
    /// channel; `dm` covers group conversations, so it is never `direct`
    /// here: only a confirmed private conversation is (outbound).
    pub fn destination(&self) -> &'static str {
        match self.kind.as_deref() {
            Some("dm") => "dm_conversation",
            Some("mention") | Some("message") | Some("channel") => "channel_thread",
            Some(_) => "parent_conversation",
            None => "unknown",
        }
    }

    /// Judges `endpoint` against this parent. A channel root is answered in
    /// its thread with `thread_id`, never as a reply naming a recipient.
    pub fn binding(&self, endpoint: &crate::relay::links::Endpoint) -> ReplyBinding {
        use crate::relay::links::Endpoint;
        // A channel root or plain channel post is answered in its thread with
        // `thread_id`, as its reply instructions say; a named reply beneath it
        // would publish to the whole channel.
        if matches!(self.kind.as_deref(), Some("channel") | Some("message")) {
            return ReplyBinding::Mismatched;
        }
        if self.peer_name.is_none() && self.peer_address.is_none() {
            return ReplyBinding::Unrecorded;
        }
        let name_of = |address: &str| address.split('@').next().map(str::to_string);
        let matched = match endpoint {
            Endpoint::Name(name) => {
                self.peer_name.as_deref() == Some(name.as_str())
                    || self.peer_address.as_deref().and_then(name_of).as_deref()
                        == Some(name.as_str())
            }
            Endpoint::Address(address) => match &self.peer_address {
                Some(peer) => peer == address,
                // A name cannot confirm which machine an address names.
                None => return ReplyBinding::Unverifiable,
            },
        };
        if !matched {
            return ReplyBinding::Mismatched;
        }
        let in_dm = self.kind.as_deref() == Some("dm")
            || (self.kind.as_deref() == Some("thread-reply") && self.dm_channel().is_some());
        if !in_dm {
            return match self.kind.as_deref() {
                Some("mention") | Some("thread-reply") => match endpoint {
                    Endpoint::Name(_) => ReplyBinding::Thread,
                    Endpoint::Address(_) => ReplyBinding::SharedThread,
                },
                _ => ReplyBinding::Unverifiable,
            };
        }
        match (&self.peer_id, self.dm_channel()) {
            (Some(peer_id), Some(channel)) => ReplyBinding::DirectCandidate {
                peer_id: peer_id.clone(),
                channel: channel.to_string(),
            },
            // A DM whose conversation or sender id is unknown may be a group.
            _ => ReplyBinding::Unverifiable,
        }
    }
}

impl Store {
    pub fn reply_routes_for(&self, agent_id: &str) -> HashSet<String> {
        self.reply_routes
            .iter()
            .flatten()
            .filter(|route| route.agent_id == agent_id)
            .map(|route| route.message_id.clone())
            .collect()
    }

    /// The recorded route for one parent, if the session may answer it.
    pub fn reply_route(&self, agent_id: &str, message_id: &str) -> Option<ReplyRoute> {
        self.reply_routes
            .iter()
            .flatten()
            .find(|route| route.agent_id == agent_id && route.message_id == message_id)
            .cloned()
    }

    /// Records a parent without its destination (legacy and migration).
    pub fn record_reply_route(&mut self, agent_id: &str, message_id: &str) {
        self.upsert_reply_route(ReplyRoute {
            agent_id: agent_id.into(),
            message_id: message_id.into(),
            ..ReplyRoute::default()
        });
    }

    /// Records a delivered message as a parent, with the sender its reply
    /// command names and where the message lives.
    pub fn record_reply_route_for(&mut self, agent_id: &str, delivery: &Delivery) {
        self.upsert_reply_route(ReplyRoute {
            agent_id: agent_id.into(),
            message_id: delivery.message_id.clone(),
            peer_name: delivery.sender.clone(),
            peer_address: delivery.sender_address.clone(),
            peer_id: delivery.sender_id.clone(),
            kind: Some(delivery.reason.clone().unwrap_or_else(|| "unknown".into())),
            channel_id: delivery.channel_id.clone(),
        });
    }

    /// Records a channel thread root, answered only with `thread_id`.
    pub fn record_channel_reply_route(&mut self, agent_id: &str, message_id: &str) {
        self.upsert_reply_route(ReplyRoute {
            agent_id: agent_id.into(),
            message_id: message_id.into(),
            kind: Some("channel".into()),
            ..ReplyRoute::default()
        });
    }

    /// Adds a route once. A later delivery of the same parent completes the
    /// fields it lacks (a legacy or senderless route learns its sender, a
    /// name-only one its id and conversation), but never rewrites one it
    /// already has: any conflicting field leaves the route as it was.
    fn upsert_reply_route(&mut self, route: ReplyRoute) {
        let routes = self.reply_routes.get_or_insert_with(Vec::new);
        match routes
            .iter_mut()
            .find(|r| r.agent_id == route.agent_id && r.message_id == route.message_id)
        {
            Some(existing) => existing.complete_from(&route),
            None => routes.push(route),
        }
        self.prune_reply_routes();
    }

    /// Drops one parent authorized before a prompt that never arrived.
    pub fn forget_reply_route(&mut self, agent_id: &str, message_id: &str) {
        let Some(mut routes) = self.reply_routes.take() else {
            return;
        };
        routes.retain(|route| !(route.agent_id == agent_id && route.message_id == message_id));
        if !routes.is_empty() {
            self.reply_routes = Some(routes);
        }
    }

    /// Keeps every reply path that may have been shown to a session. An
    /// injection can become uncertain after the prompt was written, so this
    /// runs for confirmed and in-doubt outcomes alike.
    pub fn record_reply_opportunity(
        &mut self,
        delivery: &Delivery,
        registration: &Registration,
        manual_reply_allowed: bool,
        prefix: &str,
    ) {
        if manual_reply_allowed {
            self.record_reply_route_for(&registration.agent_id, delivery);
        }
        // A session that can reply through the socket chooses its own
        // answer; the automatic one is a fallback unless explicitly enabled.
        if !manual_reply_allowed || registration.answers_finally_to(delivery) {
            if let Some(reply) = Reply::for_delivery(delivery, registration, prefix) {
                let replies = self.replies.get_or_insert_with(Vec::new);
                if !replies
                    .iter()
                    .any(|r| r.agent_id == reply.agent_id && r.message_id == reply.message_id)
                {
                    replies.push(reply);
                }
            }
        }
    }

    /// Claims the automatic answer a socket send replaces, before the send.
    /// `reply_to` names the exact turn; a plain DM answers the latest
    /// injection from that endpoint, so repeated sends never consume an
    /// older opportunity. True when something was claimed.
    ///
    /// A session can answer while injection is still running, before the
    /// automatic answer is written. When that answer will be written, the
    /// claim records it now, already claimed, so the later write does not
    /// queue a second one.
    pub fn claim_socket_reply(
        &mut self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> bool {
        if self.claim_queued_socket_reply(agent_id, endpoint, reply_to) {
            return true;
        }
        let Some(parent) = reply_to else {
            return false;
        };
        if self
            .replies
            .iter()
            .flatten()
            .any(|reply| reply.agent_id == agent_id && reply.message_id == parent)
        {
            return false;
        }
        let automatic = self.registrations.iter().any(|registration| {
            registration.agent_id == agent_id && registration.answers_requester_finally()
        });
        if !automatic {
            return false;
        }
        let (sender_name, sender_address) = match endpoint {
            Endpoint::Name(name) => (Some(name.clone()), None),
            Endpoint::Address(address) => (None, Some(address.clone())),
        };
        self.replies.get_or_insert_with(Vec::new).push(Reply {
            agent_id: agent_id.into(),
            message_id: parent.into(),
            destination: Destination::thread(parent),
            claimed: Some(true),
            sender_name,
            sender_address,
            channel_id: None,
            routing_version: Some(1),
        });
        true
    }

    /// Marks an automatic answer that is already queued. False when there
    /// is nothing queued for this send.
    fn claim_queued_socket_reply(
        &mut self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> bool {
        let Some(replies) = self.replies.as_mut() else {
            return false;
        };
        let index = match reply_to {
            Some(parent) => replies
                .iter()
                .rposition(|r| r.agent_id == agent_id && r.message_id == parent),
            None => replies.iter().rposition(|r| {
                r.agent_id == agent_id
                    && match endpoint {
                        Endpoint::Name(name) => r.sender_name.as_deref() == Some(name.as_str()),
                        Endpoint::Address(address) => {
                            r.sender_address.as_deref() == Some(address.as_str())
                        }
                    }
            }),
        };
        match index {
            Some(index) if replies[index].claimed != Some(true) => {
                replies[index].claimed = Some(true);
                true
            }
            _ => false,
        }
    }

    /// Moves answers owed and reply routes from one agent to another, as
    /// after a rename.
    pub fn rekey_replies(&mut self, from: &str, to: &str) {
        for reply in self.replies.iter_mut().flatten() {
            if reply.agent_id == from {
                reply.agent_id = to.into();
            }
        }
        for route in self.reply_routes.iter_mut().flatten() {
            if route.agent_id == from {
                route.agent_id = to.into();
            }
        }
    }

    /// Drops work that can no longer be sent (its agent is gone or has
    /// answers off) and all but the most recent sent records.
    pub fn prune_replies(&mut self) {
        if let Some(mut list) = self.replies.take() {
            let replying: HashSet<&str> = self
                .registrations
                .iter()
                .filter(|r| r.final_answers_on())
                .map(|r| r.agent_id.as_str())
                .collect();
            list.retain(|r| r.claimed == Some(true) || replying.contains(r.agent_id.as_str()));
            let sent: Vec<usize> = list
                .iter()
                .enumerate()
                .filter(|(_, r)| r.claimed == Some(true))
                .map(|(index, _)| index)
                .collect();
            if sent.len() > REMEMBERED_REPLIES {
                let drop: HashSet<usize> = sent[..sent.len() - REMEMBERED_REPLIES]
                    .iter()
                    .copied()
                    .collect();
                list = list
                    .into_iter()
                    .enumerate()
                    .filter(|(index, _)| !drop.contains(index))
                    .map(|(_, r)| r)
                    .collect();
            }
            self.replies = (!list.is_empty()).then_some(list);
        }
        self.prune_reply_routes();
    }

    fn prune_reply_routes(&mut self) {
        if let Some(mut routes) = self.reply_routes.take() {
            let current: HashSet<&str> = self
                .registrations
                .iter()
                .map(|r| r.agent_id.as_str())
                .collect();
            routes.retain(|route| current.contains(route.agent_id.as_str()));
            if routes.len() > REMEMBERED_REPLIES {
                routes.drain(..routes.len() - REMEMBERED_REPLIES);
            }
            self.reply_routes = (!routes.is_empty()).then_some(routes);
        }
    }

    /// Drops unsent thread replies queued by 2026.09.8 and earlier: they do
    /// not record their channel, so any could be an automatic answer to a
    /// provider event. Skipping a pending answer is the safe side.
    pub fn drop_legacy_thread_replies(&mut self) {
        if let Some(mut list) = self.replies.take() {
            list.retain(|r| !r.is_unattributed_legacy_thread_reply());
            self.replies = (!list.is_empty()).then_some(list);
        }
    }
}
