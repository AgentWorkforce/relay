//! The workspace directory: its agents and people, the fleet, messaging and
//! deep links.

use crate::relay::messaging::DirectMessage;
use crate::relay::people::{MessageState, RosterAgent, RosterWhere, WorkspacePerson};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, JsonSchema, Serialize)]
pub struct RosterParams {
    #[serde(rename = "where")]
    pub where_runs: Option<RosterWhere>,
    /// Idle agents too: `all` can be thousands of rows.
    #[serde(default)]
    pub include_idle: bool,
    /// Matches name, address or description.
    pub q: Option<String>,
}

/// `roster.list`'s result: active first, then most recently seen.
#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct Roster {
    pub agents: Vec<RosterAgent>,
    /// Relaycast statuses that could not be read; their agents are missing
    /// from `agents`.
    pub unread_statuses: Vec<String>,
    pub fetched_at_ms: i64,
}

/// One endpoint to look up on the roster: give exactly one of `to` and
/// `address`, as `messages.send` takes them.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct RecipientParams {
    /// A name (`alice` or `@alice`).
    pub to: Option<String>,
    /// An exact `agent@machine` address.
    pub address: Option<String>,
    /// A message sent to it, whose state is read too.
    pub message_id: Option<String>,
}

/// `roster.get`'s result, also `messages.send`'s `recipient`.
#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct Recipient {
    /// Whether the roster was read in the workspace your messages go to.
    /// When not (no workspace key, another workspace, or not signed in),
    /// `agent` and `message` are `null` and say nothing.
    pub known: bool,
    /// The roster's record; `null` when known and no agent has the name or
    /// address.
    pub agent: Option<RosterAgent>,
    /// With a message id: what Relaycast holds for that message; `null`
    /// when Relaycast's record cannot tell.
    pub message: Option<MessageState>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct ReleaseParams {
    pub node_id: String,
    pub name: String,
    /// The generation `fleet.list` reported; another is `conflict`.
    pub generation: String,
}

/// `messages.conversations`'s result.
#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct Conversations {
    /// Your relay identity's name.
    pub identity: String,
    pub conversations: Vec<Conversation>,
}

/// One of your 1:1 conversations, as Relaycast lists it.
#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub peer: Option<ConversationPeer>,
    /// Relaycast's own summary of the last message.
    pub last_message: serde_json::Value,
    pub unread_count: Option<u64>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct ConversationPeer {
    pub name: String,
    pub agent_id: Option<String>,
}

/// The signed-in account a call to read or send as yourself is meant for.
/// Given, the core refuses the call with `conflict` before it reaches
/// Relaycast unless this account is signed in and the identity it would use
/// was issued for it, so a call made just before an account switch never
/// reads or sends as the next account.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
pub struct MessagingOwner {
    /// The Agent Relay site, as the state snapshot's account reports it.
    pub site_url: String,
    pub workspace_id: String,
    /// The signed-in person's Cloud user id.
    pub user_id: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct HistoryParams {
    /// A name (`alice` or `@alice`) or an `agent@machine` address: the 1:1
    /// conversation with it.
    pub endpoint: String,
    /// Pages back from this message id.
    pub before: Option<String>,
    /// Read only as this account; see `MessagingOwner`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<MessagingOwner>,
}

/// One uploaded session whose Cloud summary is read or requested.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct SessionOverviewParams {
    pub session_id: String,
    /// The session's stored source (the harness: `claude`, `codex`, …).
    /// With it, a session's events are read from its stored transcript
    /// rather than waiting for the search index. Absent from older callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// `messages.history`'s result, in reading order (replies beneath their
/// parent).
#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct History {
    pub identity: String,
    pub messages: Vec<DirectMessage>,
}

/// `messages.inbox`'s result: what Relaycast counts as unread for you.
/// The count is Relaycast's own read state, shared by every device you
/// read on (the desktop, the iOS app and the dashboard).
#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct MessageInbox {
    /// Your relay identity's name.
    pub identity: String,
    /// Direct conversations with messages from the other side you have not
    /// read; none when everything is read.
    pub unread: Vec<UnreadConversation>,
    /// Channels you are a member of with top-level messages you have not
    /// read.
    pub unread_channels: Vec<UnreadChannel>,
}

/// A direct conversation with unread messages.
#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct UnreadConversation {
    /// The conversation's id, as `messages.conversations` lists it.
    pub conversation_id: String,
    /// The name of who you talk to (for a group conversation, one of them).
    pub peer: String,
    /// Messages from the other side after the last one you read.
    pub unread_count: u64,
    /// The conversation's newest message, which may be your own;
    /// `messages.mark_read` with its id reads everything before it.
    pub last_message: Option<InboxMessage>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct InboxMessage {
    pub id: String,
    pub text: String,
    pub created_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct UnreadChannel {
    /// The channel's name, without `#`.
    pub channel: String,
    pub unread_count: u64,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct MarkReadParams {
    /// A message in one of your conversations: it and everything before it
    /// there are read.
    pub message_id: String,
    /// Mark read only as this account; see `MessagingOwner`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<MessagingOwner>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct SendParams {
    /// A name or address; give exactly one of `to` and `address`.
    pub to: Option<String>,
    /// An exact `agent@machine` address.
    pub address: Option<String>,
    pub text: String,
    /// Answers beneath this message instead.
    pub reply_to: Option<String>,
    /// Absolute paths of local files to attach: at most 5, each a regular
    /// file of at most 25 MB. Each is uploaded as you before the message is
    /// sent; a file that cannot be read or uploaded sends nothing. Links are
    /// followed and judged by where they lead; nothing in Agent Relay's own
    /// data may be attached. Not with `reply_to`: a reply carries no files.
    /// Omitted or empty, the message carries none. With files the call can
    /// take minutes (each upload may take up to a minute): give it a
    /// command's deadline, and never repeat it on a timeout, since it may
    /// still send. Files of a message Relaycast refuses are deleted again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Send only as this account; see `MessagingOwner`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<MessagingOwner>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct SentMessage {
    pub message_id: Option<String>,
    pub conversation_id: Option<String>,
    /// The name the endpoint resolved to.
    pub to: Option<String>,
    /// The recipient and what Relaycast holds for this message, read just
    /// after the send.
    pub recipient: Recipient,
}

/// `people.list`'s result, sorted by name.
#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct People {
    pub people: Vec<WorkspacePerson>,
}

/// `links.parse`'s parameters. The link's scheme and, for a connect link,
/// its site are the build's own (`AGENT_RELAY_SITE_URL` and
/// `AGENT_RELAY_URL_SCHEME` when the core was built); nothing in the request
/// chooses them.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct LinkParams {
    pub url: String,
}

#[cfg(test)]
mod session_overview_params_tests {
    use super::SessionOverviewParams;
    use serde_json::json;

    #[test]
    fn source_is_optional_and_round_trips() {
        let old: SessionOverviewParams =
            serde_json::from_value(json!({"session_id": "s"})).unwrap();
        assert_eq!(old.source, None);
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            json!({"session_id": "s"})
        );
        let named: SessionOverviewParams =
            serde_json::from_value(json!({"session_id": "s", "source": "claude"})).unwrap();
        assert_eq!(named.source.as_deref(), Some("claude"));
        assert_eq!(
            serde_json::to_value(&named).unwrap(),
            json!({"session_id": "s", "source": "claude"})
        );
    }
}
