//! Devin configuration, process/lock verification, and session discovery.

use super::is_session_id;
use crate::relay::existing_session::platform;
use crate::relay::process::ProcessTable;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{SessionKind, Target};
use std::path::{Component, Path, PathBuf};

/// Where Devin keeps its state: `XDG_DATA_HOME/devin`, else
/// `~/.local/share/devin` — the same path on Linux and macOS. Its
/// configuration, including the lifecycle hooks, lives apart in
/// `XDG_CONFIG_HOME/devin`, else `~/.config/devin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DevinConfig {
    pub data_dir: PathBuf,
    pub config_dir: PathBuf,
    /// The user's home, kept for the cloud route's credential lookup:
    /// `devin-cloud`'s send resolves `credentials.toml`/`config.json`
    /// from it with the same XDG resolution `data_dir`/`config_dir` used.
    pub home: PathBuf,
}

impl DevinConfig {
    /// Reads `XDG_DATA_HOME` and `XDG_CONFIG_HOME` from `env`; `home` is
    /// the user's home directory.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> DevinConfig {
        let xdg = |key: &str, fallback: &[&str]| {
            env(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .map(|value| expand_tilde(&value, home))
                .unwrap_or_else(|| {
                    fallback
                        .iter()
                        .fold(home.to_path_buf(), |p, part| p.join(part))
                })
        };
        DevinConfig {
            data_dir: xdg("XDG_DATA_HOME", &[".local", "share"]).join("devin"),
            config_dir: xdg("XDG_CONFIG_HOME", &[".config"]).join("devin"),
            home: home.to_path_buf(),
        }
    }

    /// The CLI's directory: `session_locks/`, `transcripts/`, `sessions.db`.
    pub fn cli(&self) -> PathBuf {
        self.data_dir.join("cli")
    }

    /// A session's lock file names its holding process while it lives.
    pub fn session_locks(&self) -> PathBuf {
        self.cli().join("session_locks")
    }

    /// The file queue hooks drain into the conversation.
    pub fn inbox(&self) -> PathBuf {
        self.data_dir.join("relay").join("inbox.d")
    }

    /// Devin's own configuration, whose `hooks` object runs a command at
    /// each lifecycle boundary — Agent Relay's route into the conversation.
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }
}

fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => PathBuf::from(path),
    }
}

/// A lexical absolute spelling, so a missing path cannot bypass a symlinked
/// home merely because `canonicalize` needs it to exist.
fn normalized(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::RootDir => result.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            Component::Normal(part) => result.push(part),
        }
    }
    result
}

/// One inbox file path spelling: the lock directory's canonical form, so a
/// descriptor read through `/proc` (whose target is fully resolved) still
/// matches a `devin` data directory reached through a symlink.
fn session_lock_variants(config: &DevinConfig) -> Vec<PathBuf> {
    let lexical = normalized(&config.session_locks());
    let mut variants = vec![lexical.clone()];
    if let Ok(resolved) = std::fs::canonicalize(&lexical) {
        let resolved = normalized(&resolved);
        if resolved != lexical {
            variants.push(resolved);
        }
    }
    variants
}

/// Whether the kernel's executable for `pid` is Devin.
pub fn is_devin_process(table: &dyn ProcessTable, pid: i32) -> bool {
    table.executable(pid).is_some_and(|executable| {
        executable
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "devin" || name == "devin.exe")
    })
}

/// The session a held descriptor names and the held inode's birth, if it is
/// a session lock in `config`'s lock directory whose recorded birth still
/// matches the directory entry's own inode. A lock replaced after it was
/// opened — which a new file's recorded pid could impersonate — never
/// matches, and a filesystem that cannot say the birth names nothing.
fn held_lock(
    locks: &[PathBuf],
    file: &crate::relay::process::OpenedFile,
) -> Option<(String, i128)> {
    let parent = file.path.parent()?;
    if !locks.iter().any(|locks| parent == locks) {
        return None;
    }
    let name = file.path.file_name()?.to_str()?;
    let id = name.strip_suffix(".lock")?;
    if !is_session_id(id) {
        return None;
    }
    let held = file.birth_ns?;
    let named = crate::relay::process::file_birth_ns(&file.path)?;
    (held == named).then(|| (id.to_string(), held))
}

/// Every session lock `pid` provably holds open: each session id with the
/// birth of the inode its descriptor holds. Devin Desktop's one `devin acp`
/// multiplexes every session it runs, holding all their locks at once, so a
/// first-match read would name only one of its sessions.
fn held_locks(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    pid: i32,
) -> std::collections::HashMap<String, i128> {
    let locks = session_lock_variants(config);
    table
        .opened_files(pid)
        .iter()
        .filter_map(|file| held_lock(&locks, file))
        .collect()
}

/// The session `pid` is, from the lock it holds open — never from what the
/// process says about itself. A `devin` process that holds no session lock
/// is a command, not a session, and names nobody. Neither does one holding
/// several: Devin Desktop's shared `acp` holds every session's lock, so
/// naming the first would lend a caller the wrong session's identity.
pub fn held_session(config: &DevinConfig, table: &dyn ProcessTable, pid: i32) -> Option<String> {
    let held = held_locks(config, table, pid);
    (held.len() == 1).then(|| held.into_keys().next()).flatten()
}

/// One live session's holding process, as its lock and the kernel agree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldSession {
    pub session_id: String,
    pub pid: i32,
}

/// The sessions a live `devin` process of `uid`'s provably holds, from each
/// lock file's recorded pid re-proven against the descriptor it keeps. A
/// stale or rewritten lock names no live holder, so it lists nothing. One
/// process may hold several sessions' locks — Devin Desktop's `acp` runs
/// them all — so each lock is checked against the whole set it holds.
pub fn held_sessions(config: &DevinConfig, table: &dyn ProcessTable, uid: u32) -> Vec<HeldSession> {
    let mut sessions = Vec::new();
    // Devin is not available on Windows: no session there is held, listed
    // or delivered to.
    if !platform::SUPPORTED {
        return sessions;
    }
    let mut held_by_pid: std::collections::HashMap<i32, std::collections::HashMap<String, i128>> =
        std::collections::HashMap::new();
    let Ok(entries) = std::fs::read_dir(config.session_locks()) else {
        return sessions;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".lock"))
            .filter(|id| is_session_id(id))
        else {
            continue;
        };
        let Ok(contents) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(pid) = contents.trim().parse::<i32>() else {
            continue;
        };
        let Some(process) = table.process(pid) else {
            continue;
        };
        let held = held_by_pid
            .entry(pid)
            .or_insert_with(|| held_locks(config, table, pid));
        // The cached proof names the inode the descriptor holds; the entry
        // must still be that inode, re-stated now, or a lock replaced
        // mid-scan would pass on a stale name. A birth the filesystem
        // cannot say proves nothing either.
        if process.uid != uid
            || !is_devin_process(table, pid)
            || crate::relay::process::file_birth_ns(&path)
                .is_none_or(|named| held.get(id) != Some(&named))
        {
            continue;
        }
        sessions.push(HeldSession {
            session_id: id.to_string(),
            pid,
        });
    }
    sessions
}

/// The live Devin session `id` names, if one is held now.
pub fn held(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
) -> Option<HeldSession> {
    held_sessions(config, table, uid)
        .into_iter()
        .find(|session| session.session_id == session_id)
}

fn modified_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    i64::try_from(
        modified
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()
}

/// Devin's session database, opened read-only; a missing or unreadable one
/// degrades a listing to lock-file facts, never to nothing listed.
fn open_database(config: &DevinConfig) -> Option<rusqlite::Connection> {
    let path = config.cli().join("sessions.db");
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

/// What Devin's session database says a session is: its title, workspace and
/// last activity (stored as epoch seconds). A missing database, table or
/// row reads as none of it.
struct SessionRecord {
    title: Option<String>,
    working_directory: Option<String>,
    last_activity_ms: Option<i64>,
}

fn session_record(
    database: Option<&rusqlite::Connection>,
    session_id: &str,
) -> Option<SessionRecord> {
    database?
        .prepare_cached(
            "SELECT title, working_directory, last_activity_at FROM sessions WHERE id = ?1",
        )
        .ok()?
        .query_row([session_id], |row| {
            Ok(SessionRecord {
                title: row.get::<_, Option<String>>(0)?,
                working_directory: row.get::<_, Option<String>>(1)?,
                last_activity_ms: row
                    .get::<_, Option<i64>>(2)?
                    .and_then(|seconds| seconds.checked_mul(1000)),
            })
        })
        .ok()
}

/// The live Devin sessions on this computer, for the session list.
pub fn discover(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    uid: u32,
) -> Vec<DiscoveredSession> {
    let database = open_database(config);
    held_sessions(config, table, uid)
        .into_iter()
        .map(|held| {
            let record = session_record(database.as_ref(), &held.session_id);
            let lock = config
                .session_locks()
                .join(format!("{}.lock", held.session_id));
            DiscoveredSession {
                target: Target::new(SessionKind::Devin, held.session_id.clone()),
                title: record
                    .as_ref()
                    .and_then(|record| record.title.clone())
                    .unwrap_or_else(|| held.session_id.clone()),
                directory: record
                    .as_ref()
                    .and_then(|record| record.working_directory.clone())
                    .or_else(|| {
                        table
                            .cwd(held.pid)
                            .map(|path| path.to_string_lossy().into_owned())
                    }),
                updated_at_ms: record
                    .and_then(|record| record.last_activity_ms)
                    .or_else(|| modified_ms(&lock)),
                host: None,
                live: true,
                holder: None,
            }
        })
        .collect()
}

/// The live Devin session `id` names, as one listing row.
pub fn session(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
) -> Option<DiscoveredSession> {
    discover(config, table, uid)
        .into_iter()
        .find(|session| session.target.id == session_id)
}
