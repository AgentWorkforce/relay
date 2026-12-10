//! Antigravity App sidecar: start an idle turn when the existing hook inbox
//! has a relayed message. Only the authenticated hook may claim its text.
use super::{session_hook_socket, socket_response};
use crate::relay::outbound::Build;
use crate::relay::store::is_uuid;
use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(600);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const NUDGE: &str = "An Agent Relay message is waiting for this conversation. Allow the Agent Relay Stop hook to attach it, then respond to that message. If no message is attached after the hook runs, stop without taking action.";

/// Runs only as Antigravity's managed sidecar. Its caller is verified again
/// by the core on every poll, so a command launched elsewhere cannot wake a
/// conversation or learn which chat has a pending message.
pub fn antigravity_sidecar(development: bool) -> Result<()> {
    if std::env::var_os("ANTIGRAVITY_LS_ADDRESS").is_none() {
        return Ok(());
    }
    let build = if development {
        Build::Development
    } else {
        Build::Production
    };
    loop {
        if let Some(sid) = session_hook_socket(None, &build)
            .as_deref()
            .and_then(poll_candidate)
        {
            if let Err(error) = nudge(&sid) {
                eprintln!("Agent Relay Antigravity wake failed: {error}");
            }
        }
        std::thread::sleep(POLL);
    }
}

fn poll_candidate(socket: &Path) -> Option<String> {
    let (200, body) =
        socket_response(socket, "POST", "/antigravity/wake", b"{}", REQUEST_TIMEOUT).ok()?
    else {
        return None;
    };
    let value: Value = serde_json::from_slice(&body).ok()?;
    value["data"]["conversationId"]
        .as_str()
        .filter(|sid| is_uuid(sid))
        .map(str::to_owned)
}

fn nudge(sid: &str) -> std::io::Result<()> {
    let mut child = Command::new("agentapi")
        .args(["send-message", sid, NUDGE])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + SEND_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(
                    "Antigravity refused the wake request",
                ))
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Antigravity did not answer the wake request",
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
