//! Which chat started a command under a Codex app-server that cannot be
//! watched, read from the chats' own transcripts.
//!
//! [`super::watch`] asks the managed app-server daemon which chat announced
//! a command. An app-server another program runs over stdio (the ChatGPT
//! desktop app's, say) accepts no second client, so nothing can subscribe to
//! its announcements. It does keep every chat's rollout open, and Codex
//! records the model's tool call there (a code-mode `exec` script, or an
//! `exec_command`/`shell` call) before it starts the command the call asks
//! for, and records the call's output only once the call is over.
//!
//! So a caller under such an app-server is the claimed chat's only when, of
//! all the chats whose writer locks the app-server holds, exactly that one has
//! a tool call
//!
//! - still pending in its current turn (no output recorded yet),
//! - recorded no later than the caller's ancestor directly under the
//!   app-server started, and
//! - that asked for exactly the command line that ancestor runs: a code-mode
//!   script hands it as a whole string literal to a `cmd`/`command`
//!   property, or an `exec_command`/`shell` call names it as its `cmd` or
//!   `command`. A command built any other way is not seen, and refused.
//!
//! Every chat's current turn must be read in full. A rollout the app-server
//! does not have open, a current turn longer than the bounded tail this
//! reads, or a file that is not the one the app-server has open (its
//! creation time differs) leaves the answer unknown, and the caller is
//! refused. A copied `CODEX_THREAD_ID` therefore names nobody: the copying
//! chat's own pending call asked for its command too, so the claimed chat is
//! not the only one that did. As with the watcher, the first process to ask
//! binds the requested command, in every form a process can run it.
//!
//! The trust this rests on: a chat cannot write another chat's rollout. Any
//! process of this user can, so forging attribution takes deliberately
//! writing a tool call into another chat's transcript, not just copying its
//! environment. As with the watcher, a chat that builds another chat's
//! pending command line some other way and starts it first is named as that
//! chat for that one command, whose text the other chat chose; the other
//! chat's own process is then refused.

mod bind;
mod command;
mod js;

#[cfg(test)]
use bind::bound;
use bind::{bind, retire};
pub(crate) use command::{argv_runs, script_runs};
pub(crate) use js::js_command_literals;
#[cfg(test)]
pub(crate) use js::js_string_literals;

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::watch::Spawned;

/// The first tail read of a rollout; most turns fit.
const FIRST_TAIL: u64 = 256 * 1024;
/// The most read from the end of one rollout. A current turn longer than
/// this leaves that chat unknown.
pub const MAX_TAIL: u64 = 8 * 1024 * 1024;
/// How long after the caller's command started its call record is surely on
/// disk: reads before then are not trusted to show every chat's calls.
const SETTLE_MS: i64 = 100;
/// How often the rollouts are read again while no chat shows the command.
const POLL: Duration = Duration::from_millis(50);

/// One tool call a chat has made in its current turn and has no output for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pending {
    pub call: String,
    /// When Codex recorded the call, in milliseconds since the epoch.
    pub recorded_ms: i64,
    /// The command scripts the call asked for: in a code-mode script, each
    /// whole string literal given as a `cmd`/`command` property; in an
    /// `exec_command`/`shell` function call, its `cmd` or `command` string.
    pub literals: Vec<String>,
    /// Command argument arrays the call asked for (`shell`'s `command`,
    /// `local_shell_call`'s action).
    pub argvs: Vec<Vec<String>>,
}

impl Pending {
    /// Which of this call's requested commands (`literals`, then `argvs`, by
    /// index) the command `argv` is running is.
    fn requested(&self, argv: &[String]) -> Vec<usize> {
        let scripts = self
            .literals
            .iter()
            .enumerate()
            .filter(|(_, script)| script_runs(script, argv))
            .map(|(at, _)| at);
        let arrays = self
            .argvs
            .iter()
            .enumerate()
            .filter(|(_, announced)| argv_runs(announced, argv))
            .map(|(at, _)| self.literals.len() + at);
        scripts.chain(arrays).collect()
    }
}

/// The function tools that run a command line.
const EXEC_TOOLS: [&str; 5] = [
    "exec_command",
    "shell",
    "shell_command",
    "local_shell",
    "container.exec",
];

/// The tool calls the rollout at `path` shows pending in the chat's current
/// turn, read from its end. `None` when that turn cannot be read in full, or
/// the file opened is not the one the app-server has open (`birth_ns`, its
/// open file's creation time, when the platform reports one).
#[cfg(test)]
pub(crate) fn pending_calls(path: &Path, birth_ns: Option<i128>) -> Option<Vec<Pending>> {
    match read_pending(path, birth_ns) {
        Ok(pending) => Some(pending),
        Err(_) => None,
    }
}

/// Why a rollout's current turn could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unread {
    /// Its last record is still being written: read it again.
    Writing,
    /// It cannot be read in full.
    Unknown,
}

/// [`pending_calls`], telling a record still being written apart.
pub(crate) fn read_pending(path: &Path, birth_ns: Option<i128>) -> Result<Vec<Pending>, Unread> {
    let unknown = |_| Unread::Unknown;
    let mut file = std::fs::File::open(path).map_err(unknown)?;
    let metadata = file.metadata().map_err(unknown)?;
    if let Some(expected) = birth_ns {
        let created = metadata
            .created()
            .map_err(unknown)?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Unread::Unknown)?;
        if i128::try_from(created.as_nanos()).ok() != Some(expected) {
            return Err(Unread::Unknown);
        }
    }
    let length = metadata.len();
    let mut window = FIRST_TAIL;
    loop {
        let start = length.saturating_sub(window);
        file.seek(SeekFrom::Start(start)).map_err(unknown)?;
        let mut bytes = Vec::with_capacity((length - start) as usize);
        file.by_ref()
            .take(length - start)
            .read_to_end(&mut bytes)
            .map_err(unknown)?;
        // A record without its newline yet may be another call: wait for it
        // rather than read the turn without it.
        if bytes.last().is_some_and(|last| *last != b'\n') {
            return Err(Unread::Writing);
        }
        let text = String::from_utf8_lossy(&bytes);
        let whole = start == 0;
        if let Some(found) = current_turn(&text, whole) {
            return Ok(found);
        }
        if whole || window >= MAX_TAIL {
            return Err(Unread::Unknown);
        }
        window = (window * 4).min(MAX_TAIL);
    }
}

/// The pending calls in `text`, the end of a rollout (all of it when
/// `whole`). `None` when the text does not reach back to the current turn's
/// start, or a record in that turn does not parse.
pub(crate) fn current_turn(text: &str, whole: bool) -> Option<Vec<Pending>> {
    let records = turn_records(text, whole)?;
    let mut pending: Vec<Pending> = Vec::new();
    for record in &records {
        apply_turn_record(&mut pending, record);
    }
    Some(pending)
}

fn turn_records(text: &str, whole: bool) -> Option<Vec<Value>> {
    // A partial first line (a cut mid-record) and an unfinished last line
    // (still being written) are not records.
    let body = if whole {
        text
    } else {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    };
    let complete = match body.rfind('\n') {
        Some(end) => &body[..end],
        None => "",
    };
    let lines: Vec<&str> = complete.lines().filter(|l| !l.trim().is_empty()).collect();
    let mut records = Vec::with_capacity(lines.len());
    let mut boundary = false;
    for line in lines.iter().rev() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            // A broken record inside the current turn leaves it unknown.
            if !boundary {
                return None;
            }
            break;
        };
        if is_turn_boundary(&record) {
            boundary = true;
            break;
        }
        records.push(record);
    }
    if !boundary && !whole {
        return None;
    }
    records.reverse();
    Some(records)
}

fn is_output_kind(kind: &str) -> bool {
    matches!(
        kind,
        "custom_tool_call_output"
            | "function_call_output"
            | "local_shell_call_output"
            | "tool_search_output"
    )
}

fn is_call_kind(kind: &str) -> bool {
    matches!(
        kind,
        "custom_tool_call" | "function_call" | "local_shell_call"
    )
}

fn call_commands(kind: &str, payload: &Value) -> (Vec<String>, Vec<Vec<String>>) {
    let mut literals = Vec::new();
    let mut argvs = Vec::new();
    match kind {
        "custom_tool_call" => {
            if payload["name"] == "exec" {
                literals = js_command_literals(payload["input"].as_str().unwrap_or(""));
            }
        }
        "function_call" => {
            let exec = payload["name"]
                .as_str()
                .is_some_and(|name| EXEC_TOOLS.contains(&name));
            if let Some(arguments) = payload["arguments"]
                .as_str()
                .and_then(|a| serde_json::from_str::<Value>(a).ok())
                .filter(|_| exec)
            {
                command_fields(&arguments, &mut literals, &mut argvs);
            }
        }
        _ => command_fields(&payload["action"], &mut literals, &mut argvs),
    }
    (literals, argvs)
}

fn apply_turn_record(pending: &mut Vec<Pending>, record: &Value) {
    if record["type"] != "response_item" {
        return;
    }
    let payload = &record["payload"];
    let Some(kind) = payload["type"].as_str() else {
        return;
    };
    let call = payload["call_id"].as_str().map(str::to_string);
    if is_output_kind(kind) {
        if let Some(call) = call {
            pending.retain(|p| p.call != call);
        }
        return;
    }
    if !is_call_kind(kind) {
        return;
    }
    let (Some(call), Some(recorded_ms)) = (call, record_ms(record)) else {
        return;
    };
    let (literals, argvs) = call_commands(kind, payload);
    pending.retain(|p| p.call != call);
    pending.push(Pending {
        call,
        recorded_ms,
        literals,
        argvs,
    });
}

/// A record that starts or ends a turn: calls before it are no longer
/// running.
fn is_turn_boundary(record: &Value) -> bool {
    record["type"] == "event_msg"
        && matches!(
            record["payload"]["type"].as_str(),
            Some(
                "task_started"
                    | "task_complete"
                    | "turn_aborted"
                    | "turn_started"
                    | "turn_complete"
            )
        )
}

/// A record's `timestamp`, in milliseconds since the epoch.
fn record_ms(record: &Value) -> Option<i64> {
    let text = record["timestamp"].as_str()?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// The command an exec tool's arguments ask for: a `cmd` or `command`
/// string as a script, or a `command` array of strings as an argv.
fn command_fields(value: &Value, literals: &mut Vec<String>, argvs: &mut Vec<Vec<String>>) {
    for field in ["cmd", "command"] {
        match &value[field] {
            Value::String(script) => literals.push(script.clone()),
            Value::Array(items) => {
                let words: Option<Vec<String>> = items
                    .iter()
                    .map(|item| item.as_str().map(str::to_string))
                    .collect();
                if let Some(words) = words.filter(|words| !words.is_empty()) {
                    argvs.push(words);
                }
            }
            _ => {}
        }
    }
}

/// What the held chats' transcripts say about one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reading {
    /// The chats with a pending call that asked for the command, and those
    /// calls.
    Matched {
        matched: BTreeMap<String, Vec<(String, usize)>>,
        /// Every held chat's pending call ids, matching or not.
        live: BTreeMap<String, BTreeSet<String>>,
    },
    /// A held chat's current turn could not be read.
    Unknown(String),
    /// A held chat's last record is still being written.
    Writing(String),
}

/// Reads every held chat's rollout (`rollouts`: thread → the file the
/// app-server has open) for a pending call, recorded by `latest_ms`, that
/// asked for the command `argv` runs: each as (call id, which of its
/// requested commands).
pub(crate) fn read(
    rollouts: &BTreeMap<String, Rollout>,
    argv: &[String],
    latest_ms: i64,
) -> Reading {
    let mut matched = BTreeMap::new();
    let mut live = BTreeMap::new();
    for (thread, rollout) in rollouts {
        let pending = match read_pending(&rollout.path, rollout.birth_ns) {
            Ok(pending) => pending,
            Err(Unread::Writing) => return Reading::Writing(thread.clone()),
            Err(Unread::Unknown) => return Reading::Unknown(thread.clone()),
        };
        let calls: Vec<(String, usize)> = pending
            .iter()
            .filter(|call| call.recorded_ms <= latest_ms)
            .flat_map(|call| {
                call.requested(argv)
                    .into_iter()
                    .map(|which| (call.call.clone(), which))
            })
            .collect();
        if !calls.is_empty() {
            matched.insert(thread.clone(), calls);
        }
        live.insert(
            thread.clone(),
            pending.iter().map(|call| call.call.clone()).collect(),
        );
    }
    Reading::Matched { matched, live }
}

/// One held chat's rollout, as the app-server has it open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rollout {
    pub path: PathBuf,
    /// The open file's creation time, when the platform reports it: the file
    /// read must be that same file, not one put in its place.
    pub birth_ns: Option<i128>,
}

/// One stable observation of every writer lock and its open rollout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldRollouts {
    locks: BTreeSet<String>,
    rollouts: BTreeMap<String, Rollout>,
}

impl HeldRollouts {
    pub(crate) fn rollouts(&self) -> &BTreeMap<String, Rollout> {
        &self.rollouts
    }
}

/// Why the held rollouts could not be established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldRolloutsRefusal {
    /// Two open files claimed to be the same chat's rollout.
    ConflictingRollouts,
    /// A held chat had no open rollout or durable record. Store absence does
    /// not prove whether it was never written or was deleted after an
    /// incomplete runtime shutdown.
    AbsentWithoutShutdownProof,
    /// A held chat was recorded but did not have its rollout open.
    RecordedWithoutRollout,
    /// A required Codex store could not be inspected.
    UninspectableStore,
}

/// The held chats' rollouts as the app-server has them open: thread → rollout.
/// Every writer lock needs its own rollout. Durable-store absence cannot tell
/// a not-yet-persisted chat from a deleted chat whose shutdown timed out or
/// could not be submitted, so it is not proof that the missing chat cannot own
/// the caller. Recorded and unreadable stores are unknown too, as are two open
/// rollouts that disagree.
pub(crate) fn held_rollouts(
    locks: &BTreeSet<String>,
    open: &[crate::relay::process::OpenedFile],
    history: impl Fn(&BTreeSet<String>) -> super::super::rollout::DurableHistory,
) -> Result<HeldRollouts, HeldRolloutsRefusal> {
    let mut rollouts: BTreeMap<String, Rollout> = BTreeMap::new();
    for file in open {
        let Some(thread) = crate::relay::process::rollout_thread_of_path(&file.path) else {
            continue;
        };
        if !locks.contains(&thread) {
            continue;
        }
        let rollout = Rollout {
            path: file.path.clone(),
            birth_ns: file.birth_ns,
        };
        match rollouts.get(&thread) {
            Some(existing) if *existing != rollout => {
                return Err(HeldRolloutsRefusal::ConflictingRollouts);
            }
            _ => {
                rollouts.insert(thread, rollout);
            }
        }
    }
    let missing: BTreeSet<String> = locks
        .iter()
        .filter(|thread| !rollouts.contains_key(*thread))
        .cloned()
        .collect();
    if !missing.is_empty() {
        match history(&missing) {
            super::super::rollout::DurableHistory::Absent => {
                return Err(HeldRolloutsRefusal::AbsentWithoutShutdownProof);
            }
            super::super::rollout::DurableHistory::Recorded => {
                return Err(HeldRolloutsRefusal::RecordedWithoutRollout);
            }
            super::super::rollout::DurableHistory::Uninspectable => {
                return Err(HeldRolloutsRefusal::UninspectableStore);
            }
        }
    }
    Ok(HeldRollouts {
        locks: locks.clone(),
        rollouts,
    })
}

/// Why the transcripts did not name the caller, for diagnostics (no command
/// text: it can carry secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    NoOpenRollout,
    Unknown(String),
    NotSeen,
    OtherChats(Vec<String>),
    AlreadyBound,
}

/// Whether the transcripts of the chats an unwatchable app-server holds
/// (`rollouts`) name `thread` as the chat that started `spawned`, waiting up
/// to `wait` for its call to be readable. `slack_ms` is how far the kernel's
/// start time can lag Codex's clock. The first process to be vouched for
/// binds the call.
pub fn vouch(
    rollouts: &BTreeMap<String, Rollout>,
    thread: &str,
    spawned: &Spawned,
    slack_ms: i64,
    wait: Duration,
) -> Result<(), Refusal> {
    let thread = thread.to_lowercase();
    if !rollouts.contains_key(&thread) {
        return Err(Refusal::NoOpenRollout);
    }
    let latest_ms = spawned.start_ms.saturating_add(slack_ms);
    let deadline = Instant::now() + wait;
    // Wait until the command has run long enough that every call made before
    // it started is surely on disk.
    let settled = spawned.start_ms.saturating_add(SETTLE_MS);
    let now_ms = chrono::Utc::now().timestamp_millis();
    if now_ms < settled {
        std::thread::sleep(Duration::from_millis((settled - now_ms) as u64).min(wait));
    }
    loop {
        match read(rollouts, &spawned.argv, latest_ms) {
            Reading::Unknown(chat) => return Err(Refusal::Unknown(chat)),
            Reading::Writing(chat) => {
                if Instant::now() >= deadline {
                    return Err(Refusal::Unknown(chat));
                }
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Reading::Matched { matched, .. } if matched.is_empty() => {}
            Reading::Matched { matched, live } => {
                retire(&live);
                let others: Vec<String> = matched
                    .keys()
                    .filter(|chat| **chat != thread)
                    .cloned()
                    .collect();
                if !others.is_empty() {
                    return Err(Refusal::OtherChats(others));
                }
                let calls = matched.get(&thread).cloned().unwrap_or_default();
                return if bind(&thread, &calls, spawned) {
                    Ok(())
                } else {
                    Err(Refusal::AlreadyBound)
                };
            }
        }
        if Instant::now() >= deadline {
            return Err(Refusal::NotSeen);
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, target_os = "macos"))]
mod shell_tests;
