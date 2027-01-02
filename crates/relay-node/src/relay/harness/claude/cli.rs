//! Claude Code CLI arguments, environment overrides, and stream-json log helpers.

use super::channel;
use crate::relay::spawn::observe::read_tail;
use crate::relay::state::WorkState;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// How long a new Claude process gets to publish its session and show
/// that it took its first message. Kept under Relaycast's 30 s dispatch
/// timeout, after which it may dispatch the spawn again and reject this
/// node's late answer.
pub(super) const READY_TIMEOUT: Duration = Duration::from_secs(20);

/// How much of a log's end is read.
pub(super) const LOG_TAIL: u64 = 64 * 1024;
/// How much of a log's start is read for the first message's receipt: its
/// `init` event lists the tools, skills and MCP servers, so it can be long.
pub(super) const LOG_HEAD: u64 = 1024 * 1024;

/// Why no relay-ready session record matched a Claude process (a record
/// for its session, pid and start time, with a messaging socket): it ended
/// (or its pid went to another process) first, or it was still running at
/// the deadline; with how much it had written to `log` by then.
pub(super) fn not_ready(ended: bool, log: &Path) -> String {
    let what = if ended {
        "ended before a matching relay-ready session record appeared".to_owned()
    } else {
        format!(
            "was still running but no matching relay-ready session record appeared within {} s",
            READY_TIMEOUT.as_secs()
        )
    };
    let written = std::fs::metadata(log).map_or_else(
        |_| "no output".to_owned(),
        |log| format!("{} bytes of output", log.len()),
    );
    format!("Claude Code {what} ({written}); see {}", log.display())
}

/// What signs Claude Code in without its config folder's login: API keys,
/// OAuth and session tokens (or descriptors carrying them), identity
/// tokens, and the switches to another provider's credentials. A spawn
/// that names an account runs under that folder's login alone, so none of
/// them reaches it (Claude Code 2.1 reads each of these).
pub const LOGIN_OVERRIDES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_FOUNDRY_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
];

/// Runs a spawned Claude under the login in `account`: its
/// `CLAUDE_CONFIG_DIR`, with every [`LOGIN_OVERRIDES`] variable removed.
/// `implicit` is the folder Claude Code uses with no `CLAUDE_CONFIG_DIR`
/// at all (`~/.claude`): for that folder the variable is removed rather
/// than set, because Claude Code keys its stored login (the macOS
/// keychain entry, `~/.claude.json`) on whether the variable is set, and
/// setting it to the default folder would find no login there.
pub fn account_environment(
    environment: &mut BTreeMap<String, String>,
    account: &Path,
    implicit: Option<&Path>,
) {
    environment.retain(|key, _| {
        !LOGIN_OVERRIDES
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
            && !key.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR")
    });
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if implicit.is_some_and(|implicit| real(implicit) == real(account)) {
        return;
    }
    environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        account.to_string_lossy().into_owned(),
    );
}

/// `claude -p` reading and writing stream-json, its input echoed into its
/// output so its transcript shows what it was asked. It names its session,
/// so the core knows it before Claude Code publishes it. Its permission
/// prompts, MCP elicitations and dialogs come to the core on its output
/// (`--permission-prompt-tool stdio`) rather than being refused. Like the
/// broker's workers it loads the person's own MCP servers and connectors.
/// A fork resumes `fork`'s transcript into its own new session
/// (`--fork-session`), leaving the original untouched.
pub fn arguments(session_id: &str, fork: Option<&str>, full_access: bool) -> Vec<String> {
    let mut arguments: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--replay-user-messages",
        "--session-id",
        session_id,
        "--permission-prompt-tool",
        "stdio",
    ]
    .map(String::from)
    .to_vec();
    if let Some(source) = fork {
        arguments.extend(["--resume".into(), source.into(), "--fork-session".into()]);
    }
    if full_access {
        arguments.push("--dangerously-skip-permissions".into());
    } else {
        arguments.extend(["--permission-mode".into(), "acceptEdits".into()]);
    }
    arguments
}

pub(super) fn apply_model_options(
    arguments: &mut Vec<String>,
    environment: &mut BTreeMap<String, String>,
    options: &crate::relay::spawn::wire::ModelOptions,
) {
    if let Some(model) = &options.model {
        arguments.extend(["--model".into(), model.clone()]);
    }
    if let Some(effort) = &options.reasoning_effort {
        // An inherited effort can take precedence over the CLI flag.
        environment.retain(|key, _| !key.eq_ignore_ascii_case("CLAUDE_CODE_EFFORT_LEVEL"));
        arguments.extend(["--effort".into(), effort.clone()]);
    }
}

/// The stream-json line that is the agent's first message.
pub fn first_message(text: &str) -> String {
    serde_json::json!({
        "type": "user",
        "message": {"role": "user", "content": text},
    })
    .to_string()
}

/// Whether a headless Claude's stream-json output shows it took the first
/// message of `session_id`: an event of that session that Claude Code
/// writes only once it has read a message and begun its turn, `system`
/// `init` (written at the start of each turn, not at launch), an
/// `assistant` message or a turn's `result`. Nothing but the first message
/// is on its input before the spawn is answered, so the first such event is
/// that message's. Lines that do not parse (a partial last line) are not
/// evidence.
pub fn task_taken(head: &[u8], session_id: &str) -> bool {
    head.split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|event| event["session_id"].as_str() == Some(session_id))
        .any(|event| match event["type"].as_str() {
            Some("system") => event["subtype"] == "init",
            Some("assistant" | "result") => true,
            _ => false,
        })
}

/// What `path` holds from `offset` on.
pub(super) fn read_from(path: &Path, offset: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut rest = Vec::new();
    file.read_to_end(&mut rest).ok()?;
    Some(rest)
}

/// Up to `bytes` from the start of `path`.
pub(super) fn read_head(path: &Path, bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(bytes)
        .read_to_end(&mut head)
        .ok()?;
    Some(head)
}

/// Claude Code's registry `status` for a session.
pub fn registry_status(status: &str) -> WorkState {
    let status = status.to_ascii_lowercase();
    match status.as_str() {
        "busy" | "working" | "running" => WorkState::Working,
        // `shell`: idle with a background shell still running.
        "idle" | "shell" => WorkState::Idle,
        _ if status.contains("wait")
            || status.contains("permission")
            || status.contains("approval") =>
        {
            WorkState::Waiting
        }
        _ => WorkState::Unknown,
    }
}

/// What the tail of a headless Claude's stream-json output says. Its last
/// `session_state_changed` says it outright; without one, a `result` last
/// means its turn ended (idle), a control request that it waits for an
/// answer, and any other turn event after it that a turn runs. Bookkeeping
/// Claude Code writes between turns too is passed over. `None` when no such
/// event is readable.
pub fn log_state(tail: &[u8]) -> Option<WorkState> {
    tail.split(|byte| *byte == b'\n')
        .rev()
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find_map(|event| event_state(&event))
}

fn event_state(event: &Value) -> Option<WorkState> {
    if event["subtype"] == "session_state_changed" {
        return match event["state"].as_str()? {
            "idle" => Some(WorkState::Idle),
            "running" => Some(WorkState::Working),
            "requires_action" => Some(WorkState::Waiting),
            _ => None,
        };
    }
    match event["type"].as_str()? {
        "result" => Some(WorkState::Idle),
        "control_request" => Some(WorkState::Waiting),
        "system" if event["subtype"] != "init" => None,
        "command_lifecycle"
        | "rate_limit_event"
        | "prompt_suggestion"
        | "control_response"
        | "control_cancel_request" => None,
        _ => Some(WorkState::Working),
    }
}

/// Current turn state from `session_id`'s stream-json output log.
pub(super) fn session_log_state(logs: &Path, session_id: &str) -> Option<WorkState> {
    let tail = read_tail(&channel::log_path(logs, session_id), LOG_TAIL)?;
    log_state(&tail)
}
