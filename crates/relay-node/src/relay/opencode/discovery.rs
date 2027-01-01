//! OpenCode plugin process discovery, database lookups, and route binding.

use super::{is_session_id, OpenCodeConfig, OpenCodeSettings};
use crate::relay::existing_session::platform::{self, FileTypeExt, MetadataExt};
use crate::relay::opencode_existing::{self, Binding};
use crate::relay::process::ProcessTable;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{SessionKind, Target};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The prefix of the reference an open OpenCode agent is pinned to.
const ROUTE_PREFIX: &str = "opencode-plugin:";

/// One session a plugin process holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldSession {
    pub session_id: String,
    pub title: Option<String>,
    pub directory: PathBuf,
    pub updated_at_ms: Option<i64>,
}

/// One live OpenCode process running the plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenProcess {
    pub pid: i32,
    pub start: u64,
    pub uid: u32,
    pub executable: PathBuf,
    pub socket: PathBuf,
    pub sessions: Vec<HeldSession>,
}

/// Whether the kernel's executable for `pid` is OpenCode: `opencode`, or
/// the `opencode.exe` the npm package installs and execs.
pub(crate) fn is_opencode_process(table: &dyn ProcessTable, pid: i32) -> bool {
    opencode_executable(table, pid).is_some()
}

pub(crate) fn opencode_executable(table: &dyn ProcessTable, pid: i32) -> Option<PathBuf> {
    table.executable(pid).filter(|executable| {
        executable
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "opencode" || name == "opencode.exe")
    })
}

pub(crate) fn private_dir(path: &Path, uid: u32) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0
    })
}

/// The socket's device and inode, as the binding pins it.
pub(crate) fn socket_identity(path: &Path, uid: u32) -> Option<(u64, u64)> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    (metadata.file_type().is_socket() && metadata.uid() == uid)
        .then(|| (metadata.dev(), metadata.ino()))
}

/// Decodes one `<pid>.json` record. Lenient, since a dying process can
/// leave anything: a record that does not name its own pid and socket, or
/// a session without a valid id or an absolute directory, is skipped.
pub(super) fn decode_record(data: &[u8], pid: i32, socket: &Path) -> Option<Vec<HeldSession>> {
    let record: Value = serde_json::from_slice(data).ok()?;
    if record["pid"].as_i64() != Some(i64::from(pid))
        || record["socket"].as_str() != socket.to_str()
    {
        return None;
    }
    let sessions = record["sessions"].as_array()?;
    Some(
        sessions
            .iter()
            .filter_map(|session| {
                let session_id = session["id"].as_str()?;
                if !Target::new(SessionKind::OpenCodeOpen, session_id).is_valid() {
                    return None;
                }
                let directory = session["directory"]
                    .as_str()
                    .filter(|path| path.starts_with('/'))?;
                Some(HeldSession {
                    session_id: session_id.to_string(),
                    title: session["title"]
                        .as_str()
                        .map(str::trim)
                        .filter(|title| !title.is_empty())
                        .map(str::to_string),
                    directory: PathBuf::from(directory),
                    updated_at_ms: session["updated"].as_i64(),
                })
            })
            .collect(),
    )
}

/// The live plugin processes of this user. A record is believed only while
/// its pid is alive, this user's and an OpenCode executable, and its socket
/// is a socket of this user's in the private runtime directory.
pub fn open_processes(
    config: &OpenCodeConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<OpenProcess> {
    // No plugin listens on Windows, where it would need a Unix socket.
    if !platform::SUPPORTED || !private_dir(&config.runtime, uid) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&config.runtime) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(pid) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|stem| stem.parse::<i32>().ok())
            .filter(|pid| *pid > 1)
        else {
            continue;
        };
        let record_private = std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
            metadata.is_file() && metadata.uid() == uid && metadata.mode() & 0o022 == 0
        });
        let socket = config.runtime.join(format!("{pid}.sock"));
        let Some(process) = table.process(pid).filter(|process| process.uid == uid) else {
            continue;
        };
        if !record_private
            || !is_opencode_process(table, pid)
            || socket_identity(&socket, uid).is_none()
        {
            continue;
        }
        let Some(executable) = table.executable(pid) else {
            continue;
        };
        let Some(sessions) = std::fs::read(&path)
            .ok()
            .and_then(|data| decode_record(&data, pid, &socket))
        else {
            continue;
        };
        found.push(OpenProcess {
            pid,
            start: process.start,
            uid,
            executable,
            socket,
            sessions,
        });
    }
    found.sort_by_key(|process| process.pid);
    found
}

/// Why a session has no single live route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    /// No live OpenCode process with the plugin holds it.
    NotOpen,
    /// More than one does, so which one would run the turn is a guess.
    Ambiguous,
}

/// The one live process holding `session_id`, and its record of it.
pub fn holder(
    config: &OpenCodeConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
) -> Result<(OpenProcess, HeldSession), Miss> {
    let mut holders = open_processes(config, table, uid)
        .into_iter()
        .filter_map(|process| {
            let session = process
                .sessions
                .iter()
                .find(|session| session.session_id == session_id)
                .cloned()?;
            Some((process, session))
        });
    let first = holders.next().ok_or(Miss::NotOpen)?;
    if holders.next().is_some() {
        return Err(Miss::Ambiguous);
    }
    Ok(first)
}

/// The sessions open OpenCode processes hold, as `opencode-open` rows. A
/// session two processes hold is listed once; delivery refuses it until
/// only one does.
pub fn discover(
    config: &OpenCodeConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<DiscoveredSession> {
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for process in open_processes(config, table, uid) {
        for session in process.sessions {
            if !seen.insert(session.session_id.clone()) {
                continue;
            }
            let directory = session.directory.to_str().map(str::to_string);
            rows.push(DiscoveredSession {
                title: session.title.clone().unwrap_or_else(|| {
                    directory
                        .as_deref()
                        .map(|cwd| cwd.trim_end_matches('/'))
                        .and_then(|cwd| cwd.rsplit('/').next())
                        .filter(|name| !name.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| session.session_id.clone())
                }),
                target: Target::new(SessionKind::OpenCodeOpen, session.session_id),
                directory,
                updated_at_ms: session.updated_at_ms,
                host: None,
                live: true,
                holder: None,
            });
        }
    }
    rows
}

/// `opencode` subcommands that are not an interactive session.
const NOT_A_SESSION: &[&str] = &[
    "acp",
    "agent",
    "attach",
    "auth",
    "completion",
    "db",
    "debug",
    "export",
    "github",
    "import",
    "mcp",
    "models",
    "plugin",
    "plug",
    "pr",
    "providers",
    "run",
    "serve",
    "session",
    "stats",
    "uninstall",
    "upgrade",
    "web",
];

/// Whether `pid` is an interactive OpenCode TUI: OpenCode on a terminal
/// whose arguments name no other subcommand. Flags can take values, so any
/// argument that is a subcommand word counts, not only the first; a TUI
/// opened on a project directory named like one is missed, never a server
/// listed.
fn is_tui(table: &dyn ProcessTable, pid: i32) -> bool {
    is_opencode_process(table, pid)
        && table.has_terminal(pid)
        && !table
            .arguments(pid)
            .iter()
            .skip(1)
            .any(|argument| NOT_A_SESSION.contains(&argument.as_str()))
}

/// OpenCode TUIs of this user's that run without the plugin, because they
/// started before it was installed: the session each most recently worked
/// on in its directory, from OpenCode's own database, as rows that are not
/// live. They cannot be reached until OpenCode restarts, and are listed so
/// the app can say so. Sessions a plugin process already holds are skipped.
/// With the plugin off, a restart would not connect them, so none is listed.
pub fn needing_restart(
    config: &OpenCodeConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<DiscoveredSession> {
    if !platform::SUPPORTED || !OpenCodeSettings::new(config).plugin_enabled() {
        return Vec::new();
    }
    let reachable: HashSet<i32> = open_processes(config, table, uid)
        .iter()
        .map(|process| process.pid)
        .collect();
    let held: HashSet<String> = discover(config, table, uid)
        .into_iter()
        .map(|row| row.target.id)
        .collect();
    let directories: Vec<PathBuf> = table
        .all_pids()
        .into_iter()
        .filter(|pid| !reachable.contains(pid))
        .filter(|pid| {
            table
                .process(*pid)
                .is_some_and(|process| process.uid == uid)
        })
        .filter(|pid| is_tui(table, *pid))
        .filter_map(|pid| table.cwd(pid))
        .collect();
    if directories.is_empty() {
        return Vec::new();
    }
    let Some(database) = open_database(config) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for directory in directories {
        let Some(directory_text) = directory.to_str() else {
            continue;
        };
        let Some((id, title, updated)) = latest_session(&database, directory_text) else {
            continue;
        };
        if held.contains(&id) || !seen.insert(id.clone()) {
            continue;
        }
        let target = Target::new(SessionKind::OpenCodeOpen, id);
        if !target.is_valid() {
            continue;
        }
        rows.push(DiscoveredSession {
            title: Some(title.trim().to_string())
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| target.id.clone()),
            target,
            directory: Some(directory_text.to_string()),
            updated_at_ms: Some(updated),
            host: None,
            live: false,
            holder: None,
        });
    }
    rows
}

/// OpenCode's session database, opened read-only.
pub(crate) fn open_database(config: &OpenCodeConfig) -> Option<rusqlite::Connection> {
    let path = config.data_dir.join("opencode.db");
    if !path.is_file() {
        return None;
    }
    let connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    connection
        .busy_timeout(std::time::Duration::from_millis(200))
        .ok()?;
    Some(connection)
}

/// The top-level, unarchived session most recently updated in `directory`.
fn latest_session(
    database: &rusqlite::Connection,
    directory: &str,
) -> Option<(String, String, i64)> {
    database
        .prepare_cached(
            "SELECT id, title, time_updated FROM session \
             WHERE directory = ?1 AND parent_id IS NULL AND time_archived IS NULL \
             ORDER BY time_updated DESC LIMIT 1",
        )
        .ok()?
        .query_row([directory], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok()
}

/// Those of `session_ids` OpenCode's own database records as archived,
/// read over one connection. A missing database, table or row archives
/// nothing.
pub fn archived_ids<'a>(
    config: &OpenCodeConfig,
    session_ids: impl IntoIterator<Item = &'a str>,
) -> HashSet<String> {
    let ids: Vec<&str> = session_ids
        .into_iter()
        .filter(|id| is_session_id(id))
        .collect();
    if ids.is_empty() {
        return HashSet::new();
    }
    let Some(database) = open_database(config) else {
        return HashSet::new();
    };
    let Ok(mut statement) = database.prepare(
        "SELECT EXISTS(SELECT 1 FROM session WHERE id = ?1 AND time_archived IS NOT NULL)",
    ) else {
        return HashSet::new();
    };
    ids.into_iter()
        .filter(|id| statement.query_row([id], |row| row.get(0)).unwrap_or(false))
        .map(str::to_string)
        .collect()
}

/// The reference an open OpenCode agent's registration is pinned to.
pub fn route_reference(session_id: &str) -> String {
    format!("{ROUTE_PREFIX}{session_id}")
}

/// Whether `reference` pins exactly `session_id`.
pub fn is_route_reference(reference: &str, session_id: &str) -> bool {
    reference.strip_prefix(ROUTE_PREFIX) == Some(session_id)
}

/// Pin a plugin without performing a prompt, registration or credential lookup.
pub(crate) fn plugin_candidate(
    process: &OpenProcess,
    session: &HeldSession,
    relay_workspace_id: &str,
    owner_id: &str,
) -> Result<Binding, opencode_existing::Failure> {
    let (dev, ino) = socket_identity(&process.socket, process.uid)
        .ok_or(opencode_existing::Failure::StaleServer)?;
    let mut candidate = Binding {
        relay_workspace_id: relay_workspace_id.to_string(),
        owner_id: owner_id.to_string(),
        session_id: session.session_id.clone(),
        endpoint: format!("unix:{}", process.socket.display()),
        server_pid: process.pid,
        server_start: process.start,
        server_uid: process.uid,
        executable: process.executable.clone(),
        directory: session.directory.clone(),
        project_id: String::new(),
        model_options: Default::default(),
        opencode_workspace_id: None,
        api: Default::default(),
        credential_reference: String::new(),
    };
    candidate.credential_reference =
        opencode_existing::credential_reference(&candidate, &plugin_marker(dev, ino));
    Ok(candidate)
}

/// The delivery binding for one held session: the exact process and socket,
/// with OpenCode's own project and workspace ids read back over that socket.
/// The credential reference pins the socket's inode, so a plugin that
/// restarted, even under the same pid, is a different route.
pub fn binding(
    table: &dyn ProcessTable,
    http: &dyn opencode_existing::HttpTransport,
    process: &OpenProcess,
    session: &HeldSession,
    relay_workspace_id: &str,
    owner_id: &str,
) -> Result<Binding, opencode_existing::Failure> {
    let mut candidate = plugin_candidate(process, session, relay_workspace_id, owner_id)?;
    let (project_id, workspace_id) = opencode_existing::inspect_session(
        table,
        http,
        &candidate,
        std::time::Duration::from_secs(10),
    )?;
    candidate.project_id = project_id;
    candidate.opencode_workspace_id = workspace_id;
    Ok(candidate)
}

/// The marker a plugin route's credential reference is made from.
pub(crate) fn plugin_marker(dev: u64, ino: u64) -> String {
    format!("plugin:{dev}:{ino}")
}
