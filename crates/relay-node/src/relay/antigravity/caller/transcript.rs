//! Transcript reading, backward launch scanning, and in-flight hook checks.

use super::shell::command_invokes_hook_helper;
use super::{AntigravityConfig, Command, Host, LAUNCH_SLACK_MS};
use crate::relay::store::is_uuid;
use serde_json::Value;
use std::borrow::Cow;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const TAIL_BYTES: u64 = 256 * 1024;
const SCAN_CHUNK_BYTES: usize = 64 * 1024;
const MAX_TRANSCRIPT_ROW_BYTES: usize = 16 * 1024 * 1024;

pub(super) enum TranscriptFile {
    Absent,
    Readable(PathBuf),
    Unreadable,
}

pub(super) fn transcript_file(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
) -> TranscriptFile {
    if !is_uuid(sid) {
        return TranscriptFile::Unreadable;
    }
    let logs = config
        .brain_of(host)
        .join(sid)
        .join(".system_generated/logs");
    for name in ["transcript_full.jsonl", "transcript.jsonl"] {
        let path = logs.join(name);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => return TranscriptFile::Readable(path),
            Ok(_) => return TranscriptFile::Unreadable,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return TranscriptFile::Unreadable,
        }
    }
    TranscriptFile::Absent
}

/// The transcript of `sid`, in the folder of the host whose conversation it
/// is (`AntigravityConfig::host_of_conversation`).
pub(in crate::relay::antigravity) fn transcript_path(
    config: &AntigravityConfig,
    sid: &str,
) -> Option<PathBuf> {
    let host = config.host_of_conversation(sid)?;
    match transcript_file(config, host, sid) {
        TranscriptFile::Readable(path) => Some(path),
        TranscriptFile::Absent | TranscriptFile::Unreadable => None,
    }
}

/// Whether a finished `run_command` step's `content` says its command exited.
/// The line follows the step's two times, or a notice that the output was cut.
fn says_exited(content: &str) -> bool {
    let mut lines = content.lines().skip(2);
    let exited = |line: &str| line.starts_with("Command exited with code ");
    lines.next().is_some_and(|line| {
        exited(line)
            || (line.starts_with("The tool's output was truncated") && lines.take(6).any(exited))
    })
}

/// What a chat had to start when a tool process started.
#[derive(Debug, Default)]
pub(super) struct Launches {
    pub(super) commands: Vec<Command>,
    /// Something else that can start a process, or a number of them.
    other: bool,
}

impl Launches {
    pub(super) fn possible(&self) -> bool {
        self.other || !self.commands.is_empty()
    }
}

/// Reads a transcript's rows newest first, for the commands that can have
/// started one process.
struct LaunchScan {
    started: Option<i64>,
    /// Whether a response without a time leaves the answer unknown.
    dated: bool,
    /// When the model response after the row being read began: by then the
    /// commands of the response before it had started. None at the newest.
    next_response: Option<i64>,
    /// Steps read since that response that have ended, each with whether its
    /// command exited.
    ended: Vec<(i64, bool)>,
    /// A response without a time was read, so times cannot bound the scan.
    untimed: bool,
    found: Launches,
}

enum CallLaunch {
    Skip,
    Command(Command),
    Other,
}

impl LaunchScan {
    /// Reads one row. True once no older row can matter, None when the row
    /// leaves that unknown.
    fn row(&mut self, line: &[u8]) -> Option<bool> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Some(false);
        }
        let row: Value = serde_json::from_slice(line).ok()?;
        match row["type"].as_str() {
            // A message keeps the time it was typed, which can be before the
            // response it waited for, so its time bounds nothing. A command
            // left running by an earlier turn is still that chat's.
            Some("USER_INPUT") if row["source"].as_str() == Some("USER_EXPLICIT") => {
                Some(self.started.is_none() || self.untimed)
            }
            Some("PLANNER_RESPONSE") => self.response(&row),
            _ => {
                let status = row["status"].as_str();
                if let (Some(step), Some("DONE" | "ERROR" | "CANCELED" | "INVALID")) =
                    (row["step_index"].as_i64(), status)
                {
                    let exited =
                        status == Some("DONE") && row["content"].as_str().is_some_and(says_exited);
                    self.ended.push((step, exited));
                }
                Some(false)
            }
        }
    }

    fn in_time_window(&self, began: Option<i64>) -> bool {
        self.started.is_none_or(|started| {
            began.is_none_or(|began| began - LAUNCH_SLACK_MS <= started)
                && self
                    .next_response
                    .is_none_or(|next| started <= next + LAUNCH_SLACK_MS)
        })
    }

    fn response(&mut self, row: &Value) -> Option<bool> {
        let began = row["created_at"]
            .as_str()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.timestamp_millis());
        if began.is_none() {
            if self.dated {
                return None;
            }
            self.untimed = true;
        }
        if self.in_time_window(began) {
            let step = row["step_index"].as_i64();
            for (index, call) in (1..).zip(row["tool_calls"].as_array().into_iter().flatten()) {
                let call_step = step.and_then(|step| step.checked_add(index));
                match classify_call(call, call_step, began, self.next_response, &self.ended) {
                    CallLaunch::Skip => {}
                    CallLaunch::Command(command) => self.found.commands.push(command),
                    CallLaunch::Other => self.found.other = true,
                }
            }
        }
        self.ended.clear();
        self.next_response = began;
        Some(matches!((began, self.started), (Some(began), Some(started))
            if began < started - LAUNCH_SLACK_MS))
    }
}

fn classify_call(
    call: &Value,
    step: Option<i64>,
    response: Option<i64>,
    next_response: Option<i64>,
    ended_steps: &[(i64, bool)],
) -> CallLaunch {
    let ended = step.and_then(|step| ended_steps.iter().find(|(ended, _)| *ended == step));
    // The process runs now, so a command that exited is not it, though
    // the terminal it asked to keep may be. A workflow may leave
    // processes behind; any other tool may run a hook, which ends
    // before its step does.
    let exited = ended.is_some_and(|(_, exited)| *exited);
    let keeps_terminal = !matches!(
        call["args"]["RunPersistent"],
        Value::Null | Value::Bool(false)
    );
    let over = match call["name"].as_str() {
        Some("run_command") => exited && !keeps_terminal,
        Some("run_workflow") => false,
        _ => ended.is_some(),
    };
    if over {
        return CallLaunch::Skip;
    }
    let recorded = (call["name"].as_str() == Some("run_command") && !exited)
        .then(|| call["args"]["CommandLine"].as_str())
        .flatten();
    match recorded {
        Some(recorded) => CallLaunch::Command(Command {
            step,
            recorded: recorded.to_owned(),
            response,
            next_response,
        }),
        None => CallLaunch::Other,
    }
}

/// What `sid` had to start at `started`, or in its current turn when that is
/// not known. `dated` says whether rows must have times. Scan backward without a fixed
/// tail window: a sibling may produce much more than 256 KiB of tool output
/// before the next call, and a short tail is not evidence that its command
/// did not match. Keep only one bounded row in memory and a shared byte
/// budget across all candidate chats. An incomplete scan is unknown, never a
/// miss.
pub(super) fn launches(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    started: Option<i64>,
    dated: bool,
    scan_budget: &mut u64,
) -> Option<Launches> {
    let path = match transcript_file(config, host, sid) {
        TranscriptFile::Absent => return Some(Launches::default()),
        TranscriptFile::Unreadable => return None,
        TranscriptFile::Readable(path) => path,
    };
    let mut file = std::fs::File::open(path).ok()?;
    let mut position = file.metadata().ok()?.len();
    // Pieces of one row, encountered from right to left. They are joined
    // once, when its leading newline arrives, rather than copied on each
    // preceding chunk.
    let mut fragments: Vec<Vec<u8>> = Vec::new();
    let mut fragment_bytes = 0usize;
    let mut scan = LaunchScan {
        started,
        dated,
        next_response: None,
        ended: Vec::new(),
        untimed: false,
        found: Launches::default(),
    };
    while position > 0 {
        let bytes = read_prev_chunk(&mut file, &mut position, scan_budget)?;
        if scan_chunk(&bytes, &mut scan, &mut fragments, &mut fragment_bytes)? {
            return Some(scan.found);
        }
    }
    let complete = complete_row(&[], &mut fragments, &mut fragment_bytes)?;
    scan.row(complete.as_ref())?;
    Some(scan.found)
}

fn read_prev_chunk(
    file: &mut std::fs::File,
    position: &mut u64,
    scan_budget: &mut u64,
) -> Option<Vec<u8>> {
    let count = (*position).min(SCAN_CHUNK_BYTES as u64).min(*scan_budget) as usize;
    if count == 0 {
        return None;
    }
    *scan_budget -= count as u64;
    *position -= count as u64;
    file.seek(SeekFrom::Start(*position)).ok()?;
    let mut bytes = vec![0; count];
    file.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn scan_chunk(
    bytes: &[u8],
    scan: &mut LaunchScan,
    fragments: &mut Vec<Vec<u8>>,
    fragment_bytes: &mut usize,
) -> Option<bool> {
    let mut end = bytes.len();
    while let Some(newline) = bytes[..end].iter().rposition(|byte| *byte == b'\n') {
        let prefix = &bytes[newline + 1..end];
        let complete = complete_row(prefix, fragments, fragment_bytes)?;
        if scan.row(complete.as_ref())? {
            return Some(true);
        }
        end = newline;
    }
    *fragment_bytes = fragment_bytes.checked_add(end)?;
    if *fragment_bytes > MAX_TRANSCRIPT_ROW_BYTES {
        return None;
    }
    fragments.push(bytes[..end].to_vec());
    Some(false)
}

fn complete_row<'a>(
    prefix: &'a [u8],
    fragments: &mut Vec<Vec<u8>>,
    fragment_bytes: &mut usize,
) -> Option<Cow<'a, [u8]>> {
    let size = prefix.len().checked_add(*fragment_bytes)?;
    if size > MAX_TRANSCRIPT_ROW_BYTES {
        return None;
    }
    if fragments.is_empty() {
        return Some(Cow::Borrowed(prefix));
    }
    let mut row = Vec::with_capacity(size);
    row.extend_from_slice(prefix);
    for fragment in fragments.drain(..).rev() {
        row.extend_from_slice(&fragment);
    }
    *fragment_bytes = 0;
    Some(Cow::Owned(row))
}

/// Parse the tail rows of `sid`'s transcript for the in-flight hook check.
/// Returns `Some(rows)` (empty when no transcript file exists yet), or `None`
/// when an existing transcript cannot be read or contains invalid JSON.
fn recent_turn_rows(config: &AntigravityConfig, host: Host, sid: &str) -> Option<Vec<Value>> {
    let path = match transcript_file(config, host, sid) {
        TranscriptFile::Absent => return Some(Vec::new()),
        TranscriptFile::Unreadable => return None,
        TranscriptFile::Readable(path) => path,
    };
    let (tail, _truncated) = read_tail_checked(&path, TAIL_BYTES)?;
    let mut rows = Vec::new();
    for line in tail.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            return None;
        };
        rows.push(row);
    }
    let user_idx = rows.iter().rposition(|row| {
        row["source"].as_str() == Some("USER_EXPLICIT")
            && row["type"].as_str() == Some("USER_INPUT")
    });
    let turn_start = user_idx.map_or(0, |idx| idx + 1);
    Some(rows.split_off(turn_start))
}

/// Whether `sid` currently has an in-flight `run_command` tool call that could
/// invoke the managed hook helper directly under `language_server` (either by
/// invoking the helper for `antigravity-hook`, or by replacing its shell via
/// `exec`), or has an unreadable/corrupt transcript (fail closed). Harmless
/// commands like `rg antigravity-hook` and completed commands return `false`.
pub(in crate::relay::antigravity) fn inflight_hook_invocation(
    config: &AntigravityConfig,
    host: Host,
    sid: &str,
    helper: &Path,
    event: &str,
) -> bool {
    let Some(rows) = recent_turn_rows(config, host, sid) else {
        return true;
    };
    let Some(last_planner_idx) = rows
        .iter()
        .rposition(|row| row["type"].as_str() == Some("PLANNER_RESPONSE"))
    else {
        return false;
    };
    let Some(calls) = rows[last_planner_idx]["tool_calls"].as_array() else {
        return false;
    };
    let run_commands: Vec<&str> = calls
        .iter()
        .filter(|call| call["name"].as_str() == Some("run_command"))
        .filter_map(|call| call["args"]["CommandLine"].as_str())
        .collect();
    if run_commands.is_empty() {
        return false;
    }
    let done_after = rows[last_planner_idx + 1..]
        .iter()
        .filter(|row| {
            matches!(row["type"].as_str(), Some("RUN_COMMAND" | "TOOL_RESULT"))
                && row["status"].as_str() == Some("DONE")
        })
        .count();
    if done_after >= run_commands.len() {
        return false;
    }
    let helper_name = helper
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    run_commands
        .into_iter()
        .any(|cmd| command_invokes_hook_helper(cmd, helper_name, event))
}

fn read_tail_checked(path: &Path, limit: u64) -> Option<(String, bool)> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let offset = len.saturating_sub(limit);
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).ok()?;
    }
    let mut buf = Vec::new();
    file.take(limit).read_to_end(&mut buf).ok()?;
    let slice = if offset > 0 {
        match buf.iter().position(|b| *b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => return None,
        }
    } else {
        &buf[..]
    };
    Some((String::from_utf8_lossy(slice).into_owned(), offset > 0))
}

pub(in crate::relay::antigravity) fn read_tail(path: &Path, limit: u64) -> Option<String> {
    read_tail_checked(path, limit).map(|(text, _)| text)
}
