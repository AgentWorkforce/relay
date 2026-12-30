//! Desktop/VS Code only. An assistant turn may end for a tool call. Require
//! Copilot's final-answer marker and its matching end before reporting idle.
use super::*;
use crate::relay::{copilot, process::start_epoch_ms};
use serde_json::Value;

pub(crate) struct Evidence(State);
impl Evidence {
    pub(super) fn map(&self) -> WorkObservation {
        observed(self.0)
    }
}

enum TurnStep {
    State(State),
    Clear,
    Abort,
}

fn matching_session_id(event: &Value, id: &str) -> bool {
    let data = &event["data"];
    [
        event.get("sessionId"),
        data.get("sessionId"),
        data.pointer("/input/sessionId"),
    ]
    .into_iter()
    .flatten()
    .all(|sid| sid.as_str() == Some(id))
}

fn is_tracked_event(kind: &str) -> bool {
    matches!(
        kind,
        "session.start"
            | "session.resume"
            | "session.shutdown"
            | "user.message"
            | "assistant.turn_start"
            | "assistant.message"
            | "assistant.turn_end"
            | "abort"
            | "session.error"
    )
}

fn turn_id(data: &Value) -> Option<&str> {
    data["turnId"].as_str().filter(|s| !s.is_empty())
}

fn is_final_answer(data: &Value) -> bool {
    copilot::final_message(data)
        && data["content"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
        && (data["toolRequests"].is_null() || data["toolRequests"].is_array())
}

fn step_turn(
    kind: &str,
    data: &Value,
    active: &mut Option<String>,
    answer: &mut bool,
) -> TurnStep {
    match kind {
        "assistant.turn_start" => start_turn(data, active, answer),
        "assistant.message" => step_assistant_message(data, active, answer),
        "assistant.turn_end" => step_turn_end(data, active, *answer),
        "abort" | "session.error" => stop_turn(kind, data, active),
        _ => {
            *active = None;
            TurnStep::Clear
        }
    }
}

fn start_turn(data: &Value, active: &mut Option<String>, answer: &mut bool) -> TurnStep {
    let Some(turn) = turn_id(data) else {
        return TurnStep::Abort;
    };
    *active = Some(turn.to_owned());
    *answer = false;
    TurnStep::State(State::InProgress)
}

fn step_assistant_message(
    data: &Value,
    active: &mut Option<String>,
    answer: &mut bool,
) -> TurnStep {
    let Some(turn) = turn_id(data) else {
        return TurnStep::Abort;
    };
    if active.as_deref() != Some(turn) {
        *active = None;
        return TurnStep::Clear;
    }
    *answer = is_final_answer(data);
    TurnStep::State(State::InProgress)
}

fn step_turn_end(data: &Value, active: &mut Option<String>, answer: bool) -> TurnStep {
    let Some(turn) = turn_id(data) else {
        return TurnStep::Abort;
    };
    let matches = active.as_deref() == Some(turn);
    *active = None;
    if matches && answer {
        TurnStep::State(State::Idle)
    } else {
        TurnStep::Clear
    }
}

fn stop_turn(kind: &str, data: &Value, active: &mut Option<String>) -> TurnStep {
    if data.get("turnId").is_some() {
        let Some(turn) = turn_id(data) else {
            return TurnStep::Abort;
        };
        if active.as_deref() != Some(turn) {
            return TurnStep::Abort;
        }
    }
    *active = None;
    if kind == "abort" {
        TurnStep::State(State::Interrupted)
    } else {
        TurnStep::State(State::Failed)
    }
}

fn latest(bytes: &[u8], id: &str, start: i64) -> Option<(i64, Evidence)> {
    let mut active = None;
    let mut answer = false;
    let mut sample = None;
    let mut last = 0;
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let event: Value = serde_json::from_slice(line).ok()?;
        if !matching_session_id(&event, id) {
            return None;
        }
        let kind = event["type"].as_str()?;
        if !is_tracked_event(kind) {
            continue;
        }
        let at = chrono::DateTime::parse_from_rfc3339(event["timestamp"].as_str()?)
            .ok()?
            .timestamp_millis();
        if at < start {
            continue;
        }
        if at < last || at > now_ms() {
            return None;
        }
        last = at;
        match step_turn(kind, &event["data"], &mut active, &mut answer) {
            TurnStep::State(state) => sample = Some((at, Evidence(state))),
            TurnStep::Clear => sample = None,
            TurnStep::Abort => return None,
        }
    }
    sample
}

impl KindEvidence for Evidence {
    fn collect(local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, (i64, Self)> {
        let config = &local.config.copilot;
        let table = local.processes();
        if !config.enabled() {
            return HashMap::new();
        }
        targets
            .iter()
            .copied()
            .filter_map(|t| {
                let p = copilot::recorded_owner(config, table, &t.id)?;
                if copilot::proof::sole_holder(config, table, local.config.uid, &t.id)? != p {
                    return None;
                }
                let bytes = copilot::stop_wait::status_tail(config, &t.id)?;
                let value = latest(&bytes, &t.id, start_epoch_ms(table.start_clock(), &p)?)?;
                (copilot::recorded_owner(config, table, &t.id) == Some(p) && !table.zombie(p.pid))
                    .then(|| (t.clone(), value))
            })
            .collect()
    }
}
