//! ACP event decoding and per-prompt delivery evidence for Grok leaders.

use super::Failure;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Event {
    Ignored,
    Response {
        id: String,
        result: Option<Value>,
        error: bool,
        /// The error's JSON-RPC code, when it has one.
        code: Option<i64>,
    },
    Consumed {
        prompt_id: String,
    },
    Completed {
        prompt_id: String,
        stop_reason: String,
        model_id: Option<String>,
    },
    /// `_x.ai/queue/changed`: the prompts the leader holds for `session_id`,
    /// queued or running, as (server prompt id, text).
    Queued {
        session_id: Option<String>,
        prompts: Vec<(String, String)>,
    },
    /// `user_message_chunk`: `session_id` recorded a prompt with this text.
    Echoed {
        session_id: Option<String>,
        text: String,
    },
    Other,
}

pub(crate) fn text_at(value: &Value, paths: &[&[&str]]) -> Option<String> {
    paths.iter().find_map(|path| {
        let mut value = value;
        for component in *path {
            value = value.get(*component)?;
        }
        value.as_str().map(str::to_owned)
    })
}

fn u64_at(value: &Value, paths: &[&[&str]]) -> Option<u64> {
    paths.iter().find_map(|path| {
        let mut value = value;
        for component in *path {
            value = value.get(*component)?;
        }
        value.as_u64()
    })
}

pub(crate) fn loaded_session_id(value: &Value) -> Option<String> {
    text_at(value, &[&["sessionId"], &["_meta", "sessionId"]])
}

pub(super) fn decode_event(line: &str) -> Event {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Event::Other;
    };
    let method = value.get("method").and_then(Value::as_str);
    if method == Some("_x.ai/mcp/servers_updated") {
        return Event::Ignored;
    }
    if let Some(id) = value.get("id").and_then(Value::as_str) {
        return Event::Response {
            id: id.to_owned(),
            result: value.get("result").cloned(),
            error: value.get("error").is_some(),
            code: value["error"]["code"].as_i64(),
        };
    }
    match method {
        Some("session/update") => decode_session_update(&value),
        Some("_x.ai/queue/changed") => decode_queue_changed(&value),
        Some("_x.ai/session/prompt_complete") => decode_prompt_complete(&value),
        _ => Event::Other,
    }
}

fn decode_session_update(value: &Value) -> Event {
    let update_kind = text_at(
        value,
        &[
            &["params", "update", "sessionUpdate"],
            &["params", "update", "type"],
        ],
    );
    match update_kind.as_deref() {
        Some("user_message_chunk") => {
            text_at(value, &[&["params", "update", "content", "text"]]).map_or(
                Event::Other,
                |text| Event::Echoed {
                    session_id: text_at(value, &[&["params", "sessionId"]]),
                    text,
                },
            )
        }
        Some("agent_message_chunk") => text_at(
            value,
            &[
                &["params", "promptId"],
                &["params", "_meta", "promptId"],
                &["params", "update", "promptId"],
                &["params", "update", "_meta", "promptId"],
            ],
        )
        .map_or(Event::Other, |prompt_id| Event::Consumed { prompt_id }),
        _ => Event::Other,
    }
}

fn decode_queue_changed(value: &Value) -> Event {
    let params = value.get("params").cloned().unwrap_or(Value::Null);
    let mut prompts = Vec::new();
    if let (Some(id), Some(text)) = (
        text_at(&params, &[&["runningPromptId"]]),
        text_at(&params, &[&["runningText"]]),
    ) {
        prompts.push((id, text));
    }
    for entry in params["entries"].as_array().into_iter().flatten() {
        if let (Some(id), Some(text)) = (text_at(entry, &[&["id"]]), text_at(entry, &[&["text"]])) {
            prompts.push((id, text));
        }
    }
    Event::Queued {
        session_id: text_at(&params, &[&["sessionId"]]),
        prompts,
    }
}

fn decode_prompt_complete(value: &Value) -> Event {
    let prompt_id = text_at(
        value,
        &[&["params", "promptId"], &["params", "_meta", "promptId"]],
    );
    let stop_reason = text_at(
        value,
        &[
            &["params", "stopReason"],
            &["params", "result", "stopReason"],
        ],
    );
    let (Some(prompt_id), Some(stop_reason)) = (prompt_id, stop_reason) else {
        return Event::Other;
    };
    Event::Completed {
        prompt_id,
        stop_reason,
        model_id: text_at(
            value,
            &[
                &["params", "modelId"],
                &["params", "result", "modelId"],
                &["params", "_meta", "modelId"],
            ],
        ),
    }
}

const MAX_PROMPT_EVIDENCE: usize = 64;

#[derive(Default)]
pub(super) struct PromptEvidence {
    pub(super) server_prompt_id: Option<String>,
    pub(super) consumed: HashSet<String>,
    pub(super) completed: HashMap<String, Vec<(String, Option<String>)>>,
    /// The server prompt id under which the leader holds exactly our text,
    /// from its queue notifications: the message is in the session even
    /// when the turn outlives the receipt window.
    pub(super) accepted: Option<String>,
    /// The session recorded our exact text as a user message.
    pub(super) echoed: bool,
    /// Prompt ids the leader held before our `session/prompt` was written:
    /// an earlier prompt with the same text is never our receipt.
    pub(super) known_before_send: HashSet<String>,
}

impl PromptEvidence {
    /// Notes the leader queuing or running our exact prompt text in our
    /// session, and that session recording it. A leader holds several
    /// sessions, so a notification for another session, or one naming no
    /// session, is never our receipt.
    pub(super) fn note_accepted(&mut self, event: &Event, text: &str, session: &str) {
        match event {
            Event::Queued {
                session_id,
                prompts,
            } if session_id.as_deref() == Some(session) => {
                if let Some((id, _)) = prompts
                    .iter()
                    .find(|(id, queued)| queued == text && !self.known_before_send.contains(id))
                {
                    if self
                        .accepted
                        .as_deref()
                        .is_none_or(|existing| existing == id)
                    {
                        self.accepted = Some(id.clone());
                    }
                }
            }
            Event::Echoed {
                session_id,
                text: echoed,
            } if session_id.as_deref() == Some(session) && echoed == text => self.echoed = true,
            _ => {}
        }
    }

    /// The receipt once the session has recorded our prompt under a known
    /// server prompt id: it is in the conversation, and the turn runs on
    /// whether or not this client stays.
    pub(super) fn recorded(&self) -> Option<String> {
        self.echoed.then(|| self.accepted.clone()).flatten()
    }

    pub(super) fn record(
        &mut self,
        event: Event,
        rpc_id: &str,
        expected_model: &str,
    ) -> Result<Option<String>, Failure> {
        match event {
            Event::Consumed { prompt_id } => {
                if self.consumed.len() >= MAX_PROMPT_EVIDENCE && !self.consumed.contains(&prompt_id)
                {
                    return Err(Failure::ProviderRefused);
                }
                self.consumed.insert(prompt_id);
            }
            Event::Completed {
                prompt_id,
                stop_reason,
                model_id,
            } => {
                if self.completed.values().map(Vec::len).sum::<usize>() >= MAX_PROMPT_EVIDENCE {
                    return Err(Failure::ProviderRefused);
                }
                self.completed
                    .entry(prompt_id)
                    .or_default()
                    .push((stop_reason, model_id));
            }
            Event::Response {
                id, result, error, ..
            } if id == rpc_id => {
                self.record_response(result, error, expected_model)?;
            }
            _ => {}
        }
        self.resolve_completion(expected_model)
    }

    fn record_response(
        &mut self,
        result: Option<Value>,
        error: bool,
        expected_model: &str,
    ) -> Result<(), Failure> {
        let Some(result) = result.filter(|_| !error) else {
            return Err(Failure::ProviderRefused);
        };
        let prompt_id = text_at(
            &result,
            &[
                &["promptId"],
                &["_meta", "promptId"],
                &["result", "promptId"],
                &["result", "_meta", "promptId"],
            ],
        )
        .filter(|value| crate::relay::existing_session::printable(value, 256))
        .ok_or(Failure::ProviderRefused)?;
        let model = text_at(
            &result,
            &[&["modelId"], &["_meta", "modelId"], &["usage", "modelId"]],
        );
        let stop = text_at(&result, &[&["stopReason"], &["_meta", "stopReason"]]);
        let output_tokens = u64_at(
            &result,
            &[
                &["outputTokens"],
                &["_meta", "outputTokens"],
                &["usage", "outputTokens"],
            ],
        );
        if stop.as_deref() != Some("end_turn")
            || model.as_deref() != Some(expected_model)
            || output_tokens.is_none()
            || self
                .server_prompt_id
                .as_deref()
                .is_some_and(|existing| existing != prompt_id)
        {
            return Err(Failure::ProviderRefused);
        }
        self.server_prompt_id = Some(prompt_id);
        Ok(())
    }

    fn resolve_completion(&self, expected_model: &str) -> Result<Option<String>, Failure> {
        let Some(prompt_id) = self.server_prompt_id.as_deref() else {
            return Ok(None);
        };
        if !self.consumed.contains(prompt_id) {
            return Ok(None);
        }
        let Some(completions) = self.completed.get(prompt_id) else {
            return Ok(None);
        };
        if completions.iter().any(|(stop, model)| {
            stop != "end_turn"
                || model
                    .as_deref()
                    .is_some_and(|model| model != expected_model)
        }) {
            return Err(Failure::ProviderRefused);
        }
        Ok(completions
            .iter()
            .any(|(stop, _)| stop == "end_turn")
            .then(|| prompt_id.to_owned()))
    }
}
