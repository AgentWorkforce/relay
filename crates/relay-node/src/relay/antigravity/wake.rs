//! A sidecar nudges an idle desktop conversation so its next PreInvocation
//! hook can take a relayed message. The nudge carries no message text and
//! never claims the hook's delivery; the existing hook receipt remains the
//! sole proof of handoff.
use super::{proof, AntigravityConfig, Host};
use crate::relay::process::ProcessTable;
use crate::relay::store::is_uuid;
use std::collections::HashSet;
use std::time::{Duration, Instant};

const RETRY_AFTER: Duration = Duration::from_secs(20);

/// One live desktop chat with an offered message, for this Antigravity-owned
/// sidecar to wake. `allowed` binds the offer to the core's current workspace
/// registration or Connect membership; a stale account's offer cannot wake.
pub fn wake_candidate(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    allowed: &(dyn Fn(&str, &str) -> bool + Sync),
    still_current: &(dyn Fn() -> bool + Sync),
) -> Option<String> {
    let table = table.uncached().unwrap_or(table);
    if !config.enabled() || !super::sidecar_settings::active(config) || !still_current() {
        return None;
    }
    let pending = config.inbox.pending_offers();
    if pending.is_empty() {
        config
            .wake_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        return None;
    }
    let sidecar = table
        .process(pid)
        .filter(|p| p.uid == uid && !table.zombie(pid))?;
    let executable = table.executable(pid)?;
    if !same_file::is_same_file(&executable, config.helper()).unwrap_or(false)
        || !table.is_trusted_antigravity_helper(pid, &executable)
        || table.arguments(pid).get(1).map(String::as_str) != Some("antigravity-sidecar")
    {
        return None;
    }
    let (runtime, host) = proof::host(table, sidecar.parent, uid)?;
    if host != Host::Desktop {
        return None;
    }
    let held: HashSet<_> = proof::held_by(config, table, runtime, host, uid)
        .into_iter()
        .collect();
    let working: HashSet<_> = proof::attributable(config, table, runtime.pid, uid)
        .into_iter()
        .collect();
    if table.process(pid) != Some(sidecar) || table.process(runtime.pid) != Some(runtime) {
        return None;
    }
    let pending_ids: HashSet<&str> = pending.iter().map(|(_, id)| id.as_str()).collect();
    let now = Instant::now();
    let mut attempts = config
        .wake_attempts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    attempts.retain(|id, _| pending_ids.contains(id.as_str()));
    for (thread, claim_id) in pending {
        let Some((sid, binding)) = thread.split_once(':') else {
            continue;
        };
        if !eligible(config, &held, &working, sid, binding, allowed)
            || attempts
                .get(&claim_id)
                .is_some_and(|last| now.duration_since(*last) < RETRY_AFTER)
        {
            continue;
        }
        if !config.inbox.has_offered(&thread) {
            continue;
        }
        if !still_current() || table.process(runtime.pid) != Some(runtime) {
            return None;
        }
        attempts.insert(claim_id, now);
        return Some(sid.to_owned());
    }
    None
}

fn eligible(
    config: &AntigravityConfig,
    held: &HashSet<String>,
    working: &HashSet<String>,
    sid: &str,
    binding: &str,
    allowed: &(dyn Fn(&str, &str) -> bool + Sync),
) -> bool {
    is_uuid(sid)
        && held.contains(sid)
        && !working.contains(sid)
        && config.host_of_conversation(sid) == Some(Host::Desktop)
        && allowed(sid, binding)
}
