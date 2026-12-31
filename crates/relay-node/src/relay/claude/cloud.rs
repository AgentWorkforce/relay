//! Claude app (cloud) sessions and the `claude --print --cloud` command runner.

use super::{cli_name, sorted_entries, ClaudeConfig};
use crate::relay::inject::InjectOutcome;
use crate::relay::store::is_claude_session_id;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// How long one `claude --print --cloud` send may take before it is stopped.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(60);

/// How long `claude --help` may take when probing for the JSON result.
const HELP_TIMEOUT: Duration = Duration::from_secs(10);

/// A cloud session the Claude desktop app has open against local folders,
/// as its `remote-session-spaces.json` records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloudSession {
    /// A tagged `session_…` / `cse_…` id.
    pub session_id: String,
    pub folders: Vec<String>,
}

impl CloudSession {
    /// The last component of the first folder, or the id.
    pub fn display_name(&self) -> String {
        self.folders
            .first()
            .and_then(|folder| Path::new(folder).file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.session_id.clone())
    }
}

/// Decodes one `remote-session-spaces.json`. Lenient, since the file is
/// the desktop app's: unknown fields are ignored and entries without a
/// valid tagged id are skipped; a file of another shape is an error.
pub fn decode_spaces(data: &[u8]) -> Result<Vec<CloudSession>, String> {
    let file: Value = serde_json::from_slice(data).map_err(|e| e.to_string())?;
    let entries = file["entries"]
        .as_array()
        .ok_or("the file has no entries list")?;
    Ok(entries
        .iter()
        .filter_map(|entry| {
            let session_id = entry["sessionId"]
                .as_str()
                .filter(|id| is_claude_session_id(id))?;
            let folders = entry["folders"]
                .as_array()
                .map(|folders| {
                    folders
                        .iter()
                        .filter_map(|f| f.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Some(CloudSession {
                session_id: session_id.to_string(),
                folders,
            })
        })
        .collect())
}

/// The cloud sessions the Claude desktop app has against local folders,
/// across every signed-in account
/// (`<app sessions>/<account>/<organization>/remote-session-spaces.json`).
/// Empty when the desktop app is absent.
pub fn cloud_sessions(config: &ClaudeConfig) -> Vec<CloudSession> {
    let Some(root) = &config.app_sessions else {
        return Vec::new();
    };
    let visible = |path: &PathBuf| {
        path.file_name()
            .is_some_and(|n| !n.to_string_lossy().starts_with('.'))
    };
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for account in sorted_entries(root).into_iter().filter(visible) {
        for organization in sorted_entries(&account).into_iter().filter(visible) {
            let Ok(data) = std::fs::read(organization.join("remote-session-spaces.json")) else {
                continue;
            };
            let Ok(sessions) = decode_spaces(&data) else {
                continue;
            };
            for session in sessions {
                if seen.insert(session.session_id.clone()) {
                    found.push(session);
                }
            }
        }
    }
    found
}

/// Arguments for sending into `session_id`; the text goes on standard
/// input, never in the arguments, so it can neither be parsed as a flag nor
/// show in `ps`. `--output-format json` only when the CLI advertises it: a
/// CLI that cannot parse the option exits before sending anything.
pub fn cloud_arguments(session_id: &str, json_result: bool) -> Vec<String> {
    let mut arguments: Vec<String> = vec!["--print".into(), "--cloud".into(), session_id.into()];
    if json_result {
        arguments.extend(["--output-format".into(), "json".into()]);
    }
    arguments
}

/// Whether a CLI whose `--help` reads like this can be asked for the JSON
/// result: it has to know both the flag and the `--cloud` send itself.
pub fn advertises_json_result(help: &str) -> bool {
    help.contains("--output-format") && help.contains("--cloud")
}

/// What one `claude --print --cloud` run amounted to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    /// Claude accepted the message; `url` links the session when reported.
    Sent { url: Option<String> },
    /// Refused in a way trying again cannot fix: archived or unknown
    /// session, or an account that cannot send to cloud sessions.
    Refused(String),
    /// Failed in a way that may pass: network, sign-in, a busy service.
    Failed(String),
}

const SENT_MARKER: &str = "Sent to cloud session.";
const PERMANENT_MARKERS: [&str; 4] = [
    "is archived",
    "invalid session id",
    "is not a cloud session id",
    "not enabled for your account",
];

/// Whether a refusal `reason` is a Claude app session saying it is archived.
pub fn is_archived_refusal(reason: &str) -> bool {
    reason.to_lowercase().contains(PERMANENT_MARKERS[0])
}

/// Reads the outcome from the exit code and output. The documented JSON
/// result (`{ok, session_id, url}` or `{ok: false, error}`) decides when
/// present; configuration errors print plain text, and an older CLI prints
/// only its confirmation line, which is accepted on exit 0. Anything unclear
/// is a failure, never a success.
pub fn send_outcome(exit_code: i32, stdout: &str, stderr: &str) -> SendOutcome {
    if let Some(result) = json_result(stdout) {
        if result["ok"] == true {
            return SendOutcome::Sent {
                url: result["url"].as_str().map(str::to_string),
            };
        }
        return classify(
            result["error"]
                .as_str()
                .unwrap_or("claude reported a failed send"),
        );
    }
    if exit_code == 0 && stdout.contains(SENT_MARKER) {
        return SendOutcome::Sent { url: None };
    }
    let detail = first_line(if stderr.is_empty() { stdout } else { stderr });
    if detail.is_empty() {
        classify(&format!("claude exited with code {exit_code}"))
    } else {
        classify(detail)
    }
}

/// The one JSON object in the output, ignoring anything printed around it.
/// Only `ok` is required, so an added field cannot spoil a send.
fn json_result(output: &str) -> Option<Value> {
    let start = output.find('{')?;
    let end = output.rfind('}')?;
    if start >= end {
        return None;
    }
    let value: Value = serde_json::from_str(&output[start..=end]).ok()?;
    value["ok"].is_boolean().then_some(value)
}

fn first_line(output: &str) -> &str {
    output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Held to 300 characters, so a runaway message cannot bloat an ack.
fn classify(detail: &str) -> SendOutcome {
    let trimmed = detail.trim();
    let cleaned = trimmed.strip_prefix("Error: ").unwrap_or(trimmed);
    let capped: String = cleaned.chars().take(300).collect();
    let lowered = capped.to_lowercase();
    if PERMANENT_MARKERS.iter().any(|m| lowered.contains(m)) {
        SendOutcome::Refused(capped)
    } else {
        SendOutcome::Failed(capped)
    }
}

/// How one command run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Exited {
        code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// The program could not be started.
    NotStarted(String),
    /// It did not finish in time and was stopped.
    TimedOut,
}

/// Runs a command line; the seam that keeps tests from executing `claude`.
pub trait CommandRunner: Send + Sync {
    /// Runs `program` in a neutral directory with `input` on standard input,
    /// stopping it after `timeout`.
    fn run(
        &self,
        program: &Path,
        arguments: &[String],
        input: &[u8],
        timeout: Duration,
    ) -> RunOutcome;
}

/// The environment a launched agent CLI runs with, given its name and this
/// process's environment through an optional caller-supplied hook.
pub type AgentEnvironment = std::sync::Arc<
    dyn Fn(
            &str,
            std::collections::BTreeMap<String, String>,
        ) -> std::collections::BTreeMap<String, String>
        + Send
        + Sync,
>;

/// Runs commands on this computer.
#[derive(Clone, Default)]
pub struct SystemRunner {
    /// Replaces the inherited environment when set.
    pub environment: Option<AgentEnvironment>,
}

impl CommandRunner for SystemRunner {
    fn run(
        &self,
        program: &Path,
        arguments: &[String],
        input: &[u8],
        timeout: Duration,
    ) -> RunOutcome {
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        // A neutral directory: the send must not pick up a project's
        // settings, hooks or MCP servers from wherever the core started.
        let mut command = Command::new(program);
        crate::platform::process::hide_window(&mut command);
        if let Some(environment) = &self.environment {
            let cli = cli_name(program);
            command
                .env_clear()
                .envs(environment(&cli, std::env::vars().collect()));
        }
        crate::relay::workspace::remove_workspace_key_env(&mut command);
        let spawned = command
            .args(arguments)
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => return RunOutcome::NotStarted(error.to_string()),
        };
        // Written and read off-thread, so a child that never reads, or
        // fills a pipe, cannot wedge the timeout below.
        if let Some(mut stdin) = child.stdin.take() {
            let input = input.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&input);
            });
        }
        let reader = |pipe: Option<Box<dyn Read + Send>>| {
            let (sender, receiver) = mpsc::channel();
            if let Some(mut pipe) = pipe {
                std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    let _ = pipe.read_to_end(&mut bytes);
                    let _ = sender.send(bytes);
                });
            }
            receiver
        };
        let stdout = reader(
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let stderr = reader(
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        );
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25))
                }
                _ => {
                    stop(&mut child);
                    return RunOutcome::TimedOut;
                }
            }
        };
        let collect = |receiver: mpsc::Receiver<Vec<u8>>| {
            receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_default()
        };
        RunOutcome::Exited {
            code: status.code().unwrap_or(-1),
            stdout: collect(stdout),
            stderr: collect(stderr),
        }
    }
}

/// SIGTERM, then SIGKILL after five seconds (Windows terminates at once;
/// see `platform::process`).
fn stop(child: &mut std::process::Child) {
    // A child this process spawned and has not reaped, so its pid is its own.
    crate::platform::process::terminate(child.id());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
}

type CapabilityKey = (PathBuf, Option<SystemTime>);

/// Whether each CLI advertises the JSON result, keyed by path and
/// modification time so an updated CLI is asked again.
fn json_support() -> &'static Mutex<HashMap<CapabilityKey, bool>> {
    static SUPPORT: OnceLock<Mutex<HashMap<CapabilityKey, bool>>> = OnceLock::new();
    SUPPORT.get_or_init(Default::default)
}

/// Read from the CLI's own `--help`, once per build. A probe that does not
/// run or answer in time is not remembered; the send uses the confirmation
/// line for now.
pub fn supports_json_result(runner: &dyn CommandRunner, claude: &Path) -> bool {
    let modified = std::fs::metadata(claude).and_then(|m| m.modified()).ok();
    let key = (claude.to_path_buf(), modified);
    if let Some(known) = json_support()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
    {
        return *known;
    }
    let RunOutcome::Exited {
        code: 0, stdout, ..
    } = runner.run(claude, &["--help".to_string()], b"", HELP_TIMEOUT)
    else {
        return false;
    };
    let supported = advertises_json_result(&String::from_utf8_lossy(&stdout));
    json_support()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, supported);
    supported
}

/// Sends `text` into the Claude app session `session_id` as a user message.
/// Blocking, for up to `SEND_TIMEOUT`.
pub fn send_to_cloud(
    config: &ClaudeConfig,
    runner: &SystemRunner,
    session_id: &str,
    text: &str,
) -> InjectOutcome {
    send_to_cloud_with(config, runner, session_id, text)
}

/// `send_to_cloud` through `runner`. The id is checked against Claude's
/// exact tagged shape first: a free-form word given to `--cloud` would
/// start a new session described by it.
pub fn send_to_cloud_with(
    config: &ClaudeConfig,
    runner: &dyn CommandRunner,
    session_id: &str,
    text: &str,
) -> InjectOutcome {
    if !is_claude_session_id(session_id) {
        return InjectOutcome::Refused("invalid session id".into());
    }
    let Some(claude) = &config.executable else {
        return InjectOutcome::Retry("the claude command line is not installed".into());
    };
    let arguments = cloud_arguments(session_id, supports_json_result(runner, claude));
    match runner.run(claude, &arguments, text.as_bytes(), SEND_TIMEOUT) {
        RunOutcome::NotStarted(_) => {
            InjectOutcome::Retry("the claude command line is not installed".into())
        }
        RunOutcome::TimedOut => InjectOutcome::InDoubt("claude did not answer in time".into()),
        RunOutcome::Exited {
            code,
            stdout,
            stderr,
        } => match send_outcome(
            code,
            &String::from_utf8_lossy(&stdout),
            &String::from_utf8_lossy(&stderr),
        ) {
            SendOutcome::Sent { .. } => InjectOutcome::Delivered,
            SendOutcome::Refused(reason) => InjectOutcome::Refused(reason),
            SendOutcome::Failed(reason) => InjectOutcome::Retry(reason),
        },
    }
}
