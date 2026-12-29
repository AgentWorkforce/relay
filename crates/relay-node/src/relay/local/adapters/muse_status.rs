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
    if row.paseo_agent.is_none() {
        let file = row.store.registry_dir().join(format!("{id}.json"));
        let meta = std::fs::symlink_metadata(&file).ok()?;
        let modified = i64::try_from(
            meta.modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis(),
        )
        .ok()?;
        if !meta.is_file()
            || modified < start
            || modified > now_ms()
            || table.arguments(p.pid).iter().any(|arg| arg == "serve")
            || muse::decode_registry_record(&std::fs::read(file).ok()?)? != row.session
        {
            return None;
        }
    }
    Some((row, p, start))
}

fn latest(bytes: &[u8], id: &str, start: i64) -> Option<(i64, Evidence)> {
    let mut active = None;
    let mut sample = None;
    let mut last = 0;
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let r: Value = serde_json::from_slice(line).ok()?;
        if r["stream"]["id"].as_str()? != id {
            continue;
        }
        let at = r["recorded_at"].as_i64()?.checked_div(1000)?;
        if at < start {
            continue;
        }
        if at < last || at > now_ms() {
            return None;
        }
        last = at;
        match r["payload_type"].as_str()? {
            "session.end" | "session.resumed" | "session.opened.observed" => {
                active = None;
                sample = None;
                continue;
            }
            "runtime.session" if r["payload"]["kind"] == "run" => {}
            _ => continue,
        }
        let run = r["payload"]["run_id"].as_str().filter(|s| !s.is_empty())?;
        let event = &r["payload"]["event"];
        let kind = event["kind"].as_str()?;
        if kind == "started" {
            active = Some(run.to_owned());
            sample = Some((at, Evidence(State::InProgress)));
            continue;
        }
        if active.as_deref() != Some(run) {
            continue;
        }
        let state = match kind {
            "terminal" => {
                active = None;
                match event["terminal"].as_str()? {
                    "interrupted" => State::Interrupted,
                    "failed" => State::Failed,
                    _ => State::harness(run_state(&r)?),
                }
            }
            "reasoning_committed" | "tool_result_batch_committed" | "model_completed" => {
                State::InProgress
            }
            _ => match run_state(&r) {
                Some(s) => State::harness(s),
                None => continue,
            },
        };
        sample = Some((at, Evidence(state)));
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
