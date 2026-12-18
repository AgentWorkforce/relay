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
pub fn antigravity_sidecar(development: bool, profile: Option<&str>) -> Result<()> {
    if std::env::var_os("ANTIGRAVITY_LS_ADDRESS").is_none() {
        return Ok(());
    }
    let build = Build::named(development, profile).map_err(anyhow::Error::msg)?;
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
    #[cfg(windows)]
    let program = agentapi()?;
    #[cfg(not(windows))]
    let program = std::path::PathBuf::from("agentapi");
    // Rust's Windows Command implementation runs .bat/.cmd through cmd.exe
    // and quotes each argument for that shell. Batch arguments cannot contain
    // line breaks, so keep the wake request on one line.
    #[cfg(windows)]
    let message = batch_safe_message(NUDGE);
    #[cfg(not(windows))]
    let message = NUDGE.to_string();
    let mut child = Command::new(program)
        .args(["send-message", sid, &message])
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

#[cfg(windows)]
fn batch_safe_message(message: &str) -> String {
    message.replace(['\r', '\n'], " ")
}

#[cfg(windows)]
fn agentapi() -> std::io::Result<std::path::PathBuf> {
    use std::path::PathBuf;
    let home = crate::platform::home_dir();
    let known = home
        .as_deref()
        .map(|home| home.join(".gemini").join("antigravity").join("bin"));
    let directories = known.into_iter().chain(
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>()),
    );
    find_agentapi(directories).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "agentapi.exe, .cmd or .bat was not found",
        )
    })
}

#[cfg(windows)]
fn find_agentapi(
    directories: impl IntoIterator<Item = std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    directories.into_iter().find_map(|directory| {
        ["agentapi.exe", "agentapi.cmd", "agentapi.bat"]
            .into_iter()
            .map(|name| directory.join(name))
            .find(|path| path.is_file())
    })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn child_wake_path() {
        if std::env::var_os("AGENT_RELAY_SIDECAR_TEST_CHILD").is_some() {
            nudge("test-session").unwrap();
        }
    }

    #[test]
    fn production_wake_finds_batch_outside_path() {
        let folder = tempfile::tempdir().unwrap();
        let bin = folder
            .path()
            .join(".gemini")
            .join("antigravity")
            .join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let batch = bin.join("agentapi.bat");
        std::fs::write(
            &batch,
            format!("@echo off\r\nif not \"%~1\"==\"send-message\" exit /b 1\r\nif not \"%~2\"==\"test-session\" exit /b 2\r\nif not \"%~3\"==\"{NUDGE}\" exit /b 3\r\n> \"%RELAY_TEST_OUT%\" echo called\r\n"),
        )
        .unwrap();
        let log = folder.path().join("wake.log");
        let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let path = std::path::Path::new(&system_root).join("System32");
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "relay::cli::antigravity_sidecar::tests::child_wake_path",
            ])
            .env("AGENT_RELAY_SIDECAR_TEST_CHILD", "1")
            .env("USERPROFILE", folder.path())
            .env("PATH", &path)
            .env("RELAY_TEST_OUT", &log)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert_eq!(std::fs::read_to_string(log).unwrap().trim(), "called");
    }

    #[test]
    fn finds_batch_wrapper_without_pathext_or_path_entry() {
        let folder = tempfile::tempdir().unwrap();
        let bin = folder
            .path()
            .join(".gemini")
            .join("antigravity")
            .join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let batch = bin.join("agentapi.bat");
        std::fs::write(&batch, "@echo off\r\nexit /b 0\r\n").unwrap();
        assert_eq!(find_agentapi([bin]), Some(batch));
    }

    #[test]
    fn batch_wrapper_receives_the_wake_arguments() {
        let folder = tempfile::tempdir().unwrap();
        let batch = folder.path().join("agentapi.bat");
        std::fs::write(&batch, format!("@echo off\r\nif not \"%~1\"==\"send-message\" exit /b 1\r\nif not \"%~2\"==\"test-session\" exit /b 2\r\nif not \"%~3\"==\"{NUDGE}\" exit /b 3\r\nexit /b 0\r\n")).unwrap();
        let status = Command::new(batch)
            .args(["send-message", "test-session", NUDGE])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn batch_message_has_no_line_breaks() {
        assert_eq!(
            batch_safe_message("first\r\nsecond\nthird"),
            "first  second third"
        );
    }
}
