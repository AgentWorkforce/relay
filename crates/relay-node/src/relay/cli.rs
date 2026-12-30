//! `agent-relay-node call`: one request to a running core, for
//! scripts and support. It speaks the same bridge as the apps.

use crate::relay::daemon::SafeError;
use crate::relay::delivery::policy::relayfile_glob;
use crate::relay::files::FETCH_TIMEOUT;
use crate::relay::integrations::CONNECT_WAIT;
use crate::relay::outbound::Build;
use crate::relay::paths::{self, CorePaths};
use crate::relay::peer::current_uid;
use crate::relay::protocol::{Response, BRIDGE_VERSION, MAX_REPLY_BYTES};
use crate::relay::store::SessionKind;
use crate::relay::transport::BlockingCoreStream;
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

mod socket_request;

pub use socket_request::socket_request;
#[cfg(test)]
use socket_request::socket_request_allowed;

/// Sends `hello` then `method` with `params`, and returns the result.
pub fn call(
    socket: Option<&Path>,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    let home = paths::home()?;
    let paths = CorePaths::resolve(socket, |key| std::env::var(key).ok(), &home)
        .map_err(|error| SafeError(error.to_string()))?;
    let stream = BlockingCoreStream::connect(&paths.socket).map_err(|_| {
        SafeError(format!(
            "Agent Relay core is not running at {}.",
            paths.socket.display()
        ))
    })?;
    // The same trust boundary as the daemon's admission: only a daemon run
    // by this user is spoken to.
    if stream.peer_credentials().map(|peer| peer.uid).ok() != Some(current_uid()) {
        return Err(SafeError(format!(
            "{} is not served by your own Agent Relay core.",
            paths.socket.display()
        ))
        .into());
    }
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let mut request = |id: u64, method: &str, params: Value| -> Result<Value> {
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writer.write_all(format!("{line}\n").as_bytes())?;
        loop {
            let mut line = Vec::new();
            (&mut reader)
                .take(MAX_REPLY_BYTES as u64 + 2)
                .read_until(b'\n', &mut line)?;
            if line.is_empty() {
                return Err(SafeError("Agent Relay core closed the connection.".into()).into());
            }
            if line.last() != Some(&b'\n') || line.len() - 1 > MAX_REPLY_BYTES {
                return Err(SafeError("Agent Relay core sent an oversized reply.".into()).into());
            }
            let value: Value = serde_json::from_slice(&line)?;
            // Events can arrive between responses; only this id answers.
            if value.get("id") != Some(&json!(id)) {
                continue;
            }
            let response: Response = serde_json::from_value(value)?;
            return match (response.result, response.error) {
                (Some(result), _) => Ok(result),
                (None, Some(error)) => Err(SafeError(error.message).into()),
                (None, None) => Ok(Value::Null),
            };
        }
    };
    // `daemon.shutdown` needs no handshake, so a stale daemon on another
    // bridge version can still be retired.
    if method != "daemon.shutdown" {
        request(1, "hello", json!({"bridge_version": BRIDGE_VERSION}))?;
    }
    request(2, method, params)
}

/// `read <ref>`: prints a relayed message this session was handed as a
/// pointer, then its note (`message_pointer::read_note`). Like the other
/// session commands (`session_cli`), the session is told from this process,
/// so it reads only its own messages.
/// When Core attests an explicit read, separately acknowledge only after
/// complete output and flush. A failed acknowledgment returns an error even
/// if text was shown. Legacy reads without a ticket keep their print behavior.
pub fn read_message(socket: &Path, message_ref: &str) -> Result<()> {
    read_message_to(socket, message_ref, &mut std::io::stdout().lock())
}

fn read_message_to(socket: &Path, message_ref: &str, output: &mut impl Write) -> Result<()> {
    let (text, framing, ticket) = read_text_with_ticket(socket, message_ref)?;
    show_read(&text, framing, output, || {
        let Some(ticket) = ticket else {
            return Ok(());
        };
        // Ticket stays in the authenticated socket body, never argv/output.
        // A write/flush failure above cannot reach this acknowledgment.
        let body = serde_json::to_vec(&json!({"ref": message_ref, "ticket": ticket}))?;
        let (status, body) =
            socket_response(socket, "POST", "/messages/consume", &body, SOCKET_TIMEOUT)?;
        let answer: Value = serde_json::from_slice(&body).unwrap_or_default();
        if (200..300).contains(&status) && answer["data"]["consume_queued"] == true {
            return Ok(());
        }
        Err(SafeError(
            "Message text was shown, but its verified consumption could not be saved.".into(),
        )
        .into())
    })
}

fn show_read(
    text: &str,
    framing: crate::relay::message_pointer::Framing,
    output: &mut impl Write,
    acknowledge: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let note = crate::relay::message_pointer::read_note(framing);
    output.write_all(format!("{text}\n\n{note}\n").as_bytes())?;
    output.flush()?;
    acknowledge()
}

/// The text of message `message_ref` kept for the calling session, and the
/// framing the core proved for it (a peer's when the core names none).
#[cfg(test)]
fn read_text(
    socket: &Path,
    message_ref: &str,
) -> Result<(String, crate::relay::message_pointer::Framing)> {
    read_text_with_ticket(socket, message_ref).map(|(text, framing, _)| (text, framing))
}

fn read_text_with_ticket(
    socket: &Path,
    message_ref: &str,
) -> Result<(
    String,
    crate::relay::message_pointer::Framing,
    Option<String>,
)> {
    let request = crate::relay::session_cli::SessionCommand::Read {
        message_ref: message_ref.to_string(),
    }
    .request()?;
    let (status, body) =
        socket_response(socket, request.method, &request.path, b"", SOCKET_TIMEOUT)?;
    let answer: Value = serde_json::from_slice(&body).unwrap_or_default();
    match answer["data"]["text"].as_str() {
        Some(text) if (200..300).contains(&status) => Ok((
            text.to_string(),
            crate::relay::message_pointer::Framing::parse(answer["data"]["framing"].as_str()),
            answer["data"]["consume_ticket"]
                .as_str()
                .filter(|ticket| {
                    ticket.len() == 64 && ticket.bytes().all(|b| b.is_ascii_hexdigit())
                })
                .map(str::to_owned),
        )),
        _ => Err(SafeError(match answer["error"]["message"].as_str() {
            Some(message) => format!("Agent Relay could not read message {message_ref}: {message}"),
            None => format!("Agent Relay could not read message {message_ref} ({status})."),
        })
        .into()),
    }
}

fn socket_request_timeout(path: &str) -> Duration {
    if path.starts_with("/attachments/fetch?file_id=") {
        // The server may use the entire attachment-fetch budget. Leave time
        // for it to serialize the successful response instead of making the
        // recovery command report a client-side timeout first.
        FETCH_TIMEOUT.saturating_add(Duration::from_secs(10))
    } else {
        SOCKET_TIMEOUT
    }
}

/// How long `relay socket` waits for the core to answer. The core bounds its
/// own slow upstreams (a Relaycast roster read waits at most five seconds
/// before serving the last-known roster), so this only trips when the core
/// itself is stuck; it is long enough not to give up on a slow but working
/// answer.
pub const SOCKET_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether an I/O error is a socket read or write timing out. A timed-out
/// read reports `WouldBlock` on macOS and `TimedOut` on Linux.
fn timed_out(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// What to say when the core does not answer in time. It names the route
/// (without its query, which can carry addresses) and says this is not a
/// setup problem, so a caller retries instead of re-running setup.
fn timeout_error(method: &str, path: &str, timeout: Duration) -> SafeError {
    let route = path.split('?').next().unwrap_or(path);
    SafeError(format!(
        "Agent Relay did not answer {method} {route} within {} seconds. \
This is not a setup problem; the core is still running. Try again shortly.",
        timeout.as_secs()
    ))
}

/// What to say when the session socket cannot be reached. A refused
/// connection (`PermissionDenied`) is not a missing core: an agent's sandbox
/// refuses it that way, Codex's whenever a command is not one its Agent
/// Relay rules can read, as is a socket that belongs to another user.
/// Saying "unavailable" there sent agents to report a dead core.
fn connect_error(error: &std::io::Error, method: &str, path: &str, timeout: Duration) -> SafeError {
    if timed_out(error) {
        timeout_error(method, path, timeout)
    } else if error.kind() == std::io::ErrorKind::PermissionDenied {
        SafeError(format!(
            "Access to Agent Relay's session socket was refused; the core may still be running. \
Either the agent's sandbox refused the command, or the socket belongs to another user. In a \
sandbox: {}",
            crate::relay::hosted_mcp::QUOTING_RULE
        ))
    } else {
        SafeError("Agent Relay's session socket is unavailable.".into())
    }
}

/// How long a subscription may take. The core waits up to five minutes for
/// a person to connect the provider in the browser
/// (`integrations::CONNECT_WAIT`), then makes several cloud requests; a
/// shorter wait here would report a failure the core goes on to complete.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(CONNECT_WAIT.as_secs() + 120);

/// The request `subscribe` sends for `pull`, or why it names no pull
/// request. Checked here so a mistyped argument never reaches the socket.
fn pull_subscription(pull: &str) -> Result<Vec<u8>> {
    let pull = pull.trim();
    // Judged on the glob's shape, not on finding "pulls" in it: a whole
    // repository named `pulls`, or owned by `pulls`, is not a pull request.
    let numbered = !pull.starts_with('/')
        && relayfile_glob("github", pull).is_some_and(|glob| {
            matches!(
                glob.split('/').collect::<Vec<_>>()[..],
                ["", "github", "repos", _, _, "pulls", number, "**"]
                    if number.bytes().all(|byte| byte.is_ascii_digit())
            )
        });
    if !numbered {
        return Err(SafeError(
            "Name one pull request as owner/repo#123 or https://github.com/owner/repo/pull/123."
                .into(),
        )
        .into());
    }
    Ok(serde_json::to_vec(
        &json!({"provider": "github", "resource": pull}),
    )?)
}

/// The session socket named by `build`'s pointer file
/// (`outbound::pointer_path`): Agent Relay's `relay-socket`, Agent Relay
/// Dev's `relay-socket.dev` or a profile build's `relay-socket.<id>`. Which
/// build a session belongs to cannot be told from here, so another build's
/// pointer is never tried in its place; when this build's is missing, the
/// error names the build asked for and the builds that are running.
pub fn pointed_socket(home: &Path, build: &Build) -> Result<std::path::PathBuf> {
    let directory = crate::relay::outbound::pointer_directory(home);
    let path = std::fs::read_to_string(directory.join(build.pointer_name()))
        .map_err(|_| SafeError(missing_pointer(&directory, build)))?;
    let path = Path::new(path.trim());
    if !path.is_absolute() {
        return Err(SafeError(format!(
            "{}'s session socket pointer is unreadable.",
            build.describe()
        ))
        .into());
    }
    Ok(path.to_path_buf())
}

fn missing_pointer(directory: &Path, build: &Build) -> String {
    let mut message = format!(
        "{} is not running: its session socket pointer {} is missing.",
        build.describe(),
        build.pointer_name()
    );
    match other_builds_hint(directory, build) {
        Some(others) => {
            message.push(' ');
            message.push_str(&others);
        }
        None => message.push_str(" Start the app or service."),
    }
    message
}

/// The other builds with a pointer in `directory`, and the flag that names
/// each; `None` when `build` is the only one, or none has one.
pub(crate) fn other_builds_hint(directory: &Path, build: &Build) -> Option<String> {
    let mut others: Vec<Build> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| Build::of_pointer(entry.file_name().to_str()?))
        .filter(|other| other != build)
        .collect();
    if others.is_empty() {
        return None;
    }
    others.sort_by_key(|other| other.pointer_name());
    let running = others
        .iter()
        .map(|other| format!("{} ({})", other.describe(), other.flag()))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Another build has a pointer: {running}. Pass that build's flag to go through it."
    ))
}

/// `agent-relay-node subscribe <pull>`: subscribes (or, with
/// `remove`, unsubscribes) the calling Codex or Claude session to one GitHub
/// pull request. The core identifies the session from this process; nothing
/// names it and no credential is sent.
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
type StartupReceipt = (std::path::PathBuf, Vec<u8>);

/// The answer [`codex_stop_hook`] prints for the hook's `input`, and the
/// startup receipt to acknowledge once it is printed: `{}` for any failure,
/// a SessionStart that took longer than `session_start` included.
fn codex_hook_answer(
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
fn write_codex_hook_answer(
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
    let written = serde_json::to_vec(&output)
        .map_err(std::io::Error::other)
        .and_then(|bytes| {
            stdout.write_all(&bytes)?;
            stdout.write_all(b"\n")?;
            stdout.flush()
        });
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

/// Agent Relay's Devin lifecycle hook (`devin::DevinSettings` installs it).
/// Reads Devin's hook payload on stdin and prints the injection for the
/// event — pending inbox messages as `additionalContext` while the session
/// works, or a `block` decision when it stops. The files are removed only
/// once the answer is fully written, so a failed or partial write keeps
/// the queue for a later boundary. An empty inbox, an event that does not
/// inject or any failure prints nothing and exits 0, so a hook boundary
/// can never break the session it observes. `--dev` selects Agent Relay
/// Dev's session socket (and drains an unmigrated legacy `inbox-dev.d` if
/// present, without reading production's `inbox.d`).
///
/// `question` is the question hook (`devin-hook --question`): it hands
/// `ask_user_question` over and never drains the inbox. A plain
/// `devin-hook` at PreToolUse, the question hook of an earlier build, hands
/// it over too.
pub fn devin_hook(development: bool, question: bool) -> Result<()> {
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 << 20).read_to_end(&mut input);
    let payload = serde_json::from_slice::<Value>(&input).unwrap_or_else(|_| json!({}));
    if question && payload["hook_event_name"] != crate::relay::devin::QUESTION_EVENT {
        return Ok(());
    }
    let home = match paths::home() {
        Ok(home) => home,
        Err(_) => return Ok(()),
    };
    // The question hook: Devin's ask_user_question goes to question
    // escalation, and is blocked with the reason once it was sent. Any
    // failure prints nothing, and Devin shows the question.
    if payload["hook_event_name"] == crate::relay::devin::QUESTION_EVENT {
        if payload["tool_name"] != crate::relay::devin::QUESTION_TOOL {
            return Ok(());
        }
        let output = session_hook_socket(None, &hook_build(development)).and_then(|socket| {
            let (status, body) = socket_response(
                &socket,
                "POST",
                "/claude/question",
                &input,
                QUESTION_HOOK_WAIT,
            )
            .ok()?;
            crate::relay::devin::question_hook_output(status, &body)
        });
        if let Some(output) = output {
            let mut stdout = std::io::stdout();
            stdout.write_all(&serde_json::to_vec(&output)?)?;
            stdout.write_all(b"\n")?;
        }
        return Ok(());
    }
    let config = crate::relay::devin::DevinConfig::from_env(&|key| std::env::var(key).ok(), &home);
    let legacy_dev_inbox = config.data_dir.join("relay").join("inbox-dev.d");
    // Hold a shared migration lock across reading, printing, and settling a
    // legacy `inbox-dev.d` queue so Dev startup migration (which takes an
    // exclusive lock) cannot move pending files underneath a running hook.
    let _migrate_guard = (development && owned_real_dir(&legacy_dev_inbox))
        .then(|| legacy_dev_inbox.parent())
        .flatten()
        .and_then(|parent| {
            crate::platform::fs::lock_shared(&parent.join(".inbox-migrate.lock")).ok()
        });
    let mut answer = if development {
        owned_real_dir(&legacy_dev_inbox)
            .then(|| crate::relay::devin::hook_answer_in(&legacy_dev_inbox, &payload))
            .flatten()
    } else {
        crate::relay::devin::hook_answer(&config, &payload)
    };
    // At a Stop not already continuing from a block, the build's turn-end
    // advisory from the core, after any pending messages or alone.
    let session = payload["session_id"].as_str().unwrap_or("");
    let turn_end = (payload["hook_event_name"] == "Stop"
        && !payload["stop_hook_active"].as_bool().unwrap_or(false))
    .then(|| {
        let socket = session_hook_socket(None, &hook_build(development))?;
        let advisory = turn_end_take(&socket, SessionKind::Devin, session)?;
        Some((socket, advisory))
    })
    .flatten();
    if !development {
        let _ = crate::relay::devin::activity::observe(
            &config,
            &crate::relay::process::SystemProcesses::default(),
            std::process::id() as i32,
            &payload,
            answer.is_some() || turn_end.is_some(),
        );
    }
    if let Some((_, advisory)) = &turn_end {
        let (output, consumed) = answer.unwrap_or_else(|| (json!({}), Vec::new()));
        answer = Some((
            crate::relay::turn_end_advisories::merge_stop(output, &advisory.text),
            consumed,
        ));
    }
    if let Some((output, consumed)) = answer {
        let mut stdout = std::io::stdout();
        let written = serde_json::to_vec(&output)
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                stdout.write_all(&bytes)?;
                stdout.write_all(b"\n")?;
                stdout.flush()
            });
        if written.is_ok() {
            crate::relay::devin::settle(&consumed);
            if let Some((socket, advisory)) = &turn_end {
                turn_end_shown(socket, SessionKind::Devin, session, &advisory.ids);
            }
        }
    }
    Ok(())
}

fn owned_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.file_type().is_dir() && crate::platform::fs::owned_by_current_user(&meta)
    })
}

fn hook_build(development: bool) -> Build {
    if development {
        Build::Development
    } else {
        Build::Production
    }
}

/// The core's turn-end advisory for `kind`'s session `session`
/// (`POST /turn-end/take`), or `None` when there is none or the core cannot
/// be reached within the hook's budget.
fn turn_end_take(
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
fn turn_end_shown(socket: &Path, kind: SessionKind, session: &str, ids: &[String]) {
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

/// Agent Relay's Cursor CLI hook (`cursor_cli::CursorSettings` installs it
/// for `postToolUse`, `stop` and `beforeSubmitPrompt`). Reads Cursor's hook
/// payload and, only when this process runs under the `cursor-agent`
/// holding the payload's conversation or directly under a Cursor editor
/// window's extension host (which it records as running that
/// conversation), claims that session's staged messages and prints them:
/// `additional_context` after a tool call, `followup_message` when the turn
/// completes. With `--wait` (the `stop` entry) a completed turn with
/// nothing pending, in the editor or a CLI session, waits for its next
/// message instead
/// (`cursor_cli::wait`). A claim is tombstoned once the answer is written
/// and put back if it is not (`cursor_cli::run_hook`). Anything else exits 0
/// with `cursor_cli::no_answer`'s output (`{}`, or `{"continue":true}` for
/// `beforeSubmitPrompt`), so a hook can never break the session it runs in.
/// `--dev` selects Agent Relay Dev's session socket (and drains an unmigrated
/// legacy `inbox-dev.d` if present, without reading production's `inbox.d`).
pub fn cursor_hook(development: bool, wait: bool) -> Result<()> {
    use crate::relay::cursor_cli::{wait as waiting, CursorConfig, CursorSettings};
    let mut input = Vec::new();
    let _ = std::io::stdin().take(4 << 20).read_to_end(&mut input);
    let payload = serde_json::from_slice::<Value>(&input).unwrap_or_else(|_| json!({}));
    let mut stdout = std::io::stdout();
    let mut answered = false;
    if let Some(target) = crate::relay::session_socket::provider_hook_target(development) {
        let config = CursorConfig::from_env(&|key| target.env(key), &target.home);
        let table = crate::relay::process::SystemProcesses::default();
        // From this process, so its own environment is checked too.
        let pid = std::process::id() as i32;
        let settings = CursorSettings::new(
            &config,
            CursorSettings::command_for(&std::env::current_exe().unwrap_or_default()),
        );
        let legacy_dev_inbox = target
            .home
            .join(".agentworkforce")
            .join("desktop")
            .join("cursor")
            .join("inbox-dev.d");
        let effective_config = if development {
            owned_real_dir(&legacy_dev_inbox)
                .then(|| config.clone().with_inbox(legacy_dev_inbox.clone()))
        } else {
            Some(config.clone())
        };
        if let Some(hook_config) = effective_config {
            let interrupts = wait.then(waiting::Interrupts::install);
            let stopping = || {
                interrupts
                    .as_ref()
                    .is_some_and(waiting::Interrupts::requested)
            };
            let installed =
                || settings.waits() && (!development || owned_real_dir(&legacy_dev_inbox));
            let claiming = |claim: &mut dyn FnMut() -> Option<waiting::Ended>| {
                if development {
                    let _migrate_guard = legacy_dev_inbox.parent().and_then(|parent| {
                        crate::platform::fs::lock_shared(&parent.join(".inbox-migrate.lock")).ok()
                    });
                    if !owned_real_dir(&legacy_dev_inbox) {
                        return Some(waiting::Ended::Removed);
                    }
                    settings
                        .while_waiting(claim)
                        .unwrap_or(Some(waiting::Ended::Removed))
                } else {
                    settings
                        .while_waiting(claim)
                        .unwrap_or(Some(waiting::Ended::Removed))
                }
            };
            let watch = wait.then(|| waiting::Watch {
                pid,
                until: std::time::Instant::now() + waiting::WAIT,
                poll: waiting::POLL,
                stopping: &stopping,
                installed: &installed,
                claiming: &claiming,
            });
            let mut write = |output: &Value| {
                answered = true;
                serde_json::to_vec(output)
                    .map_err(std::io::Error::other)
                    .and_then(|bytes| {
                        stdout.write_all(&bytes)?;
                        stdout.write_all(b"\n")?;
                        stdout.flush()
                    })
                    .is_ok()
            };
            // The build's turn-end advisory, asked of the core only once
            // `run_hook_with` has proved this hook runs under the conversation's
            // holder and its turn completed.
            let take = |session: &str| {
                turn_end_take(target.socket.as_deref()?, SessionKind::CursorCli, session)
            };
            let shown = |session: &str, ids: &[String]| {
                if let Some(socket) = target.socket.as_deref() {
                    turn_end_shown(socket, SessionKind::CursorCli, session, ids);
                }
            };
            let turn_end = crate::relay::cursor_cli::TurnEnd {
                take: &take,
                shown: &shown,
            };
            crate::relay::cursor_cli::run_hook_with(
                &hook_config,
                &table,
                pid,
                &payload,
                watch.as_ref(),
                Some(&turn_end),
                &mut write,
            );
        }
    }
    if !answered {
        let output = crate::relay::cursor_cli::no_answer(&payload);
        stdout.write_all(output.to_string().as_bytes())?;
        stdout.write_all(b"\n")?;
    }
    Ok(())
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

pub fn subscribe(socket: &Path, pull: &str, remove: bool) -> Result<()> {
    let body = pull_subscription(pull)?;
    let method = if remove { "DELETE" } else { "POST" };
    socket_exchange(
        socket,
        method,
        "/integrations/subscribe",
        &body,
        SUBSCRIBE_TIMEOUT,
    )
}

pub(crate) fn socket_exchange(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<()> {
    let (status, response) = socket_response_with(socket, method, path, body, timeout, &[])?;
    std::io::stdout().write_all(&response)?;
    std::io::stdout().write_all(b"\n")?;
    if !(200..300).contains(&status) {
        return Err(SafeError(format!(
            "The session socket refused this request ({status})."
        ))
        .into());
    }
    Ok(())
}

pub fn socket_response(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, Vec<u8>)> {
    socket_response_with(socket, method, path, body, timeout, &[])
}

/// Sends one request to the session socket with additional bounded headers.
/// Callers own validation of header names and values before using this seam.
pub fn socket_response_with_headers(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
    headers: &[(&str, &str)],
) -> Result<(u16, Vec<u8>)> {
    socket_response_with(socket, method, path, body, timeout, headers)
}

fn socket_response_with(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
    headers: &[(&str, &str)],
) -> Result<(u16, Vec<u8>)> {
    socket_response_with_peer(socket, method, path, body, timeout, headers)
        .map(|(status, body, _)| (status, body))
}

/// Returns the peer verified on this exchange for callers that need its PID.
pub(crate) fn socket_response_with_peer(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
    headers: &[(&str, &str)],
) -> Result<(u16, Vec<u8>, crate::relay::peer::PeerCredentials)> {
    socket_exchange_reading(socket, method, path, body, timeout, headers, false)
        .map(|(status, body, peer)| (status, body.to_vec(), peer))
}

/// The longest answer the session socket client reads.
const SOCKET_READ_LIMIT: usize = 4 * 1024 * 1024;

/// One request whose answer may carry a secret (a leased credential): the
/// read buffer is reserved at its full bound up front, so it never moves
/// and leaves an unzeroed copy behind, and the answer is returned in place,
/// zeroed when dropped.
pub(crate) fn socket_response_sensitive(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, zeroize::Zeroizing<Vec<u8>>)> {
    socket_exchange_reading(socket, method, path, body, timeout, &[], true)
        .map(|(status, body, _)| (status, body))
}

fn socket_exchange_reading(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
    headers: &[(&str, &str)],
    sensitive: bool,
) -> Result<(
    u16,
    zeroize::Zeroizing<Vec<u8>>,
    crate::relay::peer::PeerCredentials,
)> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| timeout_error(method, path, timeout))?;
    let on_timeout = |error: std::io::Error| -> anyhow::Error {
        if timed_out(&error) {
            timeout_error(method, path, timeout).into()
        } else {
            error.into()
        }
    };
    let mut stream = BlockingCoreStream::connect_until(socket, deadline)
        .map_err(|error| connect_error(&error, method, path, timeout))?;
    let peer = stream
        .peer_credentials()
        .ok()
        .filter(|peer| peer.uid == current_uid())
        .ok_or_else(|| {
            SafeError("The session socket is not served by your own Agent Relay core.".into())
        })?;
    let content_type = if matches!(
        path,
        "/register"
            | "/integrations/subscribe"
            | "/connect/join"
            | "/codex/stop-hook"
            | "/copilot/mcp"
            | "/antigravity/hook"
            | "/settings"
            | "/messages/consume"
    ) {
        "application/json"
    } else {
        "text/plain; charset=utf-8"
    };
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: relay\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n",
        body.len()
    )
    .map_err(on_timeout)?;
    for (name, value) in headers {
        write!(stream, "{name}: {value}\r\n").map_err(on_timeout)?;
    }
    write!(stream, "Connection: close\r\n\r\n").map_err(on_timeout)?;
    stream.write_all(body).map_err(on_timeout)?;
    // Zeroed when dropped: an answer may carry a leased credential.
    let mut response = zeroize::Zeroizing::new(if sensitive {
        Vec::with_capacity(SOCKET_READ_LIMIT + 1)
    } else {
        Vec::new()
    });
    (&mut stream)
        .take(SOCKET_READ_LIMIT as u64 + 1)
        .read_to_end(&mut response)
        .map_err(on_timeout)?;
    if Instant::now() >= deadline {
        return Err(timeout_error(method, path, timeout).into());
    }
    if response.len() > SOCKET_READ_LIMIT {
        return Err(SafeError("The session socket response was too large.".into()).into());
    }
    let split = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .ok_or_else(|| SafeError("The session socket returned an unreadable response.".into()))?;
    let status = std::str::from_utf8(&response[..split])?
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or_else(|| SafeError("The session socket returned an unreadable status.".into()))?;
    // In place: the head is drained without reallocating.
    response.drain(..split + 4);
    Ok((status, response, peer))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A Codex worker's send was refused by its sandbox (EPERM) and the probe
    // said the socket was unavailable, so the worker reported a dead core.
    #[test]
    fn a_refused_socket_is_not_reported_as_unavailable() {
        let wait = Duration::from_secs(5);
        let refused = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let text = connect_error(&refused, "POST", "/send?to=a", wait).0;
        assert!(text.starts_with("Access to Agent Relay's session socket was refused"));
        assert!(text.contains("the core may still be running"));
        assert!(text.contains(crate::relay::hosted_mcp::QUOTING_RULE));
        assert!(!text.contains("unavailable"));

        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::ConnectionRefused,
        ] {
            let text = connect_error(&kind.into(), "POST", "/send", wait).0;
            assert_eq!(
                text, "Agent Relay's session socket is unavailable.",
                "{kind:?}"
            );
        }
        let late = connect_error(
            &std::io::ErrorKind::TimedOut.into(),
            "POST",
            "/send?to=a",
            wait,
        )
        .0;
        assert!(late.starts_with("Agent Relay did not answer POST /send within 5 seconds."));
    }

    /// Codex's question hook with no core to reach prints `{}`, which Codex
    /// takes as allow: the question shows in its dialog, never lost.
    #[test]
    fn the_codex_question_hook_lets_the_dialog_show_when_the_core_is_unreachable() {
        let fixture: Value = serde_json::from_str(include_str!(
            "fixtures/questions/codex-0.154-pre-tool-use-request-user-input.json"
        ))
        .unwrap();
        let input = serde_json::to_vec(&fixture["input"]).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("no-core.sock");
        let not_a_socket = temp.path().join("plain-file.sock");
        std::fs::write(&not_a_socket, b"").unwrap();
        for socket in [&missing, &not_a_socket] {
            let (answer, receipt) = codex_hook_answer(
                &input,
                Some(socket),
                &Build::Production,
                SESSION_START_TIMEOUT,
            );
            assert_eq!(answer, json!({}), "{}", socket.display());
            assert!(receipt.is_none());
        }
        let (answer, _) = codex_hook_answer(
            b"not json",
            Some(&missing),
            &Build::Production,
            SESSION_START_TIMEOUT,
        );
        assert_eq!(answer, json!({}));
    }

    /// Failed writes/flushes must leave startup fallback available.
    #[test]
    fn codex_startup_ack_follows_successful_output_flush() {
        struct Output {
            bytes: Vec<u8>,
            fail_write: bool,
            fail_flush: bool,
        }
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.fail_write {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail_flush {
                    Err(std::io::ErrorKind::BrokenPipe.into())
                } else {
                    Ok(())
                }
            }
        }
        for (fail_write, fail_flush) in [(false, false), (true, false), (false, true)] {
            let mut output = Output {
                bytes: Vec::new(),
                fail_write,
                fail_flush,
            };
            let mut acknowledged = false;
            let result =
                write_codex_hook_answer(&mut output, &json!({"hookSpecificOutput":{}}), || {
                    acknowledged = true
                });
            assert_eq!(result.is_ok(), !fail_write && !fail_flush);
            assert_eq!(acknowledged, result.is_ok());
            // cs#30: a hook whose output is gone says so, not "check your
            // connection" (`cli::main`'s generic line).
            if let Err(error) = result {
                assert_eq!(
                    error.downcast_ref::<SafeError>().unwrap().0,
                    CODEX_HOOK_WRITE_FAILED
                );
            }
        }
        assert_eq!(
            CODEX_HOOK_WRITE_FAILED,
            "Agent Relay hook could not write its answer to Codex (the hook was stopped or its \
             output closed)."
        );
    }

    /// cs#30: the whole SessionStart hook run stays within Codex's limit for
    /// it, with room for `cmd.exe` and the process start on Windows; other
    /// platforms keep their eight seconds.
    #[test]
    fn the_session_start_wait_stays_within_codex_hook_limit() {
        let limit = Duration::from_secs(crate::relay::codex::stop_hook::HOOK_TIMEOUT_SECS);
        for windows in [true, false] {
            let wait = session_start_timeout(windows);
            assert!(!wait.is_zero(), "windows={windows}");
            assert!(
                wait + hook_start_margin(windows) <= limit,
                "windows={windows}"
            );
        }
        assert!(hook_start_margin(true) >= Duration::from_secs(4));
        assert_eq!(session_start_timeout(true), Duration::from_secs(6));
        assert_eq!(session_start_timeout(false), Duration::from_secs(8));
        assert_eq!(SESSION_START_TIMEOUT, session_start_timeout(cfg!(windows)));
    }

    /// cs#30: a core that does not answer a SessionStart within the wait
    /// gets `{}` printed, and the hook succeeds (exit 0), so Codex goes on.
    #[test]
    fn a_session_start_past_its_wait_prints_an_empty_answer() {
        let (_directory, socket, held) = serve_once(|stream| async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(stream);
        });
        let input = serde_json::to_vec(
            &json!({"session_id": "019a0000-0000-7000-8000-000000000001",
            "hook_event_name": "SessionStart", "source": "compact", "cwd": "/w"}),
        )
        .unwrap();
        let started = Instant::now();
        let (answer, receipt) = codex_hook_answer(
            &input,
            Some(&socket),
            &Build::Production,
            Duration::from_millis(200),
        );
        assert!(started.elapsed() < Duration::from_millis(1500));
        assert_eq!(answer, json!({}));
        assert!(receipt.is_none());
        let mut output = Vec::new();
        write_codex_hook_answer(&mut output, &answer, || {}).unwrap();
        assert_eq!(output, b"{}\n");
        held.join().unwrap();
    }

    /// A SessionStart names its source to the core, which restores the
    /// reply guidance after a compaction; other events send no source.
    #[test]
    fn the_session_start_source_reaches_the_core() {
        for (event, source) in [("SessionStart", Some("compact")), ("Stop", None)] {
            let (_directory, socket, served) = serve_once(|stream| async move {
                let (read, mut write) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if let Some(value) = line.strip_prefix("Content-Length: ") {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                tokio::io::AsyncReadExt::read_exact(&mut reader, &mut body)
                    .await
                    .unwrap();
                let answer = br#"{"ok":true,"data":{}}"#;
                write
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                            answer.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                write.write_all(answer).await.unwrap();
                serde_json::from_slice::<Value>(&body).unwrap()
            });
            let input = serde_json::to_vec(
                &json!({"session_id": "019a0000-0000-7000-8000-000000000001",
                "hook_event_name": event, "source": "compact"}),
            )
            .unwrap();
            let (answer, _) = codex_hook_answer(
                &input,
                Some(&socket),
                &Build::Production,
                Duration::from_secs(5),
            );
            assert_eq!(answer, json!({}));
            let sent = served.join().unwrap();
            assert_eq!(sent["hook_event_name"], event);
            assert_eq!(sent["source"].as_str(), source, "{event}");
        }
    }

    use crate::relay::transport::{CoreListener, CoreStream};
    use std::future::Future;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    /// Serves one connection at a fresh socket, on a runtime of its own in a
    /// thread, as `serve` decides.
    fn serve_once<F, Fut, T>(
        serve: F,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::thread::JoinHandle<T>,
    )
    where
        F: FnOnce(CoreStream) -> Fut + Send + 'static,
        Fut: Future<Output = T>,
        T: Send + 'static,
    {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("s.sock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut listener = {
            let _entered = runtime.enter();
            CoreListener::bind(&socket).unwrap()
        };
        let served = std::thread::spawn(move || {
            runtime.block_on(async move {
                let stream = listener.accept().await.unwrap();
                serve(stream).await
            })
        });
        (directory, socket, served)
    }

    #[test]
    fn native_copilot_transport_posts_json() {
        let (_directory, socket, served) = serve_once(|mut stream| async move {
            use tokio::io::AsyncReadExt;
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                assert!(head.len() < 4096);
                head.push(stream.read_u8().await.unwrap());
            }
            let mut body = [0; 2];
            stream.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"{}");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
            String::from_utf8(head).unwrap()
        });
        let (status, _) = socket_response(
            &socket,
            "POST",
            "/copilot/mcp",
            b"{}",
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(status, 200);
        let head = served.join().unwrap();
        assert!(head.starts_with("POST /copilot/mcp HTTP/1.1\r\n"));
        assert!(head.contains("\r\nContent-Type: application/json\r\n"));
    }

    #[test]
    fn a_trickling_response_cannot_renew_the_whole_request_deadline() {
        let (_directory, socket, served) = serve_once(|stream| async move {
            let (read, mut write) = stream.into_split();
            let mut reader = tokio::io::BufReader::new(read);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            for byte in b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}" {
                tokio::time::sleep(Duration::from_millis(25)).await;
                if write.write_all(&[*byte]).await.is_err() {
                    break;
                }
            }
        });
        let error = socket_response(
            &socket,
            "POST",
            "/copilot/hook",
            b"",
            Duration::from_millis(150),
        )
        .unwrap_err();
        assert!(error
            .downcast_ref::<SafeError>()
            .unwrap()
            .0
            .contains("POST /copilot/hook"));
        served.join().unwrap();
    }

    #[test]
    fn an_expired_session_deadline_never_attempts_connection_setup() {
        let error = match BlockingCoreStream::connect_until(Path::new("/unused"), Instant::now()) {
            Ok(_) => panic!("an expired deadline connected"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_silent_core_times_out_as_a_named_route_not_a_setup_failure() {
        // Accept and hold the connection without ever answering.
        let (_directory, socket, held) = serve_once(|stream| async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            drop(stream);
        });
        let error = socket_response(
            &socket,
            "GET",
            "/agents?address=alice",
            b"",
            Duration::from_millis(200),
        )
        .unwrap_err();
        let safe = error
            .downcast_ref::<SafeError>()
            .expect("a timeout is reported as a SafeError");
        assert!(safe.0.contains("GET /agents"), "{}", safe.0);
        assert!(
            !safe.0.contains("alice"),
            "the query is not echoed: {}",
            safe.0
        );
        assert!(safe.0.contains("not a setup problem"), "{}", safe.0);
        held.join().unwrap();
    }

    /// A socket that answers one request with `status` and `body`, and
    /// hands back the request line it read.
    fn answer_once(
        status: u16,
        body: &str,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::thread::JoinHandle<String>,
    ) {
        let body = body.to_string();
        serve_once(move |stream| async move {
            let (read, mut write) = stream.into_split();
            let mut request = String::new();
            let mut reader = tokio::io::BufReader::new(read);
            reader.read_line(&mut request).await.unwrap();
            // Closing a Unix socket with unread request bytes can reset the
            // client's connection instead of delivering this fixture's error.
            loop {
                let mut header = String::new();
                assert_ne!(reader.read_line(&mut header).await.unwrap(), 0);
                if header == "\r\n" {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            write.write_all(response.as_bytes()).await.unwrap();
            request
        })
    }

    #[test]
    fn relay_read_prints_the_kept_message_or_says_why_not() {
        let text = "[via Agent Relay — from @alice · ref 0123456789ab]\n\nCheck CI.";
        let ok =
            json!({"ok": true, "data": {"message_id": "m1", "ref": "0123456789ab", "text": text}});
        let (_dir, socket, served) = answer_once(200, &ok.to_string());
        // A core that names no framing gives a peer's.
        assert_eq!(
            read_text(&socket, "0123456789ab").unwrap(),
            (
                text.to_string(),
                crate::relay::message_pointer::Framing::Peer
            )
        );
        assert!(served
            .join()
            .unwrap()
            .starts_with("GET /messages?ref=0123456789ab "));
        let owner = json!({"ok": true, "data": {"message_id": "m1", "ref": "0123456789ab",
            "text": text, "framing": "owner"}});
        let (_dir, socket, served) = answer_once(200, &owner.to_string());
        assert_eq!(
            read_text(&socket, "0123456789ab").unwrap().1,
            crate::relay::message_pointer::Framing::Owner
        );
        served.join().unwrap();

        let missing = json!({"ok": false, "error": {"code": "message_not_found",
            "message": "No message 0123456789ab was kept for this session, or it expired."}});
        let (_dir, socket, served) = answer_once(404, &missing.to_string());
        let error = read_text(&socket, "0123456789ab").unwrap_err();
        let safe = error.downcast_ref::<SafeError>().unwrap();
        assert!(safe.0.contains("was kept for this session"), "{}", safe.0);
        served.join().unwrap();

        let error = read_text(Path::new("/unused"), "../etc").unwrap_err();
        assert!(error
            .downcast_ref::<SafeError>()
            .unwrap()
            .0
            .contains("12-character ref"));
    }

    #[test]
    fn native_read_acknowledges_only_after_complete_successful_output_and_flush() {
        use crate::relay::message_pointer::Framing;
        struct Sink {
            fail_write: bool,
            fail_flush: bool,
            flushed: std::rc::Rc<std::cell::Cell<bool>>,
        }
        impl Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.fail_write {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail_flush {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                self.flushed.set(true);
                Ok(())
            }
        }
        for (fail_write, fail_flush) in [(true, false), (false, true), (false, false)] {
            let flushed = std::rc::Rc::new(std::cell::Cell::new(false));
            let acknowledged = std::cell::Cell::new(false);
            let mut output = Sink {
                fail_write,
                fail_flush,
                flushed: flushed.clone(),
            };
            let result = show_read("complete message", Framing::Peer, &mut output, || {
                assert!(flushed.get());
                acknowledged.set(true);
                Ok(())
            });
            assert_eq!(result.is_ok(), !fail_write && !fail_flush);
            assert_eq!(acknowledged.get(), result.is_ok());
        }
    }

    async fn read_protocol(
        mut listener: CoreListener,
        replies: Vec<(u16, Value)>,
    ) -> Vec<(String, Vec<u8>)> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let mut requests = Vec::new();
        for (status, reply) in replies {
            let stream = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let (read, mut write) = stream.into_split();
            let mut read = tokio::io::BufReader::new(read);
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(read.read_line(&mut line).await.unwrap() > 0);
                if let Some(value) = line.strip_prefix("Content-Length: ") {
                    length = value.trim().parse().unwrap();
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; length];
            read.read_exact(&mut body).await.unwrap();
            requests.push((head, body));
            let response = reply.to_string();
            let header = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response.len(),
            );
            write.write_all(header.as_bytes()).await.unwrap();
            write.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    }

    fn read_round_trip(
        ticket: Option<String>,
        ack_status: u16,
        ack_reply: Value,
    ) -> (Result<(), String>, String, Vec<(String, Vec<u8>)>) {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("s.sock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = {
            let _entered = runtime.enter();
            CoreListener::bind(&socket).unwrap()
        };
        let mut data = json!({"text": "synthetic whole message", "framing": "peer"});
        let mut replies = Vec::new();
        if let Some(ticket) = ticket {
            data["consume_ticket"] = json!(ticket);
            replies.push((ack_status, ack_reply));
        }
        replies.insert(0, (200, json!({"ok": true, "data": data})));
        let served = std::thread::spawn(move || runtime.block_on(read_protocol(listener, replies)));
        let mut output = Vec::new();
        let result = read_message_to(&socket, "0123456789ab", &mut output)
            .map_err(|error| error.to_string());
        (
            result,
            String::from_utf8(output).unwrap(),
            served.join().unwrap(),
        )
    }

    #[test]
    fn native_read_helper_round_trip_keeps_ticket_out_of_output_and_posts_json() {
        let ticket = "b".repeat(64);
        let (result, output, requests) = read_round_trip(
            Some(ticket.clone()),
            200,
            json!({"ok": true, "data": {"consume_queued": true}}),
        );
        result.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].0.starts_with("GET /messages?ref=0123456789ab "));
        assert!(requests[1].0.starts_with("POST /messages/consume "));
        assert!(requests[1]
            .0
            .contains("\r\nContent-Type: application/json\r\n"));
        assert_eq!(
            serde_json::from_slice::<Value>(&requests[1].1).unwrap(),
            json!({"ref": "0123456789ab", "ticket": ticket})
        );
        assert!(output.starts_with("synthetic whole message\n\n"));
        assert!(!output.contains(&ticket));
    }

    #[test]
    fn native_read_helper_keeps_legacy_reads_and_reports_failed_admission() {
        let (result, output, requests) = read_round_trip(None, 200, Value::Null);
        result.unwrap();
        assert!(output.starts_with("synthetic whole message\n\n"));
        assert_eq!(requests.len(), 1, "no consume POST without a ticket");
        for (status, response) in [
            (
                409,
                json!({"ok": false, "error": {"code": "consume_unverified"}}),
            ),
            (
                503,
                json!({"ok": false, "error": {"code": "consume_save_unavailable"}}),
            ),
            (200, json!({"ok": true, "data": {}})),
        ] {
            let (result, output, requests) =
                read_round_trip(Some("b".repeat(64)), status, response);
            assert!(result.unwrap_err().contains("could not be saved"));
            assert!(output.starts_with("synthetic whole message\n\n"));
            assert_eq!(requests.len(), 2);
        }
    }

    #[test]
    fn the_socket_client_waits_longer_than_the_core_bounds_its_upstreams() {
        assert!(SOCKET_TIMEOUT >= Duration::from_secs(60));
    }

    #[test]
    fn socket_client_allows_only_named_session_routes() {
        for (method, path) in [
            ("POST", "/send"),
            ("POST", "/send?address=alice"),
            ("POST", "/attachments/fetch?file_id=file_1"),
            ("POST", "/connect/send"),
            ("POST", "/connect/send?to=alice"),
            ("POST", "/register"),
            ("DELETE", "/register"),
            ("POST", "/connect/leave"),
            ("POST", "/integrations/subscribe"),
            ("DELETE", "/integrations/subscribe"),
            ("POST", "/setup/sign-in"),
            ("POST", "/setup/sharing"),
            ("POST", "/setup/auto-activate"),
            ("POST", "/setup/direct-delivery"),
            ("POST", "/webhooks"),
            ("DELETE", "/webhooks"),
            ("GET", "/agents"),
            ("GET", "/setup/status"),
            ("GET", "/whoami"),
            ("GET", "/connect/status"),
            ("GET", "/messages?ref=0123456789ab"),
            ("GET", "/messages?sent_message_id=message_123"),
            ("GET", "/settings"),
            ("PATCH", "/settings"),
            ("POST", "/channels/subscribe?channel=swarm"),
            ("DELETE", "/channels/subscribe?channel=swarm"),
            ("POST", "/channels"),
            ("POST", "/channels?channel=swarm"),
            ("POST", "/channels?channel=swarm&topic=Release%20work"),
        ] {
            assert!(socket_request_allowed(method, path), "{method} {path}");
        }
        for (method, path) in [
            ("GET", "/setup/sign-in"),
            ("GET", "/setup/sharing"),
            ("POST", "/setup/sign-in?extra=1"),
            ("POST", "/setup/status"),
            ("GET", "/webhooks"),
            ("PATCH", "/webhooks"),
            ("POST", "/attachments/fetch"),
            ("GET", "/messages"),
            ("GET", "/messages?sent_message_id=.."),
            (
                "GET",
                "/messages?sent_message_id=message_123&ref=0123456789ab",
            ),
            ("POST", "/messages?sent_message_id=message_123"),
            ("POST", "/messages?ref=0123456789ab"),
            ("POST", "/connect/join"),
            ("POST", "/whoami"),
            ("DELETE", "/connect/leave"),
            ("GET", "/setup/status?extra=1"),
            ("POST", "/integrations/subscribe?extra=1"),
            ("GET", "/agents\r\nInjected: yes"),
            ("post", "/register"),
            ("PATCH", "/settings?extra=1"),
            ("PATCH", "/register"),
            ("PUT", "/settings"),
            ("POST", "/channels/subscribe"),
            ("GET", "/channels/subscribe?channel=swarm"),
            ("GET", "/channels"),
            ("DELETE", "/channels"),
            ("DELETE", "/channels?channel=swarm"),
            ("POST", "/channels?extra=1"),
            ("POST", "/channels/swarm"),
            ("POST", "/channels?channel=a b"),
        ] {
            assert!(!socket_request_allowed(method, path), "{method} {path}");
        }
        let error =
            socket_request(Path::new("/unused"), "GET", "/setup/sign-in", None).unwrap_err();
        assert!(error
            .to_string()
            .contains("Unsupported relay socket request"));
    }

    #[test]
    fn attachment_fetch_outlives_the_servers_fetch_budget() {
        assert!(socket_request_timeout("/attachments/fetch?file_id=file_1") > FETCH_TIMEOUT);
        assert_eq!(socket_request_timeout("/send?to=alice"), SOCKET_TIMEOUT);
    }

    #[test]
    fn subscribe_sends_only_one_named_pull_request() {
        for pull in [
            "acme/api#42",
            " acme/api#42 ",
            "https://github.com/acme/api/pull/42",
            "https://github.com/acme/api/pull/42/files",
        ] {
            let body: Value = serde_json::from_slice(&pull_subscription(pull).unwrap()).unwrap();
            assert_eq!(
                body,
                json!({"provider": "github", "resource": pull.trim()}),
                "{pull}"
            );
        }
        // A whole repository, another provider's tree, a raw glob and an
        // address elsewhere are refused before any socket is opened.
        for bad in [
            "",
            "acme/api",
            "acme/api#",
            "42",
            "pulls/api",
            "acme/pulls",
            "pulls/pulls",
            "https://github.com/acme/pulls",
            "/github/repos/acme/api/pulls/42/**",
            "/github/repos/acme/api/**",
            "https://example.com/acme/api/pull/42",
            "https://github.com/acme/api/issues/42",
            "acme/api#42\",\"to\":\"@other",
        ] {
            let error = pull_subscription(bad).unwrap_err().to_string();
            assert!(error.contains("owner/repo#123"), "{bad}: {error}");
            let error = subscribe(Path::new("/unused"), bad, false).unwrap_err();
            assert!(error.to_string().contains("owner/repo#123"), "{bad}");
        }
    }

    #[test]
    fn subscribe_accepts_a_pull_request_of_a_repository_named_pulls() {
        for pull in [
            "pulls/api#7",
            "acme/pulls#7",
            "https://github.com/pulls/pulls/pull/7",
        ] {
            assert!(pull_subscription(pull).is_ok(), "{pull}");
        }
    }

    #[test]
    fn subscribe_waits_longer_than_the_core_waits_for_a_provider() {
        assert!(SUBSCRIBE_TIMEOUT > CONNECT_WAIT + Duration::from_secs(60));
    }

    #[test]
    fn subscribe_finds_the_socket_through_its_own_builds_pointer() {
        let home = tempfile::tempdir().unwrap();
        let production = Build::Production;
        let development = Build::Development;
        let devaws = Build::Profile("devaws".into());
        let missing = pointed_socket(home.path(), &production)
            .unwrap_err()
            .to_string();
        assert_eq!(
            missing,
            "Agent Relay is not running: its session socket pointer relay-socket is missing. Start the app or service."
        );
        let directory = home.path().join(".agentworkforce/desktop");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("relay-socket"), "relative.sock\n").unwrap();
        let relative = pointed_socket(home.path(), &production)
            .unwrap_err()
            .to_string();
        assert_eq!(
            relative,
            "Agent Relay's session socket pointer is unreadable."
        );
        // Absolute on this platform.
        let absolute = |path: &str| {
            if cfg!(windows) {
                format!("C:{path}")
            } else {
                path.to_string()
            }
        };
        let live = absolute("/run/user/1/relay.sock");
        std::fs::write(directory.join("relay-socket"), format!("{live}\n")).unwrap();
        assert_eq!(
            pointed_socket(home.path(), &production).unwrap(),
            Path::new(&live)
        );
        // Another build's pointer is named, never used in its place.
        let other = pointed_socket(home.path(), &development)
            .unwrap_err()
            .to_string();
        assert_eq!(
            other,
            "Agent Relay Dev is not running: its session socket pointer relay-socket.dev is missing. Another build has a pointer: Agent Relay (neither --dev nor --profile). Pass that build's flag to go through it."
        );
        let dev = absolute("/tmp/dev/relay.sock");
        std::fs::write(directory.join("relay-socket.dev"), format!("{dev}\n")).unwrap();
        assert_eq!(
            pointed_socket(home.path(), &development).unwrap(),
            Path::new(&dev)
        );
        let profile = pointed_socket(home.path(), &devaws)
            .unwrap_err()
            .to_string();
        assert!(
            profile.starts_with("the devaws profile build of Agent Relay is not running: its session socket pointer relay-socket.devaws is missing."),
            "{profile}"
        );
        let aws = absolute("/tmp/aws/relay.sock");
        std::fs::write(directory.join("relay-socket.devaws"), format!("{aws}\n")).unwrap();
        assert_eq!(
            pointed_socket(home.path(), &devaws).unwrap(),
            Path::new(&aws)
        );
        // A profile build's pointer never answers for Agent Relay, and the
        // temporary files a write leaves are not builds.
        std::fs::remove_file(directory.join("relay-socket")).unwrap();
        std::fs::write(directory.join(".relay-socket.abc123"), "x").unwrap();
        let other = pointed_socket(home.path(), &production)
            .unwrap_err()
            .to_string();
        assert_eq!(
            other,
            "Agent Relay is not running: its session socket pointer relay-socket is missing. Another build has a pointer: Agent Relay Dev (--dev), the devaws profile build of Agent Relay (--profile=devaws). Pass that build's flag to go through it."
        );
    }
}

pub(crate) mod antigravity_hook;
pub use antigravity_hook::{antigravity_call, antigravity_hook};
mod antigravity_sidecar;
pub use antigravity_sidecar::antigravity_sidecar;
mod copilot_hook;
pub use copilot_hook::copilot_hook;
