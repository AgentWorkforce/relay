use super::date_fields::{null_as_default, optional_timestamp, timestamp};
use super::{AgentAlias, Integration, RetiredAlias, SessionKind, SpawnOrigin};
use crate::relay::workspace::Secret;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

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
            // Only an installed, trusted extension can own a routable external target.
            SessionKind::External => crate::relay::harness::extension::owner(self).is_some(),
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
    /// Local native-input instance. Assigned on registration, retained on
    /// renewal, and never an authority grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_input_generation: Option<String>,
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
    /// The original Relaycast session binding retained when Claude Code's
    /// `/clear` moves this registration to a successor conversation. Older
    /// moved rows lack this proof and cannot use owner recovery.
    #[serde(
        rename = "registeredTarget",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub registered_target: Option<Target>,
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
    /// Follow a verified Claude `/clear` without losing the session binding
    /// Relaycast stored when this agent was registered. The first transition
    /// is the only one that can establish that original binding; older rows
    /// already moved without one remain unproven.
    pub(crate) fn follow_clear(&mut self, old: &Target, new: &Target, at_ms: i64) {
        if self.cleared.is_none() {
            self.registered_target = Some(old.clone());
        }
        self.target = new.clone();
        self.cleared = Some(at_ms);
        self.missing_since = None;
    }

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
