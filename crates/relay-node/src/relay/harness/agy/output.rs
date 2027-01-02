//! Stream-json parsing, turn markers, and executable discovery for `agy`.

use crate::relay::harness::claude::channel;
use crate::relay::spawn::observe::read_tail;
use crate::relay::state::WorkState;
use crate::relay::store::is_uuid;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// How much of a log's end is read first for its state.
pub(super) const LOG_TAIL: u64 = 64 * 1024;
/// How far back a log is read for its last whole event: a turn's `result`
/// carries its whole answer, so it can be much longer than `LOG_TAIL`.
pub(super) const LOG_EVENT_MAX: u64 = 32 * 1024 * 1024;
/// How much of a log's start is read for its conversation: the first
/// `init` event lists every tool, so it can be long.
pub(super) const LOG_HEAD: u64 = 1024 * 1024;
/// How long a turn written but not yet seen starting holds later ones back.
const START_WAIT: Duration = Duration::from_secs(120);

/// `agy` reading and writing stream-json, one turn per input line, the
/// chat open until its input ends. Full access skips every permission
/// prompt; without it, agy's accept-edits mode lets it edit files.
pub fn arguments(full_access: bool) -> Vec<String> {
    let mut arguments: Vec<String> = [
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
    ]
    .map(String::from)
    .to_vec();
    if full_access {
        arguments.push("--dangerously-skip-permissions".into());
    } else {
        arguments.extend(["--mode".into(), "accept-edits".into()]);
    }
    // An empty print prompt: every turn comes from the input.
    arguments.push("-p=".into());
    arguments
}

/// The stream-json input line of one user turn.
pub fn user_turn(text: &str) -> String {
    serde_json::json!({"event": "user", "message": {"content": text}}).to_string()
}

/// The conversation agy's output names first: its `init` event's, else any
/// event's. Lines that do not parse (a partial last line) name none.
pub fn conversation_id(head: &[u8]) -> Option<String> {
    events(head).find_map(|event| {
        let kind = event["event"].as_str()?;
        [&event["conversation_id"], &event[kind]["conversation_id"]]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|id| is_uuid(id))
            .map(str::to_lowercase)
    })
}

/// Whether agy's output shows it took a message of conversation `sid`: its
/// user input step, an answer, or a turn's result.
pub fn task_taken(head: &[u8], sid: &str) -> bool {
    events(head).any(|event| match event["event"].as_str() {
        Some("step_update") => {
            let step = &event["step_update"];
            step["conversation_id"].as_str() == Some(sid)
                && matches!(
                    step["step_type"].as_str(),
                    Some("user_input" | "agent_response")
                )
        }
        Some("result") => event["result"]["conversation_id"].as_str() == Some(sid),
        _ => false,
    })
}

/// What agy's output at `path` last says (`log_state`), read back from its
/// end, `tail` bytes first and further, up to `max`, until a whole event is
/// in view: a long answer's `result` line still counts as one.
pub fn last_state(path: &Path, tail: u64, max: u64) -> Option<WorkState> {
    let mut window = tail.max(1);
    loop {
        let bytes = read_tail(path, window)?;
        let whole = (bytes.len() as u64) < window;
        // Unless the read starts the file, its first line may be cut.
        let from = if whole {
            0
        } else {
            bytes
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(bytes.len(), |at| at + 1)
        };
        if let Some(state) = log_state(&bytes[from..]) {
            return Some(state);
        }
        if whole || window >= max {
            return None;
        }
        window = window.saturating_mul(4).min(max);
    }
}

/// What the tail of agy's output says: idle after a turn's `result`, a
/// turn running after any other event. `None` when no event is readable.
pub fn log_state(tail: &[u8]) -> Option<WorkState> {
    let event = events(tail).last()?;
    Some(match event["event"].as_str() {
        Some("result") => WorkState::Idle,
        _ => WorkState::Working,
    })
}

fn events(bytes: &[u8]) -> impl Iterator<Item = Value> + '_ {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|event| event["event"].is_string())
}

/// Why agy's output named no conversation in time.
pub(super) fn not_ready(ended: bool, timeout: Duration, log: &Path) -> String {
    let what = if ended {
        "ended before it took its first message".to_owned()
    } else {
        format!(
            "was still running but named no conversation within {} s",
            timeout.as_secs()
        )
    };
    let written = std::fs::metadata(log).map_or_else(
        |_| "no output".to_owned(),
        |log| format!("{} bytes of output", log.len()),
    );
    format!("agy {what} ({written}); see {}", log.display())
}

/// Per spawn's output log, the turn written and not yet seen: where its
/// output was and when.
pub(super) fn submitted() -> std::sync::MutexGuard<'static, HashMap<PathBuf, (u64, Instant)>> {
    static SUBMITTED: OnceLock<Mutex<HashMap<PathBuf, (u64, Instant)>>> = OnceLock::new();
    SUBMITTED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Whether the spawn writing `log` has part of a line in its input that a
/// write could not finish (`SendError::Partial`). Kept beside the log, so a
/// restarted core that recovers the spawn knows it too, and never cleared:
/// nothing can finish that line, and any later line would join it. Its
/// messages go through agy's hooks instead, as while a turn runs.
pub(super) fn unfinished(log: &Path) -> bool {
    marked_unfinished().contains(log) || log.with_extension("unfinished").exists()
}

/// Marks `log`'s spawn in this core too, so the mark holds even when its
/// file cannot be saved.
pub(super) fn mark_unfinished(log: &Path) {
    marked_unfinished().insert(log.to_path_buf());
    let _ = std::fs::write(log.with_extension("unfinished"), b"");
}

fn marked_unfinished() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    static MARKED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    MARKED
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Whether a turn written to `name`'s input has not shown up in its output
/// yet: until agy writes an event after it, the chat is not idle.
pub(super) fn starting(logs: &Path, name: &str) -> bool {
    let log = channel::log_path(logs, name);
    let Some(marker) = submitted().get(&log).copied() else {
        return false;
    };
    let (at, when) = marker;
    let started = length(&log) > at
        && read_from(&log, at).is_some_and(|output| events(&output).next().is_some());
    if started || when.elapsed() >= START_WAIT {
        // Only this turn's marker is cleared: a turn written since is
        // still starting.
        let mut markers = submitted();
        if markers.get(&log) == Some(&marker) {
            markers.remove(&log);
            return false;
        }
        return markers.contains_key(&log);
    }
    true
}

pub(super) fn length(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

/// What `path` holds from `offset` on.
fn read_from(path: &Path, offset: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut rest = Vec::new();
    file.read_to_end(&mut rest).ok()?;
    Some(rest)
}

/// Up to `bytes` from the start of `path`.
pub(super) fn read_head(path: &Path, bytes: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(bytes)
        .read_to_end(&mut head)
        .ok()?;
    Some(head)
}

/// An id safe in a file name: letters, digits and dashes.
pub(super) fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// The system folders' `agy` on Linux, after the user's `~/.local/bin`.
const SYSTEM_AGY: [&str; 2] = ["/usr/local/bin/agy", "/usr/bin/agy"];

/// `agy` on this computer, only where Antigravity's caller proof
/// (`antigravity::proof`) trusts it, so a spawned `agy` can always be told
/// apart as the registered conversation and reply:
/// - macOS: its installer's `~/.local/bin/agy`, else the first on `PATH`
///   (Google's signature is the proof, wherever the file is);
/// - Linux: `~/.local/bin/agy`, `/usr/local/bin/agy` or `/usr/bin/agy`
///   (the folders are the proof; a `--dir` install elsewhere is not offered);
/// - Windows: `%LOCALAPPDATA%\agy\bin\agy.exe` only.
pub fn find_executable(env: &BTreeMap<String, String>, home: &Path) -> Option<PathBuf> {
    find_executable_in(env, home, &SYSTEM_AGY.map(Path::new))
}

/// [`find_executable`], with Linux's system `agy` files given.
pub(super) fn find_executable_in(
    env: &BTreeMap<String, String>,
    home: &Path,
    system: &[&Path],
) -> Option<PathBuf> {
    use crate::platform::exe::runnable;
    if cfg!(windows) {
        let local = env.get("LOCALAPPDATA").filter(|value| !value.is_empty())?;
        // Exactly the installer's `agy.exe`: `runnable` would also take an
        // `agy.com` or script beside it, which the caller proof never trusts.
        let exe = Path::new(local).join("agy").join("bin").join("agy.exe");
        return exe.is_file().then_some(exe);
    }
    let installed = home.join(".local").join("bin").join("agy");
    if cfg!(target_os = "macos") {
        return runnable(&installed)
            .filter(|path| owned_safely(path))
            .or_else(|| {
                let path = env.get("PATH")?;
                crate::platform::exe::find_on(std::ffi::OsStr::new(path), "agy")
                    .filter(|path| owned_safely(path))
            });
    }
    std::iter::once(installed.as_path())
        .chain(system.iter().copied())
        .filter(|path| runs_as_itself(path) && owned_safely(path))
        .find_map(runnable)
}

/// Whether `path` is a file only root or this user can change, as the
/// caller proof requires on Linux: the core runs it as this user before
/// any proof is asked, so an `agy` another user could replace is never
/// offered.
#[cfg(unix)]
pub(super) fn owned_safely(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let uid = crate::relay::peer::current_uid();
    std::fs::metadata(path).is_ok_and(|meta| {
        meta.is_file() && (meta.uid() == 0 || meta.uid() == uid) && meta.mode() & 0o022 == 0
    })
}

/// Windows offers only the installer's folder, under this user's
/// `%LOCALAPPDATA%`, and its signature is the proof.
#[cfg(not(unix))]
pub(super) fn owned_safely(_path: &Path) -> bool {
    true
}

/// Whether `path` is not itself a symlink: Linux names a running program
/// by its resolved file, and the caller proof trusts the approved folders'
/// `agy`, never a file a link there points to elsewhere. The folder may
/// still be a link (the proof resolves it).
fn runs_as_itself(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.file_type().is_symlink())
}
