//! A TUI registry proves ownership. A separate, dated turn event proves
//! activity. A shared ACP leader or a Paseo client is never a focus target.
use super::*;
use crate::relay::{
    grok::{self, ActiveSession, GrokConfig},
    harness::grok::turn_state,
    state::WorkState,
};
use serde_json::Value;

pub(crate) struct Evidence(WorkState);
impl Evidence {
    pub(super) fn map(&self) -> WorkObservation {
        // Only Grok's permission_requested and permission_prompt produce this wait.
        observed(match self.0 {
            WorkState::Waiting => State::WaitingForApproval,
            work => State::harness(work),
        })
    }
}

fn interactive<'a>(
    local: &LocalSessions,
    rows: &'a [ActiveSession],
    id: &str,
) -> Option<(&'a ActiveSession, ProcessInfo)> {
    let mut candidates = rows.iter().filter(|s| s.session_id == id);
    let row = candidates.next()?;
    if candidates.next().is_some() || rows.iter().any(|s| s.pid == row.pid && s.session_id != id) {
        return None;
    }
    let table = local.processes();
    let process = table.process(row.pid)?;
    let opened = row.opened_at_ms?;
    if process.uid != local.config.uid
        || table.zombie(process.pid)
        || opened > now_ms()
        || crate::relay::process::start_epoch_ms(table.start_clock(), &process)? > opened
    {
        return None;
    }
    Some((row, process))
}

fn event_ms(ts: &Value) -> Option<i64> {
    if let Some(s) = ts.as_str() {
        return Some(
            chrono::DateTime::parse_from_rfc3339(s)
                .ok()?
                .timestamp_millis(),
        );
    }
    let n = ts.as_f64()?;
    Some(if n < 1e11 { n * 1000.0 } else { n } as i64)
}

fn latest(bytes: &[u8], id: &str, modified: i64) -> Option<(i64, Evidence)> {
    for (index, line) in bytes
        .split(|c| *c == b'\n')
        .rev()
        .filter(|l| !l.is_empty())
        .enumerate()
    {
        // A torn tail may contain a cancellation. Do not resurrect the prior prompt.
        let event: Value = serde_json::from_slice(line).ok()?;
        if event
            .get("session_id")
            .is_some_and(|s| s.as_str() != Some(id))
        {
            return None;
        }
        let Some(work) = turn_state(&event) else {
            continue;
        };
        let at = match event.get("ts") {
            Some(ts) => event_ms(ts)?,
            // Legacy logs without timestamps can use the final record's mtime.
            None if index == 0 => modified,
            None => return None,
        };
        return Some((at, Evidence(work)));
    }
    None
}

fn sample(config: &GrokConfig, cwd: &str, id: &str, opened: i64) -> Option<(i64, Evidence)> {
    if !crate::relay::store::is_uuid(id) || !Path::new(cwd).is_absolute() {
        return None;
    }
    let path = config.session_dir(cwd, id).join("events.jsonl");
    let (tail, modified) = journal_tail(&path)?;
    let (at, evidence) = latest(&tail, id, modified)?;
    (at >= opened && at <= now_ms()).then_some((at, evidence))
}

impl KindEvidence for Evidence {
    fn collect(local: &LocalSessions, targets: &[&Target]) -> HashMap<Target, (i64, Self)> {
        let table = local.processes();
        let config = &local.config.grok;
        let rows = grok::active_sessions(config, table, local.config.uid);
        targets
            .iter()
            .copied()
            .filter_map(|t| {
                let value = match t.kind {
                    SessionKind::GrokOpen => {
                        let (row, p) = interactive(local, &rows, &t.id)?;
                        let value = sample(config, row.cwd.as_deref()?, &t.id, row.opened_at_ms?)?;
                        if table.process(p.pid) != Some(p) {
                            return None;
                        }
                        value
                    }
                    SessionKind::Grok => {
                        let ManagedBinding::Grok(b) = local.managed.as_ref()?.binding(t)? else {
                            return None;
                        };
                        let p = table.process(b.leader_pid)?;
                        if p.start != b.leader_start
                            || p.uid != local.config.uid
                            || table.zombie(p.pid)
                        {
                            return None;
                        }
                        let home = crate::relay::existing_session::grok::grok_home(table, p.pid)?;
                        let start = crate::relay::process::start_epoch_ms(table.start_clock(), &p)?;
                        let value = sample(&GrokConfig { home }, b.cwd.to_str()?, &t.id, start)?;
                        if table.process(p.pid) != Some(p) {
                            return None;
                        }
                        value
                    }
                    _ => return None,
                };
                Some((t.clone(), value))
            })
            .collect()
    }
    fn owner(local: &LocalSessions, t: &Target) -> Option<ProcessInfo> {
        if t.kind != SessionKind::GrokOpen {
            return None;
        }
        let table = local.processes();
        let rows = grok::active_sessions(&local.config.grok, table, local.config.uid);
        let (_, p) = interactive(local, &rows, &t.id)?;
        table.has_terminal(p.pid).then_some(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn only_an_explicit_current_permission_event_means_approval() {
        let mut events = String::new();
        for (i, (event, state)) in [
            (json!({"type":"turn_started"}), State::InProgress),
            (
                json!({"type":"permission_requested"}),
                State::WaitingForApproval,
            ),
            (
                json!({"type":"phase_changed","phase":"permission_prompt"}),
                State::WaitingForApproval,
            ),
            (json!({"type":"permission_resolved"}), State::InProgress),
            (json!({"type":"turn_ended"}), State::Idle),
        ]
        .into_iter()
        .enumerate()
        {
            let mut event = event;
            let ts = 1700000000000i64 + i as i64;
            event["ts"] = json!(ts);
            events.push_str(&format!("{event}\n"));
            let (at, sample) = latest(events.as_bytes(), "mine", now_ms()).unwrap();
            assert_eq!((at, sample.map().state), (ts, state));
        }
        for tail in [
            r#"{"type":"permission_requested","session_id":"other"}"#,
            r#"{"type":"permission_requested","ts":"junk"}"#,
            r#"{"type":"permission_res"#,
        ] {
            assert!(latest(format!("{events}{tail}").as_bytes(), "mine", now_ms()).is_none());
        }
        assert_eq!(
            event_ms(&json!("2025-01-01T00:00:00Z")),
            Some(1735689600000)
        );
    }
}
