//! The watched Claude Code config folders and Codex homes, and changes to
//! them.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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
