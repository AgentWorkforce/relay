//! What is known about a session beyond its state: small, rarely changing
//! facts on its `sessions.list` row, and the rest from `sessions.details`.
//! Read-only and for this computer only: nothing here is published to the
//! workspace.

use crate::relay::state::SpawnedBy;
use crate::relay::store::Target;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The git checkout a session's directory is in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionGit {
    /// The checkout's top folder.
    pub root: String,
    /// Absent when no branch is checked out, or it is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The commit, only when no branch is checked out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// A linked worktree, not the repository's main checkout.
    pub worktree: bool,
}

/// The Relay node of the computer a session runs on. Its id belongs to one
/// workspace and changes when the computer enrolls again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionNode {
    pub id: String,
    pub name: String,
}

/// Something outside the session that its agent recorded a link to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionLink {
    pub kind: SessionLinkKind,
    pub url: String,
    /// Absent when the session is linked to it and no more is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<SessionLinkRole>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "other"))]
pub enum SessionLinkKind {
    PullRequest,
    Other,
}

/// What a session did to what it is linked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionLinkRole {
    /// It made it.
    Creator,
    /// It changed it or acted on it. No agent's records show this yet.
    Contributor,
}

/// What started a session: another session, a Relay agent, or both.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionStartedBy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Target>,
    /// It may have no session on this computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<SpawnedBy>,
}

/// A part of [`SessionDetails`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "unknown"))]
pub enum SessionDetail {
    Edits,
    Uncommitted,
    Tasks,
    Usage,
    Permissions,
    /// One added later: a core that lacks it answers the others.
    #[serde(other)]
    Unknown,
}

/// `sessions.details`'s parameters.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SessionDetailsParams {
    pub target: Target,
    /// The parts to read; each costs its own work.
    pub include: Vec<SessionDetail>,
}

/// `sessions.details`'s result, read when asked. A part that was asked for
/// and is absent is not known.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionDetails {
    /// The files this session changed, from its agent's own records. Only a
    /// core with a session history (the desktop app's) has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits: Option<SessionEdits>,
    /// Everything uncommitted in the session's checkout, whoever changed it.
    /// A new folder is one entry, ending in `/`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted: Option<Vec<FileChange>>,
    /// The agent's own to-do list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<Vec<SessionTask>>,
    /// Only a core with a session history has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SessionUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<SessionPermissions>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionEdits {
    pub files: Vec<FileChange>,
    /// `false` when the session may have changed files that were not seen.
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileChange {
    /// Absolute.
    pub path: String,
    pub change: FileChangeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "unknown"))]
pub enum FileChangeKind {
    Created,
    Modified,
    Deleted,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionTask {
    pub title: String,
    pub status: SessionTaskStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "unknown"))]
pub enum SessionTaskStatus {
    Pending,
    InProgress,
    Completed,
    Unknown,
}

/// Tokens over the whole session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionUsage {
    /// Without cache reads.
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Only a cost the agent itself recorded, never an estimate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cost_usd: Option<f64>,
}

/// What the agent may do without asking, in its provider's own words, such
/// as `bypassPermissions` or `never`. Show them; do not compare providers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SessionPermissions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
}
