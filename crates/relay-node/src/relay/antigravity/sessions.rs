//! Live Antigravity session discovery and hook-authenticated state updates.
use super::{proof, AntigravityConfig, Host};
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::session_status::hook::Hook;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{is_uuid, SessionKind, Target};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io;

mod hook;
mod summaries;

pub use hook::hook_answer;
pub(crate) use hook::{activity, hook_with_advisory};
#[cfg(test)]
pub(super) use summaries::decode_file_uri_on;
use summaries::{non_blank, read_summaries, read_summary, subagent_ids, Summary};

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

fn fresh_record(config: &AntigravityConfig, sid: &str, runtime: ProcessInfo) -> Option<Record> {
    read_record(config, sid)
        .ok()
        .flatten()
        .filter(|rec| rec.pid == runtime.pid && rec.start == runtime.start)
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
    let desktops = collect_held_entries(
        config,
        table,
        uid,
        &mut seen,
        &mut entries,
        &mut withheld,
        ambiguous,
    );
    if !desktops.is_empty() {
        collect_recorded_desktop_entries(
            config,
            &desktops,
            &mut seen,
            &mut entries,
            &mut withheld,
        )?;
    }
    Some(Live { entries, withheld })
}

fn collect_held_entries(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    uid: u32,
    seen: &mut HashSet<String>,
    entries: &mut Vec<(ProcessInfo, Host, String)>,
    withheld: &mut Vec<(Host, String)>,
    ambiguous: &mut HashSet<String>,
) -> Vec<ProcessInfo> {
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
            } else if seen.insert(sid.clone()) {
                entries.push((runtime, host, sid));
            } else {
                ambiguous.insert(sid);
            }
        }
    }
    desktops
}

fn collect_recorded_desktop_entries(
    config: &AntigravityConfig,
    desktops: &[ProcessInfo],
    seen: &mut HashSet<String>,
    entries: &mut Vec<(ProcessInfo, Host, String)>,
    withheld: &mut Vec<(Host, String)>,
) -> Option<()> {
    for sid in recorded_sids(config)? {
        if seen.contains(&sid) || !conversation_on_disk(config, &sid)? {
            continue;
        }
        let Some(runtime) = desktop_runtime_for_record(config, &sid, desktops)? else {
            continue;
        };
        if config.host_of_conversation(&sid) != Some(Host::Desktop) {
            withheld.push((Host::Desktop, sid));
            continue;
        }
        seen.insert(sid.clone());
        entries.push((runtime, Host::Desktop, sid));
    }
    Some(())
}

fn desktop_runtime_for_record(
    config: &AntigravityConfig,
    sid: &str,
    desktops: &[ProcessInfo],
) -> Option<Option<ProcessInfo>> {
    let record = match read_record(config, sid) {
        Ok(Some(record)) => record,
        // Removed since the folder was listed, or not a record at all.
        Ok(None) => return Some(None),
        Err(error) if malformed(&error) => return Some(None),
        // An unreadable record fails closed, like an unreadable folder.
        Err(_) => return None,
    };
    Some(
        desktops
            .iter()
            .find(|rt| rt.pid == record.pid && rt.start == record.start)
            .copied(),
    )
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
