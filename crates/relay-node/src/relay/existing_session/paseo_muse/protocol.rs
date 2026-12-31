//! MCP JSON-RPC request builders and response classifiers for Paseo's
//! `/mcp/agents` endpoint.

use super::Posted;
use serde_json::Value;

/// What `get_agent_status` said about the agent's turn.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Turn {
    /// Not in a turn: the prompt starts one and interrupts nothing.
    Free,
    /// In a turn, starting up, closed, or a status this build does not know.
    Busy,
    /// No usable answer. Nothing was sent.
    Unknown,
    /// `401`: the daemon has a password and this route holds none.
    Locked,
}

/// Paseo's lifecycle statuses are `initializing`, `idle`, `running`,
/// `error` and `closed` (`AgentStatusEnum`, v0.11.4 through v0.17.3). Its
/// own busy set is `initializing` and `running`. `error` is set when a turn
/// ends with an error and no turn is active, so a prompt starts a new turn.
/// `closed` waits: a prompt would make Paseo load the agent again rather
/// than reach the serve process whose log is the receipt.
pub(super) fn turn_of(posted: &Posted) -> Turn {
    match posted {
        Posted::Unsent | Posted::Uncertain => Turn::Unknown,
        Posted::Answered { status: 401, .. } => Turn::Locked,
        Posted::Answered {
            status: 200..=299,
            body: Some(body),
        } => match agent_status(body).as_deref() {
            Some("idle" | "error") => Turn::Free,
            Some(_) => Turn::Busy,
            None => Turn::Unknown,
        },
        Posted::Answered { .. } => Turn::Unknown,
    }
}

/// The `status` of a `get_agent_status` result, from `structuredContent`
/// or from a JSON text item. `None` for an error, `isError`, or a body
/// without one.
fn agent_status(body: &str) -> Option<String> {
    let mut found = None;
    for message in mcp_messages(body) {
        if message.get("error").is_some() {
            return None;
        }
        let Some(result) = message.get("result") else {
            continue;
        };
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        if let Some(status) = result
            .pointer("/structuredContent/status")
            .and_then(Value::as_str)
        {
            found = Some(status.to_string());
            continue;
        }
        let texts = result
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .filter_map(|text| serde_json::from_str::<Value>(text).ok());
        for parsed in texts {
            if let Some(status) = parsed.get("status").and_then(Value::as_str) {
                found = Some(status.to_string());
            }
        }
    }
    found
}

/// The `get_agent_status` call.
pub fn status_request(agent_id: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "get_agent_status",
            "arguments": {"agentId": agent_id}
        }
    })
    .to_string()
}

/// Whether the prompt POST may have queued the prompt.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Taken {
    Maybe,
    No,
    Locked,
}

pub(super) fn taken(posted: &Posted) -> Taken {
    match posted {
        Posted::Unsent => Taken::No,
        // The request may have been written. Keep the claim and let the log
        // confirm it, or leave the attempt in doubt.
        Posted::Uncertain => Taken::Maybe,
        // 401 is the daemon asking for a password. The prompt was not taken.
        Posted::Answered { status: 401, .. } => Taken::Locked,
        Posted::Answered { body, .. } => {
            if body.as_deref().is_some_and(handler_never_ran) {
                Taken::No
            } else {
                Taken::Maybe
            }
        }
    }
}

/// Whether a `send_agent_prompt` answer proves the tool handler never ran:
/// a JSON-RPC `error` member. A tool-level failure (`isError: true`, or
/// `success: false`) does not. The MCP SDK Paseo uses turns every throw
/// inside `tools/call` into an `isError` result, and Paseo's handler
/// throws after it has dispatched the prompt when the run does not start
/// within its 60 s (`waitForAgentRunStartWithTimeout`), or when the
/// provider fails to start it. Only the error text tells those apart from
/// a refusal before dispatch, so every tool-level failure may have queued
/// the prompt and is left to the session log.
fn handler_never_ran(body: &str) -> bool {
    mcp_messages(body)
        .iter()
        .any(|message| message.get("error").is_some())
}

/// The `send_agent_prompt` call. Paseo through v0.11.4 reads `background`:
/// true returns once the turn has started instead of when it ends. From
/// v0.12.0 the field is gone from the tool's input schema, and unknown
/// keys are not refused there, so it is ignored. `activeTurnBehavior` is
/// left out: the status check above is what keeps a running turn whole.
pub fn prompt_request(agent_id: &str, prompt: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "send_agent_prompt",
            "arguments": {
                "agentId": agent_id,
                "prompt": prompt,
                "background": true
            }
        }
    })
    .to_string()
}

/// Whether `body` is an MCP result that reports the prompt was queued.
/// A JSON-RPC error, `isError`, or `success: false` does not report it. A
/// result without a success flag may have. This reads the answer only: the
/// resend decision is `handler_never_ran`, and the session log confirms.
pub fn prompt_accepted(body: &str) -> bool {
    matches!(verdict(body), Verdict::Accepted)
}

pub(super) enum Verdict {
    Accepted,
    Rejected,
    /// Empty, unparseable, or an answer that neither accepts nor refuses.
    /// The POST already happened, so this must not be sent again.
    Unclear,
}

pub(super) fn verdict(body: &str) -> Verdict {
    let messages = mcp_messages(body);
    if messages.is_empty() {
        return Verdict::Unclear;
    }
    let mut accepted = false;
    for message in &messages {
        if message.get("error").is_some() {
            return Verdict::Rejected;
        }
        let Some(result) = message.get("result") else {
            continue;
        };
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Verdict::Rejected;
        }
        match success_of(result) {
            Some(false) => return Verdict::Rejected,
            Some(true) | None => accepted = true,
        }
    }
    if accepted {
        Verdict::Accepted
    } else {
        Verdict::Unclear
    }
}

fn mcp_messages(body: &str) -> Vec<Value> {
    let data_lines: Vec<&str> = body
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty() && *data != "[DONE]")
        .collect();
    if !data_lines.is_empty() {
        return data_lines
            .into_iter()
            .filter_map(|data| serde_json::from_str(data).ok())
            .collect();
    }
    serde_json::from_str(body.trim()).into_iter().collect()
}

fn success_of(result: &Value) -> Option<bool> {
    let structured = result
        .pointer("/structuredContent/success")
        .and_then(Value::as_bool);
    let mut from_text = None;
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for item in content {
            let Some(text) = item.get("text").and_then(Value::as_str) else {
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<Value>(text) else {
                continue;
            };
            if let Some(flag) = parsed.get("success").and_then(Value::as_bool) {
                from_text = Some(flag);
            }
        }
    }
    match (structured, from_text) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) | (_, Some(true)) => Some(true),
        _ => None,
    }
}
