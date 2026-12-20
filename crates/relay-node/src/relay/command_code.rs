//! Command Code (`command-code`) sessions on this computer and the route
//! into them.
//!
//! Command Code keeps no lock or pid file for a running session, but it
//! names its own process `command-code` (`process.title`) and runs its
//! lifecycle hooks as that process's descendants, with the session's id in
//! the hook payload. Agent Relay's hook (`command-code-hook`, installed in
//! `~/.commandcode/settings.json` by [`CommandCodeSettings`]) uses both:
//!
//! - **Registration**: at each hook boundary the hook walks up from itself
//!   to the nearest `command-code` process of this user's and records which
//!   session that process holds, by its pid and kernel start time, in
//!   `~/.commandcode/relay/sessions/<pid>.json`. A process that resumes or
//!   starts another session overwrites its record, so a process names one
//!   session at a time.
//! - **Discovery** lists the records whose process is still that same
//!   `command-code` process; a record for a pid that ended, or was reused by
//!   another process, names nothing.
//! - **Caller identification** ends at the first `command-code` ancestor
//!   and names the session its record holds, so a tool Command Code runs
//!   never lends an outer session's identity.
//! - **Delivery** stages the message in the session's inbox
//!   (`~/.commandcode/relay/inbox.d`), the queue Devin's hooks use too
//!   (`devin::stage_in_inbox`). The hook drains it into the conversation as
//!   `additionalContext` after the session's next tool call, or as a `block`
//!   decision when its turn ends.
use crate::relay::existing_session::platform;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::sessions::{CallerMiss, DiscoveredSession};
use crate::relay::store::{is_uuid, SessionKind, Target};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The product name.
pub const LABEL: &str = "Command Code";

/// The title Command Code gives its own process.
const PROCESS_TITLE: &str = "command-code";

/// The store key and `settings.get`/`settings.set` name.
pub const SETTING: &str = "command_code_direct_delivery";

/// The probe subcommand Command Code's lifecycle hooks call.
pub const HOOK_SUBCOMMAND: &str = "command-code-hook";

/// The lifecycle events Agent Relay's hook runs at. `SessionStart` records
/// the session as soon as it starts or resumes, `PostToolUse` delivers
/// mid-turn and `Stop` at the turn's end. Command Code skips a hook with a
/// matcher at an event that has no tool, so none is given: every boundary
/// of these events runs it.
pub const HOOK_EVENTS: [&str; 3] = ["SessionStart", "PostToolUse", "Stop"];

/// How long Command Code waits for the hook, in seconds.
const HOOK_TIMEOUT_SECS: u64 = 10;

/// A session record larger than this is not one of ours.
const MAX_RECORD: u64 = 16 * 1024;

/// Records past this count are not read: one per running Command Code.
const MAX_RECORDS: usize = 1024;

/// How far the hook walks up from itself to its `command-code` process.
const MAX_ANCESTRY: usize = 32;

/// Where Command Code keeps its user configuration and Agent Relay's
/// state for it: `~/.commandcode`. Command Code has no variable that moves
/// it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandCodeConfig {
    pub home: PathBuf,
}

impl CommandCodeConfig {
    /// `home` is the user's home directory.
    pub fn from_home(home: &Path) -> Self {
        Self {
            home: home.join(".commandcode"),
        }
    }

    pub fn from_local(config: &crate::relay::local::LocalConfig) -> Self {
        Self::from_home(&config.devin.home)
    }

    /// Command Code's settings, whose `hooks` object runs a command at each
    /// lifecycle boundary.
    pub fn settings_file(&self) -> PathBuf {
        self.home.join("settings.json")
    }

    /// The queue the hook drains into the conversation.
    pub fn inbox(&self) -> PathBuf {
        self.home.join("relay").join("inbox.d")
    }

    /// One record per running `command-code` process, by pid.
    pub fn sessions(&self) -> PathBuf {
        self.home.join("relay").join("sessions")
    }
}

/// A Command Code session id: a lowercase hyphenated UUID, which is also
/// what the shared inbox accepts.
pub fn is_session_id(id: &str) -> bool {
    is_uuid(id) && !id.bytes().any(|byte| byte.is_ascii_uppercase())
}

/// Whether `pid` is a Command Code process: it names itself `command-code`.
pub fn is_command_code_process(table: &dyn ProcessTable, pid: i32) -> bool {
    table
        .arguments(pid)
        .first()
        .is_some_and(|title| title.trim() == PROCESS_TITLE)
}

/// Which session a `command-code` process holds, as its hook recorded it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub session_id: String,
    pub pid: i32,
    /// The process's kernel start time (`ProcessInfo::start`), so a reused
    /// pid never inherits the record.
    pub start: u64,
    /// The session's working directory, as Command Code gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
}

/// Whether `record` still describes a live `command-code` process of
/// `uid`'s: the same pid, started at the same moment.
fn verified(record: &Record, table: &dyn ProcessTable, uid: u32) -> bool {
    is_session_id(&record.session_id)
        && record.pid > 1
        && !table.zombie(record.pid)
        && table
            .process(record.pid)
            .is_some_and(|process| process.uid == uid && process.start == record.start)
        && is_command_code_process(table, record.pid)
}

/// Reads one record file: a private regular file of this user's, no larger
/// than a record can be.
fn read_record(path: &Path) -> Option<Record> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file()
        || metadata.len() > MAX_RECORD
        || !crate::platform::fs::owned_by_current_user(&metadata)
    {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn record_path(config: &CommandCodeConfig, pid: i32) -> PathBuf {
    config.sessions().join(format!("{pid}.json"))
}

/// The record of the process `pid`, when it is still that process.
fn record_of(
    config: &CommandCodeConfig,
    table: &dyn ProcessTable,
    uid: u32,
    pid: i32,
) -> Option<Record> {
    read_record(&record_path(config, pid))
        .filter(|record| record.pid == pid && verified(record, table, uid))
}

/// Every live session's record, one per session: where two processes name
/// the same session (a resume in a second terminal), the lower pid's.
pub fn records(config: &CommandCodeConfig, table: &dyn ProcessTable, uid: u32) -> Vec<Record> {
    if !platform::SUPPORTED {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(config.sessions()) else {
        return Vec::new();
    };
    let mut found: Vec<Record> = entries
        .flatten()
        .take(MAX_RECORDS)
        .filter_map(|entry| {
            let pid: i32 = entry
                .file_name()
                .to_str()?
                .strip_suffix(".json")?
                .parse()
                .ok()?;
            record_of(config, table, uid, pid)
        })
        .collect();
    found.sort_by_key(|record| record.pid);
    let mut seen = std::collections::HashSet::new();
    found.retain(|record| seen.insert(record.session_id.clone()));
    found
}

/// The live session `session_id`'s record.
pub fn session(
    config: &CommandCodeConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
) -> Option<Record> {
    records(config, table, uid)
        .into_iter()
        .find(|record| record.session_id == session_id)
}

/// The Command Code sessions running now.
pub fn discover(
    config: &CommandCodeConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<DiscoveredSession> {
    records(config, table, uid)
        .into_iter()
        .map(|record| DiscoveredSession {
            target: Target::new(SessionKind::CommandCode, record.session_id),
            title: LABEL.into(),
            directory: record.directory.map(|path| path.display().to_string()),
            updated_at_ms: None,
            host: None,
            live: true,
            holder: None,
        })
        .collect()
}

/// The caller at `current`, a process of this user's the walk up from a
/// caller reached: when it is a `command-code` process, the session it
/// holds, or nobody, so a Command Code tool never names an outer session.
/// `None` when `current` is not Command Code and the walk goes on.
pub fn caller(
    config: &CommandCodeConfig,
    table: &dyn ProcessTable,
    uid: u32,
    current: i32,
    process: ProcessInfo,
) -> Option<Result<Target, CallerMiss>> {
    if process.uid != uid || !is_command_code_process(table, current) {
        return None;
    }
    let record = record_of(config, table, uid, current);
    // Still the same process after its record was read.
    let same = table.process(current) == Some(process);
    Some(
        record
            .filter(|record| same && record.start == process.start)
            .map(|record| Target::new(SessionKind::CommandCode, record.session_id))
            .ok_or(CallerMiss::Unattributed),
    )
}

/// Records, from a hook running under it, that the hook's `command-code`
/// process holds the session `payload` names. Best-effort: a hook not under
/// Command Code, or a record that cannot be written, records nothing.
/// Records of processes that ended are taken out on the way.
pub fn register(config: &CommandCodeConfig, table: &dyn ProcessTable, payload: &serde_json::Value) {
    if !platform::SUPPORTED || !config.home.is_dir() {
        return;
    }
    let Some(session_id) = payload["session_id"]
        .as_str()
        .filter(|id| is_session_id(id))
    else {
        return;
    };
    let Some(own) = table.process(std::process::id() as i32) else {
        return;
    };
    let mut current = own.parent;
    let mut holder = None;
    for _ in 0..MAX_ANCESTRY {
        if current <= 1 {
            break;
        }
        let Some(process) = table.process(current) else {
            break;
        };
        if process.uid == own.uid && is_command_code_process(table, current) {
            holder = Some(process);
            break;
        }
        current = process.parent;
    }
    let Some(holder) = holder else {
        return;
    };
    let directory = payload["cwd"]
        .as_str()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let record = Record {
        session_id: session_id.into(),
        pid: holder.pid,
        start: holder.start,
        directory,
    };
    let path = record_path(config, holder.pid);
    if read_record(&path).as_ref() != Some(&record) {
        if let Ok(bytes) = serde_json::to_vec(&record) {
            let _ = crate::platform::fs::write_private(&path, &bytes);
        }
    }
    prune(config, table, own.uid);
}

/// Takes out the records of processes that ended or were replaced.
fn prune(config: &CommandCodeConfig, table: &dyn ProcessTable, uid: u32) {
    let Ok(entries) = std::fs::read_dir(config.sessions()) else {
        return;
    };
    for entry in entries.flatten().take(MAX_RECORDS) {
        let path = entry.path();
        let Some(pid) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|pid| pid.parse::<i32>().ok())
        else {
            continue;
        };
        let stale = match read_record(&path) {
            Some(record) => record.pid != pid || !verified(&record, table, uid),
            None => table.process_gone(pid),
        };
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The hook's answer to one lifecycle `payload`: pending inbox messages as
/// `additionalContext` while the session works, or a `block` decision when
/// its turn stops, with the inbox files to `devin::settle` once the answer
/// is written. `None` says nothing and consumes nothing.
pub fn hook_answer(
    config: &CommandCodeConfig,
    payload: &serde_json::Value,
) -> Option<(serde_json::Value, Vec<PathBuf>)> {
    let event = payload["hook_event_name"].as_str()?;
    if !HOOK_EVENTS.contains(&event) || !payload["session_id"].as_str().is_some_and(is_session_id) {
        return None;
    }
    crate::relay::devin::hook_answer_in(&config.inbox(), payload)
}

/// Queues `text` for the session in its inbox, which its next lifecycle
/// hook drains: `Accepted` once staged, `Delivered` once a hook already
/// showed the same delivery, `Waiting` while the session is not running.
pub fn send(
    config: &CommandCodeConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    if let Some(reason) = platform::unsupported(LABEL) {
        return InjectOutcome::Refused(reason);
    }
    if !is_session_id(session_id) || message_id.is_empty() {
        return InjectOutcome::Refused("invalid Command Code session id".into());
    }
    if text.trim().is_empty() {
        return InjectOutcome::Refused("invalid Command Code message size".into());
    }
    let not_running = || InjectOutcome::Waiting("that Command Code session is not running".into());
    match std::fs::metadata(&config.home) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return not_running(),
        Err(_) => return InjectOutcome::Retry("Could not inspect Command Code's folder.".into()),
        Ok(meta) if !meta.is_dir() => {
            return InjectOutcome::Retry("Command Code's folder is unavailable.".into())
        }
        Ok(_) => {}
    }
    crate::relay::devin::stage_in_inbox(
        &config.inbox(),
        LABEL,
        table,
        session_id,
        message_id,
        text,
        || {
            session(config, table, uid, session_id)
                .is_none()
                .then(not_running)
        },
    )
}

mod settings;
pub use settings::CommandCodeSettings;

#[cfg(test)]
mod tests;
