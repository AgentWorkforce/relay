//! Agents on this computer: its sessions, their registrations, settings and
//! delivery activity.

use crate::relay::delivery::DeliveryActivity;
use crate::relay::push::PushState;
use crate::relay::store::Target;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

/// The schema of a value that must be present but may be `null`.
fn nullable<T: JsonSchema>(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    generator.subschema_for::<Option<T>>()
}

/// An `Option` that must be present, `null` meaning `None`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

/// `sessions.list`'s result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LocalSessions {
    pub sessions: Vec<LocalSession>,
    /// True until every provider was looked at once since this core started,
    /// or 15 seconds have passed: a session missing meanwhile may only not
    /// have been found yet, and a slower provider's can still follow. A
    /// `sessions` invalidation follows when it ends. Absent otherwise, and
    /// in older cores.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub discovering: bool,
}

/// What holds a Claude Code session's transcript now. Claude Desktop
/// resumes a session in a process of its own, so Claude Code refuses
/// `claude --desktop --resume` while anything holds it; only the holder
/// hands the session over itself. Absent for a session nothing holds, for
/// every other provider, and in older cores.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionHolder {
    /// A session a person types in. It hands over with `/desktop`.
    Interactive,
    /// A headless process: `-p`/`--print`, a structured JSON pipe, or an
    /// SDK session. Claude Code's own advice for one is `claude agents`.
    Background,
}

/// A session on this computer, with its registration when it has one.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema, Deserialize)]
pub struct LocalSession {
    pub target: Target,
    pub title: String,
    /// Git repository name when local metadata is available, otherwise a
    /// safe working-directory hint. Relay controller roots have no project.
    pub project: Option<String>,
    pub directory: Option<String>,
    /// Whether the session can take a message now; a registered session
    /// discovery no longer finds is listed with `false`.
    pub live: bool,
    /// Registration/transport presence is not proof that the model can
    /// receive a message. Absent on older cores and when no wait is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_wait: Option<String>,
    /// Whether discovery found the session's process on this computer:
    /// `false` for a registered session that has ended, and for a recent
    /// Codex thread shown to have no process. While that cannot be shown (a
    /// Codex that could not be read, or one open without naming its thread),
    /// it stays `true`. A session that runs but is not `live` cannot take a message yet (a Grok TUI without its
    /// leader, an OpenCode window opened before the plugin). Clients treat a
    /// missing value (an older core) as running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    /// What holds this session's transcript, for a session that can be
    /// held at all (see [`SessionHolder`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<SessionHolder>,
    pub updated_at_ms: Option<i64>,
    /// Absent when its records do not say, and in older cores, as are the
    /// other facts below. They are read in the background, so a session can
    /// be listed a few seconds before they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    /// The git checkout `directory` is in. Absent when it is in none, too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<SessionGit>,
    /// The Relay node of the computer it runs on, whether or not that node
    /// started it. Absent when this computer has none in the workspace, and
    /// for a session that runs elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<SessionNode>,
    /// What its agent recorded links to, oldest first. Empty means none was
    /// found; absent, that this agent's links are not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<SessionLink>>,
    /// The model of its latest turn, as its provider names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What started it. Absent when a person did, or it is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_by: Option<SessionStartedBy>,
    /// The app a person chats with the session in, when it is not the
    /// provider's own: `conductor` or `paseo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Local presentation only. Missing on older cores and rows without a current observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_status: Option<crate::relay::session_status::SessionWorkStatus>,
    pub registration: Option<SessionRegistration>,
    /// The name `agents.register` uses without one.
    pub suggested_name: String,
}

impl LocalSession {
    /// The uploader row this discovered session belongs to. Claude Code on
    /// the web has a remote transcript under Claude's history source; a
    /// Claude app cloud session still has no transcript to join.
    pub fn upload_key(&self) -> Option<String> {
        if self.target.kind == crate::relay::store::SessionKind::ClaudeCloud
            && self.host.as_deref() == Some(crate::relay::claude_web::HOST)
        {
            let id = crate::relay::claude_web::web_session_id(&self.target)
                .unwrap_or_else(|| self.target.id.clone());
            return Some(format!("{}:{id}", self.target.kind.source()));
        }
        self.target.upload_key()
    }
}

/// Launches a provider endpoint owned by the probe. Endpoint, process,
/// socket and credentials are intentionally not accepted from the caller.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedLaunchParams {
    pub kind: crate::relay::store::SessionKind,
    pub executable: String,
    pub directory: String,
    pub session_id: String,
}

/// Registers an already-open Grok session. The probe finds the leader
/// itself; a process, socket, endpoint or credential is never accepted.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExistingRegisterParams {
    pub kind: crate::relay::store::SessionKind,
    pub session_id: String,
    /// The session's working directory, which `session/load` must accept.
    pub directory: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema, Deserialize)]
pub struct ManagedSessionStarted {
    pub target: Target,
    pub title: String,
    pub directory: Option<String>,
}

/// A session's registration, as `sessions.list` reports it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, JsonSchema, Deserialize)]
pub struct SessionRegistration {
    /// The name the agent was registered with, which it keeps while on the
    /// relay.
    pub name: String,
    /// The name it was renamed to, if any: another name that reaches it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub address: String,
    pub added_by_session: bool,
    pub push: Option<PushState>,
    /// For an agent Agent Relay spawned here: what may be done with it.
    /// Absent for every other session and in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<super::spawned::SessionSpawn>,
    /// Relay messages waiting without session progress past the threshold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_stall: Option<crate::relay::claude::inbox::InboxStall>,
}

/// `agents.list`'s result.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema, Deserialize)]
pub struct Agents {
    pub agents: Vec<LocalAgent>,
    /// Agents that left the relay because their session was archived,
    /// newest first.
    #[serde(default)]
    pub archived: Vec<ArchivedAgent>,
}

/// An agent that left the relay because its session was archived; its
/// name was released.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema, Deserialize)]
pub struct ArchivedAgent {
    pub name: String,
    pub address: String,
    pub target: Target,
    pub title: String,
    /// ISO-8601, seconds precision.
    pub archived_at: String,
}

/// An agent on the relay from this computer.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema, Deserialize)]
pub struct LocalAgent {
    /// The name the agent was registered with, which it keeps while on the
    /// relay. Agent methods take this name.
    pub name: String,
    /// The name it was renamed to, if any: another name that reaches it,
    /// shown in its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub address: String,
    pub target: Target,
    pub title: String,
    /// The repository (`owner/name`) the agent's session is in, when
    /// `auto_join_repositories` named it at registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// ISO-8601, seconds precision.
    pub registered_at: String,
    pub added_by_session: bool,
    /// `true` always answers, `false` never, `null` only when the session
    /// cannot answer itself; for Pi and Oh My Pi sessions `null` never.
    pub reply_with_final_answer: Option<bool>,
    pub webhook: Option<AgentWebhook>,
    pub integrations: Vec<AgentIntegration>,
    pub push: Option<PushState>,
    /// Why this agent's delivery queue could not be read.
    pub delivery_error: Option<String>,
    /// For an agent Agent Relay spawned here: its place and lifecycle.
    /// Absent for every other agent and in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<crate::relay::state::SpawnedAgentState>,
    /// Relay messages waiting behind a silent Codex turn or unread in a
    /// terminal Claude Code inbox past the threshold. Absent otherwise and
    /// in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_stall: Option<crate::relay::claude::inbox::InboxStall>,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema, Deserialize)]
pub struct AgentWebhook {
    pub id: String,
    pub url: String,
}

/// The webhook as listed: never its bearer token.
impl From<&crate::relay::store::Webhook> for AgentWebhook {
    fn from(webhook: &crate::relay::store::Webhook) -> AgentWebhook {
        AgentWebhook {
            id: webhook.id.clone(),
            url: webhook.url.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema, Deserialize)]
pub struct AgentIntegration {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_types: Vec<String>,
    pub provider: String,
    pub resource: String,
    pub ready: bool,
}

impl From<&crate::relay::store::Integration> for AgentIntegration {
    fn from(value: &crate::relay::store::Integration) -> Self {
        Self {
            provider: value.provider.clone(),
            resource: value.resource.clone(),
            event_types: value.effective_event_types().to_vec(),
            ready: value.ready == Some(true),
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct RegisterParams {
    pub target: Target,
    /// Without one, the session's suggested name.
    pub name: Option<String>,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct NameParams {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct RenameParams {
    pub name: String,
    pub new_name: String,
}

#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct Renamed {
    /// The name asked for: the alias, or the agent's own name when the
    /// alias was removed.
    pub name: String,
    pub address: String,
    /// The alias this rename replaced, if it had one. It keeps forwarding
    /// what is sent to it for 24 hours, then is released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct TestMessageParams {
    pub name: String,
    pub text: Option<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct TestMessageSent {
    pub message_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct ReplySettingParams {
    pub name: String,
    /// `true` always answers, `false` never, `null` only when the session
    /// cannot answer itself; for Pi and Oh My Pi sessions `null` never.
    /// Required.
    #[serde(deserialize_with = "present")]
    #[schemars(schema_with = "nullable::<bool>", required)]
    pub enabled: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct CreatedWebhook {
    pub id: String,
    pub url: String,
    /// Only to the call that created the webhook.
    pub secret: Option<String>,
    /// Whether this call created it.
    pub created: bool,
}

#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct RevokedWebhook {
    pub already_deleted: bool,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct IntegrationParams {
    /// Exact provider event names for subscribe; omitted means all events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_types: Vec<String>,
    pub name: String,
    pub provider: String,
    pub resource: String,
}

/// A subscription made or undone.
#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema, Deserialize)]
pub struct IntegrationChange {
    /// Effective exact provider event filter; omitted means all events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_types: Vec<String>,
    pub subscribed: bool,
    pub provider: String,
    pub resource: String,
    /// The relayfile paths a subscription delivers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path_glob: Option<String>,
    /// Nothing was left to undo.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub already_unsubscribed: bool,
}

mod settings;
pub use settings::{
    history_retention, AgentSettingsChange, ClaudeConfigDir, ClaudeConfigDirChange, CodexHome,
    CodexHomeChange, OrganizationPolicyState, QuestionCoverage, QuestionCoverageState,
    SettingsChange, SettingsValues, SpawnHarnessSettings, TrustedWorkspaceMember, WorkspaceLeader,
    WorkspaceLeaders,
};

#[derive(Clone, Debug, Default, Deserialize, JsonSchema, Serialize)]
pub struct LimitParams {
    pub limit: Option<usize>,
}

/// `activity.list`'s result, newest first.
#[derive(Clone, Debug, Serialize, JsonSchema, Deserialize)]
pub struct ActivityLog {
    pub activity: Vec<DeliveryActivity>,
}

/// Request a fresh focus target. No client-supplied path, pid or URL.
/// Superseded by `sessions.surfaces`, whose `focus` surface has the same plan;
/// kept for released clients.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionNavigationParams {
    pub target: Target,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "unavailable"))]
pub enum SessionNavigationAction {
    Unavailable,
    FocusTerminal,
    OpenLink,
}

/// A point-in-time hint for the native client, never a launch instruction.
/// Recheck the process incarnation and unique pane before focusing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionNavigation {
    pub action: SessionNavigationAction,
    pub runtime: Option<String>,
    pub pid: Option<i32>,
    pub process_start: Option<u64>,
    pub tty: Option<String>,
    pub url: Option<String>,
}

impl SessionNavigation {
    pub fn unavailable() -> Self {
        Self {
            action: SessionNavigationAction::Unavailable,
            runtime: None,
            pid: None,
            process_start: None,
            tty: None,
            url: None,
        }
    }
    /// The process to focus, as a `focus` surface carries it.
    pub(crate) fn process(&self) -> Option<SessionFocus> {
        Some(SessionFocus {
            runtime: self.runtime.clone(),
            pid: self.pid?,
            process_start: self.process_start?,
            tty: self.tty.clone(),
        })
    }
    pub(crate) fn terminal(p: &crate::relay::process::ProcessInfo) -> Self {
        Self {
            action: SessionNavigationAction::FocusTerminal,
            pid: Some(p.pid),
            process_start: Some(p.start),
            ..Self::unavailable()
        }
    }
    pub(crate) fn link(p: &crate::relay::process::ProcessInfo, url: String) -> Self {
        Self {
            action: SessionNavigationAction::OpenLink,
            url: Some(url),
            ..Self::terminal(p)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_registration_accepts_no_process_socket_or_binding() {
        let base = serde_json::json!({
            "kind": "grok-open",
            "session_id": "01a0fe0c-8b26-7ec2-ad2f-bab882c091f4",
            "directory": "/workspace"
        });
        assert!(serde_json::from_value::<ExistingRegisterParams>(base.clone()).is_ok());
        for forbidden in [
            "pid",
            "leader_pid",
            "socket",
            "socket_path",
            "executable",
            "credential_reference",
            "binding",
            "workspace_id",
            "owner_id",
        ] {
            let mut value = base.clone();
            value[forbidden] = serde_json::json!("attacker-controlled");
            assert!(
                serde_json::from_value::<ExistingRegisterParams>(value).is_err(),
                "{forbidden}"
            );
        }
    }

    #[test]
    fn managed_launch_accepts_no_endpoint_process_or_credentials() {
        let base = serde_json::json!({
            "kind": "opencode",
            "executable": "/usr/local/bin/opencode",
            "directory": "/workspace",
            "session_id": "ses_exact"
        });
        assert!(serde_json::from_value::<ManagedLaunchParams>(base.clone()).is_ok());
        for forbidden in [
            "endpoint",
            "pid",
            "socket",
            "password",
            "credential_reference",
        ] {
            let mut value = base.clone();
            value[forbidden] = serde_json::json!("attacker-controlled");
            assert!(
                serde_json::from_value::<ManagedLaunchParams>(value).is_err(),
                "{forbidden}"
            );
        }
    }
}

mod session_details;
pub use session_details::{
    FileChange, FileChangeKind, SessionDetail, SessionDetails, SessionDetailsParams, SessionEdits,
    SessionGit, SessionLink, SessionLinkKind, SessionLinkRole, SessionNode, SessionPermissions,
    SessionStartedBy, SessionTask, SessionTaskStatus, SessionUsage,
};

mod session_titles;
pub use session_titles::{
    SessionTitleCapability, SessionTitleIdentity, SessionTitleSetParams, SessionTitleUpdated,
};

mod session_surface;
pub use session_surface::{
    SessionFocus, SessionResumeCommand, SessionSurface, SessionSurfaceKind, SessionSurfaceReason,
    SessionSurfaces, SessionSurfacesParams,
};
