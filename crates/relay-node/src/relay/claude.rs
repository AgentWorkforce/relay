//! Claude sessions on this computer and the routes into them.
//!
//! - **Terminal sessions** (`claude-terminal`): Claude Code registers every
//!   session in `<claude home>/sessions/<pid>.json` and opens an inbox
//!   socket for cross-session messaging, authenticated by the token in the
//!   matching `<pid>.<hash>.key` (readable only by this user). A message is
//!   two JSON lines on that socket (see `peer_frames`). Claude Code labels
//!   it as coming from another session, keeps its own guardrail text around
//!   it, and may hold it for approval as `crossSessionInbound` says (see
//!   `claude_settings`).
//! - **Claude app sessions** (`claude-cloud`): the desktop app's folder
//!   sessions and claude.ai/code run on Anthropic's side; the documented way
//!   in is `claude --print --cloud <id>` under the user's own Claude sign-in.
//!   Nothing here reads Claude credentials.
//!
//! Processes are read through a `ProcessTable` and commands run through a
//! `CommandRunner`, so tests use fakes and never start a session or a CLI.

#[cfg(test)]
use crate::relay::contract::agents::SessionHolder;
use crate::relay::delivery::final_answer;
#[cfg(test)]
use crate::relay::inject::InjectOutcome;
use crate::relay::process::ProcessTable;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{is_uuid, SessionKind, Target};
#[cfg(test)]
use serde_json::Value;
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::sync::Mutex;
#[cfg(test)]
use std::time::Duration;

mod cloud;
mod config;
mod terminal;

pub use cloud::{
    advertises_json_result, cloud_arguments, cloud_sessions, decode_spaces, is_archived_refusal,
    send_outcome, send_to_cloud, send_to_cloud_with, supports_json_result, AgentEnvironment,
    CloudSession, CommandRunner, RunOutcome, SendOutcome, SystemRunner, SEND_TIMEOUT,
};
use config::cli_name;
pub use config::ClaudeConfig;
pub use terminal::{
    holder, host_owns_input, is_alive, is_conductor_chat, is_interactive_process,
    is_interactive_terminal, peer_frames, peer_token, read_registry, registry, send_to_terminal,
    terminal_session, terminal_sessions, PeerFrames, Registry, TerminalSession,
    KNOWN_PEER_PROTOCOL, MAX_LINE_BYTES,
};
use terminal::{sorted_entries, terminal_host, DRAIN_TIMEOUT, SOCKET_TIMEOUT};

// MARK: Discovery and final answers

/// Claude terminal and Claude app (cloud) sessions. A terminal session is
/// as recent as Claude Code's last write to its registry entry.
pub fn discover(config: &ClaudeConfig, table: &dyn ProcessTable) -> Vec<DiscoveredSession> {
    discover_with_owners(config, table, &mut Default::default())
}

pub(crate) fn discover_with_owners(
    config: &ClaudeConfig,
    table: &dyn ProcessTable,
    owners: &mut crate::relay::sessions::SessionOwners,
) -> Vec<DiscoveredSession> {
    let sessions = terminal_sessions(config, table);
    for session in &sessions {
        let target = Target::new(SessionKind::ClaudeTerminal, session.session_id.clone());
        // A legacy duplicate must not hide a new, verified incarnation.
        if session.proc_start.is_some() || !owners.contains_key(&target) {
            owners.insert(target, (session.pid, session.proc_start.clone()));
        }
    }
    let terminal = sessions.iter().map(|session| DiscoveredSession {
        target: Target::new(SessionKind::ClaudeTerminal, session.session_id.clone()),
        title: crate::relay::session_titles::claude::display_title(config, session),
        directory: session.cwd.clone(),
        updated_at_ms: session.updated_at_ms,
        host: terminal_host(table, session, &sessions),
        live: true,
        holder: Some(holder(session)),
    });
    let cloud = cloud_sessions(config)
        .into_iter()
        .map(|session| DiscoveredSession {
            target: Target::new(SessionKind::ClaudeCloud, session.session_id.clone()),
            title: session.display_name(),
            directory: session.folders.first().cloned(),
            updated_at_ms: None,
            host: None,
            live: true,
            // A Claude app chat is not a transcript one process holds.
            holder: None,
        });
    terminal
        .chain(cloud)
        .filter(|session| session.target.is_valid())
        .collect()
}

/// Claude Code's folder name for a working directory under `projects/`:
/// every character but an ASCII letter or digit becomes `-`.
pub fn project_folder(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The terminal session's final answer to the turn whose prompt carried
/// `message_ref`, from its transcript `projects/<folder>/<id>.jsonl`. A
/// session that has exited is out of the registry but its transcript is
/// still on disk, and its turn is over one way or another.
pub fn final_answer(
    config: &ClaudeConfig,
    table: &dyn ProcessTable,
    session_id: &str,
    message_ref: &str,
) -> Option<String> {
    let (path, live) = transcript::path(config, table, session_id)?;
    let transcript = std::fs::read(path).ok()?;
    final_answer::claude(&transcript, message_ref, live.is_none_or(|s| s.is_idle()))
}

pub mod app;
pub mod clear;
pub mod hold;
pub mod inbox;
mod inbox_socket;
pub mod status;
pub mod transcript;
pub(crate) mod turn_end;
pub use app::{is_app_hosted_chat, is_paseo_chat};
pub use clear::{cleared, started_before_clear, Cleared};
pub use hold::{predicted_hold, Hold};
pub mod session_hook;

#[cfg(test)]
mod tests;
