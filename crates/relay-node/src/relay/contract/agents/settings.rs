//! Settings shared by every native client.

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;

/// The values `history_retention_days` takes: days of local session history
/// this computer keeps, or [`FOREVER`](history_retention::FOREVER).
pub mod history_retention {
    pub const SETTING: &str = "history_retention_days";

    /// Days kept unless the person changes it.
    pub const DEFAULT_DAYS: u32 = 30;

    /// The setting's value for keeping history forever.
    pub const FOREVER: u32 = 0;

    /// Every value the setting takes, in the order Settings offers them.
    pub const CHOICES: [u32; 4] = [7, 30, 90, FOREVER];
}

/// Every setting. Those an extension owns are absent when the core runs
/// without it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingsValues {
    /// Sessions may put themselves on the relay.
    pub allow_self_registration: bool,
    /// Newly found live sessions are registered.
    pub auto_activate: bool,
    /// Your messages from the phone continue a Claude Code session as your
    /// own turns. On unless turned off, once this computer's ownership is
    /// verified; absent on cores without the native bridge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_claude_handoff: Option<bool>,
    /// Whether the native Claude bridge is verified on this platform. Read only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_claude_handoff_supported: Option<bool>,
    /// Your messages from the phone continue other supported sessions as
    /// your own turns. On unless turned off, once ownership is verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_native_continuation: Option<bool>,
    /// Whether this platform has verified native continuation adapters. Read only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mobile_native_continuation_supported: Option<bool>,
    /// Agent Relay may start agents on this computer, headless
    /// (`relay::spawn`). On unless turned off. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_spawns: Option<bool>,
    /// Spawned Codex runs without its sandbox; off keeps it to its
    /// workspace. On unless turned off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_full_access_codex: Option<bool>,
    /// Spawned Claude skips permission prompts; off lets it edit files and
    /// sends anything else that would ask to be answered remotely. On unless
    /// turned off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_full_access_claude: Option<bool>,
    /// Workspace owners and admins may spawn here too, not only this
    /// computer's owner; advertised as `teammates` and enforced by Cloud.
    /// Off unless turned on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_allow_teammates: Option<bool>,
    /// Allow verified spawning agents to send native input; on by default.
    /// Once this computer's ownership is verified, the agent that spawned
    /// a session then directs it with the person's authority, changes to
    /// permissions, instructions and configuration included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_native_input: Option<bool>,
    /// The agent that spawned a session may answer its permission and
    /// approval requests by direct message, as the machine owner may; the
    /// first answer counts. While it is on, a non-interactive spawn's
    /// approvable requests are sent to the spawning agent only, not also to
    /// the machine owner, unless the spawning agent is gone or Relaycast
    /// records none, or lookups of it keep failing. Turned off, they go to
    /// the machine owner instead. `interactive` spawns, and choices, forms,
    /// input and local verification, always go to the machine owner. Needs `spawn_native_input`. On unless the machine owner
    /// turns it off. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_requester_approvals: Option<bool>,
    /// Whether workspace leaders may approve or deny permission requests of
    /// agents spawned on this computer. A listed leader's direct message
    /// may approve or deny an open approvable request, as the machine owner
    /// could; choices, forms, input and local verification stay with the
    /// owner. Neither `spawn_requester_approvals` nor the spawn's approval
    /// profile limits it: an `interactive` spawn's approve/deny requests go
    /// to the leaders too. Needs `spawn_native_input`. Off unless the
    /// machine owner turns it on. Absent in older cores, and on a gate-only
    /// install, where it cannot work and turning it on is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_leader_approvals: Option<bool>,
    /// Whether this computer's spawn node advertises how much of each
    /// harness's subscription its login has left (percent used per limit
    /// window and when each resets), so agents can spawn where a plan has
    /// room. On unless turned off; an agent may turn it off, only the
    /// person turns it on. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_share_usage: Option<bool>,
    /// Whether a Claude spawn that names no account starts on the shared,
    /// signed-in Claude login with the most usage left
    /// (`spawn::account::AccountChooser`). On unless turned off. Owned by
    /// the desktop's chooser: absent in a core without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_account_most_usage_claude: Option<bool>,
    /// The same for a Codex spawn and the shared, signed-in Codex homes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_account_most_usage_codex: Option<bool>,
    /// Whose delegates' approvals this computer's sessions accept: `off`,
    /// `own_owner` (delegates of the person who owns this computer or the
    /// spawn) or `code_owners` (also delegates of any code owner of each
    /// action's target). A delegate is an agent an owner named in Agent Relay Cloud
    /// to relay their approval for named actions; with a choice other than
    /// `off`, a message carrying such an approval that Cloud attests is
    /// delivered with a `[delegate approval: …]` line naming those actions
    /// only. `code_owners` unless the person changes it; only the person may
    /// widen it. Absent in older cores, and on a gate-only install, where it
    /// cannot work and only `off` is taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegated_approvals_from: Option<String>,
    /// Whether the machine owner's delegates may approve or deny permission
    /// requests of agents spawned on this computer. A delegate's 1:1 direct
    /// message `approve <ref>` or `deny <ref>` whose owner approval Agent
    /// Relay Cloud attests as one `prompt_approval` action naming this
    /// session and request answers it, as the machine owner could, Codex
    /// extra-permission requests included; choices, forms, input and local
    /// verification stay with the owner. Independent of
    /// `spawn_leader_approvals` and `spawn_native_input`; needs
    /// `delegated_approvals_from` other than `off`. On unless the person
    /// turns it off. Absent in older cores, and on a gate-only install,
    /// where it cannot work and turning it on is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_delegate_approvals: Option<bool>,
    /// The workspace's leaders as Relaycast last listed them
    /// (`GET /v1/workspace/leaders`): a leader's direct message to a
    /// spawned agent (with `spawn_native_input` on) or to a Claude Code
    /// session with `teammate_native_input` on is native input, and with
    /// `spawn_leader_approvals` on its approve/deny reply to a spawned
    /// session's open request is an answer. Read only;
    /// absent until the list has been read for the current workspace, and
    /// in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_leaders: Option<WorkspaceLeaders>,
    /// A teammate's direct message to a Claude Code session with Agent
    /// Relay's plugin starts a user turn, labelled with the sender; on by
    /// default. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teammate_native_input: Option<bool>,
    /// The most spawned agents this computer runs at once: 0 to 32, where 0
    /// (or no setting) means no limit. An idle agent keeps its place until
    /// it is released.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_max_agents: Option<u32>,
    /// The name Agent Relay lists this computer's spawn node under, and the
    /// machine half of every spawned agent's address (`name@<node name>`):
    /// lowercase letters, digits and dashes, at most 63 characters. Empty
    /// means the computer's own (`<machine prefix>-desktop`). The node is
    /// renamed under its own id, so its claim and agents stay with it; a
    /// name another node holds is refused and the node keeps its name
    /// (`spawn.name_note`). Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_node_name: Option<String>,
    /// How spawned Codex is paid for, as advertised to requesters:
    /// `unspecified`, `subscription` or `api`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_billing_codex: Option<String>,
    /// How spawned Claude is paid for, as `spawn_billing_codex`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_billing_claude: Option<String>,
    /// Owner/name keys of the repositories this computer offers spawned
    /// agents for, advertised as the node's `repo_keys`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_repositories: Option<Vec<String>>,
    /// Each known harness's spawn settings, by id: those its descriptor
    /// offers (`SpawnStatus.harness_descriptors`). Codex and Claude have
    /// the flat keys above as well. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn_harnesses: Option<BTreeMap<String, SpawnHarnessSettings>>,
    /// Question escalation, `off` or `on`; on unless turned off. On, a
    /// question a covered session asks its user (Claude Code, Codex, Devin,
    /// Copilot, OpenCode, Pi, Oh My Pi: see `question_escalation_coverage`) is
    /// sent over Agent Relay to `question_escalation_inbox` instead, the
    /// session keeps working, and the reply (`answer <ref> <n|text>`) is
    /// delivered to it; an unanswered question expires after 30 minutes. A
    /// question that cannot be sent is asked in the session as usual. Two
    /// OpenCode exceptions: an agent Agent Relay spawned waits for the
    /// answer as its tool's result, and a question that cannot be sent, is
    /// turned off or expires is answered with no answer so it goes on; in a
    /// person's managed session the question also stays in OpenCode's
    /// dialog and the first answer wins. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_escalation: Option<String>,
    /// The agent escalated questions go to, by name; empty means the
    /// owner's person identity. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_escalation_inbox: Option<String>,
    /// Where question escalation works, in words: written from
    /// `question_escalation_coverage`. Read-only; absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_escalation_status: Option<String>,
    /// How far question escalation reaches each kind of session, by its
    /// kind (`claude-terminal`, `codex`, `cursor-cli`, ...): a state the
    /// apps switch on and a short reason they may show. One entry per kind
    /// this core knows. Read-only; absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_escalation_coverage: Option<BTreeMap<String, QuestionCoverage>>,
    /// Whether Agent Relay's Claude Code SessionStart hook is installed in
    /// each known Claude login's `settings.json`. Off unless turned on.
    /// Absent when no Claude login directory exists. The hook never
    /// registers a session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_session_hook: Option<bool>,
    /// Claude Code's `crossSessionInbound`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_delivery: Option<bool>,
    /// The organization's `crossSessionInbound`, which a user setting cannot
    /// override; read-only, and absent when the organization sets none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_delivery_managed: Option<String>,
    /// Every Claude Code config folder whose sessions this computer finds
    /// and uploads, the desktop's own first; read-only here, and
    /// `claude_config_dirs` in a change sets the folders added in Settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_config_dirs: Option<Vec<ClaudeConfigDir>>,
    /// Whether Claude Code cloud sessions on claude.ai are listed and
    /// uploaded, read with Claude Code's own login in `~/.claude` (on macOS,
    /// its Keychain item). Off unless turned on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_cloud_sessions: Option<bool>,
    /// Every Codex home (`CODEX_HOME`) this computer watches, the desktop's
    /// own first; read-only here, and `codex_homes` in a change sets the
    /// homes added in Settings. Absent from an older core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_homes: Option<Vec<CodexHome>>,
    /// Whether Agent Relay sends usage analytics (`telemetry`). On unless
    /// turned off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analytics_enabled: Option<bool>,
    /// Contractor access: a workspace owner grants a contractor's seat
    /// scoped access to the workspace's services. Off unless turned on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contractor_access: Option<bool>,
    /// Grok's `[cli] use_leader`: whether the sessions Grok opens run on its
    /// shared leader, the only route into a running Grok session. Absent
    /// where Grok has never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grok_leader: Option<bool>,
    /// Whether Agent Relay's OpenCode plugin is installed in OpenCode's
    /// global `plugins/`, the route into a plain OpenCode session. Absent
    /// where OpenCode has never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_plugin: Option<bool>,
    /// Whether Agent Relay's Pi extension is installed in Pi's global
    /// `extensions/`, the route into a Pi session. The desktop's core
    /// installs it at start unless it was turned off; a core `relay init`
    /// manages installs it only when this is turned on. Absent where Pi has
    /// never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_extension: Option<bool>,
    /// Whether an open Pi session joins the relay by itself while
    /// `auto_activate` is on. Off unless turned on (`relay init` turns it on
    /// for a person who chose Pi): with it off, a Pi session joins only when
    /// added. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_auto_activate: Option<bool>,
    /// Whether an open OpenCode session joins the relay by itself while
    /// `auto_activate` is on. Off unless turned on (`relay init` turns it on
    /// for a person who chose OpenCode): with it off, an OpenCode session
    /// joins only when added. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opencode_auto_activate: Option<bool>,
    /// Whether each registered session gets a send token, carried in the
    /// reply commands handed to that session, that names it on the session
    /// socket when its tool runs under a host process holding several
    /// sessions (a Codex app-server, an OpenCode, a Cursor window). Off
    /// unless the person turns it on; tokens are kept in memory and change
    /// when the core restarts or the session registers again. Absent in
    /// older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_send_tokens: Option<bool>,
    /// Whether a message waiting for an Aside chat on the relay may open the
    /// Aside browser on this computer when it is closed. Off unless the
    /// person turns it on: the message then waits until they open Aside. Of
    /// this computer only, and never applied to a chat that is not on the
    /// relay. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aside_open_to_deliver: Option<bool>,
    /// Whether Agent Relay lists the agents of the local OpenClaw Gateway
    /// and delivers to them, each relay sender in a session of its own.
    /// Absent where OpenClaw is not set up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openclaw_gateway: Option<bool>,
    /// The version of the local OpenClaw Gateway while it is on and cannot
    /// limit relay sessions (older than 2026.8.1): its relay senders then
    /// get the agent's usual tools. Read-only; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openclaw_unlimited_version: Option<String>,
    /// Relay senders (names or exact addresses) trusted like the person:
    /// their messages reach the person's own OpenClaw and Hermes instead of
    /// an answer-only session. Absent where neither is set up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_relay_senders: Option<Vec<String>>,
    /// Whether the people in the workspace are trusted like the person too,
    /// by their person identity's Relaycast agent id (never their agents).
    /// On unless turned off. Absent where neither OpenClaw nor Hermes is set
    /// up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_workspace_members: Option<bool>,
    /// The people in the workspace trusted while `trust_workspace_members`
    /// is on, as Agent Relay Cloud lists them; read-only. Empty while it is
    /// off, signed out, or Cloud's list has not been read lately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_members: Option<Vec<TrustedWorkspaceMember>>,
    /// Whether Agent Relay lists the local Hermes home and delivers to it
    /// through its loopback API, each relay sender in a session of its own.
    /// Absent where Hermes has never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hermes_agent: Option<bool>,
    /// Whether Agent Relay's Codex Stop hook is in `~/.codex/hooks.json`, so
    /// relayed messages show in Conductor's Codex chats. Absent where
    /// Conductor has never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_stop_hook: Option<bool>,
    /// Whether relay messages show in agent chats. Off unless turned on: the
    /// agent reads each message from hidden history and the chat shows none
    /// of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_relay_messages: Option<bool>,
    /// Whether Agent Relay's lifecycle hooks are in Devin's `config.json`,
    /// so staged inbox messages reach the conversation. Absent where Devin
    /// has never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub devin_direct_delivery: Option<bool>,
    /// Whether Agent Relay's hooks are in Cursor CLI's `~/.cursor/hooks.json`,
    /// so a Cursor CLI session gets its messages at its next tool call or
    /// when its turn ends. Off unless turned on. Absent where Cursor CLI has
    /// never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor_direct_delivery: Option<bool>,
    /// Whether Agent Relay's lifecycle hooks are in Antigravity's
    /// `~/.gemini/config/hooks.json`, so an Antigravity conversation gets its
    /// messages between invocations or when its turn ends. Off unless turned
    /// on. Absent where Antigravity has never run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub antigravity_direct_delivery: Option<bool>,
    /// Whether agents registered from now on join #general, so its posts
    /// reach them as turns. Off unless turned on; agents already registered
    /// keep the channels they are in. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_join_general: Option<bool>,
    /// Repositories whose sessions join the relay by themselves, each
    /// `owner/name` or `owner/*`, matched against the session directory's
    /// git `origin` remote. Set by the organization, a matching session is
    /// put on the relay even with automatic activation off; otherwise it
    /// follows automatic activation as any session does. A matching agent's
    /// registration names its `repository`. Empty unless set. Absent in
    /// older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_join_repositories: Option<Vec<String>>,
    /// Days this computer keeps local session history: 7, 30 or 90, or 0
    /// to keep it forever. 30 unless changed. relayhistory removes older
    /// sessions from this computer; uploaded copies are not affected.
    /// Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_retention_days: Option<u32>,
    /// Whether the tools found here are connected once the person is signed
    /// in; nothing is written to a tool before. On unless turned off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_detected_tools: Option<bool>,
    /// Read-only: the tools signing in connects, by name (`Claude Code`, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detected_tools: Option<Vec<String>>,
    /// The latest settings changes agents made on the session socket
    /// (`PATCH /settings`), newest first. Read-only: a record, not a
    /// setting. Absent in older cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_changes: Option<Vec<AgentSettingsChange>>,
    /// Read-only: the settings the organization's workspace policy decides
    /// on this computer (`relay::settings_policy`). Absent when no policy
    /// applies. A record, not a setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization_policy: Option<OrganizationPolicyState>,
}

/// Whether question escalation reaches one kind of session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuestionCoverageState {
    /// Its questions go to the question inbox.
    Covered,
    /// Some of its sessions or questions do; `reason` says which.
    Partial,
    /// It can ask its person, but Agent Relay cannot take the question
    /// over yet; `reason` says why. Its questions are asked as usual.
    NotCovered,
    /// It has no question for its person to take over.
    NotApplicable,
}

/// Question escalation's reach for one kind of session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QuestionCoverage {
    pub state: QuestionCoverageState,
    /// Why, in words the apps may show as they are.
    pub reason: String,
}

/// What the organization's workspace policy does to this computer's
/// settings, by key, for Settings to label each row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OrganizationPolicyState {
    /// Settings the organization set: the person cannot change them. Settings
    /// labels each "This setting is set by your organization."
    pub locked: Vec<String>,
    /// Settings whose value came from the organization as a starting point
    /// the person may change. Settings labels each "Managed by your
    /// organization."
    pub defaults: Vec<String>,
    /// Settings the organization would turn on or widen but that only the
    /// person turns on: they apply only on a computer enrolled with the
    /// organization's consent for that setting, so here the person's own
    /// value stays and the organization sees the difference.
    pub mismatched: Vec<String>,
    /// Whether this computer was enrolled with the organization's consent.
    pub managed: bool,
}

/// One setting an agent changed on the session socket, as Settings shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentSettingsChange {
    /// When, as RFC 3339.
    pub at: String,
    /// The agent's name on the relay, or its session when it is not on it.
    pub by: String,
    /// The setting, as `settings.get` names it.
    pub key: String,
    /// The value before, as JSON text; absent when it had none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The value set, as JSON text.
    pub to: String,
}

/// One harness's spawn settings. In `settings.get`, each one the harness
/// offers; in a change, each one to change.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnHarnessSettings {
    /// Runs without the harness's own confinement (its sandbox or
    /// permission prompts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_access: Option<bool>,
    /// How it is paid for, as advertised to requesters: `unspecified`,
    /// `subscription` or `api`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<String>,
}

/// The workspace's leaders: agents whose direct messages a session takes
/// as native input (`relay::leaders`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceLeaders {
    /// The leader agents, matched by `agent_id` alone.
    pub leaders: Vec<WorkspaceLeader>,
    /// The name patterns the workspace set (`*grok`, `admin`); Relaycast
    /// resolves them into `leaders`, and the node never matches on them.
    pub patterns: Vec<String>,
}

/// One workspace leader.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceLeader {
    /// The leader's name, as shown in the line its messages carry.
    pub name: String,
    /// The leader's immutable agent id, which its messages must come from.
    pub agent_id: String,
}

/// One watched Claude Code config folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClaudeConfigDir {
    pub path: String,
    /// Why it is watched: `default` (the desktop's own), `sibling` (a
    /// `.claude-<name>` folder beside it), `environment`
    /// (`AGENT_RELAY_CLAUDE_CONFIG_DIRS`), `added` (in Settings) or
    /// `running` (a running Claude Code session's `CLAUDE_CONFIG_DIR`).
    pub origin: String,
    /// Its sessions may be put on the relay and uploaded. An unshared
    /// folder's sessions are not listed and never uploaded.
    pub shared: bool,
}

/// One watched Codex home (`CODEX_HOME`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodexHome {
    pub path: String,
    /// Why it is watched: `default` (`CODEX_HOME`, else `~/.codex`),
    /// `sibling` (a `.codex-<name>` folder beside it holding Codex state or
    /// a login), `environment` (`AGENT_RELAY_CODEX_HOMES`), `added` (in
    /// Settings) or `running` (a running Codex's `CODEX_HOME`).
    pub origin: String,
    /// Its sessions may be put on the relay. On unless turned off.
    pub shared: bool,
}

/// A change to one watched Codex home. Each choice is optional; one left
/// out is unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodexHomeChange {
    /// The home, as `codex_homes` lists it.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<bool>,
}

/// A change to one watched Claude Code config folder. Each choice is
/// optional; one left out is unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClaudeConfigDirChange {
    /// The folder, as `claude_config_dirs` lists it.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared: Option<bool>,
}

/// The settings to change; each is optional and never `null`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingsChange {
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub mobile_native_continuation: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub allow_self_registration: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub auto_activate: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub mobile_claude_handoff: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub accept_spawns: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_full_access_codex: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_full_access_claude: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_allow_teammates: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_native_input: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_requester_approvals: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_leader_approvals: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_share_usage: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_account_most_usage_claude: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_account_most_usage_codex: Option<bool>,
    /// Whose delegates' approvals this computer's sessions accept: `off`,
    /// `own_owner` (delegates of the person who owns this computer or the
    /// spawn) or `code_owners` (also delegates of any code owner of each
    /// action's target). A delegate is an agent an owner named in Agent Relay Cloud
    /// to relay their approval for named actions; with a choice other than
    /// `off`, a message carrying such an approval that Cloud attests is
    /// delivered with a `[delegate approval: …]` line naming those actions
    /// only. `code_owners` unless the person changes it; only the person may
    /// widen it. Absent in older cores, and on a gate-only install, where it
    /// cannot work and only `off` is taken.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "String")]
    pub delegated_approvals_from: Option<String>,
    /// Whether the machine owner's delegates may approve or deny permission
    /// requests of agents spawned on this computer. A delegate's 1:1 direct
    /// message `approve <ref>` or `deny <ref>` whose owner approval Agent
    /// Relay Cloud attests as one `prompt_approval` action naming this
    /// session and request answers it, as the machine owner could, Codex
    /// extra-permission requests included; choices, forms, input and local
    /// verification stay with the owner. Independent of
    /// `spawn_leader_approvals` and `spawn_native_input`; needs
    /// `delegated_approvals_from` other than `off`. On unless the person
    /// turns it off. Absent in older cores, and on a gate-only install,
    /// where it cannot work and turning it on is refused.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub spawn_delegate_approvals: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub teammate_native_input: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "u32")]
    pub spawn_max_agents: Option<u32>,
    /// A new name for this computer's spawn node, or `""` for the
    /// computer's own.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "String")]
    pub spawn_node_name: Option<String>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "String")]
    pub spawn_billing_codex: Option<String>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "String")]
    pub spawn_billing_claude: Option<String>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<String>")]
    pub spawn_repositories: Option<Vec<String>>,
    /// Changes the spawn settings of the harnesses named, each by id; a
    /// value left out is unchanged.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "BTreeMap<String, SpawnHarnessSettings>")]
    pub spawn_harnesses: Option<BTreeMap<String, SpawnHarnessSettings>>,
    /// Turns question escalation `on` or `off`: questions a covered session
    /// asks (`question_escalation_coverage`) go over Agent Relay to
    /// `question_escalation_inbox` instead of a dialog, and expire after 30
    /// minutes. An agent may turn it on or off; only the person (or fleet
    /// policy) sets `question_escalation_inbox`.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "String")]
    pub question_escalation: Option<String>,
    /// The agent name escalated questions go to: 1 to 128 characters with
    /// no control characters, trimmed. An empty string sends them to the
    /// owner's person identity again. Only the person (or fleet policy)
    /// sets it; an agent may clear it.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "String")]
    pub question_escalation_inbox: Option<String>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub direct_delivery: Option<bool>,
    /// First-run default: `true` turns direct delivery on unless the user's
    /// own Claude settings already name `crossSessionInbound` (`hold`
    /// included); `false` changes nothing. Write-only.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub direct_delivery_default: Option<bool>,
    /// The Claude Code config folders added in Settings, replacing the
    /// last list. Each must be an existing folder.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<String>")]
    pub claude_config_dirs: Option<Vec<String>>,
    /// Changes one watched folder, such as whether it is shared.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "ClaudeConfigDirChange")]
    pub claude_config_dir: Option<ClaudeConfigDirChange>,
    /// The Codex homes added in Settings, replacing the last list. Each
    /// must be an existing folder.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<String>")]
    pub codex_homes: Option<Vec<String>>,
    /// Changes one watched Codex home, such as whether it is shared.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "CodexHomeChange")]
    pub codex_home: Option<CodexHomeChange>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub claude_cloud_sessions: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub analytics_enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub contractor_access: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub grok_leader: Option<bool>,
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub opencode_plugin: Option<bool>,
    /// Installs (`true`) or removes (`false`) Agent Relay's Pi extension.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub pi_extension: Option<bool>,
    /// Whether open Pi sessions join by themselves while `auto_activate`
    /// is on.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub pi_auto_activate: Option<bool>,
    /// Whether open OpenCode sessions join by themselves while
    /// `auto_activate` is on.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub opencode_auto_activate: Option<bool>,
    /// Turns per-session send tokens on or off. Only the person turns it on.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub session_send_tokens: Option<bool>,
    /// Lets a waiting message open the Aside browser on this computer, or
    /// stops it. Only the person turns it on.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub aside_open_to_deliver: Option<bool>,
    /// Turns the OpenClaw Gateway route on or off.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub openclaw_gateway: Option<bool>,
    /// Replaces the relay senders trusted like the person.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<String>")]
    pub trusted_relay_senders: Option<Vec<String>>,
    /// Turns trusting the people in the workspace on or off.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub trust_workspace_members: Option<bool>,
    /// Turns the Hermes route on or off.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub hermes_agent: Option<bool>,
    /// Adds or removes Agent Relay's Claude Code SessionStart hook. The hook
    /// never registers a session.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub claude_session_hook: Option<bool>,
    /// Adds or removes Agent Relay's Codex Stop hook.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub codex_stop_hook: Option<bool>,
    /// Shows each relay message whole in agent chats (`true`), or hides it
    /// (`false`, the default): the agent still reads it from hidden history.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub show_relay_messages: Option<bool>,
    /// Adds or removes Agent Relay's lifecycle hooks in Devin's
    /// `config.json`.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub devin_direct_delivery: Option<bool>,
    /// Adds or removes Agent Relay's hooks in Cursor CLI's
    /// `~/.cursor/hooks.json`.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub cursor_direct_delivery: Option<bool>,
    /// Adds or removes Agent Relay's lifecycle hooks in Antigravity's
    /// `~/.gemini/config/hooks.json`.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub antigravity_direct_delivery: Option<bool>,
    /// Whether agents registered from now on join #general.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub auto_join_general: Option<bool>,
    /// Replaces the repositories whose sessions join the relay by
    /// themselves: each `owner/name` or `owner/*`, at most 200.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "Vec<String>")]
    pub auto_join_repositories: Option<Vec<String>>,
    /// How long this computer keeps local session history: 7, 30 or 90
    /// days, or 0 to keep it forever.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "u32")]
    pub history_retention_days: Option<u32>,
    /// Whether the tools found here are connected once signed in.
    #[serde(
        default,
        deserialize_with = "given",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(with = "bool")]
    pub connect_detected_tools: Option<bool>,
}

/// A value that may be absent but is never `null`.
fn given<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// A person in the workspace trusted like the person (`workspace_members`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TrustedWorkspaceMember {
    /// Their person identity's relay name.
    pub name: String,
    /// Their name in Agent Relay, when it differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}
