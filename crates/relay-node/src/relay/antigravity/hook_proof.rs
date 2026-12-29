//! Proof that a hook request comes from the managed hook of a conversation.
use super::{caller, proof, settings, AntigravityConfig, Host};
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::store::is_uuid;
use serde_json::Value;
use std::path::Path;

const EVENTS: [&str; 6] = ["start", "pre", "post", "stop", "question", "call"];

/// A hook that Antigravity ran for the conversation `sid`.
pub(super) struct Proven<'a> {
    pub(super) sid: &'a str,
    pub(super) event: &'a str,
    pub(super) hook: ProcessInfo,
    pub(super) runtime: ProcessInfo,
    pub(super) host: Host,
}

/// Proves that `pid` is the managed hook of the conversation and event that
/// `payload` names.
pub(super) fn prove<'a>(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    payload: &'a Value,
) -> Option<Proven<'a>> {
    let sid = payload["conversationId"].as_str().filter(|s| is_uuid(s))?;
    let event = payload["relayEvent"].as_str()?;
    if !EVENTS.contains(&event) || !config.enabled() {
        return None;
    }
    let hook = table.process(pid).filter(|p| p.uid == uid)?;
    if !settings::caller_is_hook(config, table, pid, event) {
        return None;
    }
    let runtime = proof::hook_runtime(config, table, pid, uid, event)?;
    let (_, host) = proof::host(table, runtime.pid, uid).filter(|(rt, _)| *rt == runtime)?;
    let transcript = payload["transcriptPath"].as_str().unwrap_or_default();
    if !transcript.is_empty() && !transcript_path_belongs_to_sid(config, host, sid, transcript) {
        return None;
    }
    if !proof::hook_environment_ok(config, table, pid, sid) {
        return None;
    }
    let held = proof::held(config, table, runtime.pid, uid);
    if !held.iter().any(|id| id == sid) {
        return None;
    }
    let helper = config.helper();
    if held.iter().any(|other| {
        other != sid && caller::inflight_hook_invocation(config, host, other, &helper, event)
    }) {
        return None;
    }
    let same = table.process(pid) == Some(hook) && table.process(runtime.pid) == Some(runtime);
    same.then_some(Proven {
        sid,
        event,
        hook,
        runtime,
        host,
    })
}

fn transcript_path_belongs_to_sid(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    raw: &str,
) -> bool {
    let path = Path::new(raw);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let lexical_brain = config.brain_of(host).join(sid);
    let resolved_brain = std::fs::canonicalize(config.brain_of(host))
        .map(|b| b.join(sid))
        .unwrap_or_else(|_| lexical_brain.clone());
    let candidates = [lexical_brain, resolved_brain];
    let resolved_path = std::fs::canonicalize(path);
    match resolved_path {
        Ok(canon) => candidates.iter().any(|brain| canon.starts_with(brain)),
        Err(_) => candidates.iter().any(|brain| path.starts_with(brain)),
    }
}
