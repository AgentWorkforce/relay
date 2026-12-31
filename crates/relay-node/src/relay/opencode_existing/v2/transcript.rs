//! OpenCode 2's transcript in OpenCode 1's message shape.
//!
//! OpenCode 2 opens a new assistant message for each model retry, so an
//! errored assistant is an attempt, not yet the turn's result: a later
//! assistant in the same turn supersedes it, and only the idle marker that
//! ends the turn decides whether it stands.
use serde_json::{json, Value};

/// An OpenCode 2 message in OpenCode 1's `{info, parts}` shape, with
/// `parent` as an assistant message's `parentID`; `None` for the kinds
/// OpenCode 1 has no message for (idle, system, switches).
pub fn v1_message(message: &Value, session_id: &str, parent: Option<&str>) -> Option<Value> {
    let id = message["id"].as_str()?;
    match message["type"].as_str()? {
        "user" => {
            let parts = match message["text"].as_str() {
                Some(text) => vec![json!({"type": "text", "text": text})],
                None => Vec::new(),
            };
            Some(json!({
                "info": {"id": id, "sessionID": session_id, "role": "user", "time": message["time"]},
                "parts": parts,
            }))
        }
        "assistant" => {
            let mut parts: Vec<Value> = message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| match item["type"].as_str()? {
                    "text" => Some(json!({"type": "text", "text": item["text"]})),
                    "tool" => {
                        let mut tool = json!({"type": "tool", "state": item["state"]});
                        if item["executed"] == true {
                            tool["metadata"] = json!({"providerExecuted": true});
                        }
                        Some(tool)
                    }
                    _ => None,
                })
                .collect();
            let finish = message["finish"].as_str();
            let completed = message
                .pointer("/time/completed")
                .is_some_and(Value::is_number);
            if let (Some(finish), true) = (finish, completed) {
                parts.push(json!({
                    "type": "step-finish",
                    "sessionID": session_id,
                    "messageID": id,
                    "reason": finish,
                }));
            }
            let mut info = json!({
                "id": id,
                "sessionID": session_id,
                "role": "assistant",
                "time": message["time"],
                "error": message.get("error").cloned().unwrap_or(Value::Null),
            });
            if let Some(parent) = parent {
                info["parentID"] = json!(parent);
            }
            if let Some(finish) = finish {
                info["finish"] = json!(finish);
            }
            Some(json!({"info": info, "parts": parts}))
        }
        _ => None,
    }
}

/// OpenCode 2 messages, oldest first, in OpenCode 1's shape.
///
/// An errored assistant is held back until its turn ends. A later assistant
/// replaces it, and an idle marker releases it unless the turn succeeded:
/// `failed` settles the last attempt with the turn's error and `interrupted`
/// settles it as aborted, and either one is the turn's terminal result.
pub fn v1_messages(messages: &[Value], session_id: &str) -> Vec<Value> {
    let mut parent: Option<String> = None;
    let mut out = Vec::new();
    let mut held: Option<Value> = None;
    for message in messages {
        match message["type"].as_str() {
            Some("user") => {
                parent = message["id"].as_str().map(str::to_owned);
                held = None;
            }
            Some("assistant") => held = None,
            Some("idle") => {
                let ended = held.take();
                if message["outcome"] != "succeeded" {
                    out.extend(ended);
                }
            }
            _ => {}
        }
        let Some(converted) = v1_message(message, session_id, parent.as_deref()) else {
            continue;
        };
        if converted["info"]["role"] == "assistant" && !converted["info"]["error"].is_null() {
            held = Some(converted);
        } else {
            out.push(converted);
        }
    }
    out
}
