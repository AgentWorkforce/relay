//! Persistent ownership records and locks for Cursor editor conversations.
use super::{is_editor_host, is_session_id, may_claim, CursorConfig, IDLE};
use crate::relay::existing_session::platform;
use crate::relay::process::ProcessTable;
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Which extension host last ran a hook of a conversation, and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::relay::cursor_cli) struct Record {
    pub host_pid: i32,
    pub host_start: u64,
    /// The window's first workspace folder.
    pub workspace: Option<String>,
    pub seen_ms: i64,
}

/// One live editor conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditorSession {
    pub session_id: String,
    pub host_pid: i32,
    pub workspace: Option<String>,
    pub seen_ms: i64,
}

/// Where `workspace` in a `record` call comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::relay::cursor_cli) enum Workspace<'a> {
    /// The window's own folders, from a hook payload: it replaces any; a
    /// payload with none keeps what the same host recorded.
    Window(Option<&'a str>),
    /// A tool's working directory: used only when the same host recorded
    /// none for the conversation.
    Fallback(Option<&'a str>),
}

pub(super) fn records(config: &CursorConfig) -> PathBuf {
    config
        .home
        .join(".agentworkforce")
        .join("desktop")
        .join("cursor")
        .join("editor")
}

pub(in crate::relay::cursor_cli) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|now| i64::try_from(now.as_millis()).ok())
        .unwrap_or(0)
}

/// Claims `session_id` for the extension host `host` on behalf of the hook
/// process `pid`, and records it (`record`): under a lock per conversation,
/// so two windows' first hooks cannot both pass `may_claim` and both record
/// themselves. Whoever records second finds the first one's record and is
/// refused. `false` when the claim or the record failed.
pub(in crate::relay::cursor_cli) fn claim(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    pid: i32,
    host: i32,
    session_id: &str,
    workspace: Workspace<'_>,
) -> bool {
    if !is_session_id(session_id) {
        return false;
    }
    locked(config, session_id, || {
        let uid = crate::relay::peer::current_uid();
        may_claim(config, table, uid, pid, host, session_id)
            && record(config, table, host, session_id, workspace)
    })
    .unwrap_or(false)
}

/// `session_id`'s record lock file, not yet locked.
#[cfg(test)]
pub(in crate::relay::cursor_cli) fn lock_file(
    config: &CursorConfig,
    session_id: &str,
) -> Option<std::fs::File> {
    crate::platform::fs::open_private_lock(&records(config).join(format!(".{session_id}.lock")))
        .ok()
}

/// Runs `run` under `session_id`'s record lock. `None` when it cannot be
/// taken.
fn locked<T>(config: &CursorConfig, session_id: &str, run: impl FnOnce() -> T) -> Option<T> {
    let _lock =
        crate::platform::fs::lock_exclusive(&records(config).join(format!(".{session_id}.lock")))
            .ok()?;
    Some(run())
}

/// Removes `session_id`'s record if it is still `stale`: under the record
/// lock, so a window that claimed the conversation since `stale` was read
/// keeps its own. Discovery calls this and a claim can hold the lock through
/// a signature check, so it never waits: when the lock is held the record
/// stays for the next discovery.
pub(in crate::relay::cursor_cli) fn remove_stale(
    config: &CursorConfig,
    session_id: &str,
    stale: &Record,
) {
    let path = records(config).join(format!("{session_id}.json"));
    let lock_path = records(config).join(format!(".{session_id}.lock"));
    let Ok(Some(_lock)) = crate::platform::fs::try_lock_exclusive(&lock_path) else {
        return;
    };
    if read(&path).as_ref() == Some(stale) {
        let _ = std::fs::remove_file(&path);
    }
}

/// Records that `host`, a verified extension host of this user's, runs
/// `session_id`. The record is written beside and renamed into place, so a
/// reader never sees half of one. Failure only leaves the old record, and
/// answers `false`.
pub(in crate::relay::cursor_cli) fn record(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    host: i32,
    session_id: &str,
    workspace: Workspace<'_>,
) -> bool {
    if !is_session_id(session_id) {
        return false;
    }
    let Some(process) = table.process(host) else {
        return false;
    };
    let dir = records(config);
    let path = dir.join(format!("{session_id}.json"));
    let previous = || {
        read(&path)
            .filter(|previous| previous.host_pid == host && previous.host_start == process.start)
            .and_then(|previous| previous.workspace)
    };
    let workspace = match workspace {
        Workspace::Window(Some(workspace)) => Some(workspace.to_string()),
        Workspace::Window(None) => previous(),
        Workspace::Fallback(workspace) => previous().or_else(|| workspace.map(str::to_string)),
    };
    let record = Record {
        host_pid: host,
        host_start: process.start,
        workspace,
        seen_ms: now_ms(),
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let _ = platform::set_mode(&dir, 0o700);
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let write = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let staging = dir.join(format!(
        ".{session_id}.json.{}.{write}.tmp",
        std::process::id()
    ));
    let Ok(bytes) = serde_json::to_vec(&record) else {
        return false;
    };
    use platform::OpenOptionsExt;
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staging)
        .and_then(|mut file| {
            file.write_all(&bytes)?;
            file.sync_all()
        });
    if written.is_err() || std::fs::rename(&staging, &path).is_err() {
        let _ = std::fs::remove_file(&staging);
        return false;
    }
    true
}

pub(in crate::relay::cursor_cli) fn read(path: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The extension host a record gives `session_id` to, while that same host
/// still runs, however long since its last hook.
pub(in crate::relay::cursor_cli) fn owner(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
) -> Option<i32> {
    let record = read(&records(config).join(format!("{session_id}.json")))?;
    hosts(table, uid, &record).then_some(record.host_pid)
}

/// Whether `record`'s host is still the same extension host of `uid`'s.
fn hosts(table: &dyn ProcessTable, uid: u32, record: &Record) -> bool {
    table
        .process(record.host_pid)
        .is_some_and(|process| process.uid == uid && process.start == record.host_start)
        && !table.zombie(record.host_pid)
        && is_editor_host(table, record.host_pid)
}

/// Whether `record`'s host is still the same extension host of `uid`'s and
/// ran a hook of the conversation within `IDLE`.
fn alive(table: &dyn ProcessTable, uid: u32, record: &Record) -> bool {
    now_ms().saturating_sub(record.seen_ms) < IDLE.as_millis() as i64 && hosts(table, uid, record)
}

/// Whether `session_id`'s record still gives it to the extension host
/// `host` started at `host_start`, and a hook of it ran within `IDLE`.
pub(in crate::relay::cursor_cli) fn holds(
    config: &CursorConfig,
    session_id: &str,
    host: i32,
    host_start: u64,
) -> bool {
    read(&records(config).join(format!("{session_id}.json"))).is_some_and(|record| {
        record.host_pid == host
            && record.host_start == host_start
            && now_ms().saturating_sub(record.seen_ms) < IDLE.as_millis() as i64
    })
}

/// The live editor conversation `session_id` names, if its host still runs.
pub fn live(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
) -> Option<EditorSession> {
    if !platform::SUPPORTED || !is_session_id(session_id) {
        return None;
    }
    let record = read(&records(config).join(format!("{session_id}.json")))?;
    alive(table, uid, &record).then(|| EditorSession {
        session_id: session_id.to_string(),
        host_pid: record.host_pid,
        workspace: record.workspace,
        seen_ms: record.seen_ms,
    })
}

/// Every live editor conversation, by id. A record whose host is gone, or
/// whose pid another process now has, is left out, and removed unless a claim
/// holds its lock (`remove_stale`), which leaves it for the next discovery.
pub fn sessions(config: &CursorConfig, table: &dyn ProcessTable, uid: u32) -> Vec<EditorSession> {
    if !platform::SUPPORTED {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(records(config)) else {
        return Vec::new();
    };
    let mut found: Vec<EditorSession> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let id = path
                .file_name()?
                .to_str()?
                .strip_suffix(".json")?
                .to_string();
            if !is_session_id(&id) {
                return None;
            }
            let record = read(&path)?;
            if !alive(table, uid, &record) {
                let replaced = table
                    .process(record.host_pid)
                    .is_some_and(|process| process.start != record.host_start);
                if replaced || table.process_gone(record.host_pid) {
                    remove_stale(config, &id, &record);
                }
                return None;
            }
            Some(EditorSession {
                session_id: id,
                host_pid: record.host_pid,
                workspace: record.workspace,
                seen_ms: record.seen_ms,
            })
        })
        .collect();
    found.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    found
}

/// Whether the window `host` holds a live conversation other than
/// `session_id` (`sessions`). A window running several conversations starts
/// their tools from the one extension host, and `CURSOR_CONVERSATION_ID` is
/// environment any process there can set, so it cannot prove which of them a
/// tool belongs to.
pub(in crate::relay::cursor_cli) fn holds_another(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    uid: u32,
    host: i32,
    session_id: &str,
) -> bool {
    sessions(config, table, uid)
        .iter()
        .any(|session| session.host_pid == host && session.session_id != session_id)
}
