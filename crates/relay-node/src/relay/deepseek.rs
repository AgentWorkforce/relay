//! DeepSeek Harness (`dsh`) sessions on this computer and the route into
//! them.
//!
//! DeepSeek Harness has no lifecycle hooks, but it loads plugins its user
//! patch (`$DSH_HOME/cordis.patch.yml`) mounts. Agent Relay's plugin
//! (`deepseek/plugin.mjs`, installed by [`DeepSeekSettings`]) runs inside the
//! harness's process and calls this build's `deepseek-hook` as its direct
//! child:
//!
//! - **Registration**: when a top-level session's agent is created
//!   (`SessionStart`), the hook records which session its parent process
//!   holds, by that process's pid and kernel start time, in
//!   `$DSH_HOME/relay/sessions/<session>.json`. One process can run several
//!   sessions (the web and desktop hosts do), so records are kept per
//!   session. `SessionEnd`, when the agent goes away or the plugin unloads,
//!   takes the record out.
//! - **Discovery** lists the records whose process is still that same
//!   process; a record for a pid that ended, or was reused, names nothing.
//! - **Caller identification** ends at the first process that holds a
//!   record, or that is DeepSeek Harness, and names its session when it holds
//!   exactly one; a process running several names nobody, so a tool never
//!   speaks for the wrong session.
//! - **Delivery** stages the message in the session's inbox
//!   (`$DSH_HOME/relay/inbox.d`), the queue Devin's hooks use too
//!   (`devin::stage_in_inbox`). The plugin watches it; for a message of its
//!   session's it runs the hook (`Deliver`), which claims it, and the plugin
//!   steers the text into the agent: an idle session starts a turn with it,
//!   a working one reads it at its next step.
use crate::relay::existing_session::platform;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::sessions::{CallerMiss, DiscoveredSession};
use crate::relay::store::{SessionKind, Target};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The product name.
pub const LABEL: &str = "DeepSeek Harness";

/// The store key and `settings.get`/`settings.set` name.
pub const SETTING: &str = "deepseek_direct_delivery";

/// The probe subcommand Agent Relay's DeepSeek Harness plugin calls.
pub const HOOK_SUBCOMMAND: &str = "deepseek-hook";

/// The plugin's events: the session started (or resumed), a message for it
/// may be waiting, and it ended.
pub const SESSION_START: &str = "SessionStart";
pub const DELIVER: &str = "Deliver";
pub const SESSION_END: &str = "SessionEnd";

/// A session record larger than this is not one of ours.
const MAX_RECORD: u64 = 16 * 1024;

/// Records past this count are not read.
const MAX_RECORDS: usize = 1024;

/// The name of DeepSeek Harness's launcher.
const DSH_BIN: &str = "dsh";

/// Where DeepSeek Harness keeps its user patch and Agent Relay's state for
/// it: `$DSH_HOME`, or `~/.dsh`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeepSeekConfig {
    pub home: PathBuf,
}

impl DeepSeekConfig {
    /// `home` is the user's home directory; `dsh_home` the `DSH_HOME` the
    /// harness runs with, which it honours only when absolute and not blank.
    pub fn resolve(home: &Path, dsh_home: Option<&std::ffi::OsStr>) -> Self {
        let configured = dsh_home
            .and_then(|value| value.to_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        Self {
            home: configured.unwrap_or_else(|| home.join(".dsh")),
        }
    }

    /// The folder DeepSeek Harness uses for `home`, ignoring `DSH_HOME`.
    pub fn from_home(home: &Path) -> Self {
        Self::resolve(home, None)
    }

    /// The folder for this process's environment.
    pub fn from_local(config: &crate::relay::local::LocalConfig) -> Self {
        Self::resolve(&config.devin.home, std::env::var_os("DSH_HOME").as_deref())
    }

    /// The user patch layer DeepSeek Harness applies to every profile.
    pub fn patch_file(&self) -> PathBuf {
        self.home.join("cordis.patch.yml")
    }

    /// Agent Relay's plugin, as the patch mounts it.
    pub fn plugin_file(&self) -> PathBuf {
        self.home.join("relay").join("agent-relay-plugin.mjs")
    }

    /// The queue the plugin drains into the session.
    pub fn inbox(&self) -> PathBuf {
        self.home.join("relay").join("inbox.d")
    }

    /// One record per running session.
    pub fn sessions(&self) -> PathBuf {
        self.home.join("relay").join("sessions")
    }
}

/// A session id this route carries: what the shared inbox accepts
/// (lowercase letters, digits and hyphens). DeepSeek Harness names its
/// sessions `session-<uuid>`.
pub fn is_session_id(id: &str) -> bool {
    crate::relay::devin::is_session_id(id)
}

/// Whether `pid` is DeepSeek Harness's launcher: `dsh`, or Node running its
/// `dsh/lib/bin.js`.
pub fn is_dsh_process(table: &dyn ProcessTable, pid: i32) -> bool {
    table.arguments(pid).iter().take(3).any(|argument| {
        let path = Path::new(argument.trim());
        path.file_name().and_then(|name| name.to_str()) == Some(DSH_BIN)
            || path.ends_with("dsh/lib/bin.js")
    })
}

/// Which process holds a session, as the plugin's hook recorded it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub session_id: String,
    pub pid: i32,
    /// The process's kernel start time (`ProcessInfo::start`), so a reused
    /// pid never inherits the record.
    pub start: u64,
    /// The session's working directory, as its header gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<PathBuf>,
}

/// Whether `record` still describes a live process of `uid`'s: the same
/// pid, started at the same moment.
fn verified(record: &Record, table: &dyn ProcessTable, uid: u32) -> bool {
    is_session_id(&record.session_id)
        && record.pid > 1
        && !table.zombie(record.pid)
        && table
            .process(record.pid)
            .is_some_and(|process| process.uid == uid && process.start == record.start)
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

fn record_path(config: &DeepSeekConfig, session_id: &str) -> PathBuf {
    config.sessions().join(format!("{session_id}.json"))
}

/// Every record file's session, with the record it holds.
fn record_files(config: &DeepSeekConfig) -> Vec<(PathBuf, String, Option<Record>)> {
    let Ok(entries) = std::fs::read_dir(config.sessions()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .take(MAX_RECORDS)
        .filter_map(|entry| {
            let path = entry.path();
            let session = path
                .file_name()?
                .to_str()?
                .strip_suffix(".json")
                .filter(|id| is_session_id(id))?
                .to_string();
            let record = read_record(&path);
            Some((path, session, record))
        })
        .collect()
}

/// Every live session's record, by session id.
pub fn records(config: &DeepSeekConfig, table: &dyn ProcessTable, uid: u32) -> Vec<Record> {
    if !platform::SUPPORTED {
        return Vec::new();
    }
    let mut found: Vec<Record> = record_files(config)
        .into_iter()
        .filter_map(|(_, session, record)| {
            record.filter(|record| record.session_id == session && verified(record, table, uid))
        })
        .collect();
    found.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    found
}

/// The live session `session_id`'s record.
pub fn session(
    config: &DeepSeekConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
) -> Option<Record> {
    if !platform::SUPPORTED || !is_session_id(session_id) {
        return None;
    }
    read_record(&record_path(config, session_id))
        .filter(|record| record.session_id == session_id && verified(record, table, uid))
}

/// The DeepSeek Harness sessions running now.
pub fn discover(
    config: &DeepSeekConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<DiscoveredSession> {
    records(config, table, uid)
        .into_iter()
        .map(|record| DiscoveredSession {
            target: Target::new(SessionKind::DeepSeek, record.session_id),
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
/// caller reached: when it holds DeepSeek Harness sessions, the one it
/// holds, or nobody when it holds several; when it is DeepSeek Harness with
/// none on the relay, nobody. `None` when it is neither and the walk goes
/// on, so a DeepSeek Harness tool never names an outer session.
pub fn caller(
    config: &DeepSeekConfig,
    table: &dyn ProcessTable,
    uid: u32,
    current: i32,
    process: ProcessInfo,
) -> Option<Result<Target, CallerMiss>> {
    if process.uid != uid || !platform::SUPPORTED {
        return None;
    }
    let held: Vec<Record> = records(config, table, uid)
        .into_iter()
        .filter(|record| record.pid == current && record.start == process.start)
        .collect();
    if held.is_empty() && !is_dsh_process(table, current) {
        return None;
    }
    // Still the same process after its records were read.
    let same = table.process(current) == Some(process);
    Some(match held.as_slice() {
        [record] if same => Ok(Target::new(
            SessionKind::DeepSeek,
            record.session_id.clone(),
        )),
        _ => Err(CallerMiss::Unattributed),
    })
}

/// The process the plugin runs in: the hook's parent, which the plugin
/// names by pid in the payload. `None` when the two disagree, so a hook run
/// through a wrapper records nothing.
fn holder(table: &dyn ProcessTable, own: i32, payload: &serde_json::Value) -> Option<ProcessInfo> {
    let own = table.process(own)?;
    let parent = table.process(own.parent)?;
    let named = payload["pid"].as_i64()?;
    (parent.pid > 1 && i64::from(parent.pid) == named && parent.uid == own.uid).then_some(parent)
}

/// Records, from the plugin's hook, that the process above it holds the
/// session `payload` names (`SessionStart`), or that it no longer does
/// (`SessionEnd`). Best-effort: a hook not run by the plugin, or a record
/// that cannot be written, records nothing. Records of processes that ended
/// are taken out on the way.
pub fn register(config: &DeepSeekConfig, table: &dyn ProcessTable, payload: &serde_json::Value) {
    register_from(config, table, std::process::id() as i32, payload)
}

pub(crate) fn register_from(
    config: &DeepSeekConfig,
    table: &dyn ProcessTable,
    own: i32,
    payload: &serde_json::Value,
) {
    if !platform::SUPPORTED || !config.home.is_dir() {
        return;
    }
    let event = payload["hook_event_name"].as_str().unwrap_or("");
    if event != SESSION_START && event != SESSION_END {
        return;
    }
    let Some(session_id) = payload["session_id"]
        .as_str()
        .filter(|id| is_session_id(id))
    else {
        return;
    };
    let Some(holder) = holder(table, own, payload) else {
        return;
    };
    let path = record_path(config, session_id);
    let existing = read_record(&path);
    if event == SESSION_END {
        if existing.is_some_and(|record| record.pid == holder.pid && record.start == holder.start) {
            let _ = std::fs::remove_file(&path);
        }
        prune(config, table, holder.uid);
        return;
    }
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
    if existing.as_ref() != Some(&record) {
        if let Ok(bytes) = serde_json::to_vec(&record) {
            let _ = crate::platform::fs::write_private(&path, &bytes);
        }
    }
    prune(config, table, holder.uid);
}

/// Takes out the records of processes that ended or were replaced.
fn prune(config: &DeepSeekConfig, table: &dyn ProcessTable, uid: u32) {
    for (path, session, record) in record_files(config) {
        let stale = match record {
            Some(record) => record.session_id != session || !verified(&record, table, uid),
            None => true,
        };
        if stale {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The hook's answer to the plugin's `Deliver`: the session's pending inbox
/// messages as `{"text": …}`, with the inbox files to `devin::settle` once
/// the answer is written. `None` says nothing and consumes nothing.
pub fn hook_answer(
    config: &DeepSeekConfig,
    payload: &serde_json::Value,
) -> Option<(serde_json::Value, Vec<PathBuf>)> {
    if payload["hook_event_name"].as_str() != Some(DELIVER) {
        return None;
    }
    let session_id = payload["session_id"]
        .as_str()
        .filter(|id| is_session_id(id))?;
    // The shared inbox's mid-turn shape: the texts folded into one
    // injection, as `additionalContext`.
    let claim = serde_json::json!({
        "hook_event_name": "PostToolUse",
        "session_id": session_id,
    });
    let (output, consumed) = crate::relay::devin::hook_answer_in(&config.inbox(), &claim)?;
    let text = output["hookSpecificOutput"]["additionalContext"].as_str()?;
    Some((serde_json::json!({ "text": text }), consumed))
}

/// Queues `text` for the session in its inbox, which the plugin drains:
/// `Accepted` once staged, `Delivered` once the plugin already took the
/// same delivery, `Waiting` while the session is not running.
pub fn send(
    config: &DeepSeekConfig,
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
        return InjectOutcome::Refused("invalid DeepSeek Harness session id".into());
    }
    if text.trim().is_empty() {
        return InjectOutcome::Refused("invalid DeepSeek Harness message size".into());
    }
    let not_running =
        || InjectOutcome::Waiting("that DeepSeek Harness session is not running".into());
    match std::fs::metadata(&config.home) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return not_running(),
        Err(_) => {
            return InjectOutcome::Retry("Could not inspect DeepSeek Harness's folder.".into())
        }
        Ok(meta) if !meta.is_dir() => {
            return InjectOutcome::Retry("DeepSeek Harness's folder is unavailable.".into())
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
pub use settings::DeepSeekSettings;

#[cfg(test)]
mod tests;
