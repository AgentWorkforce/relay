//! Devin's hook is a local command. Never accept a session ID on stdin
//! alone. The nearest Devin must uniquely hold that same, current lock.
use super::{held, held_session, is_devin_process, is_session_id, DevinConfig};
use crate::{
    platform::fs,
    relay::{
        process::{ProcessInfo, ProcessTable},
        session_status::hook::{Hook, Phase},
    },
};
use serde_json::Value;
use std::path::Path;

fn read(path: &Path) -> Option<Hook> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file()
        || meta.len() > 2048
        || !fs::owned_by_current_user(&meta)
        || !fs::private_to_owner(&meta, 0o077)
    {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub(crate) fn sample(config: &DevinConfig, sid: &str, p: ProcessInfo) -> Option<(i64, Phase)> {
    if !is_session_id(sid) {
        return None;
    }
    read(
        &config
            .data_dir
            .join("relay/activity")
            .join(format!("{sid}.json")),
    )?
    .sample(p, sid)
}

pub(crate) fn observe(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    pid: i32,
    payload: &Value,
    continued: bool,
) -> Option<()> {
    let sid = payload["session_id"]
        .as_str()
        .filter(|s| is_session_id(s))?;
    let phase = match payload["hook_event_name"].as_str()? {
        "UserPromptSubmit" | "PostToolUse" => Phase::InProgress,
        "Stop" if !continued => Phase::Idle,
        "SessionStart" | "Stop" => Phase::Unknown,
        _ => return None,
    };
    let helper = table.process(pid)?;
    let uid = crate::relay::peer::current_uid();
    let mut parent = helper.parent;
    for _ in 0..8 {
        let owner = table.process(parent)?;
        if owner.uid != uid || parent <= 1 {
            return None;
        }
        if is_devin_process(table, parent) {
            if held_session(config, table, parent).as_deref() != Some(sid)
                || held(config, table, uid, sid)?.pid != parent
            {
                return None;
            }
            let hook = Hook::capture(table, owner, helper, sid, phase)?;
            let dir = config.data_dir.join("relay/activity");
            fs::create_private_dir(&dir).ok()?;
            let _lock = fs::lock_exclusive_bounded(
                &dir.join(".lock"),
                std::time::Duration::from_millis(20),
            )
            .ok()?;
            let path = dir.join(format!("{sid}.json"));
            let record = hook.merge(read(&path));
            return fs::write_atomic(&path, &serde_json::to_vec(&record).ok()?).ok();
        }
        if crate::relay::hook_agents::is_other_agent(table, parent)
            || crate::relay::hook_agents::is_claude_process(table, parent)
        {
            return None;
        }
        parent = owner.parent;
    }
    None
}
