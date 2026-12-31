use super::{session_hook_socket, socket_response};
use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufReader, Read, Write};
use std::time::Duration;

const MAX_INPUT: u64 = 16 << 20;

/// How long the question hook waits for the core: past the route's own
/// limit and the proof before it (`outbound::hooks::antigravity`'s
/// `QUESTION_BUDGET`), inside the 30 s Antigravity waits for the hook
/// (`antigravity::settings::QUESTION_TIMEOUT_SECS`).
pub(crate) const QUESTION_WAIT: Duration = Duration::from_secs(28);

/// How long the call hook waits for the core, inside the 10 s Antigravity
/// waits for the hook. Without an answer the command runs as it was.
const CALL_WAIT: Duration = Duration::from_secs(8);

/// How long a command waits for its ticket to be bound.
const PRESENT_WAIT: Duration = Duration::from_secs(5);

/// Presents the ticket in this process's own arguments, which the core reads
/// itself (`antigravity-call --ticket=<id>`, `relay::antigravity::call`). It
/// goes before a person's command, so it prints nothing and never fails.
pub fn antigravity_call(development: bool, profile: Option<&str>) {
    let Ok(build) = crate::relay::outbound::Build::named(development, profile) else {
        return;
    };
    let Some(socket) = session_hook_socket(None, &build) else {
        return;
    };
    let body = json!({"relayEvent": crate::relay::antigravity::call::PRESENT}).to_string();
    let _ = socket_response(
        &socket,
        "POST",
        "/antigravity/hook",
        body.as_bytes(),
        PRESENT_WAIT,
    );
}

/// Antigravity lifecycle hook client (`antigravity-hook --event
/// start|pre|post|stop|question|call`). Talks only to this user's session socket.
/// On `stop` after normal turn completion (`NO_TOOL_CALL`), briefly waits for
/// an incoming relay message. Later messages stay queued for the
/// conversation's next hook invocation. `question` is `PreToolUse` for
/// `ask_question`: one request, whose answer refuses the tool call once the
/// question went to the question inbox; anything else prints `{}`, and
/// Antigravity asks as usual.
pub fn antigravity_hook(development: bool, profile: Option<&str>, event: &str) -> Result<()> {
    let Some(mut value) = input(std::io::stdin().lock(), event) else {
        std::io::stdout().write_all(b"{}\n")?;
        return Ok(());
    };
    let build =
        crate::relay::outbound::Build::named(development, profile).map_err(anyhow::Error::msg)?;
    let Some(socket) = session_hook_socket(None, &build) else {
        std::io::stdout().write_all(b"{}\n")?;
        return Ok(());
    };
    if event == crate::relay::antigravity::QUESTION_FLAG {
        let answer = run_question_hook(&socket, &mut value)?;
        return write_answer(&answer);
    }
    if event == crate::relay::antigravity::call::CALL_FLAG {
        return ask_once(&socket, &value, CALL_WAIT, |answer| {
            answer["overwrite"]["CommandLine"].is_string()
        });
    }
    let wait = event == "stop" && value["terminationReason"].as_str() == Some("NO_TOOL_CALL");
    let transcript = transcript_snapshot(&value, wait);
    if let Some(answer) = poll_loop(&socket, &mut value, event, wait, &transcript)? {
        return write_answer(&answer);
    }
    std::io::stdout().write_all(b"{}\n")?;
    Ok(())
}

/// Asks the core once and prints its answer when it is `usable`, and `{}`,
/// which leaves the tool call as it was, when it is not or none came.
fn ask_once(
    socket: &std::path::Path,
    value: &Value,
    wait: Duration,
    usable: impl Fn(&Value) -> bool,
) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    let answer = socket_response(socket, "POST", "/antigravity/hook", &body, wait)
        .ok()
        .filter(|(status, _)| *status == 200)
        .and_then(|(_, bytes)| parse_answer(&bytes))
        .filter(usable)
        .unwrap_or_else(|| json!({}));
    write_answer(&answer)
}

fn poll_loop(
    socket: &std::path::Path,
    value: &mut Value,
    event: &str,
    wait: bool,
    transcript: &Option<(std::path::PathBuf, u64)>,
) -> Result<Option<Value>> {
    // Stop hooks are synchronous in Antigravity: a long poll leaves the chat
    // showing "Working" after it has already answered. Keep a short idle
    // window, while giving an in-flight poll enough time to return any
    // message the core has already handed to this hook.
    let until = std::time::Instant::now() + Duration::from_secs(if wait { 5 } else { 0 });
    for poll in 0u64.. {
        let remaining = until.saturating_duration_since(std::time::Instant::now());
        if poll > 0 && remaining.is_zero() {
            break;
        }
        let timeout = poll_timeout(event, wait, remaining);
        match poll_once(socket, value, poll, timeout)? {
            PollReply::Answer(answer) => return Ok(Some(answer)),
            PollReply::Break => break,
            PollReply::Continue { wait_allowed } => {
                let left = until.saturating_duration_since(std::time::Instant::now());
                if !wait || !wait_allowed || left.is_zero() || transcript_changed(transcript) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1000).min(left));
            }
        }
    }
    Ok(None)
}

enum PollReply {
    Break,
    Continue { wait_allowed: bool },
    Answer(Value),
}

fn run_question_hook(socket: &std::path::Path, value: &mut Value) -> Result<Value> {
    // The core bounds the proof and the question by this, the moment
    // this hook stops waiting, so a question it sends always reaches
    // the hook before Antigravity gives up on it.
    value["relayQuestionDeadlineMs"] = json!(now_ms()? + QUESTION_WAIT.as_millis());
    Ok(serde_json::to_vec(value)
        .ok()
        .and_then(|body| {
            socket_response(socket, "POST", "/antigravity/hook", &body, QUESTION_WAIT).ok()
        })
        .filter(|(status, _)| *status == 200)
        .and_then(|(_, bytes)| parse_answer(&bytes))
        .filter(|answer| answer["decision"] == "deny")
        .unwrap_or_else(|| json!({})))
}

fn transcript_snapshot(value: &Value, wait: bool) -> Option<(std::path::PathBuf, u64)> {
    if !wait {
        return None;
    }
    value["transcriptPath"]
        .as_str()
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_file())
        .and_then(|p| std::fs::metadata(&p).ok().map(|m| (p, m.len())))
}

fn transcript_changed(transcript: &Option<(std::path::PathBuf, u64)>) -> bool {
    transcript.as_ref().is_some_and(|(path, start_len)| {
        std::fs::metadata(path).is_ok_and(|m| m.len() != *start_len)
    })
}

fn poll_timeout(event: &str, wait: bool, remaining: Duration) -> Duration {
    match event {
        "start" => Duration::from_secs(18),
        "stop" if wait => stop_poll_timeout(remaining),
        "stop" => Duration::from_secs(5),
        _ => Duration::from_secs(8),
    }
}

fn now_ms() -> Result<u128> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis())
}

fn poll_once(
    socket: &std::path::Path,
    value: &mut Value,
    poll: u64,
    timeout: Duration,
) -> Result<PollReply> {
    // The core logs a waiting stop hook's decision on its first poll only.
    value["relayPoll"] = json!(poll);
    // The server's blocking claim may resume after this socket poll has
    // timed out. Leave a small response margin and fence the claim on the
    // server while its journal lock is held.
    let margin = timeout.saturating_sub(Duration::from_millis(500));
    value["relayClaimDeadlineMs"] = json!(now_ms()? + margin.as_millis());
    let body = serde_json::to_vec(value)?;
    let Ok((status, bytes)) = socket_response(socket, "POST", "/antigravity/hook", &body, timeout)
    else {
        return Ok(PollReply::Break);
    };
    if status != 200 {
        return Ok(PollReply::Break);
    }
    let Some(mut answer) = parse_answer(&bytes) else {
        return Ok(PollReply::Break);
    };
    let wait_allowed = answer
        .as_object_mut()
        .and_then(|o| o.remove("relayWait"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if answer.as_object().is_some_and(|o| !o.is_empty()) {
        return Ok(PollReply::Answer(answer));
    }
    Ok(PollReply::Continue { wait_allowed })
}

fn write_answer(answer: &Value) -> Result<()> {
    let mut stdout = std::io::stdout();
    stdout.write_all(serde_json::to_string(answer)?.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

fn stop_poll_timeout(remaining: Duration) -> Duration {
    remaining.max(Duration::from_secs(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The question hook hands the whole tool call to the core, from
    /// agy's own `PreToolUse` stdin
    /// (`fixtures/questions/agy-1.6.1-pre-tool-use-ask-question.json`); a
    /// question event without its call asks nothing.
    #[test]
    fn the_question_hook_hands_over_the_tool_call() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../fixtures/questions/agy-1.6.1-pre-tool-use-ask-question.json"
        ))
        .unwrap();
        let stdin = serde_json::to_vec(&fixture["input"]).unwrap();
        let value = input(stdin.as_slice(), "question").unwrap();
        assert_eq!(value["relayEvent"], "question");
        assert_eq!(value["conversationId"], fixture["input"]["conversationId"]);
        assert_eq!(value["cwd"], "/work/project");
        assert_eq!(value["toolCall"]["name"], "ask_question");
        assert_eq!(
            value["toolCall"]["args"],
            fixture["input"]["toolCall"]["args"]
        );
        // Other events never carry a tool call.
        assert!(input(stdin.as_slice(), "pre")
            .unwrap()
            .get("toolCall")
            .is_none());
        let mut without = fixture["input"].clone();
        without.as_object_mut().unwrap().remove("toolCall");
        let stdin = serde_json::to_vec(&without).unwrap();
        assert!(input(stdin.as_slice(), "question").is_none());
    }

    /// The call hook asks the core only about a command that may call Agent
    /// Relay. Every other `run_command` runs as it was, without waiting.
    #[test]
    fn the_call_hook_hands_over_only_commands_that_may_call_agent_relay() {
        let stdin = |name: &str, command: &str| {
            json!({"conversationId": "c", "toolCall":
                {"id": "1", "name": name, "args": {"CommandLine": command, "Cwd": "/work"}}})
            .to_string()
        };
        let whoami = stdin("run_command", "agent-relay-probe whoami");
        let value = input(whoami.as_bytes(), "call").unwrap();
        assert_eq!(value["relayEvent"], "call");
        assert_eq!(
            value["toolCall"],
            json!({"name": "run_command", "args": {"CommandLine": "agent-relay-probe whoami"}})
        );
        for other in [
            stdin("run_command", "npm test"),
            stdin("read_file", "agent-relay-probe whoami"),
            json!({"conversationId": "c"}).to_string(),
        ] {
            assert!(input(other.as_bytes(), "call").is_none(), "{other}");
        }
    }

    #[test]
    fn a_stop_poll_near_the_deadline_can_receive_an_in_flight_message() {
        assert_eq!(
            stop_poll_timeout(Duration::from_millis(1)),
            Duration::from_secs(2)
        );
        assert_eq!(
            stop_poll_timeout(Duration::from_secs(5)),
            Duration::from_secs(5)
        );
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HookInput {
    conversation_id: String,
    cwd: Option<String>,
    transcript_path: Option<String>,
    workspace_paths: Option<Vec<String>>,
    last_user_input: Option<String>,
    termination_reason: Option<String>,
    continuation_active: Option<bool>,
    fully_idle: Option<bool>,
    /// A tool event's call: `{id, name, args}` (`PreToolUse`).
    tool_call: Option<Value>,
}

fn input<R: Read>(reader: R, event: &str) -> Option<Value> {
    let hook: HookInput = serde_json::from_reader(BufReader::new(reader.take(MAX_INPUT))).ok()?;
    let mut fields = serde_json::Map::new();
    fields.insert("relayEvent".into(), json!(event));
    fields.insert(
        "conversationId".into(),
        json!(hook.conversation_id.chars().take(128).collect::<String>()),
    );
    if let Some(cwd) = hook.cwd {
        fields.insert(
            "cwd".into(),
            json!(cwd.chars().take(4096).collect::<String>()),
        );
    }
    if let Some(transcript_path) = hook.transcript_path {
        fields.insert(
            "transcriptPath".into(),
            json!(transcript_path.chars().take(4096).collect::<String>()),
        );
    }
    if let Some(paths) = hook.workspace_paths {
        let bounded: Vec<String> = paths
            .into_iter()
            .take(8)
            .map(|p| p.chars().take(4096).collect())
            .collect();
        fields.insert("workspacePaths".into(), json!(bounded));
    }
    if let Some(text) = hook.last_user_input {
        fields.insert(
            "lastUserInput".into(),
            json!(text.chars().take(128).collect::<String>()),
        );
    }
    if let Some(reason) = hook.termination_reason {
        fields.insert(
            "terminationReason".into(),
            json!(reason.chars().take(128).collect::<String>()),
        );
    }
    if let Some(active) = hook.continuation_active {
        fields.insert("continuationActive".into(), json!(active));
    }
    if let Some(idle) = hook.fully_idle {
        fields.insert("fullyIdle".into(), json!(idle));
    }
    // The call hook's command, when it may call Agent Relay. Any other runs
    // as it is, without asking the core.
    if event == crate::relay::antigravity::call::CALL_FLAG {
        let call = hook.tool_call.as_ref()?;
        let command = call["args"]["CommandLine"].as_str()?;
        if call["name"] != "run_command"
            || !crate::relay::antigravity::call::may_call_relay(command)
        {
            return None;
        }
        fields.insert(
            "toolCall".into(),
            json!({"name": "run_command", "args": {"CommandLine": command}}),
        );
    }
    // The question hook's tool call, whole: its arguments are the question.
    if event == crate::relay::antigravity::QUESTION_FLAG {
        let call = hook.tool_call?;
        fields.insert(
            "toolCall".into(),
            json!({"name": call["name"].as_str()?, "args": call["args"].clone()}),
        );
    }
    Some(Value::Object(fields))
}

fn parse_answer(bytes: &[u8]) -> Option<Value> {
    let envelope: Value = serde_json::from_slice(bytes).ok()?;
    if envelope.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    envelope.get("data").cloned()
}
