//! Hook-authenticated state observation and relay message answering.

use super::super::{proof, AntigravityConfig, Host};
use super::summaries::non_blank;
use super::{fresh_record, Record};
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::session_status::hook::{Hook, Phase};
use crate::relay::store::is_uuid;
use serde_json::{json, Value};
use std::io;
use std::path::Path;

fn record_lock(config: &AntigravityConfig, sid: &str) -> io::Result<std::fs::File> {
    crate::platform::fs::lock_exclusive_bounded(
        &config.state().join(format!("{sid}.lock")),
        super::super::LOCK_TIMEOUT,
    )
}

pub(crate) fn activity(
    config: &AntigravityConfig,
    sid: &str,
    runtime: ProcessInfo,
) -> Option<(i64, Phase)> {
    fresh_record(config, sid, runtime)?
        .activity?
        .sample(runtime, sid)
}

// The caller holds record_lock from preparation through the inbox claim.
fn observe(
    activity: Option<Hook>,
    pending: Option<ProcessInfo>,
    config: &AntigravityConfig,
    sid: &str,
    runtime: ProcessInfo,
    payload: &Value,
) -> Option<Option<Record>> {
    let old = fresh_record(config, sid, runtime);
    let cwd = payload["cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            payload["workspacePaths"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| old.as_ref().and_then(|r| r.cwd.clone()));
    let title = payload["lastUserInput"]
        .as_str()
        .and_then(non_blank)
        .or_else(|| old.as_ref().and_then(|r| non_blank(&r.title)))
        .unwrap_or_else(|| {
            cwd.as_deref()
                .and_then(|p| Path::new(p).file_name())
                .and_then(|s| s.to_str())
                .map(|name| format!("Antigravity ({name})"))
                .unwrap_or_else(|| "Antigravity session".into())
        });
    let mut record = Record {
        activity: activity.map(|h| h.merge(old.and_then(|r| r.activity))),
        pid: runtime.pid,
        start: runtime.start,
        title,
        cwd,
    };
    // Only a confirmed empty stop may publish Idle. Keep the helper
    // timestamp as a barrier to late polls even when a message is claimed.
    let idle = if let Some(helper) = pending {
        record.activity.as_mut().and_then(|h| h.defer_idle(helper))
    } else {
        None
    };
    save_record(config, sid, &record)?;
    if let Some(idle) = idle {
        record.activity = Some(idle);
        Some(Some(record))
    } else {
        Some(None)
    }
}

fn save_record(config: &AntigravityConfig, sid: &str, record: &Record) -> Option<()> {
    let bytes = serde_json::to_vec(record).ok()?;
    crate::platform::fs::write_atomic(&config.state().join(format!("{sid}.json")), &bytes).ok()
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

/// Handle a peer-authenticated Antigravity lifecycle hook request from the
/// session socket (`POST /antigravity/hook`).
///
/// `still_current` fences workspace/identity-generation changes immediately
/// before claiming an inbox message, so a claimed offer is never discarded and
/// stranded in `InDoubt`.
pub fn hook_answer(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    payload: &Value,
    still_current: &(dyn Fn() -> bool + Sync),
) -> Option<Value> {
    hook_with_advisory(config, table, uid, pid, payload, still_current, &mut || {
        false
    })
}

/// Take an advisory only after authenticating the hook. A pending hint
/// alone does not establish that the final answer continues the turn.
pub(crate) fn hook_with_advisory(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    payload: &Value,
    still_current: &(dyn Fn() -> bool + Sync),
    take: &mut dyn FnMut() -> bool,
) -> Option<Value> {
    let table = table.uncached().unwrap_or(table);
    let sid = payload["conversationId"].as_str().filter(|s| is_uuid(s))?;
    let event = payload["relayEvent"].as_str()?;
    let (hook, runtime) = authenticate_hook(config, table, uid, pid, sid, event, payload)?;
    let phase = hook_phase(event, payload);
    let activity = Hook::capture(table, runtime, hook, sid, phase);
    let _lock = record_lock(config, sid).ok()?;
    let idle = observe(
        activity,
        (phase == Phase::Idle).then_some(hook),
        config,
        sid,
        runtime,
        payload,
    )?;
    let claim_deadline_ms = payload["relayClaimDeadlineMs"].as_u64();
    let still_waiting =
        || hook_still_waiting(table, hook, runtime, claim_deadline_ms, still_current);
    let answer = take_answer(config, payload, sid, event, still_current, &still_waiting)?;
    if answer["decision"] == "continue" {
        drop(_lock);
        take();
    } else if !take() {
        if let Some(record) = idle {
            let _ = save_record(config, sid, &record);
        }
    }
    Some(answer)
}

fn hook_phase(event: &str, payload: &Value) -> Phase {
    match event {
        "pre" | "post" => Phase::InProgress,
        "stop" if payload["terminationReason"] == "NO_TOOL_CALL" => Phase::Idle,
        _ => Phase::Unknown,
    }
}

fn authenticate_hook(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
    sid: &str,
    event: &str,
    payload: &Value,
) -> Option<(ProcessInfo, ProcessInfo)> {
    if !matches!(event, "start" | "pre" | "post" | "stop" | "question") || !config.enabled() {
        return None;
    }
    let hook = table.process(pid).filter(|p| p.uid == uid)?;
    if !super::super::settings::caller_is_hook(config, table, pid, event) {
        return None;
    }
    let runtime = proof::hook_runtime(config, table, pid, uid, event)?;
    let (_, host) = proof::host(table, runtime.pid, uid).filter(|(rt, _)| *rt == runtime)?;
    if let Some(transcript_path) = payload["transcriptPath"].as_str().filter(|s| !s.is_empty()) {
        if !transcript_path_belongs_to_sid(config, host, sid, transcript_path) {
            return None;
        }
    }
    if !proof::hook_environment_ok(config, table, pid, sid) {
        return None;
    }
    let held = proof::held(config, table, runtime.pid, uid);
    if !held.iter().any(|id| id == sid)
        || has_sibling_hook_invocation(config, host, sid, &held, event)
    {
        return None;
    }
    (table.process(pid) == Some(hook) && table.process(runtime.pid) == Some(runtime))
        .then_some((hook, runtime))
}

fn has_sibling_hook_invocation(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    held: &[String],
    event: &str,
) -> bool {
    if held.len() <= 1 {
        return false;
    }
    let helper = config.helper();
    held.iter().any(|other| {
        other != sid
            && super::super::caller::inflight_hook_invocation(config, host, other, &helper, event)
    })
}

fn hook_still_waiting(
    table: &dyn ProcessTable,
    hook: ProcessInfo,
    runtime: ProcessInfo,
    claim_deadline_ms: Option<u64>,
    still_current: &(dyn Fn() -> bool + Sync),
) -> bool {
    still_current()
        && table.process(hook.pid) == Some(hook)
        && !table.zombie(hook.pid)
        && table.process(runtime.pid) == Some(runtime)
        && !table.zombie(runtime.pid)
        && claim_deadline_ms.is_none_or(|deadline| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .is_ok_and(|now| now.as_millis() <= u128::from(deadline))
        })
}

fn take_answer(
    config: &AntigravityConfig,
    payload: &Value,
    sid: &str,
    event: &str,
    still_current: &(dyn Fn() -> bool + Sync),
    still_waiting: &dyn Fn() -> bool,
) -> Option<Value> {
    if !still_current() {
        return None;
    }
    // The question hook only proves its caller here: the core takes the
    // question over (`Outbound::antigravity_question`), and no relay
    // message is handed to it.
    if event == "start" || event == "question" {
        return Some(json!({}));
    }
    if event == "stop" && payload["terminationReason"].as_str() != Some("NO_TOOL_CALL") {
        return Some(json!({"relayWait": false}));
    }
    let (bindings, waits) = query_bindings(config, payload, sid);
    let idle = || {
        if event == "stop" && !waits {
            json!({"relayWait": false})
        } else {
            json!({})
        }
    };
    if bindings.is_empty() {
        return Some(idle());
    }
    let kind = if event == "stop" {
        crate::relay::codex::turn_hook::HookEvent::Stop
    } else {
        crate::relay::codex::turn_hook::HookEvent::PostToolUse
    };
    // Re-check workspace, generation and hook liveness under the journal
    // lock. A blocked server task may run after its socket client exits.
    let Some(answer) = bindings
        .iter()
        .map(|binding| {
            config
                .inbox
                .answer_if(&format!("{sid}:{binding}"), kind, still_waiting)
        })
        .find(|answer| answer.as_object().is_some_and(|o| !o.is_empty()))
    else {
        return Some(idle());
    };
    Some(format_hook_answer(event, &answer))
}

fn query_bindings<'a>(
    config: &AntigravityConfig,
    payload: &'a Value,
    sid: &str,
) -> (Vec<&'a str>, bool) {
    // The relay registration's thread first, then the Relay Connect room's.
    let registration = payload["relayBinding"].as_str().filter(|s| !s.is_empty());
    // Only a registered conversation, or one in a Connect room, waits for
    // messages; any other only takes what is already waiting.
    let member = payload["relayConnectMember"] == true;
    let waits = registration.is_some() || member;
    // Outside a room the Connect thread is read only when something waits
    // on it, so other hooks never touch the claims journal for it.
    let connect = payload["relayConnectBinding"]
        .as_str()
        .filter(|s| !s.is_empty())
        .filter(|binding| member || config.inbox.has_offered(&format!("{sid}:{binding}")));
    (registration.into_iter().chain(connect).collect(), waits)
}

fn format_hook_answer(event: &str, answer: &Value) -> Value {
    if event == "stop" {
        let Some(reason) = answer["reason"].as_str().filter(|s| !s.is_empty()) else {
            return json!({});
        };
        return json!({
            "decision": "continue",
            "reason": reason,
        });
    }
    let Some(text) = answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .filter(|s| !s.is_empty())
    else {
        return json!({});
    };
    if event == "post" {
        json!({
            "injectSteps": [{"systemMessage": {"systemMessage": text}}],
            "terminationBehavior": "force_continue",
        })
    } else {
        json!({
            "injectSteps": [{"systemMessage": {"systemMessage": text}}],
        })
    }
}
