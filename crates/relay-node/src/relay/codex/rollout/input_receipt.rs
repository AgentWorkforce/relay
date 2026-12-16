//! Exact completed input events, independent of inferred rollout turn matches.
use super::*;

/// Only a completed full input item in the pinned session proves consumption.
/// Hidden history, task start, client IDs and references alone are insufficient.
pub(crate) fn consumed_input(
    config: &CodexConfig,
    session: &str,
    message_id: &str,
    injected: &str,
) -> Option<String> {
    let path = rollout_path(config, session)?;
    use std::io::Read;
    // Bound a synchronous receipt scan independently of transcript size.
    // Oversized rollouts retain unknown state rather than blocking delivery.
    const LIMIT: u64 = 32 * 1024 * 1024;
    let file = std::fs::File::open(path).ok()?;
    if file.metadata().ok()?.len() > LIMIT {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    input_turn(&bytes, session, message_id, injected)
}

fn input_turn(bytes: &[u8], session: &str, message_id: &str, injected: &str) -> Option<String> {
    let reference = MessageRef::of(message_id);
    if MessageRef::in_text(injected).as_deref() != Some(&reference) {
        return None;
    }
    let mut pinned = false;
    let mut found: Option<String> = None;
    // Ignore a partial last line even when it happens to contain valid JSON.
    for line in bytes
        .split_inclusive(|b| *b == b'\n')
        .filter(|line| line.ends_with(b"\n"))
    {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if row["type"] == "session_meta" {
            if row["payload"]["id"].as_str() != Some(session) {
                return None;
            }
            pinned = true;
        }
        if !pinned || row["type"] != "event_msg" || row["payload"]["type"] != "item_completed" {
            continue;
        }
        let payload = &row["payload"];
        if payload
            .get("thread_id")
            .is_some_and(|id| id.as_str() != Some(session))
        {
            return None;
        }
        let item = &payload["item"];
        let parts = match item["type"].as_str() {
            Some("UserMessage") => item["content"].as_array(),
            Some("HookPrompt") => item["fragments"].as_array(),
            _ => None,
        };
        // Do not match one excerpt of a multi-part or altered input.
        let Some(parts) = parts.filter(|parts| parts.len() == 1) else {
            continue;
        };
        let expected = if item["type"] == "HookPrompt" {
            crate::relay::codex::turn_hook::framed_with_note(
                injected,
                crate::relay::codex::compact::PEER_AUTHORITY_NOTE,
            )
        } else {
            injected.to_string()
        };
        if parts[0]["text"].as_str().map(super::without_t3_tool_notice) != Some(expected.as_str()) {
            continue;
        }
        let turn = payload["turn_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())?;
        if found.as_deref().is_some_and(|old| old != turn) {
            return None;
        }
        found = Some(turn.into());
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn fixture(kind: &str, session: &str, turn: &str, text: &str) -> Vec<u8> {
        let field = if kind == "HookPrompt" {
            "fragments"
        } else {
            "content"
        };
        let mut item = json!({"type":kind});
        let text = if kind == "HookPrompt" {
            crate::relay::codex::turn_hook::framed_with_note(
                text,
                crate::relay::codex::compact::PEER_AUTHORITY_NOTE,
            )
        } else {
            text.to_string()
        };
        item[field] = json!([{"type":"text","text":text}]);
        format!("{}\n{}\n", json!({"type":"session_meta","payload":{"id":session}}),
            json!({"type":"event_msg","payload":{"type":"item_completed","turn_id":turn,"item":item}})).into_bytes()
    }
    #[test]
    fn completed_full_input_is_bound_to_session_message_and_turn() {
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nexact body",
            MessageRef::of("message")
        );
        for kind in ["UserMessage", "HookPrompt"] {
            let bytes = fixture(kind, "session", "turn", &text);
            assert_eq!(
                input_turn(&bytes, "session", "message", &text).as_deref(),
                Some("turn")
            );
            assert!(input_turn(&bytes, "foreign", "message", &text).is_none());
            assert!(input_turn(&bytes, "session", "other-message", &text).is_none());
            assert!(
                input_turn(&bytes, "session", "message", &(text.clone() + " altered")).is_none()
            );
            assert!(input_turn(&bytes[..bytes.len() - 1], "session", "message", &text).is_none());
            let mut ambiguous = bytes.clone();
            ambiguous.extend(fixture(kind, "session", "other-turn", &text));
            assert!(input_turn(&ambiguous, "session", "message", &text).is_none());
            assert!(input_turn(
                &fixture(kind, "session", "", &text),
                "session",
                "message",
                &text
            )
            .is_none());
        }
    }
    #[test]
    fn t3_full_input_accepts_only_the_known_leading_tool_notice() {
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nbody",
            MessageRef::of("message")
        );
        let wrapped = format!("[T3 Code: this message came through T3 Code's tools, not from the user typing in this chat.]\n\n{text}");
        assert_eq!(
            input_turn(
                &fixture("UserMessage", "session", "turn", &wrapped),
                "session",
                "message",
                &text
            )
            .as_deref(),
            Some("turn")
        );
        assert!(input_turn(
            &fixture(
                "UserMessage",
                "session",
                "turn",
                &format!("unknown notice\n{text}")
            ),
            "session",
            "message",
            &text
        )
        .is_none());
    }

    #[test]
    fn acceptance_history_output_and_queue_activity_are_not_reads() {
        let text = format!(
            "[via Agent Relay — ref {}]\nbody",
            MessageRef::of("message")
        );
        let mut bytes = fixture("AgentMessage", "session", "turn", &text);
        for row in [
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"text":text}]}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
            json!({"type":"queue-operation","operation":"dequeue","sessionId":"session"}),
        ] {
            bytes.extend(format!("{row}\n").bytes());
        }
        assert!(input_turn(&bytes, "session", "message", &text).is_none());
    }
}
