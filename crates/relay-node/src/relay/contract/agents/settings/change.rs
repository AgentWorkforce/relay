//! Change payload for shared client settings (`super::SettingsValues`).

use super::{ClaudeConfigDirChange, CodexHomeChange, SpawnHarnessSettings};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;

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
