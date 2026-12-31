//! Waiter, turn history, and activity persistence for Cursor's `stop` hook.
use super::super::{is_session_id, payload_session, CursorConfig};
use super::Holder;
use crate::relay::existing_session::platform;
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::session_status::hook::{Hook, Phase};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

const WAITING_DIR: &str = "waiting";

/// The newest waiting hook of a conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Waiter {
    pub pid: i32,
    /// Unique to that run of the hook.
    pub nonce: String,
    /// The turn it waits after: its `stop` payload's `generation_id`.
    pub generation: String,
}

fn dir(config: &CursorConfig) -> PathBuf {
    config.inbox().join(WAITING_DIR)
}

pub(super) fn waiter_file(config: &CursorConfig, session: &str) -> PathBuf {
    dir(config).join(format!("{session}.wait"))
}

pub(super) fn generation(payload: &Value) -> Option<&str> {
    payload["generation_id"]
        .as_str()
        .map(str::trim)
        .filter(|generation| !generation.is_empty())
}

/// Runs `run` holding the conversation's waiting lock; `None` when the
/// lock cannot be taken.
pub(super) fn locked<T>(
    config: &CursorConfig,
    session: &str,
    run: impl FnOnce() -> T,
) -> Option<T> {
    let dir = dir(config);
    let _ = crate::platform::fs::create_private_dir_all(&dir);
    let _ = platform::set_mode(&config.inbox(), 0o700);
    let _ = platform::set_mode(&dir, 0o700);
    let _lock = crate::platform::fs::lock_exclusive(&dir.join(format!(".{session}.lock"))).ok()?;
    Some(run())
}

pub(super) fn read(config: &CursorConfig, session: &str) -> Option<Waiter> {
    serde_json::from_slice(&std::fs::read(waiter_file(config, session)).ok()?).ok()
}

/// Names `waiter` the conversation's waiting hook.
pub(super) fn store(config: &CursorConfig, session: &str, waiter: &Waiter) -> bool {
    serde_json::to_vec(waiter)
        .is_ok_and(|bytes| replace(config, &waiter_file(config, session), &bytes))
}

/// Writes `bytes` to `path` in the waiting directory, beside it and
/// renamed into place.
fn replace(config: &CursorConfig, path: &Path, bytes: &[u8]) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let staging = dir(config).join(format!(".{name}.{}.tmp", nonce(std::process::id() as i32)));
    use platform::OpenOptionsExt;
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staging)
        .and_then(|mut file| file.write_all(bytes));
    if written.is_err() || std::fs::rename(&staging, path).is_err() {
        let _ = std::fs::remove_file(&staging);
        return false;
    }
    true
}

/// The format of `<id>.turn`. A file of any other version reads as no turn.
pub(super) const TURN_VERSION: u32 = 1;

/// The turn a conversation started last, as `<id>.turn` holds it.
/// `beforeSubmitPrompt` names it: Cursor runs that before a turn's other
/// hooks, in the editor a `stop` follow-up's turn included, but not for a
/// turn the editor starts itself, such as the one telling the agent a
/// background task finished, nor for a CLI follow-up's turn. Such a turn's
/// `stop` names it (`stop_seen`).
#[derive(Serialize, Deserialize)]
pub(super) struct CurrentTurn {
    pub version: u32,
    pub generation: String,
    /// Whether its `stop` ran. Cursor starts a turn only once the one
    /// before it ended, so a turn not named yet whose `stop` runs after
    /// this is newer (`stop_seen`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
    /// The turns before it, oldest first (`EARLIER_TURNS`): a hook of one
    /// is late, where a hook of an id not here may be a newer turn's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub earlier: Vec<String>,
}

/// How many earlier turns `CurrentTurn` keeps.
const EARLIER_TURNS: usize = 8;

pub(super) fn turn_file(config: &CursorConfig, session: &str) -> PathBuf {
    dir(config).join(format!("{session}.turn"))
}

/// The conversation's current turn. `None` when its file is missing,
/// unreadable, corrupt or of another version: then no hook waits after a
/// turn or claims for one until the next turn starts and writes it again.
pub(super) fn current_turn(config: &CursorConfig, session: &str) -> Option<String> {
    read_turn(config, session).map(|turn| turn.generation)
}

pub(super) fn read_turn(config: &CursorConfig, session: &str) -> Option<CurrentTurn> {
    let turn: CurrentTurn =
        serde_json::from_slice(&std::fs::read(turn_file(config, session)).ok()?).ok()?;
    (turn.version == TURN_VERSION).then_some(turn)
}

fn write_turn(config: &CursorConfig, session: &str, turn: &CurrentTurn) -> bool {
    serde_json::to_vec(turn).is_ok_and(|bytes| replace(config, &turn_file(config, session), &bytes))
}

/// Names `generation`, when there is one, the turn that just started, or
/// with `ended` the one whose `stop` just ran. When it cannot be written
/// the current turn is forgotten instead, so an older one is never taken
/// for the newest.
fn start_turn(
    config: &CursorConfig,
    session: &str,
    generation: Option<&str>,
    ended: bool,
) -> Option<String> {
    let mut earlier = Vec::new();
    if let Some(turn) = read_turn(config, session) {
        earlier = turn.earlier;
        if Some(turn.generation.as_str()) != generation {
            earlier.push(turn.generation);
        }
        earlier.drain(..earlier.len().saturating_sub(EARLIER_TURNS));
    }
    let written = generation.filter(|generation| {
        let turn = CurrentTurn {
            version: TURN_VERSION,
            generation: generation.to_string(),
            ended,
            earlier: earlier.clone(),
        };
        write_turn(config, session, &turn)
    });
    if written.is_none() {
        let _ = std::fs::remove_file(turn_file(config, session));
    }
    written.map(str::to_string)
}

pub(super) fn nonce(pid: i32) -> String {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{pid}-{now}-{}", RUNS.fetch_add(1, Ordering::Relaxed))
}

/// Notes a turn starting (`beforeSubmitPrompt`) as the conversation's
/// current one, and retires the conversation's waiting hook unless both it
/// and `payload`'s hook belong to the current turn: Cursor would drop its
/// follow-up once a newer turn owns the chat, and a hook of an unknown turn
/// may be that. Only a hook of a turn recorded as earlier leaves it waiting:
/// that one is late. Every run of Agent Relay's hook calls this first. It needs no proof of its caller: retiring and forgetting the turn
/// only leave the conversation's messages for its next hooks.
pub fn turn_seen(config: &CursorConfig, payload: &Value) {
    let Some(session) = payload_session(payload) else {
        return;
    };
    let starts = payload["hook_event_name"] == "beforeSubmitPrompt";
    if !starts && !waiter_file(config, session).exists() {
        return;
    }
    let generation = generation(payload);
    locked(config, session, || {
        let current = if starts {
            start_turn(config, session, generation, false)
        } else {
            current_turn(config, session)
        };
        let late = generation.is_some_and(|generation| {
            read_turn(config, session)
                .is_some_and(|turn| turn.earlier.iter().any(|earlier| earlier == generation))
        });
        let retired = read(config, session).is_some_and(|waiter| {
            Some(waiter.generation.as_str()) != current.as_deref()
                || (!late && Some(waiter.generation.as_str()) != generation)
        });
        if retired {
            let _ = std::fs::remove_file(waiter_file(config, session));
        }
    });
}

/// Notes that the turn whose `stop` `payload` is has ended (`CurrentTurn`).
/// A turn `<id>.turn` knows neither as the current one nor as an earlier
/// one ran no `beforeSubmitPrompt`: a CLI follow-up's, or one the editor
/// started itself. It becomes the current turn once the current one has
/// ended, as Cursor started it after that; without this its `stop` would
/// not wait and the idle chat would take no message until its person
/// typed. A current turn that has not ended may be newer than the one this
/// `stop` ends (its prompt submitted before this hook ran), and one that
/// cannot be read may be anything: either is left as it is. Only for a
/// hook proved to run under the conversation's holder.
pub fn stop_seen(config: &CursorConfig, payload: &Value) {
    let (Some(session), Some(generation)) = (payload_session(payload), generation(payload)) else {
        return;
    };
    if payload["hook_event_name"] != "stop" {
        return;
    }
    locked(config, session, || {
        let Some(turn) = read_turn(config, session) else {
            return;
        };
        if turn.generation == generation {
            if !turn.ended {
                let _ = write_turn(
                    config,
                    session,
                    &CurrentTurn {
                        ended: true,
                        ..turn
                    },
                );
            }
        } else if turn.ended && !turn.earlier.iter().any(|earlier| earlier == generation) {
            start_turn(config, session, Some(generation), true);
        }
    });
}

// Activity is optional. A continuation must be able to discard it
// without rewriting the turn history used for waiting and delivery.
pub(super) fn activity_path(config: &CursorConfig, sid: &str) -> PathBuf {
    dir(config).join(format!("{sid}.activity"))
}

fn read_activity(config: &CursorConfig, sid: &str, generation: &str) -> Option<Hook> {
    let (id, hook): (String, Hook) =
        serde_json::from_slice(&std::fs::read(activity_path(config, sid)).ok()?).ok()?;
    (id == generation).then_some(hook)
}

fn observe_phase(payload: &Value) -> Option<(bool, Phase)> {
    match payload["hook_event_name"].as_str()? {
        "beforeSubmitPrompt" | "postToolUse" => Some((false, Phase::InProgress)),
        "stop" if payload["status"] == "completed" => Some((true, Phase::Idle)),
        "stop" => Some((true, Phase::Unknown)),
        _ => None,
    }
}

fn persist_activity(
    config: &CursorConfig,
    sid: &str,
    generation: &str,
    stop: bool,
    hook: Hook,
) -> Option<()> {
    let turn = read_turn(config, sid)?;
    if turn.generation != generation
        || turn.ended != stop
        || turn.earlier.iter().any(|s| s == generation)
    {
        return None;
    }
    let sample = hook.merge(read_activity(config, sid, generation));
    let bytes = serde_json::to_vec(&(generation, sample)).ok()?;
    let path = activity_path(config, sid);
    if !replace(config, &path, &bytes) {
        let _ = std::fs::remove_file(path);
        return None;
    }
    Some(())
}

/// Unauthenticated turn_seen is deliberately insufficient. Only a holder
/// proven by the normal hook route can attach evidence to this generation.
pub(in crate::relay::cursor_cli) fn observe(
    config: &CursorConfig,
    table: &dyn ProcessTable,
    helper: i32,
    holder: Holder,
    payload: &Value,
) -> Option<()> {
    let sid = payload_session(payload)?;
    let generation = generation(payload)?;
    let (stop, phase) = observe_phase(payload)?;
    let hook = Hook::capture(
        table,
        table.process(holder.pid())?,
        table.process(helper)?,
        sid,
        phase,
    )?;
    locked(config, sid, || {
        persist_activity(config, sid, generation, stop, hook)
    })?
}

/// A follow-up has been handed back to Cursor. Its next generation may
/// have no prompt hook, so stop presenting the previous turn as idle.
pub(in crate::relay::cursor_cli) fn continued(
    config: &CursorConfig,
    payload: &Value,
) -> Option<()> {
    let sid = payload_session(payload)?;
    let generation = generation(payload)?;
    locked(config, sid, || {
        let turn = read_turn(config, sid)?;
        if turn.generation == generation && turn.ended {
            std::fs::remove_file(activity_path(config, sid)).ok()?;
        }
        Some(())
    })?
}

pub(crate) fn activity(config: &CursorConfig, sid: &str, p: ProcessInfo) -> Option<(i64, Phase)> {
    if !is_session_id(sid) {
        return None;
    }
    let turn = read_turn(config, sid)?;
    let (at, phase) = read_activity(config, sid, &turn.generation)?.sample(p, sid)?;
    if turn.generation.is_empty() || turn.ended == matches!(phase, Phase::InProgress) {
        return None;
    }
    Some((at, phase))
}

/// A stop naming a turn different from the recorded current one must not
/// consume that turn's advisory. Missing generation evidence is supported.
pub(in crate::relay::cursor_cli) fn stale_stop(config: &CursorConfig, payload: &Value) -> bool {
    payload["hook_event_name"] == "stop"
        && payload_session(payload)
            .zip(generation(payload))
            .is_some_and(|(session, generation)| {
                current_turn(config, session).is_some_and(|current| current != generation)
            })
}
