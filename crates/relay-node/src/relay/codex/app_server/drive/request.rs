//! Formatting, safe answers, and choice extraction for server-to-client
//! approval and elicitation requests on driven Codex turns.

use serde_json::{json, Value};

const SAFE_LABELS: [&str; 10] = [
    "install", "cancel", "allow", "deny", "approve", "reject", "yes", "no", "continue", "stop",
];

/// What the owner is told a request is. A command is shown redacted, cut
/// and fenced (`crate::relay::command_preview`) with Codex's reason; other
/// parameters never are, since they may hold credentials.
pub(super) fn describe(method: &str, params: &Value) -> Option<String> {
    Some(match method {
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            crate::relay::command_preview::render(
                "Codex",
                command_text(params).as_deref(),
                params["reason"].as_str(),
            )
        }
        "item/fileChange/requestApproval" | "applyPatchApproval" => {
            "Codex requests permission to change files.".into()
        }
        "item/permissions/requestApproval" => {
            "Codex requests additional filesystem or network permissions.".into()
        }
        "mcpServer/elicitation/request" => mcp_description(params),
        "item/tool/requestUserInput" => {
            "Codex requests a decision during a tool action, possibly involving computer use or third-party access.".into()
        }
        _ => return None,
    })
}

/// A command request's command: a string (`item/commandExecution`) or an
/// argument list (`execCommandApproval`), quoted as a shell would read it.
pub(super) fn command_text(params: &Value) -> Option<String> {
    match &params["command"] {
        Value::String(command) => Some(command.clone()),
        Value::Array(arguments) => {
            let words: Option<Vec<&str>> = arguments.iter().map(Value::as_str).collect();
            words.map(shell_words::join)
        }
        _ => None,
    }
}

fn mcp_request(params: &Value) -> &Value {
    params.get("request").unwrap_or(params)
}

fn mcp_meta(params: &Value) -> Option<&serde_json::Map<String, Value>> {
    let request = mcp_request(params);
    request
        .get("_meta")
        .or_else(|| request.get("meta"))
        .and_then(Value::as_object)
}

/// Codex marks a message-only MCP tool call approval with this metadata. A
/// real form, URL flow or user-verification request still cannot be approved
/// through Relay because it needs values or a local proof.
pub(super) fn mcp_tool_approval(params: &Value) -> bool {
    let request = mcp_request(params);
    let empty_schema = request.get("requestedSchema").is_none_or(|schema| {
        schema.is_null()
            || schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(serde_json::Map::is_empty)
    });
    empty_schema
        && mcp_meta(params).is_some_and(|meta| {
            meta.get("codex_approval_kind").and_then(Value::as_str) == Some("mcp_tool_call")
        })
}

fn safe_label(value: Option<&Value>, fallback: &str) -> String {
    value
        .and_then(Value::as_str)
        .map(|text| {
            text.chars()
                .filter(|ch| !ch.is_control())
                .take(80)
                .collect::<String>()
        })
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

fn mcp_description(params: &Value) -> String {
    let (true, Some(meta)) = (mcp_tool_approval(params), mcp_meta(params)) else {
        return "An MCP server requests confirmation or input, possibly for third-party access."
            .into();
    };
    let server = safe_label(params.get("serverName"), "unknown");
    let tool = safe_label(meta.get("tool_name"), "unknown");
    let mut arguments: Vec<String> = meta
        .get("tool_params_display")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let value = value.as_object()?;
            Some(safe_label(
                value.get("display_name").or_else(|| value.get("name")),
                "argument",
            ))
        })
        .collect();
    if arguments.is_empty() {
        arguments.extend(
            meta.get("tool_params")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .map(|(name, _)| safe_label(Some(&Value::String(name.clone())), "argument")),
        );
    }
    arguments.sort();
    arguments.dedup();
    let summary = if arguments.is_empty() {
        "No arguments were supplied.".to_string()
    } else {
        let extra = arguments.len().saturating_sub(6);
        arguments.truncate(6);
        format!(
            "Arguments: {}{} (values withheld).",
            arguments.join(", "),
            if extra == 0 {
                String::new()
            } else {
                format!(", +{extra} more")
            }
        )
    };
    format!("Codex requests permission for MCP server `{server}` to run tool `{tool}`. {summary}")
}

/// The answer for `approved`, or the refusal an expiry or a closed
/// connection gives. Codex has no cancel for a tool question: it takes an
/// error or empty answers alike as unanswered.
pub(super) fn safe_answer(method: &str, approved: bool, params: &Value) -> Value {
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({"decision": if approved { "accept" } else { "decline" }})
        }
        "execCommandApproval" | "applyPatchApproval" => {
            json!({"decision": if approved { "approved" } else { "abort" }})
        }
        "item/permissions/requestApproval" if approved => {
            json!({"permissions": params["permissions"], "scope": "turn"})
        }
        "item/permissions/requestApproval" => json!({"permissions": {}}),
        "mcpServer/elicitation/request" => json!({
            "action": if approved { "accept" } else { "decline" },
            "content": if approved { json!({}) } else { Value::Null }
        }),
        "item/tool/requestUserInput" => json!({"answers": {}}),
        _ => Value::Null,
    }
}

pub(super) fn choices(params: &Value) -> Vec<String> {
    let Some([question]) = params["questions"].as_array().map(Vec::as_slice) else {
        return Vec::new();
    };
    let options = question["options"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let safe = |option: &Value| {
        option["isOther"] != true
            && option["label"].as_str().is_some_and(|label| {
                SAFE_LABELS
                    .iter()
                    .any(|known| label.eq_ignore_ascii_case(known))
            })
    };
    if question["isSecret"] == true
        || options.is_empty()
        || options.len() > 10
        || !options.iter().all(safe)
    {
        return Vec::new();
    }
    options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            format!(
                "{}: {}",
                index + 1,
                option["label"].as_str().unwrap_or_default()
            )
        })
        .collect()
}
