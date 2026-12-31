//! Open conversation databases and presence locks held by an Antigravity runtime.

use super::{host, same_path, AntigravityConfig, Host, PLATFORM};
use crate::relay::process::{file_birth_ns, ProcessInfo, ProcessTable};
use crate::relay::store::is_uuid;
use std::path::PathBuf;

/// Conversation UUIDs the runtime `pid` holds open, verified against the
/// current directory entry's inode birth time: its
/// `<conversations>/<uuid>.db` files in its host's data folder, and its
/// `presence/<uuid>.lock` files there. Both the CLI and the desktop app
/// (2.38 on) close a conversation's database after a while idle but hold its
/// presence lock until the conversation is closed or the runtime exits.
pub fn held(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> Vec<String> {
    host(table, pid, uid)
        .map(|(runtime, kind)| held_by(config, table, runtime, kind, uid))
        .unwrap_or_default()
}

/// The conversations `held` returns that can have started a tool command
/// the runtime `pid` runs now, for telling which chat a caller is. The CLI
/// runs a command only for a conversation it holds, and it counts either
/// file. The desktop app keeps every chat open in it under a presence lock,
/// idle ones included, so there only an open database counts, as a chat's is
/// for as long as it runs a turn: an idle chat beside it then never makes a
/// running chat's command ambiguous.
pub fn attributable(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    pid: i32,
    uid: u32,
) -> Vec<String> {
    host(table, pid, uid)
        .map(|(runtime, kind)| held_with(config, table, runtime, kind, uid, kind == Host::Cli))
        .unwrap_or_default()
}

/// The conversations `runtime`, identified as `kind`, holds, read from that
/// host's folders. Empty unless its pid is still that same runtime of that
/// same kind after its open files are read: the same pid and start time then
/// mean the same process throughout, so a pid reused since `runtime` was
/// identified cannot pair one host with another process's conversations.
///
/// The open files and that re-identification are read from the kernel, past
/// any `ProcessSnapshot`: a cached answer would repeat what was read before
/// the pid could have been reused, and so prove nothing about it.
pub fn held_by(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    runtime: ProcessInfo,
    kind: Host,
    uid: u32,
) -> Vec<String> {
    held_with(config, table, runtime, kind, uid, true)
}

/// `held_by`, counting presence locks only when `presence` is set.
fn held_with(
    config: &AntigravityConfig,
    table: &dyn ProcessTable,
    runtime: ProcessInfo,
    kind: Host,
    uid: u32,
    presence: bool,
) -> Vec<String> {
    let table = table.uncached().unwrap_or(table);
    let same = || host(table, runtime.pid, uid) == Some((runtime, kind));
    let folders: Vec<([PathBuf; 2], &str)> =
        std::iter::once((config.conversations_of(kind), ".db"))
            .chain(
                config
                    .presence_of(kind)
                    .filter(|_| presence)
                    .map(|dir| (dir, ".lock")),
            )
            .map(|(dir, suffix)| {
                let canonical = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
                ([dir, canonical], suffix)
            })
            .collect();
    let mut sessions = Vec::new();
    for file in table.opened_files(runtime.pid) {
        let Some(name) = file.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(parent) = file.path.parent() else {
            continue;
        };
        let Some(sid) = folders
            .iter()
            .filter(|(roots, _)| roots.iter().any(|root| same_path(PLATFORM, parent, root)))
            .find_map(|(_, suffix)| name.strip_suffix(suffix))
            .filter(|s| is_uuid(s))
        else {
            continue;
        };
        if file.birth_ns.is_some() && file.birth_ns == file_birth_ns(&file.path) {
            sessions.push(sid.to_owned());
        }
    }
    if !same() {
        return Vec::new();
    }
    sessions.sort();
    sessions.dedup();
    sessions
}
