//! Join a live Muse incarnation to its own run stream. Child task streams
//! can be mirrored into the same file. Never use their activity for the parent.
use super::*;
use crate::relay::{
    harness::muse::run_state,
    muse::{self, OpenSession},
    process::start_epoch_ms,
};
use serde_json::Value;

pub(crate) struct Evidence(State);
impl Evidence {
    pub(super) fn map(&self) -> WorkObservation {
        observed(self.0)
    }
}

fn unique<'a>(
    local: &LocalSessions,
    rows: &'a [OpenSession],
    id: &str,
) -> Option<(&'a OpenSession, ProcessInfo, i64)> {
    let table = local.processes();
    let mut candidates = rows.iter().filter(|r| r.session.session_id == id);
    let row = candidates.next()?;
    let p = table.process(row.session.pid)?;
    if !row.session.message_capable
        || candidates.next().is_some()
        || rows.iter().filter(|r| r.session.pid == p.pid).count() != 1
        || p.uid != local.config.uid
        || table.zombie(p.pid)
        || !muse::is_muse_process(table, p.pid)
    {
        return None;
    }
    let start = start_epoch_ms(table.start_clock(), &p)?;
    if row.paseo_agent.is_none() && !verify_registry_file(table, row, id, p.pid, start) {
        return None;
    }
    Some((row, p, start))
}

fn verify_registry_file(
    table: &dyn ProcessTable,
    row: &OpenSession,
    id: &str,
    pid: i32,
    start: i64,
) -> bool {
    let file = row.store.registry_dir().join(format!("{id}.json"));
    let Ok(meta) = std::fs::symlink_metadata(&file) else {
        return false;
    };
    let Ok(modified) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .ok_or(())
        .and_then(|d| i64::try_from(d.as_millis()).map_err(|_| ()))
    else {
        return false;
    };
    if !meta.is_file()
        || modified < start
        || modified > now_ms()
        || table.arguments(pid).iter().any(|arg| arg == "serve")
    {
        return false;
    }
    std::fs::read(file)
        .ok()
        .and_then(|bytes| muse::decode_registry_record(&bytes))
        .is_some_and(|decoded| decoded == row.session)
}

fn is_reset_event(payload_type: &str) -> bool {
    matches!(
        payload_type,
        "session.end" | "session.resumed" | "session.opened.observed"
    )
}

enum RunEvent {
    Skip,
    Abort,
    State(State),
}

fn run_event_state(record: &Value, active: &mut Option<String>) -> RunEvent {
    let Some(run) = record["payload"]["run_id"]
        .as_str()
        .filter(|s| !s.is_empty())
    else {
        return RunEvent::Abort;
    };
    let event = &record["payload"]["event"];
    let Some(kind) = event["kind"].as_str() else {
        return RunEvent::Abort;
    };
    if kind == "started" {
        *active = Some(run.to_owned());
        return RunEvent::State(State::InProgress);
    }
    if active.as_deref() != Some(run) {
        return RunEvent::Skip;
    }
    match kind {
        "terminal" => {
            *active = None;
            match event["terminal"].as_str() {
                Some("interrupted") => RunEvent::State(State::Interrupted),
                Some("failed") => RunEvent::State(State::Failed),
                Some(_) => run_state(record)
                    .map_or(RunEvent::Abort, |s| RunEvent::State(State::harness(s))),
                None => RunEvent::Abort,
            }
        }
        "reasoning_committed" | "tool_result_batch_committed" | "model_completed" => {
            RunEvent::State(State::InProgress)
        }
        _ => run_state(record).map_or(RunEvent::Skip, |s| RunEvent::State(State::harness(s))),
    }
}

enum LineAction {
    Skip,
    Abort,
    Reset,
    Run(i64, State),
}

fn classify_line(
    line: &[u8],
    id: &str,
    start: i64,
    last: &mut i64,
    active: &mut Option<String>,
) -> LineAction {
    let Ok(r) = serde_json::from_slice::<Value>(line) else {
        return LineAction::Abort;
    };
    let Some(stream_id) = r["stream"]["id"].as_str() else {
        return LineAction::Abort;
    };
    if stream_id != id {
        return LineAction::Skip;
    }
    let Some(at) = r["recorded_at"].as_i64().and_then(|v| v.checked_div(1000)) else {
        return LineAction::Abort;
    };
    if at < start {
        return LineAction::Skip;
    }
    if at < *last || at > now_ms() {
        return LineAction::Abort;
    }
    *last = at;
    let Some(payload_type) = r["payload_type"].as_str() else {
        return LineAction::Abort;
    };
    if is_reset_event(payload_type) {
        return LineAction::Reset;
    }
    if payload_type != "runtime.session" || r["payload"]["kind"] != "run" {
        return LineAction::Skip;
    }
    match run_event_state(&r, active) {
        RunEvent::State(state) => LineAction::Run(at, state),
        RunEvent::Skip => LineAction::Skip,
        RunEvent::Abort => LineAction::Abort,
    }
}

fn latest(bytes: &[u8], id: &str, start: i64) -> Option<(i64, Evidence)> {
    let mut active = None;
    let mut sample = None;
    let mut last = 0;
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match classify_line(line, id, start, &mut last, &mut active) {
            LineAction::Skip => {}
            LineAction::Abort => return None,
            LineAction::Reset => {
                active = None;
                sample = None;
            }
            LineAction::Run(at, state) => sample = Some((at, Evidence(state))),
        }
    }
    sample
}

impl KindEvidence for Evidence {
    fn collect(local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, (i64, Self)> {
        if !local.config.muse_open {
            return HashMap::new();
        }
        let table = local.processes();
        let rows = muse::status_candidates(&local.config.muse, table, local.config.uid);
        targets
            .iter()
            .copied()
            .filter_map(|t| {
                let (row, p, start) = unique(local, &rows, &t.id)?;
                let (bytes, _) = journal_tail(&muse::session_log(&row.store, &t.id)?)?;
                let value = latest(&bytes, &t.id, start)?;
                (table.process(p.pid) == Some(p)).then(|| (t.clone(), value))
            })
            .collect()
    }
    fn owner(local: &LocalSessions, t: &Target) -> Option<ProcessInfo> {
        if !local.config.muse_open {
            return None;
        }
        let rows = muse::status_candidates(&local.config.muse, local.processes(), local.config.uid);
        let (row, p, _) = unique(local, &rows, &t.id)?;
        (row.paseo_agent.is_none() && local.processes().has_terminal(p.pid)).then_some(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_terminal_event_clears_stale_in_progress_status() {
        let now_us = now_ms() * 1000;
        let started = serde_json::json!({
            "stream": {"id": "sess-1"},
            "recorded_at": now_us - 2000,
            "payload_type": "runtime.session",
            "payload": {
                "kind": "run",
                "run_id": "run-1",
                "event": {"kind": "started"}
            }
        });
        let malformed_terminal = serde_json::json!({
            "stream": {"id": "sess-1"},
            "recorded_at": now_us - 1000,
            "payload_type": "runtime.session",
            "payload": {
                "kind": "run",
                "run_id": "run-1",
                "event": {"kind": "terminal"}
            }
        });
        let bytes = format!("{started}\n{malformed_terminal}\n");
        assert!(latest(bytes.as_bytes(), "sess-1", 0).is_none());
    }
}
