//! An Aside chat's answer to one message, read from its recorded turns.
//! Those are Aside's own JSON, so anything not known here is no answer.

use super::*;

/// The chat's answer to the message `reference`: the final text of the one
/// turn that message started, once that turn finished by itself. `None` for
/// a turn that carries anything else the person or another agent said, was
/// stopped, or is recorded in a way this does not know.
pub fn final_answer(config: &AsideConfig, id: &str, reference: &str) -> Option<String> {
    if !is_session_id(id) || reference.is_empty() {
        return None;
    }
    let (_, connection, chat) = find(config, id).ok()??;
    if !chat.personal {
        return None;
    }
    let turn = turn_of(&connection, id, reference)?;
    if !turn.finished || !turn.carries_only(reference)? {
        return None;
    }
    let assistant = array(&turn.assistant?)?;
    let last = assistant.last()?;
    if last["role"] != "assistant" || last["stopReason"] != "stop" {
        return None;
    }
    crate::relay::delivery::final_answer::capped(&text_of(&last["content"])?)
}

/// One recorded turn. Each message column is a JSON array.
struct Turn {
    user: String,
    assistant: Option<String>,
    steering: String,
    trailing: String,
    /// It ended, and was not stopped.
    finished: bool,
}

impl Turn {
    /// Whether the message `reference` is all that anyone said in the turn.
    fn carries_only(&self, reference: &str) -> Option<bool> {
        if !array(&self.steering)?.is_empty() || !array(&self.trailing)?.is_empty() {
            return Some(false);
        }
        let mut said = Vec::new();
        for message in array(&self.user)? {
            match message["role"].as_str()? {
                "user" => said.push(text_of(&message["content"])?),
                "system-message" => {}
                _ => return None,
            }
        }
        let [said] = said.as_slice() else {
            return Some(false);
        };
        Some(MessageRef::in_text(said).as_deref() == Some(reference))
    }
}

/// The one turn whose user message names `reference`; `None` for none, or
/// for more than one.
fn turn_of(connection: &Connection, id: &str, reference: &str) -> Option<Turn> {
    let mut statement = connection
        .prepare(
            "SELECT user_message, final_assistant_message, steering_messages, trailing_messages, \
             finished_at IS NOT NULL AND aborted_at IS NULL FROM session_turns \
             WHERE session_id = ?1 AND user_message LIKE ?2 LIMIT 2",
        )
        .ok()?;
    let mut turns = statement
        .query_map([id, &format!("%ref {reference}]%")], |row| {
            Ok(Turn {
                user: row.get(0)?,
                assistant: row.get(1)?,
                steering: row.get(2)?,
                trailing: row.get(3)?,
                finished: row.get(4)?,
            })
        })
        .ok()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .ok()?;
    let turn = turns.pop()?;
    turns.is_empty().then_some(turn)
}

fn array(text: &str) -> Option<Vec<Value>> {
    serde_json::from_str(text).ok()
}

/// A message's text: a string, or text blocks and nothing else (thinking is
/// left out).
fn text_of(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let mut texts = Vec::new();
    for block in content.as_array()? {
        match block["type"].as_str()? {
            "text" => texts.push(block["text"].as_str()?),
            "thinking" => {}
            _ => return None,
        }
    }
    Some(texts.join("\n"))
}
