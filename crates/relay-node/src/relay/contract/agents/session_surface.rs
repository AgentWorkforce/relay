//! `sessions.surfaces`: the surfaces where a session can be reached in its own
//! harness, or why it cannot be. Read-only data: Relay never focuses a
//! window, opens a link or starts a command to answer it; the native apps do
//! that, and recheck the session first.

use super::SessionHolder;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A session by its catalog identity, as `sessions.title.capability` takes
/// it: its source (`claude`, `codex`, `capy`) and its session id. No
/// client-supplied path, command or URL.
#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSurfacesParams {
    pub source: String,
    pub session_id: String,
}

/// `sessions.surfaces`'s result.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema, Serialize)]
pub struct SessionSurfaces {
    /// One entry per surface the session's harness has, available or
    /// not, in the order an app offers them. A way its harness does not have
    /// at all (an app link for Grok) is left out.
    pub surfaces: Vec<SessionSurface>,
    /// Whether the session is running on this computer now: discovery found
    /// it running, or its facet found a process holding it (an `in_use`
    /// surface); `null` when it is not this computer's to say (a cloud session, one on
    /// another computer).
    pub running: Option<bool>,
    /// What holds the session's transcript, where its harness says
    /// (`sessions.list`'s `holder`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<SessionHolder>,
}

/// One surface of a session.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema, Serialize)]
pub struct SessionSurface {
    pub kind: SessionSurfaceKind,
    /// What its button says, such as `Resume in Codex`.
    pub label: String,
    pub available: bool,
    /// Why it is not available; `null` when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SessionSurfaceReason>,
    /// A sentence to show with an unavailable option: for `other_computer`,
    /// it names that computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// For `app` and `web`: the link to open. For `focus`: the link that brings
    /// the session forward in its app; without one, its window is a terminal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// For `terminal`: the command that resumes the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<SessionResumeCommand>,
    /// For `focus`: the process whose window to bring forward. Absent in
    /// cores that answered only `sessions.navigation` with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<SessionFocus>,
}

/// The process behind a `focus` surface, as a point-in-time hint: ask again at
/// click time, and check `pid` and `process_start` (and, in a terminal, that one
/// tab or pane alone has it) before focusing. Never a reason to start anything.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema, Serialize)]
pub struct SessionFocus {
    /// What runs the session, more exactly than its kind: `claude-terminal`,
    /// `claude-desktop-local`, `codex-desktop`.
    pub runtime: Option<String>,
    pub pid: i32,
    /// When `pid` started, as the operating system counts it, to recognize a
    /// reused one.
    pub process_start: u64,
    /// The terminal's device, when the surface is a terminal and it is known.
    pub tty: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSurfaceKind {
    /// Bring the running session to the front, as `url` and `focus` say. Asked
    /// again at click time.
    Focus,
    /// A deep link into the harness's own desktop app.
    App,
    /// Resume the session in a new terminal.
    Terminal,
    /// The session's page on the web, for a cloud session.
    Web,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
#[schemars(extend("x-fallback" = "unknown"))]
pub enum SessionSurfaceReason {
    /// A cloud session (Claude on the web, Devin Cloud, Cursor Cloud, Capy,
    /// Replicas): only its web page, when it has one, can open it.
    Remote,
    /// It runs on another computer on the relay, which `detail` names.
    OtherComputer,
    /// The harness is not installed, or not usable, here.
    NotInstalled,
    /// The harness records nothing that can bring the session back.
    NoResume,
    /// The session was deleted, or archived where it cannot be resumed.
    Ended,
    /// Something on this computer holds the session now, and a second
    /// client would compete with it: focus it instead.
    InUse,
    /// Not enough evidence to say. Relay refuses rather than guesses.
    Unknown,
}

/// A command line that resumes a session, as plain data: the app picks the
/// terminal and starts it there.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema, Serialize)]
pub struct SessionResumeCommand {
    /// The executable's absolute path, then its arguments.
    pub argv: Vec<String>,
    /// The folder to start it in, when the harness needs one.
    pub directory: Option<String>,
    /// Variables to set for it, beyond the app's own environment: only those
    /// that pick the harness's home and store (`CLAUDE_CONFIG_DIR`,
    /// `CODEX_HOME`, `CODEX_SQLITE_HOME`, `GROK_HOME`, OpenCode's
    /// `XDG_DATA_HOME`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}
