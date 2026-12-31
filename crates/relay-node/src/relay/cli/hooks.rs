//! Agent lifecycle and question hooks invoked by Codex and Claude Code.

use super::{pointed_socket, socket_response, socket_response_with};
use crate::relay::daemon::SafeError;
use crate::relay::outbound::Build;
use crate::relay::paths;
use crate::relay::store::SessionKind;
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

/// How long Agent Relay's Codex Stop hook waits for the core.
const STOP_HOOK_TIMEOUT: Duration = Duration::from_secs(5);

/// How long it waits at SessionStart, where the core may first put the
/// session on the relay (`outbound::codex_hook`): Codex's limit for the hook
/// (`codex::stop_hook::HOOK_TIMEOUT_SECS`) less [`hook_start_margin`], so a
/// slow start never gets the hook stopped while it waits.
pub(crate) const SESSION_START_TIMEOUT: Duration = session_start_timeout(cfg!(windows));

/// The part of Codex's hook limit kept back for everything around the
/// SessionStart request: Codex starting the hook (through `cmd.exe` on
/// Windows, where starting a process is slower, and more so after a
/// compaction), reading its input, finding the socket and writing the answer.
pub(crate) const fn hook_start_margin(windows: bool) -> Duration {
    Duration::from_secs(if windows { 4 } else { 2 })
}

/// [`SESSION_START_TIMEOUT`] on Windows (`true`) or elsewhere.
pub(crate) const fn session_start_timeout(windows: bool) -> Duration {
    Duration::from_secs(crate::relay::codex::stop_hook::HOOK_TIMEOUT_SECS)
        .saturating_sub(hook_start_margin(windows))
}

pub(super) fn write_json_line(stdout: &mut impl Write, output: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(output).map_err(std::io::Error::other)?;
    stdout.write_all(&bytes)?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

/// Agent Relay's Codex hook (`codex::stop_hook`), run after each tool call
/// (PostToolUse), as a turn ends (Stop), as a session starts (SessionStart)
/// and before `request_user_input` (PreToolUse): reads Codex's hook input,
/// asks the core what this thread's running turn should be given (at
/// SessionStart, its Agent Relay preamble; at PreToolUse, whether its
/// question went to the question inbox), and prints Codex's hook output.
/// Only the thread, turn, event, working folder and whether the turn
/// already continued are sent, and at PreToolUse the tool's name and its
/// input too, so a long tool output or last message cannot exceed the
/// socket's body limit; a question too large for it is refused, and Codex
/// shows it. Any failure prints `{}`, so Codex goes on as it would without
/// the hook.
pub fn codex_stop_hook(socket: Option<&Path>, build: &Build) -> Result<()> {
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 << 20).read_to_end(&mut input);
    let (answer, receipt) = codex_hook_answer(&input, socket, build, SESSION_START_TIMEOUT);
    let mut stdout = std::io::stdout();
    write_codex_hook_answer(&mut stdout, &answer, || {
        if let Some((socket, body)) = receipt {
            // Output is already flushed; acknowledgement cannot replace it
            // with {} or extend the normal hook budget substantially.
            let _ = socket_response(
                &socket,
                "POST",
                "/codex/stop-hook",
                &body,
                Duration::from_millis(250),
            );
        }
    })
}

/// The core's socket and the body to acknowledge a startup answer with.
pub(super) type StartupReceipt = (std::path::PathBuf, Vec<u8>);

/// The answer [`codex_stop_hook`] prints for the hook's `input`, and the
/// startup receipt to acknowledge once it is printed: `{}` for any failure,
/// a SessionStart that took longer than `session_start` included.
pub(super) fn codex_hook_answer(
    input: &[u8],
    socket: Option<&Path>,
    build: &Build,
    session_start: Duration,
) -> (Value, Option<StartupReceipt>) {
    (|| -> Result<(Value, Option<StartupReceipt>)> {
        let hook: Value = serde_json::from_slice(input)?;
        let question = hook["hook_event_name"] == crate::relay::codex::stop_hook::QUESTION_EVENT;
        let mut body = json!({
            "session_id": hook["session_id"],
            "turn_id": hook["turn_id"],
            "hook_event_name": hook["hook_event_name"],
            "stop_hook_active": hook["stop_hook_active"],
            "cwd": hook["cwd"],
        });
        // The Codex home this hook runs in, whose inbox answers it
        // (`codex::stop_hook::HomeHooks`).
        let codex_home = codex_hook_home();
        if let Some(home) = &codex_home {
            body["codex_home"] = json!(home);
        }
        // The question hook: the tool and the question, which the core
        // hands to question escalation.
        if question {
            body["tool_name"] = hook["tool_name"].clone();
            body["tool_input"] = hook["tool_input"].clone();
        }
        // Why the session started (startup, resume, clear or compact): the
        // core restores the reply guidance a compaction dropped.
        if hook["hook_event_name"] == "SessionStart" && hook["source"].is_string() {
            body["source"] = hook["source"].clone();
        }
        let body = serde_json::to_vec(&body)?;
        let timeout = if question {
            QUESTION_HOOK_WAIT
        } else if hook["hook_event_name"] == "SessionStart" {
            session_start
        } else {
            STOP_HOOK_TIMEOUT
        };
        let socket = match socket {
            Some(socket) => socket.to_path_buf(),
            None => pointed_socket(&paths::home()?, build)?,
        };
        let (status, response) =
            socket_response(&socket, "POST", "/codex/stop-hook", &body, timeout)?;
        anyhow::ensure!((200..300).contains(&status), "refused");
        let response: Value = serde_json::from_slice(&response)?;
        let mut answer = response["data"].clone();
        let receipt = answer
            .as_object_mut()
            .and_then(|object| object.remove("relayIdentityReceipt"))
            .and_then(|value| value.as_str().map(str::to_string))
            .map(|receipt| {
                let mut body = json!({"session_id":hook["session_id"],
                    "hook_event_name":"RelayIdentityReceipt", "receipt":receipt});
                if let Some(home) = &codex_home {
                    body["codex_home"] = json!(home);
                }
                let body = serde_json::to_vec(&body)?;
                Ok::<_, anyhow::Error>((socket, body))
            })
            .transpose()?;
        Ok((answer, receipt))
    })()
    .ok()
    .filter(|(answer, _)| answer.is_object())
    .unwrap_or_else(|| (json!({}), None))
}

/// What the hook reports when Codex cannot be given its answer.
pub(crate) const CODEX_HOOK_WRITE_FAILED: &str = "Agent Relay hook could not write its answer to \
    Codex (the hook was stopped or its output closed).";

/// The Codex home Codex runs this hook in, as Codex picks it: its
/// `CODEX_HOME`, else `~/.codex`. Named even when it is `~/.codex`, as the
/// core's own default may be another home (its own `CODEX_HOME`).
fn codex_hook_home() -> Option<String> {
    let env = |key: &str| std::env::var(key).ok();
    let home = crate::relay::codex::default_home(&env, &paths::home().ok()?);
    let home = std::fs::canonicalize(&home).unwrap_or(home);
    Some(home.to_string_lossy().into_owned())
}

/// Flush context to the host before acknowledging the startup response.
pub(super) fn write_codex_hook_answer(
    stdout: &mut impl Write,
    answer: &Value,
    acknowledge: impl FnOnce(),
) -> Result<()> {
    let mut line = serde_json::to_vec(answer)?;
    line.push(b'\n');
    stdout
        .write_all(&line)
        .and_then(|()| stdout.flush())
        .map_err(|_| SafeError(CODEX_HOOK_WRITE_FAILED.into()))?;
    acknowledge();
    Ok(())
}

/// How long one `GET /setup/status` from the SessionStart hook may take.
const SESSION_HOOK_TIMEOUT: Duration = Duration::from_secs(2);

/// Agent Relay's Claude Code SessionStart hook (`claude::session_hook`).
/// Reads and discards Claude's hook input, asks whether this session is on
/// the relay, and prints Claude's hook output. The only request is
/// `GET /setup/status` with `X-Agent-Relay-Observe: 1`, so the read does not
/// apply the agent-led defaults. Claude in a session that is not registered
/// is told to ask the person first, and how to `POST /register` if they say
/// yes, when that is allowed, and otherwise which setting
/// is off. A session with no person to answer (`claude -p`, the Agent SDK,
/// a structured pipe) is not told that, but a person's chat that an app runs
/// as a structured pipe (Claude's desktop app, Conductor, T3 Code, Paseo)
/// is, as in a terminal. A session already on the relay gets
/// the preamble (`hosted_mcp::preamble`). This command never registers it.
/// Any failure prints `{}`, so the session still starts.
pub fn claude_session_hook(socket: Option<&Path>, build: &Build) -> Result<()> {
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 << 20).read_to_end(&mut input);
    drop(input);
    let table = crate::relay::process::SystemProcesses::default();
    let parent = hook_parent(&table);
    // Cursor CLI also runs the hooks in Claude's settings.json: a hook that
    // no Claude Code process owns says nothing, even when a Claude session
    // further up started that agent.
    let claude = crate::relay::claude::session_hook::claude_ancestor(&table, parent);
    let output = match session_hook_socket(socket, build).filter(|_| claude.is_some()) {
        Some(socket) => {
            let (registered, probe) = session_registered(&socket);
            // Read after the status: that read already waits for Claude to
            // write the session file an app-hosted chat is recognized by.
            let interactive = crate::relay::claude::session_hook::has_person(&table, parent)
                || claude.is_some_and(|claude| hosted_chat(&table, claude));
            // The core names its rules' probe; an older one does not, and
            // this probe is the one it runs.
            let probe = probe.or_else(crate::relay::outbound::fetch::probe_executable);
            crate::relay::claude::session_hook::hook_output(
                registered,
                &socket,
                interactive,
                probe.as_deref(),
            )
        }
        None => json!({}),
    };
    let mut stdout = std::io::stdout();
    stdout.write_all(&serde_json::to_vec(&output)?)?;
    stdout.write_all(b"\n")?;
    Ok(())
}

/// Whether the Claude Code process `claude` running this hook is a chat an
/// app hosts (Claude's desktop app, Conductor, T3 Code, Paseo), read from
/// the Claude login this hook runs under (`CLAUDE_CONFIG_DIR`, else
/// `~/.claude`) without changing anything there.
fn hosted_chat(table: &crate::relay::process::SystemProcesses, claude: i32) -> bool {
    let Ok(home) = paths::home() else {
        return false;
    };
    let config =
        crate::relay::claude::ClaudeConfig::from_env(&|key| std::env::var(key).ok(), &home);
    let registry = crate::relay::claude::read_registry(&config, table);
    crate::relay::claude::session_hook::is_hosted_chat(
        table,
        claude,
        &registry,
        crate::relay::peer::current_uid(),
    )
}

/// This hook process's parent.
fn hook_parent(_table: &crate::relay::process::SystemProcesses) -> i32 {
    #[cfg(unix)]
    let parent = std::os::unix::process::parent_id() as i32;
    // std has no parent id on Windows; the process table records it.
    #[cfg(not(unix))]
    let parent = {
        use crate::relay::process::ProcessTable;
        _table
            .process(std::process::id() as i32)
            .map_or(0, |process| process.parent)
    };
    parent
}

/// Agent Relay's Claude Code Stop hook (`claude::session_hook` installs it
/// beside the SessionStart hook). Reads Claude's Stop input and, when the
/// stop is not already continuing from a stop hook's block
/// (`stop_hook_active`) and an interactive Claude Code process owns this hook, asks the
/// core for the session's turn-end advisory (`POST /turn-end/take`, which
/// the core answers only for the Claude Code session this process runs
/// in). With one it prints `{"decision":"block","reason":<advisory>}`, so
/// Claude goes on with it, and acknowledges it (`POST /turn-end/shown`)
/// only once that is written; otherwise `{}`. Any failure prints `{}` and
/// exits 0, so the turn still ends.
pub fn claude_stop_hook(socket: Option<&Path>, build: &Build) -> Result<()> {
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 << 20).read_to_end(&mut input);
    let hook = serde_json::from_slice::<Value>(&input).unwrap_or_else(|_| json!({}));
    let active = hook["stop_hook_active"].as_bool().unwrap_or(false);
    let session = hook["session_id"].as_str().unwrap_or("").to_string();
    let table = crate::relay::process::SystemProcesses::default();
    let found = (!active)
        .then(|| {
            // Cursor CLI also runs the hooks in Claude's settings.json.
            if !crate::relay::claude::session_hook::has_person(&table, hook_parent(&table)) {
                return None;
            }
            let socket = session_hook_socket(socket, build)?;
            let advisory = turn_end_take(&socket, SessionKind::ClaudeTerminal, &session)?;
            Some((socket, advisory))
        })
        .flatten();
    let output = match &found {
        Some((_, advisory)) => {
            crate::relay::turn_end_advisories::merge_stop(json!({}), &advisory.text)
        }
        None => json!({}),
    };
    let mut stdout = std::io::stdout();
    let written = write_json_line(&mut stdout, &output);
    if let (Ok(()), Some((socket, advisory))) = (written, &found) {
        turn_end_shown(socket, SessionKind::ClaudeTerminal, &session, &advisory.ids);
    }
    Ok(())
}

/// How long the question hooks wait for the core (`POST /claude/question`,
/// and Codex's PreToolUse on `POST /codex/stop-hook`): past the route's own
/// limit (`question::ROUTE_LIMIT`), inside the time Claude Code and Codex
/// wait for the hook (`QUESTION_HOOK_TIMEOUT`,
/// `codex::stop_hook::QUESTION_TIMEOUT_SECS`).
pub(crate) const QUESTION_HOOK_WAIT: Duration = Duration::from_secs(25);

/// Agent Relay's Claude Code PreToolUse hook for `AskUserQuestion`
/// (`claude::session_hook` installs it beside the SessionStart hook). Hands
/// Claude's hook input to `POST /claude/question`; when the question went
/// to the question inbox, prints the decision that refuses the dialog with
/// the reason, so the session keeps working. Otherwise, and on any failure,
/// prints `{}`, and Claude shows the dialog as usual.
pub fn claude_question_hook(socket: Option<&Path>, build: &Build) -> Result<()> {
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 << 20).read_to_end(&mut input);
    let output = match session_hook_socket(socket, build) {
        Some(socket) => {
            match socket_response(
                &socket,
                "POST",
                "/claude/question",
                &input,
                QUESTION_HOOK_WAIT,
            ) {
                Ok((status, body)) => {
                    crate::relay::claude::session_hook::question_hook_output(status, &body)
                }
                Err(_) => json!({}),
            }
        }
        None => json!({}),
    };
    let mut stdout = std::io::stdout();
    stdout.write_all(&serde_json::to_vec(&output)?)?;
    stdout.write_all(b"\n")?;
    Ok(())
}

/// The core's turn-end advisory for `kind`'s session `session`
/// (`POST /turn-end/take`), or `None` when there is none or the core cannot
/// be reached within the hook's budget.
pub(super) fn turn_end_take(
    socket: &Path,
    kind: SessionKind,
    session: &str,
) -> Option<crate::relay::daemon::TurnEndAdvisory> {
    if session.is_empty() {
        return None;
    }
    let body = serde_json::to_vec(&json!({"kind": kind, "session_id": session})).ok()?;
    let (status, body) = socket_response(
        socket,
        "POST",
        "/turn-end/take",
        &body,
        SESSION_HOOK_TIMEOUT,
    )
    .ok()?;
    if status != 200 {
        return None;
    }
    crate::relay::turn_end_advisories::read_take(&body)
}

/// Tells the core the answer carrying `ids` was written
/// (`POST /turn-end/shown`). Best effort: the answer is already out.
pub(super) fn turn_end_shown(socket: &Path, kind: SessionKind, session: &str, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    if let Ok(body) = serde_json::to_vec(&json!({"kind": kind, "session_id": session, "ids": ids}))
    {
        let _ = socket_response(
            socket,
            "POST",
            "/turn-end/shown",
            &body,
            SESSION_HOOK_TIMEOUT,
        );
    }
}

pub fn session_hook_socket(socket: Option<&Path>, build: &Build) -> Option<std::path::PathBuf> {
    match socket {
        Some(socket) => Some(socket.to_path_buf()),
        None => pointed_socket(&paths::home().ok()?, build).ok(),
    }
}

/// `session.registered`, asking once more when Claude has not written its
/// session file yet, and the probe the core's rules name. `None` when the
/// status cannot be read: the hook then stays quiet rather than registering
/// the session.
fn session_registered(
    socket: &Path,
) -> (
    Option<crate::relay::claude::session_hook::StatusRead>,
    Option<std::path::PathBuf>,
) {
    let mut probe = None;
    let status = session_status(socket, &mut probe);
    (status, probe)
}

fn session_status(
    socket: &Path,
    probe: &mut Option<std::path::PathBuf>,
) -> Option<crate::relay::claude::session_hook::StatusRead> {
    let mut attempts = 0;
    loop {
        attempts += 1;
        let (status, body) = socket_response_with(
            socket,
            "GET",
            "/setup/status",
            b"",
            SESSION_HOOK_TIMEOUT,
            &[(
                "X-Agent-Relay-Observe",
                crate::relay::claude::session_hook::OBSERVE_VALUE,
            )],
        )
        .ok()?;
        *probe = crate::relay::claude::session_hook::read_probe(&body);
        match crate::relay::claude::session_hook::read_status(status, &body) {
            registered @ (crate::relay::claude::session_hook::StatusRead::Registered { .. }
            | crate::relay::claude::session_hook::StatusRead::Joining
            | crate::relay::claude::session_hook::StatusRead::Elsewhere
            | crate::relay::claude::session_hook::StatusRead::OnRelay { .. }) => {
                return Some(registered);
            }
            crate::relay::claude::session_hook::StatusRead::Unknown => return None,
            crate::relay::claude::session_hook::StatusRead::Again if attempts < 2 => {
                std::thread::sleep(Duration::from_millis(200));
            }
            crate::relay::claude::session_hook::StatusRead::Again => return None,
        }
    }
}
