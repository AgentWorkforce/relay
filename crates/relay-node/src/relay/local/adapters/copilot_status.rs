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

fn latest(bytes: &[u8], id: &str, start: i64) -> Option<(i64, Evidence)> {
    let mut active = None;
    let mut answer = false;
    let mut sample = None;
    let mut last = 0;
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let event: Value = serde_json::from_slice(line).ok()?;
        let data = &event["data"];
        for sid in [
            event.get("sessionId"),
            data.get("sessionId"),
            data.pointer("/input/sessionId"),
        ]
        .into_iter()
        .flatten()
        {
            if sid.as_str() != Some(id) {
                return None;
            }
        }
        let kind = event["type"].as_str()?;
        if !matches!(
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
        ) {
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
        let turn = || data["turnId"].as_str().filter(|s| !s.is_empty());
        let state = match kind {
            "assistant.turn_start" => {
                active = Some(turn()?.to_owned());
                answer = false;
                State::InProgress
            }
            "assistant.message" if active.as_deref() == Some(turn()?) => {
                answer = copilot::final_message(data)
                    && data["content"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
                    && (data["toolRequests"].is_null() || data["toolRequests"].is_array());
                State::InProgress
            }
            "assistant.turn_end" if active.as_deref() == Some(turn()?) => {
                active = None;
                if !answer {
                    sample = None;
                    continue;
                }
                State::Idle
            }
            "abort" | "session.error" => {
                if data.get("turnId").is_some() && active.as_deref() != Some(turn()?) {
                    return None;
                }
                active = None;
                if kind == "abort" {
                    State::Interrupted
                } else {
                    State::Failed
                }
            }
            _ => {
                active = None;
                sample = None;
                continue;
            }
        };
        sample = Some((at, Evidence(state)));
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
