//! Live Antigravity session discovery and hook-authenticated state updates.
use super::{proof, AntigravityConfig, Host};
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::session_status::hook::{Hook, Phase};
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{is_uuid, SessionKind, Target};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::time::Duration;

#[derive(Serialize, Deserialize, Default)]
struct Record {
    #[serde(
        default,
        deserialize_with = "Hook::optional",
        skip_serializing_if = "Option::is_none"
    )]
    activity: Option<Hook>,
    pid: i32,
    start: u64,
    title: String,
    cwd: Option<String>,
}

#[derive(Default)]
struct Summary {
    title: Option<String>,
    directory: Option<String>,
    updated_at_ms: Option<i64>,
    is_subagent: bool,
}

fn has_last_modified_time_column(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT 1 FROM pragma_table_info('conversation_summaries') WHERE name = 'last_modified_time'",
        [],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn parse_summary_timestamp_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.len() > 10 && trimmed.as_bytes()[10] == b' ' {
        format!("{}T{}", &trimmed[..10], &trimmed[11..])
    } else {
        trimmed.to_owned()
    };
    chrono::DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

/// Whether `read_record` failed because the record could not be parsed as a
/// record (not JSON, or JSON of another shape), as opposed to the file not
/// being readable (which can also be `InvalidData`).
pub(super) fn malformed(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<serde_json::Error>())
}

fn read_record(config: &AntigravityConfig, sid: &str) -> io::Result<Option<Record>> {
    if !is_uuid(sid) {
        return Ok(None);
    }
    match std::fs::read(config.state().join(format!("{sid}.json"))) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_summaries(config: &AntigravityConfig, host: Host) -> Option<HashMap<String, Summary>> {
    let db = config.summaries_db_of(host);
    match std::fs::metadata(&db) {
        Ok(meta) if meta.is_file() => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Some(HashMap::new()),
        Ok(_) | Err(_) => return None,
    }
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(500));
    let query = if has_last_modified_time_column(&conn) {
        "SELECT conversation_id, title, workspace_uris, parent_conversation_id, COALESCE(CAST(last_modified_time AS TEXT), '') FROM conversation_summaries"
    } else {
        "SELECT conversation_id, title, workspace_uris, parent_conversation_id, '' FROM conversation_summaries"
    };
    let mut stmt = conn.prepare(query).ok()?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .ok()?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, title, workspace_uris, parent, last_modified_time) = row.ok()?;
        out.insert(
            id,
            Summary {
                title: non_blank(&title),
                directory: first_workspace_dir(&workspace_uris),
                updated_at_ms: parse_summary_timestamp_ms(&last_modified_time),
                is_subagent: !parent.trim().is_empty(),
            },
        );
    }
    Some(out)
}

/// Returns `None` if `conversation_summaries.db` exists on disk (or its
/// metadata cannot be inspected) and cannot be read (fail closed so subagents
/// are not exposed), `Some(None)` if the DB is absent or no row exists for
/// `sid`, or `Some(Some(summary))` if found.
fn read_summary(config: &AntigravityConfig, host: Host, sid: &str) -> Option<Option<Summary>> {
    let db = config.summaries_db_of(host);
    match std::fs::metadata(&db) {
        Ok(meta) if meta.is_file() => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Some(None),
        Ok(_) | Err(_) => return None,
    }
    let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(500));
    let query = if has_last_modified_time_column(&conn) {
        "SELECT title, workspace_uris, parent_conversation_id, COALESCE(CAST(last_modified_time AS TEXT), '') FROM conversation_summaries WHERE conversation_id = ?1"
    } else {
        "SELECT title, workspace_uris, parent_conversation_id, '' FROM conversation_summaries WHERE conversation_id = ?1"
    };
    let row: Option<(String, String, String, String)> = conn
        .query_row(query, [sid], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()
        .ok()?;
    Some(row.map(
        |(title, workspace_uris, parent, last_modified_time)| Summary {
            title: non_blank(&title),
            directory: first_workspace_dir(&workspace_uris),
            updated_at_ms: parse_summary_timestamp_ms(&last_modified_time),
            is_subagent: !parent.trim().is_empty(),
        },
    ))
}

/// Collect child subagent conversation IDs recorded under any of `host`'s
/// live parents' `<brain>/<sid>/.system_generated/subagents/*.json`
/// directories, in that host's brain folder. A subagent runs in its parent's
/// host, so the IDs classify only that host's conversations.
/// Returns `None` if an existing subagents directory or entry cannot be read,
/// so that host's discovery fails closed rather than exposing an
/// unclassified subagent.
fn subagent_ids<'a>(
    config: &AntigravityConfig,
    host: Host,
    parents: impl IntoIterator<Item = &'a str>,
) -> Option<HashSet<String>> {
    let mut children = HashSet::new();
    for sid in parents {
        if !is_uuid(sid) {
            continue;
        }
        let dir = config
            .brain_of(host)
            .join(sid)
            .join(".system_generated/subagents");
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for entry in entries {
            let entry = entry.ok()?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let meta = entry.metadata().ok()?;
            if meta.len() > 64 * 1024 {
                continue;
            }
            let bytes = std::fs::read(&path).ok()?;
            let val = serde_json::from_slice::<Value>(&bytes).ok()?;
            if let Some(child_id) = val["conversationId"].as_str().filter(|s| is_uuid(s)) {
                children.insert(child_id.to_owned());
            }
        }
    }
    Some(children)
}

fn fresh_record(config: &AntigravityConfig, sid: &str, runtime: ProcessInfo) -> Option<Record> {
    read_record(config, sid)
        .ok()
        .flatten()
        .filter(|rec| rec.pid == runtime.pid && rec.start == runtime.start)
}

fn non_blank(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn first_workspace_dir(workspace_uris: &str) -> Option<String> {
    let parsed: Vec<String> = serde_json::from_str(workspace_uris).ok()?;
    parsed.into_iter().find_map(|uri| decode_file_uri(&uri))
}

fn decode_file_uri(uri: &str) -> Option<String> {
    decode_file_uri_on(proof::PLATFORM, uri)
}

/// A `file://` workspace URI as a local path. On Windows a drive URI
/// (`file:///C:/work/repo`) becomes `C:\work\repo` and a host URI
/// (`file://server/share`) a UNC path (`\\server\share`).
pub(super) fn decode_file_uri_on(platform: proof::Platform, uri: &str) -> Option<String> {
    let path = uri.strip_prefix("file://")?;
    let mut bytes = Vec::with_capacity(path.len());
    let raw = path.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' && i + 2 < raw.len() {
            if let Ok(hex) = std::str::from_utf8(&raw[i + 1..i + 3]) {
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    bytes.push(byte);
                    i += 3;
                    continue;
                }
            }
        }
        bytes.push(raw[i]);
        i += 1;
    }
    let decoded = String::from_utf8(bytes).ok()?;
    if decoded.is_empty() {
        return None;
    }
    if platform != proof::Platform::Windows {
        return Some(decoded);
    }
    let local = decoded.strip_prefix("localhost").unwrap_or(&decoded);
    let drive = local.as_bytes();
    let windows = if drive.len() >= 3
        && drive[0] == b'/'
        && drive[1].is_ascii_alphabetic()
        && drive[2] == b':'
    {
        local[1..].to_owned()
    } else if decoded.starts_with('/') || local.len() != decoded.len() {
        return None;
    } else {
        format!("//{decoded}")
    };
    Some(windows.replace('/', "\\"))
}

fn build_row(
    host: Host,
    sid: &str,
    summary: Option<&Summary>,
    record: Option<&Record>,
) -> DiscoveredSession {
    let title = summary
        .and_then(|s| s.title.clone())
        .or_else(|| record.and_then(|r| non_blank(&r.title)))
        .unwrap_or_else(|| "Antigravity session".into());
    let directory = record
        .and_then(|r| r.cwd.clone())
        .or_else(|| summary.and_then(|s| s.directory.clone()));
    DiscoveredSession {
        target: Target::new(SessionKind::Antigravity, sid),
        title,
        directory,
        updated_at_ms: summary.and_then(|s| s.updated_at_ms),
        host: Some(host.label().into()),
        live: true,
        holder: None,
    }
}

/// Whether the conversation's database is still in the desktop app's
/// `<conversations>`: deleting a conversation removes it. `None` when that
/// cannot be told.
fn conversation_on_disk(config: &AntigravityConfig, sid: &str) -> Option<bool> {
    if !is_uuid(sid) {
        return Some(false);
    }
    match std::fs::metadata(
        config
            .conversations_of(Host::Desktop)
            .join(format!("{sid}.db")),
    ) {
        Ok(meta) => Some(meta.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// Conversation UUIDs that have a hook record in the state folder. A missing
/// folder (nothing recorded yet) has none; `None` when the folder or one of
/// its entries cannot be read, so discovery fails closed instead of dropping
/// a live conversation.
fn recorded_sids(config: &AntigravityConfig) -> Option<Vec<String>> {
    let entries = match std::fs::read_dir(config.state()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut sids = Vec::new();
    for entry in entries {
        let name = entry.ok()?.file_name();
        let Some(sid) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
            continue;
        };
        if is_uuid(sid) {
            sids.push(sid.to_owned());
        }
    }
    sids.sort();
    Some(sids)
}

/// Every live Antigravity conversation of `uid`, the trusted runtime it
/// lives in and that runtime's host, subagents not yet removed.
///
/// A conversation is live while a running runtime holds it (`proof::held`).
///
/// The desktop app's `language_server` holds `<conversations>/<uuid>.db`
/// open only while a turn runs. From 2.38 it also holds the conversation's
/// presence lock while it is open, which `proof::held` counts; for earlier
/// versions, which keep no lock, a desktop conversation is also live while
/// its hook record names a desktop runtime that is still running (same pid
/// and start time) and its database is still on disk. That keeps an open
/// conversation live between turns. It ends when Antigravity quits (the
/// runtime is gone, or a new one has another start time) or the conversation
/// is deleted.
///
/// The CLI needs no record: it holds a conversation's presence lock for as
/// long as the conversation is open in it, turn or no turn, so a CLI
/// conversation is live exactly while its `agy` holds it and goes offline
/// when `agy` exits or leaves it.
///
/// A conversation is withheld when its UUID does not resolve to the host
/// that holds it (`AntigravityConfig::host_of_conversation`): one whose
/// database is in both hosts' folders, or whose folders cannot be read,
/// could not have its transcript read for receipts and final answers. A
/// withheld conversation is not offered, but it is still a parent whose
/// subagent sidecars classify its children (`Live::parents`), so a child
/// named only there is not offered as a chat of its own.
///
/// `None` when the hook records or a conversation database cannot be read,
/// so callers fail closed and keep what they had.
fn live_entries(config: &AntigravityConfig, table: &dyn ProcessTable, uid: u32) -> Option<Live> {
    scan_entries(config, table, uid, &mut HashSet::new())
}

fn scan_entries(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    ambiguous: &mut HashSet<String>,
) -> Option<Live> {
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    let mut withheld = Vec::new();
    let mut desktops = Vec::new();
    for pid in table.all_pids() {
        let Some((runtime, host)) = proof::host(table, pid, uid) else {
            continue;
        };
        if host == Host::Desktop {
            desktops.push(runtime);
        }
        for sid in proof::held_by(config, table, runtime, host, uid) {
            if config.host_of_conversation(&sid) != Some(host) {
                withheld.push((host, sid));
                continue;
            }
            if seen.insert(sid.clone()) {
                entries.push((runtime, host, sid));
            } else {
                ambiguous.insert(sid);
            }
        }
    }
    if desktops.is_empty() {
        return Some(Live { entries, withheld });
    }
    for sid in recorded_sids(config)? {
        if seen.contains(&sid) || !conversation_on_disk(config, &sid)? {
            continue;
        }
        let record = match read_record(config, &sid) {
            Ok(Some(record)) => record,
            // Removed since the folder was listed, or not a record at all.
            Ok(None) => continue,
            Err(error) if malformed(&error) => continue,
            // An unreadable record fails closed, like an unreadable folder.
            Err(_) => return None,
        };
        let Some(runtime) = desktops
            .iter()
            .find(|rt| rt.pid == record.pid && rt.start == record.start)
        else {
            continue;
        };
        if config.host_of_conversation(&sid) != Some(Host::Desktop) {
            withheld.push((Host::Desktop, sid));
            continue;
        }
        seen.insert(sid.clone());
        entries.push((*runtime, Host::Desktop, sid));
    }
    Some(Live { entries, withheld })
}

/// What `live_entries` found: the conversations that can be offered, and
/// the live ones withheld from that.
struct Live {
    entries: Vec<(ProcessInfo, Host, String)>,
    withheld: Vec<(Host, String)>,
}

impl Live {
    /// Every live conversation of `host`, withheld ones included: the
    /// parents whose subagent sidecars classify that host's children.
    fn parents(&self, host: Host) -> impl Iterator<Item = &str> {
        let offered = self.entries.iter().map(|(_, h, sid)| (*h, sid));
        let withheld = self.withheld.iter().map(|(h, sid)| (*h, sid));
        offered
            .chain(withheld)
            .filter(move |(h, _)| *h == host)
            .map(|(_, sid)| sid.as_str())
    }
}

/// Discover every live non-subagent Antigravity conversation of `uid` (see
/// `live_entries`).
///
/// Each host is classified on its own, and only a host with a live chat has
/// its summaries read. When a host's summaries database or a subagent
/// sidecar of one of its chats cannot be read, that host's chats are left
/// out (fail closed, so no unclassified subagent shows) while the other
/// host's chats are still returned. When no host with a live chat can be
/// classified, the whole pass is `None`, so the caller keeps what it had
/// rather than dropping every chat over a read that may only be locked.
pub fn discover(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Option<Vec<DiscoveredSession>> {
    if !proof::SUPPORTED {
        return Some(Vec::new());
    }
    classified(
        config,
        live_entries(config, table, uid)?,
        |runtime, host, sid, summary| {
            let record = fresh_record(config, sid, runtime);
            build_row(host, sid, summary, record.as_ref())
        },
    )
}

/// Same host/subagent exclusions as discovery, preserving the exact owner.
/// Discovery deduplicates rows, but conflicting owners cannot carry status.
pub(crate) fn owners(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Option<HashMap<String, (ProcessInfo, Host)>> {
    if !proof::SUPPORTED {
        return None;
    }
    let mut conflicts = HashSet::new();
    let live = scan_entries(config, table, uid, &mut conflicts)?;
    Some(
        classified(config, live, |p, host, sid, _| (sid.to_owned(), (p, host)))?
            .into_iter()
            .filter(|(sid, _)| !conflicts.contains(sid))
            .collect(),
    )
}

fn classified<T>(
    config: &AntigravityConfig,
    live: Live,
    mut project: impl FnMut(ProcessInfo, Host, &str, Option<&Summary>) -> T,
) -> Option<Vec<T>> {
    let mut classified = HashMap::new();
    let mut failed = false;
    for host in [Host::Desktop, Host::Cli] {
        if !live.entries.iter().any(|(_, h, _)| *h == host) {
            continue;
        }
        match read_summaries(config, host).zip(subagent_ids(config, host, live.parents(host))) {
            Some(classes) => {
                classified.insert(host, classes);
            }
            None => failed = true,
        }
    }
    if failed && classified.is_empty() {
        return None;
    }
    let mut sessions = Vec::new();
    for (runtime, host, sid) in live.entries {
        let Some((summaries, children)) = classified.get(&host) else {
            continue;
        };
        if children.contains(&sid) {
            continue;
        }
        let summary = summaries.get(&sid);
        if summary.is_some_and(|s| s.is_subagent) {
            continue;
        }
        sessions.push(project(runtime, host, &sid, summary));
    }
    Some(sessions)
}

/// Look up one live non-subagent Antigravity conversation by UUID (see
/// `live_entries`).
pub fn session(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    sid: &str,
) -> Option<DiscoveredSession> {
    if !proof::SUPPORTED || !is_uuid(sid) {
        return None;
    }
    let live = live_entries(config, table, uid)?;
    let (runtime, host) = live
        .entries
        .iter()
        .find(|(_, _, id)| id == sid)
        .map(|(runtime, host, _)| (*runtime, *host))?;
    if subagent_ids(config, host, live.parents(host))?.contains(sid) {
        return None;
    }
    let summary = read_summary(config, host, sid)?;
    if summary.as_ref().is_some_and(|s| s.is_subagent) {
        return None;
    }
    let record = fresh_record(config, sid, runtime);
    Some(build_row(host, sid, summary.as_ref(), record.as_ref()))
}

fn record_lock(config: &AntigravityConfig, sid: &str) -> io::Result<std::fs::File> {
    crate::platform::fs::lock_exclusive_bounded(
        &config.state().join(format!("{sid}.lock")),
        super::LOCK_TIMEOUT,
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
    if !matches!(
        event,
        "start" | "pre" | "post" | "stop" | "question" | "call"
    ) || !config.enabled()
    {
        return None;
    }
    let hook = table.process(pid).filter(|p| p.uid == uid)?;
    if !super::settings::caller_is_hook(config, table, pid, event) {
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
    if !held.iter().any(|id| id == sid) {
        return None;
    }
    if held.len() > 1 {
        let helper = config.helper();
        if held.iter().any(|other| {
            other != sid
                && super::caller::inflight_hook_invocation(config, host, other, &helper, event)
        }) {
            return None;
        }
    }
    if table.process(pid) != Some(hook) || table.process(runtime.pid) != Some(runtime) {
        return None;
    }
    if event == super::call::CALL_FLAG {
        return still_current().then(|| {
            super::call::issue(proof::PLATFORM, config, table, runtime, host, sid, payload)
        });
    }
    let phase = match event {
        "pre" | "post" => Phase::InProgress,
        "stop" if payload["terminationReason"] == "NO_TOOL_CALL" => Phase::Idle,
        _ => Phase::Unknown,
    };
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
    let still_waiting = || {
        still_current()
            && table.process(pid) == Some(hook)
            && !table.zombie(pid)
            && table.process(runtime.pid) == Some(runtime)
            && !table.zombie(runtime.pid)
            && claim_deadline_ms.is_none_or(|deadline| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .is_ok_and(|now| now.as_millis() <= u128::from(deadline))
            })
    };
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
    let idle = || {
        if event == "stop" && !waits {
            json!({"relayWait": false})
        } else {
            json!({})
        }
    };
    let bindings: Vec<&str> = registration.into_iter().chain(connect).collect();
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
    if event == "stop" {
        let Some(reason) = answer["reason"].as_str().filter(|s| !s.is_empty()) else {
            return Some(json!({}));
        };
        return Some(json!({
            "decision": "continue",
            "reason": reason,
        }));
    }
    let Some(text) = answer["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .filter(|s| !s.is_empty())
    else {
        return Some(json!({}));
    };
    if event == "post" {
        Some(json!({
            "injectSteps": [{"systemMessage": {"systemMessage": text}}],
            "terminationBehavior": "force_continue",
        }))
    } else {
        Some(json!({
            "injectSteps": [{"systemMessage": {"systemMessage": text}}],
        }))
    }
}
