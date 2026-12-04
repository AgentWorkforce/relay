//! The agent store, `injectable-agents.json` in the app data directory: one
//! format on macOS and Linux.
//!
//! It holds every registration and its agent token, so it is written 0600
//! and only by swapping a fully written temporary file into place. Every
//! writer (this daemon, and until the thin clients land the apps themselves)
//! keeps the whole store in memory and writes it back whole, so a save takes
//! an exclusive `flock` on `injectable-agents.json.lock`, reads the file,
//! folds this process's changes onto whatever another process wrote since
//! (`Store::merged`), and writes the result. A file that exists but does not
//! decode is moved aside as `injectable-agents.json.unreadable-<time>`, never
//! replaced; one that cannot be read at all blocks every save.
//!
//! ```json
//! {
//!   "registrations": [{"name": "codex-api-3f2a", "agentID": "a_1",
//!     "target": {"kind": "codex", "id": "01a0…"}, "title": "Fix tests",
//!     "baseURL": "https://cast.agentrelay.com", "registeredAt": "2026-09-30T10:00:00Z",
//!     "workspaceKey": "rk_live_…", "machinePrefix": "desk", "addedBySession": false,
//!     "webhook": {"id", "url", "token", "channelName", "channelID"},
//!     "replyWithFinalAnswer": true, "integrationChannelID": "…", "integrationChannelName": "…",
//!     "integrations": [{"id", "provider", "resource", "workspaceID", "pathGlob", …}],
//!     "alias": {"name", "agentID", "token", "registeredAt"}}],
//!   "tokens": {"codex-api-3f2a": "at_live_…"},
//!   "cloud": {"key", "baseURL", "workspaceID", "accountWorkspaceID", "name", "relayfileWorkspaceID"},
//!   "cloudSession": {"accessToken", "accessTokenExpiresAt", "refreshToken", "refreshTokenExpiresAt", "siteURL"},
//!   "allowSelfRegistration": true, "autoActivate": false, "agentLedDefaultsApplied": true,
//!   "spawnRecentFolders": ["/Users/person/code/relay"],
//!   "pendingCleanups": [{"kind": "agent", "name", "baseURL", "workspaceKey"}],
//!   "testSenders": {"<key ref>": {"name", "token"}},
//!   "replies": [{"agentID", "messageID", "destination": {"thread": {"_0": "m_1"}}, "claimed", …}],
//!   "replyRoutes": [{"agentID", "messageID"}],
//!   "injectedDeliveryIDs": ["del_…"],
//!   "inDoubtDeliveryIDs": ["del_…"]
//! }
//! ```
//!
//! This is the macOS app's format plus `inDoubtDeliveryIDs`; the macOS app
//! still decodes it. Stores written by the Linux app (a top-level
//! `workspaceID`/`workspaceName`/`relayfileWorkspaceID` for the signed-in
//! account, and webhooks, integrations and reply parents keyed by session)
//! and by macOS 2026.09.5 (`workspaceKeySource`) are migrated when read, and
//! written back once in this format.

use crate::relay::delivery::policy::{Delivery, MessageRef};
use crate::relay::links::Endpoint;
use crate::relay::workspace::{Secret, DEFAULT_BASE_URL};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
mod date_fields;
mod integration;
pub use integration::Integration;
mod session_kind;
use date_fields::{null_as_default, optional_timestamp, optional_timestamps, timestamp};
use serde_json::{Map, Value};
pub use session_kind::SessionKind;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::{
    fmt, fs,
    io::{ErrorKind, Write},
};

/// Delivery ids remembered as handled. A redelivered message is already
/// stopped by these; the bound only keeps the file small.
pub const REMEMBERED_DELIVERIES: usize = 1_000;
// Relaycast delivery IDs never use this local, versioned marker namespace.
// Legacy store writers retain the established injectedDeliveryIDs strings.
const REFUSED_DELIVERY_MARKER: &str = "local-refusal:v1:";
const PENDING_REFUSAL_MARKER: &str = "local-pending-refusal:v1:";

/// How many archived agents the store keeps a record of.
pub const ARCHIVED_SESSIONS_KEPT: usize = 50;
/// Sent reply records and reply routes kept per store.
pub const REMEMBERED_REPLIES: usize = 500;

/// One local session a message can be injected into. `id` is the session's
/// own id, never a title, so a message cannot land in whichever session
/// happens to share a name.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct Target {
    pub kind: SessionKind,
    pub id: String,
}

impl Target {
    pub fn new(kind: SessionKind, id: impl Into<String>) -> Target {
        Target {
            kind,
            id: id.into(),
        }
    }

    /// Whether `id` has the exact shape its kind uses: a UUID for Codex and
    /// Claude Code, a tagged `session_…`/`cse_…` id for the Claude app.
    pub fn is_valid(&self) -> bool {
        match self.kind {
            SessionKind::Pi
            | SessionKind::Omp
            | SessionKind::Codex
            | SessionKind::ClaudeTerminal => is_uuid(&self.id),
            SessionKind::ClaudeCloud => is_claude_session_id(&self.id),
            SessionKind::Grok | SessionKind::GrokOpen | SessionKind::MuseOpen => is_uuid(&self.id),
            SessionKind::OpenCode | SessionKind::OpenCodeOpen => {
                self.id.strip_prefix("ses_").is_some_and(|body| {
                    (4..=128).contains(&body.len())
                        && body.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
            }
            SessionKind::Devin => crate::relay::devin::is_session_id(&self.id),
            SessionKind::Copilot | SessionKind::Droid | SessionKind::Antigravity => {
                is_uuid(&self.id)
            }
            SessionKind::CursorCli => crate::relay::cursor_cli::is_session_id(&self.id),
            SessionKind::OpenClaw => crate::relay::openclaw::is_agent_id(&self.id),
            SessionKind::Hermes => crate::relay::hermes::is_profile(&self.id),
        }
    }

    /// `kind:id`.
    pub fn key(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.id)
    }
}

/// A hyphenated UUID, 36 characters, any case.
pub fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// `session_` or `cse_` followed by 8–64 ASCII letters and digits.
pub fn is_claude_session_id(value: &str) -> bool {
    let body = value
        .strip_prefix("session_")
        .or_else(|| value.strip_prefix("cse_"));
    body.is_some_and(|body| {
        (8..=64).contains(&body.len()) && body.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}

/// An inbound webhook that posts into a channel only this agent listens to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Webhook {
    pub id: String,
    pub url: String,
    /// The `wh_live_…` bearer callers send; shown once, when created.
    pub token: Secret,
    #[serde(rename = "channelName")]
    pub channel_name: String,
    #[serde(rename = "channelID")]
    pub channel_id: String,
}

impl Webhook {
    /// The channel a webhook for `agent` posts into: `hook-<agent>`, with a
    /// nonce so a recreated hook never reuses an archived channel, at most
    /// 64 characters.
    pub fn channel_name(agent: &str, nonce: Option<&str>) -> String {
        let base = format!("hook-{agent}");
        match nonce.filter(|nonce| !nonce.is_empty()) {
            None => base.chars().take(64).collect(),
            Some(nonce) => {
                let suffix: String = format!("-{}", nonce.chars().take(16).collect::<String>());
                let room = 64 - suffix.chars().count();
                format!("{}{suffix}", base.chars().take(room).collect::<String>())
            }
        }
    }
}

/// One session made reachable: the Relaycast agent that stands for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    pub name: String,
    #[serde(rename = "agentID")]
    pub agent_id: String,
    pub target: Target,
    #[serde(default, deserialize_with = "null_as_default")]
    pub title: String,
    /// The Relaycast origin the agent was registered with.
    #[serde(rename = "baseURL")]
    pub base_url: String,
    /// ISO-8601, seconds precision.
    #[serde(rename = "registeredAt", deserialize_with = "timestamp")]
    pub registered_at: String,
    /// The key the agent was registered with, so it is removed from that
    /// workspace even after this computer switches to another.
    #[serde(
        rename = "workspaceKey",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_key: Option<Secret>,
    /// The Control origin brokering `workspace_key` when it is node-scoped
    /// (`sh_wk_…`); absent for a workspace key.
    #[serde(
        rename = "controlURL",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub control_url: Option<String>,
    /// Captured at registration, so a later computer rename does not make
    /// copied addresses disagree with Relaycast.
    #[serde(
        rename = "machinePrefix",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub machine_prefix: Option<String>,
    /// The session put itself on the relay through the relay-send socket.
    #[serde(
        rename = "addedBySession",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub added_by_session: Option<bool>,
    /// Made by the bounded auto-activation reconciler, and therefore owned
    /// by its ended-session lifecycle rather than by a manual switch.
    #[serde(
        rename = "autoActivated",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_activated: Option<bool>,
    /// First pass on which this automatic registration was no longer an
    /// eligible live session. ISO-8601, after migration from legacy seconds.
    #[serde(
        rename = "missingSince",
        default,
        deserialize_with = "optional_timestamp",
        skip_serializing_if = "Option::is_none"
    )]
    pub missing_since: Option<String>,
    /// When its provider was first seen to record the session as archived.
    /// An archived session leaves the relay whatever added it, and its name
    /// is released; this marks it until Relaycast confirms the removal.
    #[serde(
        rename = "archivedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub archived_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<Webhook>,
    #[serde(
        rename = "replyWithFinalAnswer",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub reply_with_final_answer: Option<bool>,
    #[serde(
        rename = "integrationChannelID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub integration_channel_id: Option<String>,
    #[serde(
        rename = "integrationChannelName",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub integration_channel_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrations: Option<Vec<Integration>>,
    /// For a `grok-open` session, the exact already-open binding (its
    /// `existing:grok:` reference) this agent was registered against.
    /// Delivery requires that same binding; after its leader is replaced, the
    /// agent is refused until it is registered again.
    #[serde(
        rename = "routeBinding",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub route_binding: Option<String>,
    /// The hosted MCP the session said it has (`agent-relay-sessions`), or
    /// `none`, in its own `POST /register`; `None` when it did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<String>,
    /// For an agent this computer spawned for Agent Relay: the spawn node
    /// it is on and the invocation that made it (`relay::spawn`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<SpawnOrigin>,
    /// The name it was renamed to: see `aliases`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<AgentAlias>,
    /// Names it was renamed from, forwarding for a day: see `aliases`.
    #[serde(rename = "retiredAliases", default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired_aliases: Option<Vec<RetiredAlias>>,
    /// For a Claude Code terminal session: when `/clear` started the
    /// conversation this agent moved to, in milliseconds since the epoch.
    /// A message sent before then was meant for the cleared conversation
    /// and is not delivered into this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared: Option<i64>,
    /// For an agent enrolled through relaygate (a gate-only install): what
    /// it re-registers with. Absent for every agent registered with a
    /// workspace key, so their records are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateEnrolment>,
}

/// How an agent enrolled through relaygate stays enrolled. Its `rg_` token
/// is kept with the other agent tokens, `base_url` is the gate, and there
/// is no workspace key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateEnrolment {
    /// The recovery proof made for this agent when it first enrolled; every
    /// re-registration sends the same one, so relaygate keeps its agent id.
    /// Never logged. None for a launched agent's registration
    /// ([`LaunchGate`]), which is refreshed with its own token instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Secret>,
    /// When the current token stops working (RFC 3339).
    #[serde(rename = "expiresAt")]
    pub expires_at: String,
    /// When it is registered again for a new token: 80% of the way from
    /// issue to `expires_at` (RFC 3339).
    #[serde(rename = "renewAt")]
    pub renew_at: String,
}

/// A recovery proof this computer made for an agent name at one relaygate
/// ([`Store::gate_recoveries`]). Never logged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRecovery {
    /// The gate's origin (the registration's base URL).
    #[serde(rename = "gateURL")]
    pub gate_url: String,
    pub name: String,
    pub recovery: Secret,
}

impl GateEnrolment {
    /// The enrolment for a token issued `now` that expires at `expires_at`.
    pub fn issued(
        recovery: Secret,
        now: chrono::DateTime<chrono::Utc>,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> GateEnrolment {
        GateEnrolment {
            recovery: Some(recovery),
            ..GateEnrolment::launched(now, expires_at)
        }
    }

    /// The enrolment of a launched agent's registration ([`LaunchGate`]):
    /// renewed at 80% of its lifetime, by a refresh with its own token.
    pub fn launched(
        now: chrono::DateTime<chrono::Utc>,
        expires_at: chrono::DateTime<chrono::Utc>,
    ) -> GateEnrolment {
        let lifetime = (expires_at - now).max(chrono::TimeDelta::zero());
        let renew_at = now + lifetime * 4 / 5;
        GateEnrolment {
            recovery: None,
            expires_at: expires_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            renew_at: renew_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }
    }

    /// Whether the token is due for renewal at `now`. An unreadable time is
    /// due, so a damaged record renews instead of expiring silently.
    pub fn due(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        chrono::DateTime::parse_from_rfc3339(&self.renew_at)
            .map(|at| at <= now)
            .unwrap_or(true)
    }

    /// Whether the token has stopped working at `now`. An unreadable time
    /// has, so a damaged record is never trusted past its end.
    pub fn expired(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        chrono::DateTime::parse_from_rfc3339(&self.expires_at)
            .map(|at| at <= now)
            .unwrap_or(true)
    }
}

impl Registration {
    /// The machine half of this agent's address: `<prefix>-<agent id>` for
    /// a session on its own direct node (the agent id keeps it unique beside
    /// another session on the same computer), the node name for an agent on
    /// this computer's spawn node.
    pub fn machine_address(&self, current_prefix: &str) -> String {
        if let Some(spawn) = &self.spawn {
            return spawn.node_name.clone();
        }
        format!(
            "{}-{}",
            self.machine_prefix.as_deref().unwrap_or(current_prefix),
            self.agent_id
        )
    }

    /// `name@<prefix>-<agent id>`.
    pub fn direct_address(&self, current_prefix: &str) -> String {
        format!("{}@{}", self.name, self.machine_address(current_prefix))
    }

    /// The same registration under another agent, as after a rename. The
    /// integration channel belongs to the old agent and is left behind.
    pub fn renamed(&self, name: &str, agent_id: &str) -> Registration {
        Registration {
            name: name.into(),
            agent_id: agent_id.into(),
            alias: None,
            retired_aliases: None,
            ..self.clone()
        }
    }

    pub fn has_integrations(&self) -> bool {
        !self.integrations.as_deref().unwrap_or_default().is_empty()
    }
}

/// The signed-in account's Relaycast workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudWorkspace {
    pub key: Secret,
    #[serde(rename = "baseURL", default, deserialize_with = "null_as_default")]
    pub base_url: String,
    /// The Relaycast workspace id (`rw_…`).
    #[serde(
        rename = "workspaceID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    /// The Agent Relay (Cloud) workspace chosen at sign-in.
    #[serde(
        rename = "accountWorkspaceID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub account_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(
        rename = "relayfileWorkspaceID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub relayfile_workspace_id: Option<String>,
    /// The relaygate origin of a gate-only install: agents enrol there with
    /// the desktop's device token instead of the workspace key. Absent (and
    /// never written) for every other workspace.
    #[serde(
        rename = "relaygateURL",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub gate_url: Option<String>,
}

/// The Agent Relay sign-in session kept for acting later without a browser.
/// Dates stay as the ISO-8601 strings Cloud sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudSession {
    #[serde(rename = "accessToken")]
    pub access_token: Secret,
    #[serde(
        rename = "accessTokenExpiresAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub access_token_expires_at: Option<String>,
    #[serde(
        rename = "refreshToken",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh_token: Option<Secret>,
    #[serde(
        rename = "refreshTokenExpiresAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh_token_expires_at: Option<String>,
    #[serde(rename = "siteURL")]
    pub site_url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CleanupKind {
    Channel,
    Agent,
}

/// An agent whose session was archived, so it left the relay: kept so the
/// person can see where an agent went after its name was released.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedSession {
    pub name: String,
    pub address: String,
    pub target: Target,
    #[serde(default)]
    pub title: String,
    /// ISO-8601, seconds precision.
    #[serde(rename = "archivedAt")]
    pub archived_at: String,
}

/// A Relaycast leftover whose removal failed, retried until it is gone.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PendingCleanup {
    pub kind: CleanupKind,
    pub name: String,
    #[serde(rename = "baseURL")]
    pub base_url: String,
    #[serde(rename = "workspaceKey")]
    pub workspace_key: Secret,
}

/// A Cloud reconciliation that must survive sign-out, a workspace switch,
/// or the daemon stopping. The credential is retained only until Cloud has
/// accepted the empty identity set, then it is revoked when requested and
/// the record is removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopIdentityClear {
    #[serde(rename = "requestID", default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(rename = "workspaceID")]
    pub workspace_id: String,
    #[serde(rename = "sourceID")]
    pub source_id: String,
    pub session: CloudSession,
    #[serde(rename = "revokeAfter")]
    pub revoke_after: bool,
}

impl DesktopIdentityClear {
    pub fn new(
        workspace_id: String,
        source_id: String,
        session: CloudSession,
        revoke_after: bool,
    ) -> DesktopIdentityClear {
        DesktopIdentityClear {
            request_id: Some(random_uuid()),
            workspace_id,
            source_id,
            session,
            revoke_after,
        }
    }

    /// Records written before request IDs existed get one deterministic
    /// identity, so two app processes cannot fork one cleanup during load.
    fn normalized(&self) -> DesktopIdentityClear {
        if self.request_id.as_deref().is_some_and(is_uuid) {
            return self.clone();
        }
        let fields = [
            "desktop-identity-clear-v1",
            &self.workspace_id,
            &self.source_id,
            if self.revoke_after { "1" } else { "0" },
        ];
        let material = fields
            .iter()
            .map(|field| format!("{}:{field}", field.len()))
            .collect::<String>();
        let mut bytes: [u8; 16] = Sha256::digest(material.as_bytes())[..16]
            .try_into()
            .expect("SHA-256 has sixteen prefix bytes");
        // RFC 9562 version 8: an application-defined UUID with the standard
        // variant, carrying this deterministic SHA-256 prefix.
        bytes[6] = (bytes[6] & 0x0f) | 0x80;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let request_id = format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        );
        DesktopIdentityClear {
            request_id: Some(request_id),
            ..self.clone()
        }
    }
}

/// The agent this computer sends test messages as, per workspace key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestSender {
    pub name: String,
    pub token: Secret,
}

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

/// The protected operation that claimed an automatic answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyClaim {
    #[serde(rename = "agentID")]
    pub agent_id: String,
    #[serde(rename = "messageID")]
    pub message_id: String,
    /// The operation's idempotency key, scoped to its actual OP journal actor.
    pub owner: String,
    /// Core actor/lock/outbox namespace, distinct from this reply's owner
    /// when a session sends through an alias. Missing legacy scope is unknown.
    #[serde(
        rename = "journalActorID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub journal_actor_id: Option<String>,
}

/// A frozen automatic answer, reserved before HTTP. No bearer is persisted.
/// `may_have_sent` is settled before POST; uncertain attempts never replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomaticReplyAttempt {
    pub agent_id: String,
    pub message_id: String,
    pub nonce: String,
    pub sender_agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<String>,
    pub base_url: String,
    pub target: Target,
    pub destination: Destination,
    pub text: String,
    pub request_key: String,
    pub may_have_sent: bool,
}

/// Fresh authority comparison for a frozen automatic answer. Missing volatile
/// credentials are unknown, not proof that another invocation replaced it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutomaticAttemptScope {
    Current,
    AliasChanged,
    Replaced,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AutomaticReplyRecovery {
    /// This execution never reached HTTP. Retain the exact frozen attempt.
    RestoreUnsent,
    /// The actual Gate401 proved refusal. Requeue for fresh extraction.
    RequeueRefused,
    /// This local producer finished. Forget its reservation only; never
    /// reopen the claimed answer, extract again or replay its HTTP.
    FinishTerminal,
    /// A permanent requester rejection, scoped to the original row and
    /// effective registration. Never inherited from disk or another handle.
    CancelRequester(Box<AutomaticReplyCancellation>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AutomaticReplyCancellation {
    pub reply: Reply,
    pub registration: Registration,
    /// Captured actual sender/invocation before requester HTTP; volatile only.
    pub sender_identity: (String, Option<String>),
}

/// A local observation, never serialized or inherited by another StoreHandle.
/// After a crash, possible HTTP stays unknown.
#[derive(Clone, Debug)]
pub(crate) struct AutomaticReplyRelease {
    pub attempt: AutomaticReplyAttempt,
    pub visible: bool,
    pub recovery: AutomaticReplyRecovery,
}
#[derive(Clone, Debug, Default)]
pub(crate) struct AutomaticReplyReleases(pub Vec<AutomaticReplyRelease>);
impl PartialEq for AutomaticReplyReleases {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for AutomaticReplyReleases {}

/// What a protected operation's claim of its fixed answer found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetClaim {
    /// No answer was fixed for this operation.
    Nothing,
    /// Claimed now, for this operation.
    Claimed,
    /// Already claimed by this same operation (a retry).
    Owned,
    /// Already claimed by another producer: that answer was given.
    Taken,
    /// The fixed answer or its claim ownership is no longer known (pruned,
    /// omitted by a legacy writer, or no longer writable): the operation
    /// may only learn its original outcome.
    Gone,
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
        if registration
            .integration_channel_id
            .as_deref()
            .filter(|channel| !channel.is_empty())
            .is_some_and(|channel| delivery.channel_id.as_deref() == Some(channel))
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
            .is_some_and(|channel| !channel.is_empty() && self.channel_id.as_ref() == Some(channel))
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

/// Non-routable channel facts for an exact live owner/parent. A channel is
/// classified against current settings on use; recording it grants no send,
/// delivery/read, claim or lifetime permission.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ReplyChannelEvidence {
    #[serde(rename = "agentID")]
    pub agent_id: String,
    #[serde(rename = "messageID")]
    pub message_id: String,
    #[serde(rename = "channelID")]
    pub channel_id: String,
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
    fn dm_channel(&self) -> Option<&str> {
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
                Some("mention") | Some("thread-reply") => ReplyBinding::Thread,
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

/// Everything the core remembers about this computer's agents.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub registrations: Vec<Registration>,
    /// Forward-only, local binding of an immutable Relaycast agent id to the
    /// signed-in person present when this desktop registered it, or, for a
    /// spawned agent, the person its spawn node was claimed for once the
    /// agent's record names them (`spawn::credit`). Older agents have no
    /// entry and remain unknown.
    #[serde(
        rename = "agentOwners",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub agent_owners: BTreeMap<String, crate::relay::cloud_session::AgentOwner>,
    /// Agent tokens by agent name.
    #[serde(default)]
    pub tokens: BTreeMap<String, Secret>,
    /// Missing means true: self-registration is opt-out.
    #[serde(
        rename = "allowSelfRegistration",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub allow_self_registration: Option<bool>,
    /// Missing means true: live-session activation is opt-out.
    #[serde(
        rename = "autoActivate",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_activate: Option<bool>,
    /// Experimental owner-initiated Claude continuation from mobile. Off by default.
    #[serde(
        rename = "mobileClaudeHandoff",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub mobile_claude_handoff: Option<bool>,
    /// Separate opt-in: Claude-only consent never enables another provider.
    #[serde(
        rename = "mobileNativeContinuation",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub mobile_native_continuation: Option<bool>,
    /// Missing means false: relay messages are hidden from agent chats, the
    /// agent reading each one from its hidden history.
    #[serde(
        rename = "showRelayMessages",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub show_relay_messages: Option<bool>,
    /// Missing means true: Agent Relay may start agents here unless the
    /// person turned it off.
    #[serde(rename = "acceptSpawns")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_spawns: Option<bool>,
    /// Missing means true: spawned Codex runs without its sandbox.
    #[serde(rename = "spawnFullAccessCodex")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_full_access_codex: Option<bool>,
    /// Missing means true: spawned Claude skips permission prompts.
    #[serde(rename = "spawnFullAccessClaude")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_full_access_claude: Option<bool>,
    /// Missing means false: only the node's owner may spawn here, not
    /// workspace owners and admins too.
    #[serde(rename = "spawnAllowTeammates")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_allow_teammates: Option<bool>,
    /// The most spawned agents this computer runs at once; missing means
    /// no limit, as does 0. Older untouched settings were absent (default 12);
    /// explicit values, including 12, remain the person's chosen cap.
    #[serde(
        rename = "spawnMaxAgents",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub spawn_max_agents: Option<u32>,
    /// How spawned Codex is paid for (`subscription`, `api`); missing means
    /// not stated. Advertised, never checked.
    #[serde(
        rename = "spawnBillingCodex",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub spawn_billing_codex: Option<String>,
    /// How spawned Claude is paid for, as `spawn_billing_codex`.
    #[serde(
        rename = "spawnBillingClaude",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub spawn_billing_claude: Option<String>,
    /// Owner/name keys of the repositories spawned agents may be asked to
    /// work in, advertised as the node's `repo_keys`; missing means none.
    #[serde(
        rename = "spawnRepositories",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub spawn_repositories: Option<Vec<String>>,
    /// Successfully resolved spawn working folders, newest first. Kept
    /// locally after release; capability publication is separately gated by
    /// `spawnAllowTeammates` and filters folders that no longer exist.
    #[serde(
        rename = "spawnRecentFolders",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub spawn_recent_folders: Vec<String>,
    /// The spawn settings of harnesses other than Codex and Claude, by id
    /// (`spawn`).
    #[serde(rename = "spawnHarnesses")]
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub spawn_harnesses: BTreeMap<String, spawn::HarnessSpawnSettings>,
    /// Durable admission attempts inside the rate-limit window. Attempts,
    /// not just successes, are recorded so Relaycast failures cannot create
    /// a retry storm.
    #[serde(
        rename = "autoActivationEvents",
        default,
        deserialize_with = "optional_timestamps",
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_activation_events: Option<Vec<String>>,
    /// The last thing keeping each session off the relay, by `target.key()`:
    /// a failed registration attempt, or the write pause or rate window that
    /// kept the pass from attempting it at all. Diagnostics only — cleared
    /// when the session registers, kept for sessions that left while
    /// blocked, and bounded at [`AUTO_ACTIVATION_FAILURES_KEPT`]. `None` is
    /// a writer that never journaled; `Some(empty)` is a real clear a
    /// merge must propagate, like `pendingRefusalSettlements`.
    #[serde(
        rename = "autoActivationFailures",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_activation_failures: Option<BTreeMap<String, ActivationFailure>>,
    #[serde(
        rename = "agentLedDefaultsApplied",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_led_defaults_applied: Option<bool>,
    /// The integration settings (`direct_delivery`, `grok_leader`, ...) this
    /// computer has already turned on by default, or the person has set: each
    /// is turned on at most once, so turning one off stays off.
    #[serde(
        rename = "integrationDefaultsApplied",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub integration_defaults_applied: Option<Vec<String>>,
    #[serde(flatten)]
    pub extras: SettingsExtras,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<CloudWorkspace>,
    #[serde(
        rename = "cloudSession",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub cloud_session: Option<CloudSession>,
    /// Stable, non-secret installation id. Cloud reconciles only identity
    /// rows from this desktop, never another computer owned by the person.
    #[serde(
        rename = "desktopSyncSourceID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub desktop_sync_source_id: Option<String>,
    #[serde(
        rename = "desktopIdentityClearsPending",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub desktop_identity_clears_pending: Option<Vec<DesktopIdentityClear>>,
    #[serde(
        rename = "pendingCleanups",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_cleanups: Option<Vec<PendingCleanup>>,
    /// The recovery proof made for each name this computer enrolled at a
    /// relaygate, kept after the agent is removed: relaygate reserves a
    /// deleted name for its owner with the same proof, and a register whose
    /// answer was lost has already bound it. Written before the register is
    /// sent. Absent for every workspace-key install.
    #[serde(
        rename = "gateRecoveries",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub gate_recoveries: Option<Vec<GateRecovery>>,
    /// Rotations whose saved-copy rewrite is still owed, each recorded
    /// before the replacement key's verification so a failed check does not
    /// drop it. A list, not a slot: A→B followed by B→C owes A's copies the
    /// rewrite just as much as B's, so a newer record must never overwrite
    /// an unfinished one.
    #[serde(
        rename = "pendingKeyMigrations",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_key_migrations: Option<Vec<PendingKeyMigration>>,
    /// The single-slot encoding builds before this list wrote; folded into
    /// `pending_key_migrations` on decode and never serialized.
    #[serde(rename = "pendingKeyMigration", default, skip_serializing)]
    pub(crate) pending_key_migration_legacy: Option<PendingKeyMigration>,
    /// Registrations whose `renamed_to` marker Relaycast has not confirmed.
    #[serde(rename = "pendingNameMarkers", default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_name_markers: Option<Vec<String>>,
    /// Agents that left because their session was archived, newest first,
    /// at most [`ARCHIVED_SESSIONS_KEPT`].
    #[serde(
        rename = "archivedSessions",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub archived_sessions: Option<Vec<ArchivedSession>>,
    /// Complete classification identities; the rich recent-agent list stays bounded.
    #[serde(
        rename = "archivedSessionKeys",
        default,
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    pub archived_session_keys: std::sync::Arc<BTreeSet<String>>,
    #[serde(
        rename = "testSenders",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub test_senders: Option<BTreeMap<String, TestSender>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replies: Option<Vec<Reply>>,
    /// Additive, non-routing facts. Legacy omission is not deletion authority;
    /// only retirement of the exact parent ends its retained channel history.
    #[serde(
        rename = "replyChannelEvidence",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub reply_channel_evidence: Option<Vec<ReplyChannelEvidence>>,
    #[serde(
        rename = "replyRoutes",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub reply_routes: Option<Vec<ReplyRoute>>,
    /// Which protected operation (its idempotency key) claimed an automatic
    /// answer: its own retry may claim it again, while a claim by another
    /// producer (the automatic reply itself) means it was already answered.
    #[serde(
        rename = "replyClaims",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub reply_claims: Option<Vec<ReplyClaim>>,
    /// Fresh explicit replies observed before an automatic answer was queued.
    #[serde(
        rename = "preQueueIntents",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub pre_queue_intents: Option<Vec<ReplyClaim>>,
    #[serde(
        rename = "automaticReplyAttempts",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub automatic_reply_attempts: Option<Vec<AutomaticReplyAttempt>>,
    /// Put into a session: never injected again; a redelivery is acked.
    #[serde(rename = "injectedDeliveryIDs", default)]
    pub injected_delivery_ids: Vec<String>,
    /// Possibly put into a session: never injected again, and reported
    /// failed (never acked) on redelivery, since an ack records arrival.
    /// Bounded apart from `injectedDeliveryIDs`, so later traffic cannot
    /// evict one into a resend. Each is in `injectedDeliveryIDs` too: the
    /// macOS app does not keep this list and drops it when it saves.
    #[serde(rename = "inDoubtDeliveryIDs", default)]
    pub in_doubt_delivery_ids: Vec<String>,
    /// Explicitly refused: never offer the delivery to the session again;
    /// redelivery retries only its non-retryable failure settlement.
    #[serde(
        rename = "refusedDeliveryIDs",
        default,
        skip_serializing_if = "Vec::is_empty"
    )]
    pub refused_delivery_ids: Vec<String>,
    /// None is a legacy writer omitting the field; Some(empty) confirms
    /// that all pending refusals settled. Keep credentials until settlement.
    #[serde(
        rename = "pendingRefusalSettlements",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_refusal_settlements: Option<Vec<PendingRefusal>>,
    /// None means an older store writer omitted the journal.
    #[serde(
        rename = "pendingNativeSettlements",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub pending_native_settlements: Option<Vec<PendingNativeSettlement>>,
    /// Append-only host observations. Merge preserves history present in any snapshot.
    /// An offline rewrite that removes this field can erase history; an absent
    /// journal cannot authorize acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress_records: Option<ingress_records::IngressRecords>,
    /// Passive generated ordinary-send provenance, never dispatch authority.
    /// New-Core merges retain immutable events when a snapshot omits them.
    #[serde(
        rename = "ordinaryFallbackHistory",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub ordinary_fallback_history: Option<ordinary_fallbacks::History>,
    /// The organization's workspace policy for this computer's settings,
    /// as the account last gave it, and the defaults it already applied
    /// (`relay::settings_policy`). Kept so a locked setting stays locked
    /// across a restart before the account reads the policy again.
    #[serde(
        rename = "organizationPolicy",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub organization_policy: Option<crate::relay::settings_policy::Stored>,
    /// `auto_join_repositories`: the repositories whose sessions join the
    /// relay by themselves (`relay::repositories`).
    #[serde(
        rename = "autoJoinRepositories",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub auto_join_repositories: Option<Vec<String>>,
    /// The repository (`owner/name`) each agent's registration names, by
    /// Relaycast agent id: its session's, when `auto_join_repositories`
    /// named it at registration.
    #[serde(
        rename = "agentRepositories",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub agent_repositories: BTreeMap<String, String>,
    /// The relaygate registrations of launched agents, by agent name: made
    /// with each launch's one-time credential, kept in memory alone and
    /// never saved.
    #[serde(skip)]
    pub launch_gates: LaunchGates,
    #[serde(skip)]
    pub(crate) automatic_reply_releases: AutomaticReplyReleases,
}

/// A launched agent's relaygate registration ([`Store::launch_gates`]):
/// the `rg_` token its deliveries and sends use, renewed with itself. It
/// lives as long as the launch and never reaches disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchGate {
    /// The launch it was made for (its spawn's invocation): only the
    /// registration of that launch acts with it.
    pub invocation_id: String,
    /// The gate it is registered at.
    pub gate_url: String,
    /// The agent relaygate registered.
    pub agent_id: String,
    /// The `rg_` token. Never logged or saved.
    pub token: Secret,
    /// When it expires and is refreshed; no recovery proof.
    pub gate: GateEnrolment,
}

/// The in-memory [`LaunchGate`]s. Never saved, so never part of what tells
/// one store from another: a change to them alone saves nothing.
#[derive(Clone, Debug, Default)]
pub struct LaunchGates(pub BTreeMap<String, LaunchGate>);

impl PartialEq for LaunchGates {
    fn eq(&self, _: &LaunchGates) -> bool {
        true
    }
}

impl Eq for LaunchGates {}

pub use activation_failures::{ActivationFailure, PublishedJournal, AUTO_ACTIVATION_FAILURES_KEPT};
mod activation_failures;
mod archives;
pub mod ingress_records;
mod merge_helpers;
pub mod ordinary_fallbacks;

/// A workspace-key rotation whose saved-copy rewrite has not landed: the
/// superseded key, the origin it was found at, and the workspace id the
/// replacement must verify to again. Recorded before verification so a
/// failed check or a daemon stop cannot strand the saved copies — a later
/// refresh resolves it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingKeyMigration {
    #[serde(rename = "baseURL")]
    pub base_url: String,
    #[serde(rename = "oldKey")]
    pub old_key: Secret,
    #[serde(rename = "workspaceID")]
    pub workspace_id: String,
}

/// A refused delivery whose non-retryable settlement has not been confirmed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRefusal {
    #[serde(rename = "deliveryID")]
    pub delivery_id: String,
    #[serde(rename = "agentID")]
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A confirmed native handoff committed to the v1 protocol before any HTTP write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingNativeSettlement {
    pub delivery_id: String,
    pub recipient_id: String,
    pub base_url: String,
    pub session_id: String,
    pub message_id: String,
    pub acceptance: Option<crate::relay::sdk_gaps::NativeDeliveryAcceptance>,
    #[serde(default)]
    pub confirmed: bool,
    #[serde(default)]
    pub ready_to_submit: bool,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field(
                "registrations",
                &self
                    .registrations
                    .iter()
                    .map(|r| &r.name)
                    .collect::<Vec<_>>(),
            )
            .field("tokens", &self.tokens.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Creates and persists this installation's reconciliation id once.
    pub fn ensure_desktop_sync_source_id(&mut self) {
        if !self.desktop_sync_source_id.as_deref().is_some_and(is_uuid) {
            self.desktop_sync_source_id = Some(random_uuid());
        }
    }

    /// Queues an empty reconciliation for the currently stored account.
    /// Each account transition gets its own generation so a later sign-in
    /// cannot replace the credential that must clear (and perhaps revoke)
    /// an earlier session.
    pub fn queue_desktop_identity_clear(&mut self, revoke_after: bool) -> bool {
        let (Some(workspace_id), Some(source_id), Some(session)) = (
            self.cloud
                .as_ref()
                .and_then(|cloud| cloud.account_workspace_id.clone()),
            self.desktop_sync_source_id.clone(),
            self.cloud_session.clone(),
        ) else {
            return false;
        };
        let list = self
            .desktop_identity_clears_pending
            .get_or_insert_with(Vec::new);
        list.push(DesktopIdentityClear::new(
            workspace_id,
            source_id,
            session,
            revoke_after,
        ));
        true
    }

    /// Adds `registration`, replacing only the same session's earlier one.
    /// Refused (false) when another session holds the name.
    pub fn add(&mut self, registration: Registration, token: Secret) -> bool {
        if self
            .name_holder(&registration.name, &registration.target)
            .is_some()
        {
            return false;
        }
        let replaced: Vec<String> = self
            .registrations
            .iter()
            .filter(|r| r.target == registration.target)
            .map(|r| r.name.clone())
            .collect();
        let retired: Vec<String> = self
            .registrations
            .iter()
            .filter(|r| r.target == registration.target && r.agent_id != registration.agent_id)
            .map(|r| r.agent_id.clone())
            .collect();
        for id in retired {
            self.agent_owners.remove(&id);
            self.agent_repositories.remove(&id);
            self.retire_refusals(&id);
        }
        for name in &replaced {
            self.tokens.remove(name);
        }
        self.queue_replaced_aliases(&registration);
        self.registrations
            .retain(|r| r.target != registration.target);
        self.forget_activation_blocker(&registration.target.key());
        if let Some(folder) = registration
            .spawn
            .as_ref()
            .and_then(|spawn| spawn.worker_cwd.as_deref())
        {
            self.remember_spawn_folder(folder);
        }
        self.tokens.insert(registration.name.clone(), token);
        self.registrations.push(registration);
        true
    }

    /// Replaces a registration in place, by name.
    pub fn update(&mut self, registration: Registration) {
        if let Some(existing) = self
            .registrations
            .iter_mut()
            .find(|r| r.name == registration.name)
        {
            *existing = registration;
        }
    }

    pub fn remove(&mut self, name: &str) {
        let retired: Vec<String> = self
            .registrations
            .iter()
            .filter(|r| r.name == name)
            .flat_map(Registration::agent_ids)
            .collect();
        for id in retired {
            self.agent_owners.remove(&id);
            self.agent_repositories.remove(&id);
            self.retire_refusals(&id);
        }
        // A gate agent's name stays reserved at relaygate for its recovery
        // proof, which outlives the registration.
        let kept: Vec<(String, Secret)> = self
            .registrations
            .iter()
            .filter(|r| r.name == name)
            .filter_map(|r| Some((r.base_url.clone(), r.gate.as_ref()?.recovery.clone()?)))
            .collect();
        for (gate_url, recovery) in kept {
            self.keep_gate_recovery(&gate_url, name, recovery);
        }
        self.registrations.retain(|r| r.name != name);
        self.tokens.remove(name);
    }

    pub(crate) fn retire_refusals(&mut self, agent_id: &str) {
        if let Some(pending) = &mut self.pending_refusal_settlements {
            pending.retain(|p| p.agent_id != agent_id);
        }
        self.trim_injected_history();
    }

    /// A concurrent save cannot recreate settlements for a removed agent.
    /// Keep handled history, but retire work whose credentials were removed.
    fn retire_unregistered_refusals(&mut self, sources: &[&Store]) {
        let known: HashSet<String> = sources.iter().flat_map(|s| s.agent_ids()).collect();
        let kept: HashSet<String> = self.agent_ids().collect();
        if let Some(pending) = &mut self.pending_refusal_settlements {
            pending.retain(|p| !known.contains(&p.agent_id) || kept.contains(&p.agent_id));
        }
        // Every merge branch, including clone shortcuts, must remove
        // compatibility metadata for work whose credential was retired.
        self.trim_injected_history();
    }

    pub fn was_injected(&self, delivery_id: &str) -> bool {
        self.injected_delivery_ids
            .iter()
            .any(|id| id == delivery_id)
    }

    pub fn was_in_doubt(&self, delivery_id: &str) -> bool {
        self.in_doubt_delivery_ids
            .iter()
            .any(|id| id == delivery_id)
    }

    pub fn was_refused(&self, delivery_id: &str) -> bool {
        self.refused_delivery_ids.iter().any(|id| id == delivery_id)
            || self
                .injected_delivery_ids
                .iter()
                .any(|id| id.strip_prefix(REFUSED_DELIVERY_MARKER) == Some(delivery_id))
            || self
                .pending_refusal_settlements
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|pending| pending.delivery_id == delivery_id)
    }

    /// A terminal local outcome: never offer it to the session again.
    pub fn was_handled(&self, delivery_id: &str) -> bool {
        self.was_injected(delivery_id)
            || self.was_in_doubt(delivery_id)
            || self.was_refused(delivery_id)
    }

    /// Persist the exact attempt and the no-reinjection marker together.
    pub fn record_native_settlement(&mut self, attempt: PendingNativeSettlement) -> bool {
        let pending = self.pending_native_settlements.get_or_insert_with(Vec::new);
        if let Some(existing) = pending.iter_mut().find(|existing| {
            existing.delivery_id == attempt.delivery_id
                && existing.recipient_id == attempt.recipient_id
                && existing.base_url == attempt.base_url
        }) {
            if existing.session_id != attempt.session_id
                || existing.message_id != attempt.message_id
            {
                return false;
            }
            if existing.ready_to_submit && attempt.acceptance.is_none() {
                existing.ready_to_submit = false;
                return true;
            }
            if existing.acceptance.is_none() && attempt.acceptance.is_some() {
                existing.acceptance = attempt.acceptance;
                self.record_injected(&attempt.delivery_id);
                return true;
            }
            return existing == &attempt;
        }
        let delivery_id = attempt.delivery_id.clone();
        let accepted = attempt.acceptance.is_some();
        pending.push(attempt);
        if accepted {
            self.record_injected(&delivery_id);
        }
        true
    }

    pub fn record_injected(&mut self, delivery_id: &str) {
        if !self
            .injected_delivery_ids
            .iter()
            .any(|id| id == delivery_id)
        {
            self.injected_delivery_ids.push(delivery_id.into());
        }
        self.trim_injected_history();
    }

    pub fn record_in_doubt(&mut self, delivery_id: &str) {
        self.record_injected(delivery_id);
        remember(&mut self.in_doubt_delivery_ids, delivery_id);
    }

    pub fn record_refused(&mut self, delivery_id: &str) {
        remember(&mut self.refused_delivery_ids, delivery_id);
        // A plain ID protects older injectors; a versioned local marker in
        // the same established field keeps restart settlement fail-only.
        self.record_in_doubt(delivery_id);
    }

    /// Independent windows: 1,000 ordinary injections and 1,000 refusals
    /// (two compatibility entries each), plus every unsettled refusal.
    fn trim_injected_history(&mut self) {
        if self.refused_delivery_ids.is_empty()
            && self
                .pending_refusal_settlements
                .as_deref()
                .unwrap_or_default()
                .is_empty()
            && !self.injected_delivery_ids.iter().any(|id| {
                id.starts_with(REFUSED_DELIVERY_MARKER) || id.starts_with(PENDING_REFUSAL_MARKER)
            })
        {
            if self.injected_delivery_ids.len() > REMEMBERED_DELIVERIES {
                self.injected_delivery_ids
                    .drain(..self.injected_delivery_ids.len() - REMEMBERED_DELIVERIES);
            }
            return;
        }
        let own: HashSet<&str> = self
            .refused_delivery_ids
            .iter()
            .map(String::as_str)
            .collect();
        let pending: HashSet<&str> = self
            .pending_refusal_settlements
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|p| p.delivery_id.as_str())
            .collect();
        let mut seen = HashSet::new();
        let mut legacy: Vec<String> = self
            .injected_delivery_ids
            .iter()
            .filter_map(|id| id.strip_prefix(REFUSED_DELIVERY_MARKER))
            .filter(|id| {
                !own.contains(id) && !pending.contains(id) && seen.insert((*id).to_owned())
            })
            .map(str::to_owned)
            .collect();
        let legacy_capacity = REMEMBERED_DELIVERIES.saturating_sub(self.refused_delivery_ids.len());
        if legacy.len() > legacy_capacity {
            legacy.drain(..legacy.len() - legacy_capacity);
        }
        let mut refusals = legacy;
        refusals.extend(self.refused_delivery_ids.iter().cloned());
        let mut seen: HashSet<String> = refusals.iter().cloned().collect();
        for pending in self
            .pending_refusal_settlements
            .as_deref()
            .unwrap_or_default()
        {
            if seen.insert(pending.delivery_id.clone()) {
                refusals.push(pending.delivery_id.clone());
            }
        }
        let mut ordinary: Vec<String> = self
            .injected_delivery_ids
            .iter()
            .filter(|id| {
                !id.starts_with(REFUSED_DELIVERY_MARKER)
                    && !id.starts_with(PENDING_REFUSAL_MARKER)
                    && !seen.contains(*id)
            })
            .cloned()
            .collect();
        if ordinary.len() > REMEMBERED_DELIVERIES {
            ordinary.drain(..ordinary.len() - REMEMBERED_DELIVERIES);
        }
        for id in refusals {
            ordinary.push(id.clone());
            ordinary.push(format!("{REFUSED_DELIVERY_MARKER}{id}"));
        }
        for pending in self
            .pending_refusal_settlements
            .as_deref()
            .unwrap_or_default()
        {
            ordinary.push(format!(
                "{PENDING_REFUSAL_MARKER}{}",
                serde_json::to_string(pending).expect("refusal IDs serialize")
            ));
        }
        self.injected_delivery_ids = ordinary;
    }

    /// Rehydrate only when an older writer omitted the new journal.
    /// Explicit Some(empty) remains authoritative after confirmed settlement.
    fn restore_pending_refusals(&mut self) {
        if self.pending_refusal_settlements.is_some() {
            return;
        }
        let mut seen = HashSet::new();
        let pending: Vec<PendingRefusal> = self
            .injected_delivery_ids
            .iter()
            .filter_map(|id| id.strip_prefix(PENDING_REFUSAL_MARKER))
            .filter_map(|id| serde_json::from_str::<PendingRefusal>(id).ok())
            .filter(|p| seen.insert(p.delivery_id.clone()))
            .collect();
        if !pending.is_empty() {
            self.pending_refusal_settlements = Some(pending);
        }
    }

    pub fn has_pending_refusal(&self, agent_id: &str) -> bool {
        self.pending_refusal_settlements
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|pending| pending.agent_id == agent_id)
    }

    pub fn queue_refusal(&mut self, delivery_id: &str, agent_id: &str) {
        self.queue_refusal_with_reason(delivery_id, agent_id, None);
    }

    pub fn queue_refusal_with_reason(
        &mut self,
        delivery_id: &str,
        agent_id: &str,
        reason: Option<&str>,
    ) {
        self.record_refused(delivery_id);
        let list = self
            .pending_refusal_settlements
            .get_or_insert_with(Vec::new);
        if !list
            .iter()
            .any(|pending| pending.delivery_id == delivery_id)
        {
            list.push(PendingRefusal {
                delivery_id: delivery_id.into(),
                agent_id: agent_id.into(),
                reason: reason.map(str::to_owned),
            });
        }
        self.trim_injected_history();
    }

    pub fn settle_refusal(&mut self, delivery_id: &str) {
        self.pending_refusal_settlements
            .get_or_insert_with(Vec::new)
            .retain(|pending| pending.delivery_id != delivery_id);
        self.trim_injected_history();
    }

    /// The recovery proof kept for `name` at the gate `gate_url`.
    pub fn gate_recovery(&self, gate_url: &str, name: &str) -> Option<Secret> {
        self.gate_recoveries
            .iter()
            .flatten()
            .find(|kept| kept.gate_url == gate_url && kept.name == name)
            .map(|kept| kept.recovery.clone())
    }

    /// Keeps `recovery` for `name` at `gate_url` unless one is kept already,
    /// and returns the one kept: a proof relaygate may hold is never
    /// replaced.
    pub fn keep_gate_recovery(&mut self, gate_url: &str, name: &str, recovery: Secret) -> Secret {
        if let Some(kept) = self.gate_recovery(gate_url, name) {
            return kept;
        }
        self.gate_recoveries
            .get_or_insert_with(Vec::new)
            .push(GateRecovery {
                gate_url: gate_url.to_owned(),
                name: name.to_owned(),
                recovery: recovery.clone(),
            });
        recovery
    }

    /// Records a cleanup to retry, once.
    pub fn add_pending_cleanup(&mut self, cleanup: PendingCleanup) {
        let list = self.pending_cleanups.get_or_insert_with(Vec::new);
        if !list.contains(&cleanup) {
            list.push(cleanup);
        }
    }

    /// Remembers a displaced workspace key until a verified replacement's
    /// saved copies are rewritten. Records accumulate: A→B followed by B→C
    /// owes A's saved copies the rewrite as well as B's, so a record upserts
    /// into the list by its (origin, displaced key) identity rather than
    /// replacing it.
    pub fn record_pending_key_migration(&mut self, migration: PendingKeyMigration) {
        let list = self.pending_key_migrations.get_or_insert_with(Vec::new);
        if !list
            .iter()
            .any(|owed| owed.base_url == migration.base_url && owed.old_key == migration.old_key)
        {
            list.push(migration);
        }
    }

    /// The recorded rotations in `settled` are done — applied, or no longer
    /// owed — so their records drop. Anything not listed stays owed.
    pub fn clear_pending_key_migrations(&mut self, settled: &[PendingKeyMigration]) {
        let Some(list) = self.pending_key_migrations.as_mut() else {
            return;
        };
        list.retain(|owed| {
            !settled
                .iter()
                .any(|done| done.base_url == owed.base_url && done.old_key == owed.old_key)
        });
        if list.is_empty() {
            self.pending_key_migrations = None;
        }
    }

    /// Rewrites every saved copy of `old` at `base_url` to `new`: the keys
    /// registrations registered with, and the keys pending cleanups still
    /// owe Relaycast. Run when discovery produced a replacement key that
    /// verified to the SAME workspace — a rotation. The superseded key stops
    /// authenticating once its grace lapses, so copies left behind would
    /// strand the agents and the pending removals. Keys that differ from
    /// `old` belong to another workspace sharing the origin and are left
    /// alone.
    /// `control_url` is the new key's Control origin: set for a node-scoped
    /// key (a workspace key rotated to an `sh_wk_` one on the same
    /// workspace, or back), so each registration's brokered calls follow
    /// the key. A rotation, not a new workspace: nothing is enrolled again.
    pub fn rotate_workspace_key(
        &mut self,
        base_url: &str,
        old: &Secret,
        new: &Secret,
        control_url: Option<&str>,
    ) -> usize {
        let mut migrated = 0;
        for registration in self.registrations.iter_mut() {
            if registration.base_url == base_url && registration.workspace_key.as_ref() == Some(old)
            {
                registration.workspace_key = Some(new.clone());
                registration.control_url = control_url.map(str::to_owned);
                migrated += 1;
            }
        }
        if let Some(cleanups) = self.pending_cleanups.as_mut() {
            for cleanup in cleanups.iter_mut() {
                if cleanup.base_url == base_url && &cleanup.workspace_key == old {
                    cleanup.workspace_key = new.clone();
                    migrated += 1;
                }
            }
        }
        migrated
    }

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

    /// Parent selected for answer arbitration: an explicit reply selects
    /// itself, even after its answer was claimed; a plain DM selects the
    /// latest matching answer opportunity. Known channel work does not
    /// reserve an unrelated private DM to the same sender. Unknown routes
    /// remain conservative; a dmch prefix is only a candidate, never proof
    /// of a private conversation (the network check still decides).
    pub(crate) fn socket_reply_parent(
        &self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> Option<String> {
        if let Some(parent) = reply_to {
            return Some(parent.into());
        }
        let nonprivate = self.nonprivate_reply_parents(agent_id);
        self.replies
            .iter()
            .flatten()
            .rfind(|r| {
                if r.agent_id != agent_id {
                    return false;
                }
                let matched = match endpoint {
                    Endpoint::Name(name) => r.sender_name.as_deref() == Some(name.as_str()),
                    Endpoint::Address(address) => {
                        r.sender_address.as_deref() == Some(address.as_str())
                    }
                };
                if !matched {
                    return false;
                }
                !nonprivate.contains(r.message_id.as_str())
            })
            .map(|r| r.message_id.clone())
    }

    /// Positive channel evidence must be checked in the deciding Store,
    /// including when a plain-DM operation froze its parent earlier.
    fn nonprivate_reply_parents<'a>(&'a self, agent_id: &str) -> HashSet<&'a str> {
        let rows = self
            .replies
            .iter()
            .flatten()
            .filter(|row| {
                row.agent_id == agent_id
                    && row
                        .channel_id
                        .as_deref()
                        .is_some_and(|channel| !channel.starts_with("dmch_"))
            })
            .map(|row| row.message_id.as_str());
        let facts = self
            .reply_channel_evidence
            .iter()
            .flatten()
            .filter(|fact| fact.agent_id == agent_id && !fact.channel_id.starts_with("dmch_"))
            .map(|fact| fact.message_id.as_str());
        let routes = self
            .reply_routes
            .iter()
            .flatten()
            .filter(|route| {
                route.agent_id == agent_id
                    && (route
                        .channel_id
                        .as_deref()
                        .is_some_and(|channel| !channel.starts_with("dmch_"))
                        || matches!(
                            route.kind.as_deref(),
                            Some("channel" | "mention" | "message")
                        ))
            })
            .map(|route| route.message_id.as_str());
        rows.chain(facts).chain(routes).collect()
    }

    fn reply_has_nonprivate_channel_evidence(&self, agent_id: &str, message_id: &str) -> bool {
        self.nonprivate_reply_parents(agent_id).contains(message_id)
    }

    /// A retained attempt still owns its answer, including an uncertain
    /// attempt or one awaiting this process's definite-refusal cleanup.
    pub(crate) fn socket_reply_reserved(
        &self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> bool {
        let parent = self.socket_reply_parent(agent_id, endpoint, reply_to);
        self.automatic_reply_reserved_for_parent(agent_id, parent.as_deref())
    }

    pub(crate) fn automatic_reply_reserved_for_parent(
        &self,
        agent_id: &str,
        parent: Option<&str>,
    ) -> bool {
        self.automatic_reply_attempts
            .iter()
            .flatten()
            .any(|attempt| {
                attempt.agent_id == agent_id && Some(attempt.message_id.as_str()) == parent
            })
            || self.automatic_reply_releases.0.iter().any(|release| {
                // Every unresolved local release retains its exact answer.
                // Clearing an attempt row is not evidence that its release
                // completed, including terminal/refusal/cancellation cleanup.
                release.attempt.agent_id == agent_id
                    && Some(release.attempt.message_id.as_str()) == parent
            })
    }

    /// The automatic answer this socket send would claim now: for a reply,
    /// its parent while unclaimed or still to be queued under an automatic
    /// policy; for a plain DM, the latest matching answer if still unclaimed.
    /// A protected operation freezes this target (or None) at its first
    /// attempt, so a retry never claims a newer opportunity.
    pub fn socket_reply_target(
        &self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> Option<String> {
        if let Some(parent) = reply_to {
            let eligible = match self
                .replies
                .iter()
                .flatten()
                .rfind(|r| r.agent_id == agent_id && r.message_id == parent)
            {
                Some(reply) => reply.claimed != Some(true),
                None => self.registrations.iter().any(|registration| {
                    registration.agent_id == agent_id && registration.answers_requester_finally()
                }),
            };
            return eligible.then(|| parent.to_string());
        }
        let parent = self.socket_reply_parent(agent_id, endpoint, None)?;
        self.replies
            .iter()
            .flatten()
            .find(|r| r.agent_id == agent_id && r.message_id == parent)
            .filter(|r| r.claimed != Some(true))
            .map(|r| r.message_id.clone())
    }

    /// Claims exactly `target` (`socket_reply_target` at the operation's
    /// first attempt; None: no answer was eligible then, and none is
    /// claimed) for the protected operation `owner` (its idempotency key).
    /// A reply claims its parent as `claim_socket_reply` does. The same
    /// operation's retry finds its own claim (`Owned`); an answer another
    /// producer claimed (the automatic reply) is `Taken`; a fixed answer no
    /// longer remembered is `Gone` (never permission to send).
    pub fn claim_socket_reply_target(
        &mut self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
        target: Option<&str>,
        owner: &str,
        pre_queue: bool,
        journal_actor: &str,
    ) -> TargetClaim {
        let Some(target) = target else {
            return TargetClaim::Nothing;
        };
        if reply_to.is_some_and(|parent| parent != target) {
            return TargetClaim::Gone;
        }
        // One owner per answer: this operation's own claim lets its retry
        // send; any other owner (or more than one) means it was given.
        let owners: Vec<&ReplyClaim> = self
            .reply_claims
            .iter()
            .flatten()
            .filter(|c| c.agent_id == agent_id && c.message_id == target)
            .collect();
        if owners.iter().any(|claim| {
            claim.owner != owner
                || claim
                    .journal_actor_id
                    .as_deref()
                    .is_some_and(|actor| actor != journal_actor)
        }) {
            return TargetClaim::Taken;
        }
        if owners.iter().any(|claim| claim.journal_actor_id.is_none()) {
            return TargetClaim::Gone;
        }
        let row = self
            .replies
            .iter()
            .flatten()
            .find(|r| r.agent_id == agent_id && r.message_id == target)
            .map(|r| r.claimed == Some(true));
        // A saved ownership claim is not permission for another private
        // POST after channel evidence changes. Journal callback refusal
        // keeps original-outcome recovery; cached receipts bypass this gate.
        if reply_to.is_none() && self.reply_has_nonprivate_channel_evidence(agent_id, target) {
            return TargetClaim::Gone;
        }
        if !owners.is_empty() {
            return if row.is_some() {
                TargetClaim::Owned
            } else {
                TargetClaim::Gone
            };
        }
        let claimed = match (row, reply_to) {
            // A legacy writer may retain the claimed bit while omitting its
            // owner. That bit cannot prove this operation never sent: only
            // its original outcome can settle the uncertainty.
            (Some(true), _) => return TargetClaim::Gone,
            (Some(false), None) => {
                for reply in self.replies.iter_mut().flatten() {
                    if reply.agent_id == agent_id && reply.message_id == target {
                        reply.claimed = Some(true);
                    }
                }
                true
            }
            // A reply's answer, queued or still to be written.
            (None, Some(_))
                if !pre_queue
                    || !self.has_pre_queue_intent(agent_id, target, owner, journal_actor) =>
            {
                return TargetClaim::Gone;
            }
            (_, Some(_)) => self.claim_socket_reply(agent_id, endpoint, reply_to),
            (None, None) => false,
        };
        if !claimed {
            return TargetClaim::Gone;
        }
        self.reply_claims
            .get_or_insert_with(Vec::new)
            .push(ReplyClaim {
                agent_id: agent_id.into(),
                message_id: target.into(),
                owner: owner.into(),
                journal_actor_id: Some(journal_actor.into()),
            });
        TargetClaim::Claimed
    }

    /// Marks an eligible automatic answer that is already queued.
    /// False when there is no queued answer to claim for this send.
    fn claim_queued_socket_reply(
        &mut self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> bool {
        let Some(parent) = self.socket_reply_parent(agent_id, endpoint, reply_to) else {
            return false;
        };
        let Some(replies) = self.replies.as_mut() else {
            return false;
        };
        let index = replies
            .iter()
            .rposition(|r| r.agent_id == agent_id && r.message_id == parent);
        match index {
            Some(index) if replies[index].claimed != Some(true) => {
                replies[index].claimed = Some(true);
                true
            }
            _ => false,
        }
    }

    /// Legacy explicit owner-identifier migration. Current alias-based
    /// renames keep the canonical reply owner and do not call this helper.
    /// Frozen automatic attempts are not migrated by this legacy helper.
    /// Drain or explicitly settle them under their producer guards BEFORE
    /// changing any affected owner ID; `update_current` alone is insufficient.
    /// Rewriting a frozen sender/key/body is not a supported migration.
    /// Run inside `StoreHandle::update_current`, which merges the latest
    /// claims BEFORE moving rows/owners. Applying it to a stale snapshot
    /// and saving later is not a supported migration: a generic keyed
    /// merge cannot infer the semantics of an owner-identifier change.
    pub fn rekey_replies(&mut self, from: &str, to: &str) {
        for fact in self.reply_channel_evidence.iter_mut().flatten() {
            if fact.agent_id == from {
                fact.agent_id = to.into();
            }
        }
        for reply in self.replies.iter_mut().flatten() {
            if reply.agent_id == from {
                reply.agent_id = to.into();
            }
        }
        for claim in self.reply_claims.iter_mut().flatten() {
            if claim.agent_id == from {
                claim.agent_id = to.into();
            }
        }
        for route in self.reply_routes.iter_mut().flatten() {
            if route.agent_id == from {
                route.agent_id = to.into();
            }
        }
        for intent in self.pre_queue_intents.iter_mut().flatten() {
            if intent.agent_id == from {
                intent.agent_id = to.into();
            }
        }
    }

    // Missing or conflicting evidence cannot distinguish an unwritten
    // answer from a forgotten winner. This also covers older journals.
    fn has_pre_queue_intent(
        &self,
        agent: &str,
        parent: &str,
        owner: &str,
        journal_actor: &str,
    ) -> bool {
        if !self
            .reply_routes
            .iter()
            .flatten()
            .any(|route| route.agent_id == agent && route.message_id == parent)
        {
            return false;
        }
        let mut intents = self
            .pre_queue_intents
            .iter()
            .flatten()
            .filter(|intent| intent.agent_id == agent && intent.message_id == parent);
        intents.next().is_some_and(|intent| {
            intent.owner == owner && intent.journal_actor_id.as_deref() == Some(journal_actor)
        }) && intents.next().is_none()
    }

    fn retire_pre_queue_intents(&mut self) {
        // Retire eligibility while winner evidence still exists, before pruning it.
        if let Some(mut intents) = self.pre_queue_intents.take() {
            intents.retain(|intent| {
                self.reply_routes.iter().flatten().any(|route| {
                    route.agent_id == intent.agent_id && route.message_id == intent.message_id
                }) && !self.replies.iter().flatten().any(|row| {
                    row.agent_id == intent.agent_id && row.message_id == intent.message_id
                })
            });
            self.pre_queue_intents = (!intents.is_empty()).then_some(intents);
        }
    }

    /// Historical channel facts only classify an exact live parent's current
    /// integration veto. They never select a route or create work.
    pub(crate) fn reply_parent_targets_integration(
        &self,
        owner: &Registration,
        parent: &str,
    ) -> bool {
        let Some(channel) = owner.integration_channel_id.as_deref() else {
            return false;
        };
        if channel.is_empty() {
            return false;
        }
        self.replies.iter().flatten().any(|r| {
            r.agent_id == owner.agent_id
                && r.message_id == parent
                && r.channel_id.as_deref() == Some(channel)
        }) || self.reply_channel_evidence.iter().flatten().any(|e| {
            e.agent_id == owner.agent_id && e.message_id == parent && e.channel_id == channel
        })
    }

    pub(crate) fn automatic_attempt_scope(
        &self,
        attempt: &AutomaticReplyAttempt,
    ) -> AutomaticAttemptScope {
        let Some(owner) = self
            .registrations
            .iter()
            .find(|r| r.agent_id == attempt.agent_id)
        else {
            return AutomaticAttemptScope::Replaced;
        };
        if owner.target != attempt.target
            || owner.spawn.as_ref().map(|s| &s.invocation_id) != attempt.invocation_id.as_ref()
        {
            return AutomaticAttemptScope::Replaced;
        }
        let targets_integration = self.reply_parent_targets_integration(owner, &attempt.message_id);
        self.automatic_attempt_scope_with_integration(attempt, targets_integration)
    }

    fn automatic_attempt_scope_with_integration(
        &self,
        attempt: &AutomaticReplyAttempt,
        targets_integration: bool,
    ) -> AutomaticAttemptScope {
        use AutomaticAttemptScope::*;
        let Some(owner) = self
            .registrations
            .iter()
            .find(|r| r.agent_id == attempt.agent_id)
        else {
            return Replaced;
        };
        if owner.target != attempt.target
            || owner.spawn.as_ref().map(|s| &s.invocation_id) != attempt.invocation_id.as_ref()
        {
            return Replaced;
        }
        if targets_integration {
            return Replaced;
        }
        let Some((effective, _)) = self.credential_named(&owner.name) else {
            return Unknown;
        };
        if effective.base_url != attempt.base_url {
            return Replaced;
        }
        let sender = effective
            .alias
            .as_ref()
            .map(|a| a.agent_id.as_str())
            .or_else(|| self.launch_gate_of(owner).map(|g| g.agent_id.as_str()))
            .unwrap_or(&effective.agent_id);
        if sender == attempt.sender_agent_id {
            return Current;
        }
        // A rename explicitly stays within this canonical session. A changed
        // launched actor without alias evidence is replacement, not requeue.
        if owner.alias.is_some()
            || owner
                .retired()
                .any(|a| a.agent_id == attempt.sender_agent_id)
        {
            AliasChanged
        } else {
            Replaced
        }
    }

    pub fn owes_automatic_reply(&self, agent_id: &str) -> bool {
        let Some(owner) = self
            .registrations
            .iter()
            .find(|r| r.agent_id == agent_id && r.final_answers_on())
        else {
            return false;
        };
        // Any integration row for a parent excludes its automatic attempt,
        // including duplicate parent rows; another owner's rows do not.
        let integration_parents: HashSet<&str> = self
            .replies
            .iter()
            .flatten()
            .filter(|row| row.agent_id == agent_id && row.targets_integration(owner))
            .map(|row| row.message_id.as_str())
            .chain(
                self.reply_channel_evidence
                    .iter()
                    .flatten()
                    .filter(|e| {
                        e.agent_id == agent_id
                            && owner
                                .integration_channel_id
                                .as_deref()
                                .filter(|channel| !channel.is_empty())
                                == Some(e.channel_id.as_str())
                    })
                    .map(|e| e.message_id.as_str()),
            )
            .collect();
        // Retained claims include legacy owners as well as protected owners.
        // Index this owner's parents once instead of rescanning for every row.
        let claimed_parents: HashSet<&str> = self
            .reply_claims
            .iter()
            .flatten()
            .filter(|claim| claim.agent_id == agent_id)
            .map(|claim| claim.message_id.as_str())
            .collect();
        // One scan per owed decision, then exact owner/parent candidates only.
        let mut attempts: std::collections::HashMap<&str, Vec<&AutomaticReplyAttempt>> =
            std::collections::HashMap::new();
        for attempt in self.automatic_reply_attempts.iter().flatten() {
            if attempt.agent_id == agent_id {
                attempts
                    .entry(attempt.message_id.as_str())
                    .or_default()
                    .push(attempt);
            }
        }
        self.replies.iter().flatten().any(|reply| {
            if reply.agent_id != agent_id {
                return false;
            }
            // Retained ownership vetoes the automatic producer even when a
            // mixed writer omitted the redundant claimed bit on its row.
            if claimed_parents.contains(reply.message_id.as_str()) {
                return false;
            }
            if integration_parents.contains(reply.message_id.as_str()) {
                return false;
            }
            let Some(candidates) = attempts.get(reply.message_id.as_str()) else {
                return reply.claimed != Some(true);
            };
            // Ambiguity is retained for arbitration, never resumable owed work.
            if candidates.len() != 1 {
                return false;
            }
            candidates.iter().any(|&attempt| {
                attempt.destination == reply.destination
                    && !self.automatic_reply_releases.0.iter().any(|r| {
                        r.attempt == *attempt
                            && match &r.recovery {
                                AutomaticReplyRecovery::FinishTerminal => true,
                                AutomaticReplyRecovery::CancelRequester(expected) => {
                                    if reply != &expected.reply {
                                        false
                                    } else if let Some((mut effective, _)) =
                                        self.credential_named(&owner.name)
                                    {
                                        let sender = effective
                                            .alias
                                            .as_ref()
                                            .map(|alias| alias.agent_id.clone())
                                            .or_else(|| {
                                                self.launch_gate_of(owner)
                                                    .map(|gate| gate.agent_id.clone())
                                            })
                                            .unwrap_or_else(|| effective.agent_id.clone());
                                        let invocation = owner
                                            .spawn
                                            .as_ref()
                                            .map(|spawn| spawn.invocation_id.clone());
                                        // Match cancellation's existing settlement CAS: only
                                        // reply policy is irrelevant to known-unsent cleanup.
                                        effective.reply_with_final_answer =
                                            expected.registration.reply_with_final_answer;
                                        effective == expected.registration
                                            && (sender, invocation) == expected.sender_identity
                                    } else {
                                        // Missing volatile credentials do not prove the
                                        // requester rejection belongs to a new sender.
                                        true
                                    }
                                }
                                _ => false,
                            }
                    })
                    && (!attempt.may_have_sent
                        || self.automatic_reply_releases.0.iter().any(|r| {
                            r.attempt == *attempt
                                && matches!(
                                    r.recovery,
                                    AutomaticReplyRecovery::RestoreUnsent
                                        | AutomaticReplyRecovery::RequeueRefused
                                )
                        }))
                    && !matches!(
                        self.automatic_attempt_scope_with_integration(
                            attempt,
                            integration_parents.contains(attempt.message_id.as_str()),
                        ),
                        AutomaticAttemptScope::Replaced
                    )
            })
        })
    }

    /// Drops unclaimed work whose agent is gone or has answers off, and
    /// bounds ownerless completed history. Durable unfinished attempts and
    /// protected answer owners remain retained; retention alone never grants
    /// replay, terminal authority or an extended launch lifetime.
    pub fn prune_replies(&mut self) {
        self.retire_pre_queue_intents();
        // A retained attempt is unfinished, including possible HTTP. Another
        // handle cannot know this process's definite401 cleanup fact, and the
        // true marker is also the durable witness before the first POST.
        // Only actual finish/safe retirement removes this exemption.
        let protected: HashSet<_> = self
            .reply_claims
            .iter()
            .flatten()
            .map(|claim| (claim.agent_id.clone(), claim.message_id.clone()))
            .collect();
        let unfinished: HashSet<_> = self
            .automatic_reply_attempts
            .iter()
            .flatten()
            .map(|attempt| (attempt.agent_id.clone(), attempt.message_id.clone()))
            // A protected owner has no Store terminal attestation. Retain it
            // until explicit answer-row retirement, never infer completion from
            // an absent journal, another handle or a volatile observation.
            .chain(protected.iter().cloned())
            .collect();
        self.remember_reply_channel_evidence(&[]);
        // Preserve channel facts first, then classify lifecycle/cap only from
        // the primary row. A secondary claimed bit is not completion evidence.
        self.collapse_duplicate_reply_rows();
        if let Some(mut list) = self.replies.take() {
            let replying: HashSet<&str> = self
                .registrations
                .iter()
                .filter(|r| r.final_answers_on())
                .map(|r| r.agent_id.as_str())
                .collect();
            let mut keep = HashSet::new();
            let mut sent = Vec::new();
            let mut ordered = HashSet::new();
            let mut completed = HashSet::new();
            for row in &list {
                let key = (row.agent_id.clone(), row.message_id.clone());
                if row.claimed == Some(true)
                    || replying.contains(row.agent_id.as_str())
                    || unfinished.contains(&key)
                {
                    keep.insert(key.clone());
                }
                if row.claimed == Some(true) && !unfinished.contains(&key) {
                    completed.insert(key);
                }
            }
            for row in &list {
                let key = (row.agent_id.clone(), row.message_id.clone());
                if completed.contains(&key) && ordered.insert(key.clone()) {
                    sent.push(key);
                }
            }
            if sent.len() > REMEMBERED_REPLIES {
                for key in &sent[..sent.len() - REMEMBERED_REPLIES] {
                    keep.remove(key);
                }
            }
            list.retain(|row| keep.contains(&(row.agent_id.clone(), row.message_id.clone())));
            self.replies = (!list.is_empty()).then_some(list);
        }
        let retained: HashSet<_> = self
            .replies
            .iter()
            .flatten()
            .map(|r| (r.agent_id.as_str(), r.message_id.as_str()))
            .collect();
        if let Some(mut claims) = self.reply_claims.take() {
            claims.retain(|c| retained.contains(&(c.agent_id.as_str(), c.message_id.as_str())));
            self.reply_claims = (!claims.is_empty()).then_some(claims);
        }
        if let Some(mut attempts) = self.automatic_reply_attempts.take() {
            attempts.retain(|a| retained.contains(&(a.agent_id.as_str(), a.message_id.as_str())));
            self.automatic_reply_attempts = (!attempts.is_empty()).then_some(attempts);
        }
        self.remember_reply_channel_evidence(&[]);
        self.collapse_duplicate_reply_rows();
        self.prune_reply_routes();
    }

    fn prune_reply_routes(&mut self) {
        self.remember_reply_channel_evidence(&[]);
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
        // These are preservation witnesses, never new routing/admission
        // authority. Keep only rows already present on disk; an orphaned
        // claim cannot recreate a reply another writer retired.
        let protected: HashSet<(String, String)> = self
            .reply_claims
            .iter()
            .flatten()
            .filter(|claim| {
                !claim.owner.is_empty()
                    && claim
                        .journal_actor_id
                        .as_deref()
                        .is_some_and(|actor| !actor.is_empty())
                    && self.reply_routes.iter().flatten().any(|route| {
                        route.agent_id == claim.agent_id
                            && route.message_id == claim.message_id
                            && route
                                .peer_id
                                .as_deref()
                                .is_some_and(|peer| !peer.is_empty())
                            && route
                                .channel_id
                                .as_deref()
                                .is_some_and(|channel| channel.starts_with("dmch_"))
                            && matches!(route.kind.as_deref(), Some("dm" | "thread-reply"))
                    })
            })
            .map(|claim| (claim.agent_id.clone(), claim.message_id.clone()))
            .collect();
        if let Some(mut list) = self.replies.take() {
            list.retain(|r| {
                !r.is_unattributed_legacy_thread_reply()
                    || protected.contains(&(r.agent_id.clone(), r.message_id.clone()))
            });
            self.replies = (!list.is_empty()).then_some(list);
        }
    }
}

fn remember(list: &mut Vec<String>, id: &str) {
    if !list.iter().any(|existing| existing == id) {
        list.push(id.into());
    }
    if list.len() > REMEMBERED_DELIVERIES {
        list.drain(..list.len() - REMEMBERED_DELIVERIES);
    }
}

// MARK: Decoding and migration

/// A decoded store, and whether migration changed it (so it is written back).
#[derive(Debug)]
pub struct Decoded {
    pub store: Store,
    pub migrated: bool,
}

/// The `workspaceKeySource` 2026.09.5 wrote for a key fetched with the
/// sign-in: the account's key, not one pasted into the app.
const SIGN_IN_SOURCE: &str = "your Agent Relay sign-in";

impl Store {
    /// Decodes either platform's store and migrates it to this format.
    /// `machine_prefix` is given to registrations saved before prefixes were
    /// recorded: the address they were reachable at until now.
    pub fn decode(bytes: &[u8], machine_prefix: &str) -> Result<Decoded, serde_json::Error> {
        let value: Value = serde_json::from_slice(bytes)?;
        let Value::Object(mut object) = value else {
            return Err(serde::de::Error::custom("the store is not a JSON object"));
        };
        let legacy = Legacy::take(&mut object);
        let numeric_dates = object
            .get("registrations")
            .and_then(Value::as_array)
            .is_some_and(|list| list.iter().any(|r| r["registeredAt"].is_number()));
        let mut store: Store = serde_json::from_value(Value::Object(object))?;
        let before = store.clone();
        store.restore_pending_refusals();
        // The single-slot encoding predates the list: fold it in so an
        // unfinished migration written by an older build still resolves.
        if let Some(legacy) = store.pending_key_migration_legacy.take() {
            store.record_pending_key_migration(legacy);
        }
        let mut migrated = legacy.apply(&mut store) | numeric_dates | store.migrate_archive_keys();
        for registration in &mut store.registrations {
            if registration.machine_prefix.is_none() {
                registration.machine_prefix = Some(machine_prefix.into());
            }
        }
        integration::normalize_removal_ready(&mut store);
        store.remember_reply_channel_evidence(&[]);
        store.drop_legacy_thread_replies();
        store.collapse_duplicate_reply_rows();
        store.remember_reply_channel_evidence(&[]);
        store.ensure_desktop_sync_source_id();
        crate::relay::settings_policy::keep_question_escalation_off(&mut store);
        if let Some(clears) = store.desktop_identity_clears_pending.as_mut() {
            *clears = clears
                .iter()
                .map(DesktopIdentityClear::normalized)
                .collect();
        }
        migrated |= store != before;
        Ok(Decoded { store, migrated })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = serde_json::to_vec_pretty(self).expect("the store serializes");
        bytes.push(b'\n');
        bytes
    }
}

/// Fields only earlier stores have, removed from the object before decoding.
#[derive(Default)]
struct Legacy {
    // A top-level key: the sign-in's moves into `cloud`; a pasted one is dropped.
    workspace_key: Option<String>,
    workspace_key_source: Option<String>,
    workspace_base_url: Option<String>,
    // Linux: the signed-in account's Cloud workspace.
    account_workspace_id: Option<String>,
    account_workspace_name: Option<String>,
    relayfile_workspace_id: Option<String>,
    // Linux: per-session records.
    webhooks: Option<Map<String, Value>>,
    integrations: Option<Map<String, Value>>,
    reply_parents: Option<Map<String, Value>>,
    // Linux: the person identity and conversation hints, re-fetched on use.
    dropped_caches: bool,
}

impl Legacy {
    fn take(object: &mut Map<String, Value>) -> Legacy {
        let string = |object: &mut Map<String, Value>, key: &str| {
            object
                .remove(key)
                .and_then(|value| value.as_str().map(str::to_string))
        };
        let map = |object: &mut Map<String, Value>, key: &str| match object.remove(key) {
            Some(Value::Object(map)) => Some(map),
            _ => None,
        };
        let mut legacy = Legacy {
            workspace_key: string(object, "workspaceKey"),
            workspace_key_source: string(object, "workspaceKeySource"),
            workspace_base_url: string(object, "workspaceBaseURL"),
            account_workspace_id: string(object, "workspaceID"),
            account_workspace_name: string(object, "workspaceName"),
            relayfile_workspace_id: string(object, "relayfileWorkspaceID"),
            webhooks: None,
            integrations: None,
            reply_parents: None,
            dropped_caches: false,
        };
        // The Linux store keeps integrations by session at the top level;
        // this format keeps them on each registration.
        if object.get("integrations").is_some_and(Value::is_object) {
            legacy.integrations = map(object, "integrations");
        }
        legacy.webhooks = map(object, "webhooks");
        legacy.reply_parents = map(object, "replyParents");
        legacy.dropped_caches =
            object.remove("senders").is_some() | object.remove("conversations").is_some();
        legacy
    }

    /// Folds the legacy fields into `store`. True when anything was there.
    /// Moves a top-level key the sign-in fetched into `cloud`; a pasted one
    /// is dropped. True when a top-level key field was there. macOS
    /// 2026.09.5 marked a sign-in key with `workspaceKeySource`; the Linux
    /// app wrote it beside the account's workspace id.
    fn move_sign_in_key(&self, store: &mut Store) -> bool {
        let sign_in = self.workspace_key_source.as_deref() == Some(SIGN_IN_SOURCE)
            || self.account_workspace_id.is_some();
        if let (true, Some(key), None) = (sign_in, &self.workspace_key, &store.cloud) {
            store.cloud = Some(CloudWorkspace {
                key: Secret::new(key.clone()),
                // A site build records no public gateway it was never
                // told about; resolving then says the origin is missing.
                base_url: self.workspace_base_url.clone().unwrap_or_else(|| {
                    if crate::relay::links::is_site_build() {
                        String::new()
                    } else {
                        DEFAULT_BASE_URL.into()
                    }
                }),
                ..CloudWorkspace::default()
            });
        }
        self.workspace_key.is_some()
            || self.workspace_key_source.is_some()
            || self.workspace_base_url.is_some()
    }

    fn apply(self, store: &mut Store) -> bool {
        let mut changed = self.dropped_caches;
        changed |= self.move_sign_in_key(store);
        if self.account_workspace_id.is_some()
            || self.account_workspace_name.is_some()
            || self.relayfile_workspace_id.is_some()
        {
            changed = true;
            if let Some(cloud) = store.cloud.as_mut() {
                cloud.account_workspace_id = cloud
                    .account_workspace_id
                    .take()
                    .or(self.account_workspace_id.clone());
                cloud.name = cloud.name.take().or(self.account_workspace_name.clone());
                cloud.relayfile_workspace_id = cloud
                    .relayfile_workspace_id
                    .take()
                    .or(self.relayfile_workspace_id.clone());
            }
        }

        let registration_index = |store: &Store, session: &str| {
            store
                .registrations
                .iter()
                .position(|r| r.target.id == session)
        };
        if let Some(webhooks) = self.webhooks {
            changed = true;
            for (session, record) in webhooks {
                let Some(index) = registration_index(store, &session) else {
                    continue;
                };
                let field = |key: &str| record[key].as_str().map(str::to_string);
                // Kept from an agent this session had before: not this one's.
                if field("agent_id").is_some_and(|id| id != store.registrations[index].agent_id) {
                    continue;
                }
                let (Some(id), Some(url), Some(token), Some(channel), Some(channel_id)) = (
                    field("id"),
                    field("url"),
                    field("secret"),
                    field("channel"),
                    field("channel_id"),
                ) else {
                    continue;
                };
                let registration = &mut store.registrations[index];
                if registration.webhook.is_none() {
                    registration.webhook = Some(Webhook {
                        id,
                        url,
                        token: Secret::new(token),
                        channel_name: channel,
                        channel_id,
                    });
                }
            }
        }
        if let Some(integrations) = self.integrations {
            changed = true;
            for (session, records) in integrations {
                let Some(index) = registration_index(store, &session) else {
                    continue;
                };
                let workspace = self.relayfile_workspace_id.clone().unwrap_or_default();
                let registration = &mut store.registrations[index];
                let own_channel = format!("agent-events-{}", registration.agent_id);
                for record in records.as_array().into_iter().flatten() {
                    let (Some(provider), Some(resource)) =
                        (record["provider"].as_str(), record["resource"].as_str())
                    else {
                        continue;
                    };
                    if let (Some(id), Some(name)) = (
                        record["channel_id"].as_str(),
                        record["channel"]
                            .as_str()
                            .filter(|name| *name == own_channel),
                    ) {
                        registration.integration_channel_id = Some(id.into());
                        registration.integration_channel_name = Some(name.into());
                    }
                    let mut entry = Integration::new(provider, resource, &workspace);
                    entry.path_glob = Some(resource.into());
                    entry.ready = Some(true);
                    registration
                        .integrations
                        .get_or_insert_with(Vec::new)
                        .push(entry);
                }
            }
        }
        if let Some(parents) = self.reply_parents {
            changed = true;
            for (session, messages) in parents {
                let Some(index) = registration_index(store, &session) else {
                    continue;
                };
                let agent_id = store.registrations[index].agent_id.clone();
                for message in messages.as_array().into_iter().flatten() {
                    if let Some(message) = message.as_str() {
                        store.record_reply_route(&agent_id, message);
                    }
                }
            }
        }
        changed
    }
}

/// Seconds since the epoch as `YYYY-MM-DDTHH:MM:SSZ`, the form Foundation's
/// default ISO-8601 decoder reads.
pub fn iso8601_from_seconds(seconds: f64) -> String {
    chrono::DateTime::from_timestamp(seconds.trunc() as i64, 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

pub fn iso8601_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// A random lowercase UUID (v4 layout).
pub fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).expect("the OS random source");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// `count` random lowercase hex digits.
pub fn random_hex(count: usize) -> String {
    random_uuid()
        .replace('-', "")
        .chars()
        .chain(random_uuid().replace('-', "").chars())
        .take(count)
        .collect()
}

// MARK: Merge (`merge`)

mod merge;
mod settings_extras;
pub use settings_extras::SettingsExtras;
pub mod spawn;
pub use spawn::{SpawnOrigin, SpawnOwner, SpawnRequester};

// MARK: The file

/// Why the store could not be read or saved. Messages are safe to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The file did not decode; it was kept at `aside` and the core started
    /// without it.
    SetAside { aside: PathBuf },
    /// The file exists but cannot be read; nothing is saved until it can.
    Unreadable { path: PathBuf, reason: String },
    /// Another process wrote a form this version cannot read; this change
    /// was not saved.
    ChangedUnreadable { path: PathBuf },
    /// Writing failed.
    Write { path: PathBuf, reason: String },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::SetAside { aside } => write!(
                f,
                "Your saved agents could not be read. They were kept in {} and Agent Relay started without them.",
                aside.display()
            ),
            StoreError::Unreadable { path, reason } => write!(
                f,
                "Your saved agents at {} could not be read ({reason}), so changes are not being saved.",
                path.display()
            ),
            StoreError::ChangedUnreadable { path } => write!(
                f,
                "Another copy of Agent Relay wrote {} in a form this version cannot read, so this change was not saved.",
                path.display()
            ),
            StoreError::Write { path, reason } => {
                write!(f, "Could not save {} ({reason}).", path.display())
            }
        }
    }
}

impl std::error::Error for StoreError {}

enum Contents {
    Missing,
    Store(Box<Decoded>),
    Undecodable,
    Unreadable(String),
}

/// The store on disk, with this process's last view of it.
pub struct StoreFile {
    path: PathBuf,
    machine_prefix: String,
    /// The file as this process last read or wrote it: the common ancestor
    /// of this process's changes and anyone else's.
    baseline: Store,
    /// A known file cannot be rebuilt from a stale snapshot after disappearance.
    /// Only this handle's successful quarantine, returning an empty replacement,
    /// resets the guard; other handles retain their own presence observations.
    observed_present: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_writes: bool,
    blocked: Option<StoreError>,
}

// Test-only observation of synchronous whole-file reads made by a scoped
// future. Independent tasks are excluded; spawned child work must explicitly
// propagate this scope if it begins doing Store I/O in a measured journey.
#[cfg(test)]
tokio::task_local! {
    static STORE_READ_PROBE: (PathBuf, std::sync::Arc<std::sync::atomic::AtomicUsize>);
}

#[cfg(test)]
pub(crate) struct StoreReadProbe(PathBuf, std::sync::Arc<std::sync::atomic::AtomicUsize>);
#[cfg(test)]
impl StoreReadProbe {
    pub(crate) fn new(path: &Path) -> Self {
        Self(
            path.to_path_buf(),
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        )
    }
    // Tokio restores the outer task-local scope after a nested observation.
    pub(crate) async fn observe<F: std::future::Future>(&self, future: F) -> F::Output {
        STORE_READ_PROBE
            .scope((self.0.clone(), self.1.clone()), future)
            .await
    }
    pub(crate) fn count(&self) -> usize {
        self.1.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl StoreFile {
    pub fn new(path: PathBuf, machine_prefix: &str) -> StoreFile {
        StoreFile {
            path,
            machine_prefix: machine_prefix.into(),
            baseline: Store::default(),
            observed_present: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_writes: false,
            blocked: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored agents, or an empty store and the reason there is none.
    /// A store in an earlier format is migrated and written back.
    pub fn load(&mut self) -> (Store, Option<StoreError>) {
        let result = self.with_lock(|file| match file.read() {
            Contents::Missing => {
                file.baseline = Store::default();
                Ok((Store::default(), None))
            }
            Contents::Store(decoded) => {
                // A validated current file replaces an earlier missing/unreadable
                // load result; absent or undecodable bytes never grant this.
                file.blocked = None;
                // A migration that cannot be written back yet still loads:
                // the next save writes the migrated store.
                let error = match decoded.migrated {
                    true => file.write(&decoded.store).err(),
                    false => None,
                };
                file.baseline = decoded.store.clone();
                Ok((decoded.store, error))
            }
            Contents::Undecodable => {
                let aside = file.set_aside()?;
                // Only this successful quarantine grants fresh empty authority;
                // an earlier missing-file block must not survive that grant.
                file.blocked = None;
                file.baseline = Store::default();
                // This handle deliberately returns fresh empty authority. It
                // may publish that replacement; other stale handles may not.
                file.observed_present
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                Ok((Store::default(), Some(StoreError::SetAside { aside })))
            }
            Contents::Unreadable(reason) => {
                let error = StoreError::Unreadable {
                    path: file.path.clone(),
                    reason,
                };
                file.blocked = Some(error.clone());
                Ok((Store::default(), Some(error)))
            }
        });
        match result {
            Ok(loaded) => loaded,
            Err(error) => {
                self.blocked = Some(error.clone());
                (Store::default(), Some(error))
            }
        }
    }

    /// Writes `store` merged with the file's current contents and returns
    /// what was written.
    pub fn save(&mut self, store: &Store) -> Result<Store, StoreError> {
        if let Some(blocked) = &self.blocked {
            return Err(blocked.clone());
        }
        self.with_lock(|file| {
            let mut merged = match file.read() {
                Contents::Missing => store.clone(),
                Contents::Store(theirs) => Store::merged(&file.baseline, store, &theirs.store),
                Contents::Undecodable => {
                    return Err(StoreError::ChangedUnreadable {
                        path: file.path.clone(),
                    })
                }
                Contents::Unreadable(reason) => {
                    return Err(StoreError::Unreadable {
                        path: file.path.clone(),
                        reason,
                    })
                }
            };
            merged.retire_pre_queue_intents();
            file.write(&merged)?;
            file.baseline = merged.clone();
            Ok(merged)
        })
    }

    /// Calls a finite read-only decision against the actual decoded file
    /// while retaining its physical writer lock. Never quarantines, merges
    /// cached edits, writes the Store, or adopts volatile handle authority.
    fn read_current<T>(&mut self, read: impl FnOnce(&Store) -> T) -> Result<T, StoreError> {
        if let Some(blocked) = &self.blocked {
            return Err(blocked.clone());
        }
        self.with_lock(|file| file.read_current_locked(read))
    }

    fn read_current_locked<T>(&mut self, read: impl FnOnce(&Store) -> T) -> Result<T, StoreError> {
        match self.read() {
            Contents::Missing => Ok(read(&Store::default())),
            Contents::Store(decoded) => Ok(read(&decoded.store)),
            Contents::Undecodable => Err(StoreError::ChangedUnreadable {
                path: self.path.clone(),
            }),
            Contents::Unreadable(reason) => Err(StoreError::Unreadable {
                path: self.path.clone(),
                reason,
            }),
        }
    }

    fn read_current_while<T>(
        &mut self,
        waiting: &impl Fn() -> bool,
        read: impl FnOnce(&Store) -> T,
    ) -> Result<Option<T>, StoreError> {
        if let Some(blocked) = &self.blocked {
            return Err(blocked.clone());
        }
        self.with_lock_while(waiting, |file| file.read_current_locked(read))
    }

    /// [`StoreFile::save`], but `change` decides against the current file
    /// contents (what any other handle or process wrote, merged in) under
    /// the file lock, and its result is saved before the lock is released:
    /// for a decision another writer may contend.
    pub fn save_deciding<T>(
        &mut self,
        ours: &Store,
        change: impl FnOnce(&mut Store) -> T,
    ) -> Result<(Store, T), StoreError> {
        if let Some(blocked) = &self.blocked {
            return Err(blocked.clone());
        }
        self.with_lock(|file| file.decide_locked(ours, change))
    }

    fn save_deciding_while<T>(
        &mut self,
        ours: &Store,
        waiting: &impl Fn() -> bool,
        change: impl FnOnce(&mut Store) -> T,
    ) -> Result<Option<(Store, T)>, StoreError> {
        if let Some(blocked) = &self.blocked {
            return Err(blocked.clone());
        }
        self.with_lock_while(waiting, |file| file.decide_locked(ours, change))
    }

    // Shared fresh-read/merge/save body. Cancellation only changes lock
    // acquisition; once the decision admits a write, normal ownership holds.
    fn decide_locked<T>(
        &mut self,
        ours: &Store,
        change: impl FnOnce(&mut Store) -> T,
    ) -> Result<(Store, T), StoreError> {
        let (mut merged, disk, migrated) = match self.read() {
            Contents::Missing => (ours.clone(), None, false),
            Contents::Store(theirs) => {
                let merged = Store::merged(&self.baseline, ours, &theirs.store);
                (merged, Some(theirs.store), theirs.migrated)
            }
            Contents::Undecodable => {
                return Err(StoreError::ChangedUnreadable {
                    path: self.path.clone(),
                })
            }
            Contents::Unreadable(reason) => {
                return Err(StoreError::Unreadable {
                    path: self.path.clone(),
                    reason,
                })
            }
        };
        // Disk merges intentionally omit process-local launch authority.
        // The decision still runs under this handle's lock and must see
        // its current volatile bindings, never another handle's or disk's.
        merged.launch_gates = ours.launch_gates.clone();
        merged.automatic_reply_releases = ours.automatic_reply_releases.clone();
        let result = change(&mut merged);
        merged.retire_pre_queue_intents();
        // Store equality excludes its memory-only launch gates. Real
        // remembered changes and migrations still require persistence;
        // a read-only decision must not rewrite/sync the whole store.
        if migrated || disk.as_ref() != Some(&merged) {
            self.write(&merged)?;
        }
        self.baseline = merged.clone();
        Ok((merged, result))
    }

    fn read(&self) -> Contents {
        #[cfg(test)]
        let _ = STORE_READ_PROBE.try_with(|(path, count)| {
            if path == &self.path {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return if self
                    .observed_present
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    Contents::Unreadable("previously observed store is missing".into())
                } else {
                    Contents::Missing
                };
            }
            Err(error) => return Contents::Unreadable(error.kind().to_string()),
        };
        match Store::decode(&bytes, &self.machine_prefix) {
            Ok(decoded) => {
                self.observed_present
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                Contents::Store(Box::new(decoded))
            }
            Err(_) => Contents::Undecodable,
        }
    }

    fn set_aside(&self) -> Result<PathBuf, StoreError> {
        let stamp = chrono::Utc::now().format("%Y-%m-%dT%H%M%SZ");
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut aside = self
            .path
            .with_file_name(format!("{name}.unreadable-{stamp}"));
        if aside.exists() {
            aside = self
                .path
                .with_file_name(format!("{name}.unreadable-{stamp}-{}", random_hex(8)));
        }
        fs::rename(&self.path, &aside).map_err(|error| StoreError::Unreadable {
            path: self.path.clone(),
            reason: error.kind().to_string(),
        })?;
        Ok(aside)
    }

    /// Agent tokens are in here: the file is created readable by this user
    /// only, then swapped into place.
    fn write(&self, store: &Store) -> Result<(), StoreError> {
        let failed = |error: std::io::Error| StoreError::Write {
            path: self.path.clone(),
            reason: error.kind().to_string(),
        };
        #[cfg(test)]
        if self.fail_writes {
            return Err(failed(std::io::ErrorKind::PermissionDenied.into()));
        }
        let directory = self.path.parent().unwrap_or(Path::new("."));
        let temporary = directory.join(format!(".injectable-agents-{}.json", random_uuid()));
        let result = (|| {
            let mut file =
                crate::platform::fs::private(fs::OpenOptions::new().write(true).create_new(true))
                    .open(&temporary)?;
            file.write_all(&store.encode())?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)?;
            // The rename is durable once the directory is. The new file is
            // already in place, so a failure here does not undo the save.
            let _ = crate::platform::fs::sync_dir(directory);
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        if result.is_ok() {
            self.observed_present
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        result.map_err(failed)
    }

    fn with_lock_while<T>(
        &mut self,
        waiting: &impl Fn() -> bool,
        body: impl FnOnce(&mut StoreFile) -> Result<T, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        if !waiting() {
            return Ok(None);
        }
        let unreadable = |path: &Path, error: std::io::Error| StoreError::Unreadable {
            path: path.to_path_buf(),
            reason: error.kind().to_string(),
        };
        let directory = self.path.parent().unwrap_or(Path::new(".")).to_path_buf();
        if !directory.exists() {
            fs::create_dir_all(&directory).map_err(|e| unreadable(&directory, e))?;
            let _ = crate::platform::fs::set_mode(&directory, 0o700);
        } else {
            keep_private(&directory);
        }
        let mut lock_path = self.path.clone().into_os_string();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let Some(lock) = session_refresh::lock_file_while(&lock_path, waiting)
            .map_err(|e| unreadable(&lock_path, e))?
        else {
            return Ok(None);
        };
        if !waiting() {
            return Ok(None);
        }
        let result = body(self);
        let _ = FileExt::unlock(&lock);
        result.map(Some)
    }

    /// Runs `body` holding an exclusive `flock` on the sibling lock file, so
    /// another process's read-merge-write never interleaves with this one's.
    fn with_lock<T>(
        &mut self,
        body: impl FnOnce(&mut StoreFile) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let unreadable = |path: &Path, error: std::io::Error| StoreError::Unreadable {
            path: path.to_path_buf(),
            reason: error.kind().to_string(),
        };
        let directory = self.path.parent().unwrap_or(Path::new(".")).to_path_buf();
        if !directory.exists() {
            fs::create_dir_all(&directory).map_err(|e| unreadable(&directory, e))?;
            let _ = crate::platform::fs::set_mode(&directory, 0o700);
        } else {
            keep_private(&directory);
        }
        let mut lock_path = self.path.clone().into_os_string();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let lock = session_refresh::lock_file(&lock_path).map_err(|e| unreadable(&lock_path, e))?;
        let result = body(self);
        let _ = FileExt::unlock(&lock);
        result
    }
}

/// Tightens the store's folder (the app data folder) to this user alone
/// (clearing its group and other bits) when
/// it already existed with group or other access: the core did not create
/// it, or something loosened it since. A folder of another user's is left
/// as it is. Never fails the caller; a folder that cannot be tightened is
/// logged.
fn keep_private(directory: &Path) {
    let Ok(metadata) = fs::metadata(directory) else {
        return;
    };
    if !metadata.is_dir()
        || !crate::platform::fs::owned_by_current_user(&metadata)
        || crate::platform::fs::private_to_owner(&metadata, 0o077)
    {
        return;
    }
    let mode = crate::platform::fs::mode_of(&metadata).unwrap_or_default();
    // Only the group and other bits go: the owner's own bits are left as
    // they are (a folder made read-only stays read-only).
    let private = mode & 0o700;
    match crate::platform::fs::set_mode(directory, private) {
        Ok(()) => crate::relay::diagnostics::write(format_args!(
            "relay: app data folder {} was mode {mode:o}, open to other users; set it to {private:o}",
            directory.display()
        )),
        Err(error) => crate::relay::diagnostics::write(format_args!(
            "relay: app data folder {} is mode {mode:o}, open to other users, and could not be set to {private:o}: {error}",
            directory.display()
        )),
    }
}

/// The store as the daemon holds it: the in-memory copy every change goes
/// through, and the file it is saved to.
pub struct StoreHandle {
    inner: std::sync::Mutex<HandleState>,
    #[cfg(test)]
    automatic_lock_waits: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    ordinary_history_settle_fault: std::sync::atomic::AtomicBool,
    /// The store file's path, fixed at open: read without `inner`, so an
    /// async caller never waits behind a save.
    path: PathBuf,
    /// Told whenever the store's error changes, for the status snapshot.
    on_error: std::sync::OnceLock<Box<dyn Fn(Option<String>) + Send + Sync>>,
}

struct HandleState {
    store: Store,
    file: StoreFile,
    load_error: Option<StoreError>,
    save_error: Option<StoreError>,
}

impl HandleState {
    fn error(&self) -> Option<String> {
        self.save_error
            .as_ref()
            .or(self.load_error.as_ref())
            .map(ToString::to_string)
    }

    fn saved(&mut self, saved: Store) {
        // A save adopts what other processes wrote, this setting included.
        crate::relay::codex::compact::set_enabled(saved.hides_relay_messages());
        crate::relay::session_tokens::set_enabled(saved.session_send_tokens_on());
        // The launch registrations are never saved: they stay as they are.
        let launch_gates = std::mem::take(&mut self.store.launch_gates);
        let automatic_releases = std::mem::take(&mut self.store.automatic_reply_releases);
        self.store = saved;
        self.store.launch_gates = launch_gates;
        self.store.automatic_reply_releases = automatic_releases;
        self.save_error = None;
        // A migration that could not be written back is written now.
        if matches!(self.load_error, Some(StoreError::Write { .. })) {
            self.load_error = None;
        }
    }
}

impl StoreHandle {
    #[cfg(test)]
    pub(crate) fn fail_writes(&self, fail: bool) {
        self.inner.lock().unwrap().file.fail_writes = fail;
    }

    /// Where the store file lives; its directory is this core's private
    /// state directory.
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// Makes what is visible in the store file durable: the file, and the
    /// directory entry its last rename published. Unlike an ordinary save,
    /// which tolerates an unsynced directory, a failure is reported (a
    /// protected send's answer claim must be durable before it sends).
    pub fn settle_durable(&self) -> std::io::Result<()> {
        blocking(|| {
            #[cfg(not(test))]
            let _guard = self.inner.lock().unwrap();
            #[cfg(test)]
            let _guard = self.observed_automatic_lock();
            let mut file = fs::OpenOptions::new();
            file.read(true);
            #[cfg(windows)]
            file.write(true); // FlushFileBuffers requires write access; never truncate.
            file.open(&self.path)?.sync_all()?;
            crate::platform::fs::sync_dir(self.path.parent().unwrap_or(Path::new(".")))
        })
    }

    // Exact-handle fault only after the real visible file has been synced.
    // This injects a directory-settlement error, not a power-loss simulation.
    #[cfg(test)]
    pub(crate) fn fail_ordinary_history_settlement(&self, fail: bool) {
        self.ordinary_history_settle_fault
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    /// Strictly settle only the exact still-open Start in the current file.
    /// The sibling writer lock spans validation, file fsync and directory
    /// fsync. A false/error result never rolls back a visible Start or turns
    /// it into KnownUnsent. No file lock is retained across later HTTP.
    pub(crate) fn settle_ordinary_history_start(
        &self,
        expected: &ordinary_fallbacks::Attempt,
    ) -> Result<bool, StoreError> {
        self.settle_ordinary_history_start_while(expected, || true)
            .map(|value| value == Some(true))
    }

    /// None means cancellation won acquisition of the handle/physical lock.
    /// Once validation begins, finite sync work remains owned to completion.
    pub(crate) fn settle_ordinary_history_start_while(
        &self,
        expected: &ordinary_fallbacks::Attempt,
        waiting: impl Fn() -> bool,
    ) -> Result<Option<bool>, StoreError> {
        blocking(|| {
            let mut state = loop {
                if !waiting() {
                    return Ok(None);
                }
                match self.inner.try_lock() {
                    Ok(state) => break state,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        return Err(StoreError::Unreadable {
                            path: self.path.clone(),
                            reason: "store mutex poisoned".into(),
                        })
                    }
                }
            };
            if let Some(blocked) = &state.file.blocked {
                return Err(blocked.clone());
            }
            state.file.with_lock_while(&waiting, |file| {
                let pending = file.read_current_locked(|current| {
                    current
                        .ordinary_fallback_history
                        .as_ref()
                        .is_some_and(|history| history.pending_start(expected))
                })?;
                if !pending {
                    return Ok(false);
                }
                let failed = |error: std::io::Error| StoreError::Write {
                    path: file.path.clone(),
                    reason: error.kind().to_string(),
                };
                let mut options = fs::OpenOptions::new();
                options.read(true);
                #[cfg(windows)]
                options.write(true); // FlushFileBuffers needs write access, never truncate.
                options
                    .open(&file.path)
                    .map_err(&failed)?
                    .sync_all()
                    .map_err(&failed)?;
                #[cfg(test)]
                if self
                    .ordinary_history_settle_fault
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(failed(std::io::Error::other(
                        "injected ordinary history directory settlement failure",
                    )));
                }
                crate::platform::fs::sync_dir(file.path.parent().unwrap_or(Path::new(".")))
                    .map_err(failed)?;
                Ok(true)
            })
        })
    }

    /// Settles one protected answer only while the current durable file
    /// still carries its exact known owner and actor. The sibling file lock
    /// spans fresh validation and file/directory sync; no stale merge can
    /// fabricate missing ownership. This is not a remote/after-return fence.
    pub(crate) fn settle_protected_reply_claim(
        &self,
        agent_id: &str,
        parent: &str,
        owner: &str,
        actor: &str,
    ) -> Result<bool, StoreError> {
        self.settle_protected_reply_claim_on_route(agent_id, parent, owner, actor, None, false)
    }

    /// Initial sends recheck the explicit route or implicit private-parent
    /// classification in the SAME locked file that is synced. Outcome-only
    /// recovery passes no route and `private_parent = false`: it cannot
    /// authorize another POST or fabricate a replacement claim.
    pub(crate) fn settle_protected_reply_claim_on_route(
        &self,
        agent_id: &str,
        parent: &str,
        owner: &str,
        actor: &str,
        verified_route: Option<&ReplyRoute>,
        private_parent: bool,
    ) -> Result<bool, StoreError> {
        blocking(|| {
            let mut state = self.inner.lock().unwrap();
            if let Some(blocked) = &state.file.blocked {
                return Err(blocked.clone());
            }
            state.file.with_lock(|file| {
                let current = match file.read() {
                    Contents::Store(decoded) => decoded.store,
                    Contents::Missing => return Ok(false),
                    Contents::Undecodable => {
                        return Err(StoreError::ChangedUnreadable {
                            path: file.path.clone(),
                        })
                    }
                    Contents::Unreadable(reason) => {
                        return Err(StoreError::Unreadable {
                            path: file.path.clone(),
                            reason,
                        })
                    }
                };
                let mut owners = current
                    .reply_claims
                    .iter()
                    .flatten()
                    .filter(|claim| claim.agent_id == agent_id && claim.message_id == parent)
                    .peekable();
                // The known owner is authoritative even if a legacy writer
                // omitted/reset the projection bit; mirror TargetClaim::Owned.
                if verified_route.is_some_and(|expected| {
                    expected.agent_id != agent_id
                        || expected.message_id != parent
                        || current.reply_route(agent_id, parent).as_ref() != Some(expected)
                }) || (private_parent
                    && current.reply_has_nonprivate_channel_evidence(agent_id, parent))
                    || owners.peek().is_none()
                    || !owners.all(|claim| {
                        claim.owner == owner && claim.journal_actor_id.as_deref() == Some(actor)
                    })
                    || !current
                        .replies
                        .iter()
                        .flatten()
                        .any(|row| row.agent_id == agent_id && row.message_id == parent)
                {
                    return Ok(false);
                }
                let failed = |error: std::io::Error| StoreError::Write {
                    path: file.path.clone(),
                    reason: error.kind().to_string(),
                };
                let mut options = fs::OpenOptions::new();
                options.read(true);
                #[cfg(windows)]
                options.write(true); // FlushFileBuffers needs write access, never truncate.
                options
                    .open(&file.path)
                    .map_err(|e| failed(e))?
                    .sync_all()
                    .map_err(|e| failed(e))?;
                crate::platform::fs::sync_dir(file.path.parent().unwrap_or(Path::new(".")))
                    .map_err(|e| failed(e))?;
                Ok(true)
            })
        })
    }

    /// Before automatic HTTP, settle only the exact possible-send witness
    /// still present in the current file. Another whole-file writer may omit
    /// it between CAS and this decision. Never restore it from this handle.
    /// The sibling file lock spans validation and sync, not the later HTTP.
    pub(crate) fn settle_automatic_reply_attempt(
        &self,
        expected: &AutomaticReplyAttempt,
    ) -> Result<bool, StoreError> {
        if !expected.may_have_sent {
            return Ok(false);
        }
        blocking(|| {
            let mut state = self.inner.lock().unwrap();
            if let Some(blocked) = &state.file.blocked {
                return Err(blocked.clone());
            }
            let launch_gates = state.store.launch_gates.clone();
            state.file.with_lock(|file| {
                let mut current = match file.read() {
                    Contents::Store(decoded) => decoded.store,
                    Contents::Missing => return Ok(false),
                    Contents::Undecodable => {
                        return Err(StoreError::ChangedUnreadable {
                            path: file.path.clone(),
                        })
                    }
                    Contents::Unreadable(reason) => {
                        return Err(StoreError::Unreadable {
                            path: file.path.clone(),
                            reason,
                        })
                    }
                };
                // Same-handle volatile authority only, held under this handle's
                // mutex through current-file validation and sync. Never restore
                // a launch token/binding from disk or from another StoreHandle.
                current.launch_gates = launch_gates;
                if !current
                    .registrations
                    .iter()
                    .any(|owner| owner.agent_id == expected.agent_id && owner.final_answers_on())
                    || current.automatic_attempt_scope(expected) != AutomaticAttemptScope::Current
                {
                    return Ok(false);
                }
                let mut attempts = current
                    .automatic_reply_attempts
                    .iter()
                    .flatten()
                    .filter(|a| {
                        a.agent_id == expected.agent_id && a.message_id == expected.message_id
                    });
                if attempts.next() != Some(expected)
                    || attempts.next().is_some()
                    || current.reply_claims.iter().flatten().any(|c| {
                        c.agent_id == expected.agent_id && c.message_id == expected.message_id
                    })
                    || !current.replies.iter().flatten().any(|row| {
                        row.agent_id == expected.agent_id
                            && row.message_id == expected.message_id
                            && row.claimed == Some(true)
                            && row.destination == expected.destination
                    })
                {
                    return Ok(false);
                }
                let failed = |error: std::io::Error| StoreError::Write {
                    path: file.path.clone(),
                    reason: error.kind().to_string(),
                };
                let mut options = fs::OpenOptions::new();
                options.read(true);
                #[cfg(windows)]
                options.write(true);
                options
                    .open(&file.path)
                    .map_err(|e| failed(e))?
                    .sync_all()
                    .map_err(|e| failed(e))?;
                crate::platform::fs::sync_dir(file.path.parent().unwrap_or(Path::new(".")))
                    .map_err(|e| failed(e))?;
                Ok(true)
            })
        })
    }

    /// Loads (and if need be migrates) the store at `path`.
    pub fn open(path: PathBuf, machine_prefix: &str) -> StoreHandle {
        let mut file = StoreFile::new(path.clone(), machine_prefix);
        let (store, load_error) = file.load();
        StoreHandle {
            path,
            #[cfg(test)]
            automatic_lock_waits: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            ordinary_history_settle_fault: std::sync::atomic::AtomicBool::new(false),
            inner: std::sync::Mutex::new(HandleState {
                store,
                file,
                load_error,
                save_error: None,
            }),
            on_error: std::sync::OnceLock::new(),
        }
    }

    /// Calls `report` with the store's error each time it changes.
    pub fn watch_errors(&self, report: impl Fn(Option<String>) + Send + Sync + 'static) {
        let _ = self.on_error.set(Box::new(report));
    }

    fn report(&self, before: Option<String>, after: Option<String>) {
        if before != after {
            if let Some(report) = self.on_error.get() {
                report(after);
            }
        }
    }

    pub fn read<T>(&self, read: impl FnOnce(&Store) -> T) -> T {
        // A writer can hold this mutex while waiting for the Store flock.
        // Yield a multi-threaded runtime worker before that same wait here.
        blocking(|| read(&self.inner.lock().unwrap().store))
    }

    pub fn snapshot(&self) -> Store {
        self.read(Store::clone)
    }

    /// A fallible current-file read whose finite callback runs under the
    /// same physical lock as Store writers. The cached Store is unchanged.
    /// The callback must not reenter Store or wait for another mutex: callers
    /// coupling a second state use a nonwaiting lock and defer on contention.
    pub(crate) fn try_read_current<T>(
        &self,
        read: impl FnOnce(&Store) -> T,
    ) -> Result<T, StoreError> {
        blocking(|| self.inner.lock().unwrap().file.read_current(read))
    }

    /// A pre-admission read may stop waiting for this handle or the physical
    /// writer lock. No cached merge, save, quarantine or authority adoption.
    /// None means its finite read callback never began.
    pub(crate) fn read_current_while<T>(
        &self,
        waiting: impl Fn() -> bool,
        read: impl FnOnce(&Store) -> T,
    ) -> Result<Option<T>, StoreError> {
        blocking(|| {
            let mut state = loop {
                if !waiting() {
                    return Ok(None);
                }
                match self.inner.try_lock() {
                    Ok(state) => break state,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        return Err(StoreError::Unreadable {
                            path: self.path.clone(),
                            reason: "store mutex poisoned".into(),
                        })
                    }
                }
            };
            state.file.read_current_while(&waiting, read)
        })
    }

    /// Applies `change` and saves, adopting what another process wrote
    /// since. When the save fails the change is undone, so memory never
    /// claims what disk does not hold.
    pub fn update<T>(&self, change: impl FnOnce(&mut Store) -> T) -> Result<T, StoreError> {
        blocking(|| self.update_now(change))
    }

    fn update_now<T>(&self, change: impl FnOnce(&mut Store) -> T) -> Result<T, StoreError> {
        let mut state = self.inner.lock().unwrap();
        let before = state.store.clone();
        let result = change(&mut state.store);
        if state.store == before {
            return Ok(result);
        }
        let error_before = state.error();
        let changed = state.store.clone();
        let outcome = match state.file.save(&changed) {
            Ok(saved) => {
                state.saved(saved);
                Ok(result)
            }
            Err(error) => {
                state.store = before;
                state.save_error = Some(error.clone());
                Err(error)
            }
        };
        let error_after = state.error();
        drop(state);
        self.report(error_before, error_after);
        outcome
    }

    /// Applies `change` to the store as it is on disk now (what other
    /// handles and processes wrote, merged in), deciding and saving under
    /// the file lock: a claim two producers may contend is decided once,
    /// against the latest state, never against a stale copy. When the save
    /// fails, nothing changes in memory.
    pub fn update_current<T>(&self, change: impl FnOnce(&mut Store) -> T) -> Result<T, StoreError> {
        blocking(|| {
            let mut state = self.inner.lock().unwrap();
            let error_before = state.error();
            let ours = state.store.clone();
            let outcome = match state.file.save_deciding(&ours, change) {
                Ok((mut saved, result)) => {
                    // The deciding callback ran against this handle's own
                    // volatile authority. Adopt its changes only on success;
                    // ordinary merged saves still preserve their local copy.
                    state.store.launch_gates = std::mem::take(&mut saved.launch_gates);
                    state.store.automatic_reply_releases =
                        std::mem::take(&mut saved.automatic_reply_releases);
                    state.saved(saved);
                    Ok(result)
                }
                Err(error) => {
                    state.save_error = Some(error.clone());
                    Err(error)
                }
            };
            let error_after = state.error();
            drop(state);
            self.report(error_before, error_after);
            outcome
        })
    }

    /// A pre-admission decision may stop waiting for either this handle's
    /// mutex or the process-shared file lock. `None` never ran the callback.
    /// The callback itself remains the single admission-versus-cancel order.
    pub(crate) fn update_current_while<T>(
        &self,
        waiting: impl Fn() -> bool,
        change: impl FnOnce(&mut Store) -> T,
    ) -> Result<Option<T>, StoreError> {
        blocking(|| {
            let mut state = loop {
                if !waiting() {
                    return Ok(None);
                }
                match self.inner.try_lock() {
                    Ok(state) => break state,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        std::thread::sleep(std::time::Duration::from_millis(1))
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        return Err(StoreError::Unreadable {
                            path: self.path.clone(),
                            reason: "store mutex poisoned".into(),
                        })
                    }
                }
            };
            if !waiting() {
                return Ok(None);
            }
            let error_before = state.error();
            let ours = state.store.clone();
            let outcome = match state.file.save_deciding_while(&ours, &waiting, change) {
                Ok(Some((mut saved, result))) => {
                    state.store.launch_gates = std::mem::take(&mut saved.launch_gates);
                    state.store.automatic_reply_releases =
                        std::mem::take(&mut saved.automatic_reply_releases);
                    state.saved(saved);
                    Ok(Some(result))
                }
                Ok(None) => Ok(None),
                Err(error) => {
                    state.save_error = Some(error.clone());
                    Err(error)
                }
            };
            let error_after = state.error();
            drop(state);
            self.report(error_before, error_after);
            outcome
        })
    }

    /// Applies `change` and saves, keeping the change in memory even when
    /// the save fails: for delivery records, where forgetting that a message
    /// was injected would inject it again. A later `flush` makes it durable.
    pub fn remember<T>(&self, change: impl FnOnce(&mut Store) -> T) -> Result<T, StoreError> {
        let mut state = self.inner.lock().unwrap();
        let result = change(&mut state.store);
        drop(state);
        self.flush().map(|_| result)
    }

    /// Saves the current store again, to make in-memory records durable.
    pub fn flush(&self) -> Result<(), StoreError> {
        blocking(|| self.flush_now())
    }

    fn flush_now(&self) -> Result<(), StoreError> {
        let mut state = self.inner.lock().unwrap();
        let error_before = state.error();
        let store = state.store.clone();
        let outcome = match state.file.save(&store) {
            Ok(saved) => {
                state.saved(saved);
                Ok(())
            }
            Err(error) => {
                state.save_error = Some(error.clone());
                Err(error)
            }
        };
        let error_after = state.error();
        drop(state);
        self.report(error_before, error_after);
        outcome
    }

    /// Changes the launched agents' relaygate registrations, which live in
    /// memory alone: nothing is saved.
    pub fn launch_gates<T>(&self, change: impl FnOnce(&mut LaunchGates) -> T) -> T {
        change(&mut self.inner.lock().unwrap().store.launch_gates)
    }

    pub(crate) fn automatic_reply_releases<T>(
        &self,
        change: impl FnOnce(&mut AutomaticReplyReleases) -> T,
    ) -> T {
        blocking(|| {
            #[cfg(not(test))]
            let mut state = self.inner.lock().unwrap();
            #[cfg(test)]
            let mut state = self.observed_automatic_lock();
            change(&mut state.store.automatic_reply_releases)
        })
    }

    #[cfg(test)]
    fn observed_automatic_lock(&self) -> std::sync::MutexGuard<'_, HandleState> {
        match self.inner.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                // This is an actual attempt on THIS handle's mutex, inside
                // the accessor's normal blocking boundary, not task entry.
                self.automatic_lock_waits
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.inner.lock().unwrap()
            }
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("poisoned Store mutex"),
        }
    }

    /// Why the store could not be saved last time, or could not be read.
    pub fn error(&self) -> Option<String> {
        self.inner.lock().unwrap().error()
    }
}

/// Runs a save, which waits for the file lock and syncs to disk, telling a
/// multi-threaded runtime to move its other tasks off this worker first.
fn blocking<T>(save: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(save)
        }
        _ => save(),
    }
}

mod aliases;
pub use aliases::{AgentAlias, RetiredAlias};
pub mod session_refresh;

#[cfg(test)]
mod tests;
