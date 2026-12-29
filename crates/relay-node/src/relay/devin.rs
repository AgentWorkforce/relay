//! Devin CLI sessions on this computer and the route into them.
//!
//! A Devin session runs its agent in a `devin acp` process (or in the
//! `devin` process itself for harnesses without a child), which holds
//! `<data>/cli/session_locks/<session>.lock` open for as long as the
//! session lives. That open descriptor is the kernel's proof that a
//! process is that session: a pid copied out of a stale lock, or one
//! reused by an unrelated process, holds nothing, and neither does a
//! non-Devin binary.
//!
//! - **Discovery** lists the session each live `devin` process's held
//!   lock names.
//! - **Caller identification** ends at the first `devin` ancestor and
//!   names the session whose lock it holds open, so a Devin subprocess
//!   that is not a session never lends an outer session's identity.
//! - **Delivery** writes the session's inbox file under
//!   `<data>/relay/inbox.d/`, atomically renamed into place. The
//!   session's lifecycle hooks drain files named `<session>.*.msg` into
//!   the conversation at the next hook boundary.

use crate::relay::existing_session::platform;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::ProcessTable;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{SessionKind, Target};
use std::io::Write;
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

pub(crate) mod hook_command;
pub mod inbox;
pub(crate) mod pending;
pub use pending::PendingMessage;
pub(crate) mod activity;
/// A Devin session id as a lock file names it: lowercase letters, digits
/// and dashes, starting and ending alphanumeric, at most 128 bytes.
mod session_id;
pub use session_id::is_session_id;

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

/// `pipe:[N]` the child's fd 0 names, so the parent's descriptor for the
/// same pipe is its write end.
fn pipe_inode_of(path: &Path) -> Option<String> {
    let target = std::fs::read_link(path).ok()?;
    let text = target.to_str()?;
    text.strip_prefix("pipe:[")?
        .strip_suffix(']')
        .map(str::to_string)
}

/// A `devin` session's `acp` child speaks ACP over a stdio pipe its REPL
/// parent owns. `/proc` lets a same-uid process open that descriptor: the
/// parent's fd whose pipe inode matches the child's stdin is a write end
/// the relay can put a `session/prompt` on, waking even an idle session —
/// the same request the REPL sends when the person types. `None` when any
/// link of the chain is missing or unreadable, so delivery falls back to
/// the inbox queue.
fn inject_fd(proc_root: &Path, table: &dyn ProcessTable, acp_pid: i32) -> Option<PathBuf> {
    let parent = table.process(acp_pid)?.parent;
    if parent <= 0 {
        return None;
    }
    let stdin = proc_root.join(acp_pid.to_string()).join("fd").join("0");
    let inode = pipe_inode_of(&stdin)?;
    let entries = std::fs::read_dir(proc_root.join(parent.to_string()).join("fd")).ok()?;
    for entry in entries.flatten() {
        if pipe_inode_of(&entry.path()).as_deref() == Some(inode.as_str()) {
            return Some(entry.path());
        }
    }
    None
}

/// `session/prompt` is newline-framed JSON-RPC; a write above `PIPE_BUF`
/// could interleave with the REPL's own writes and corrupt both frames.
const PIPE_PROMPT_MAX: usize = 4096;

/// Writes one `session/prompt` frame on the descriptor `fd` names, one
/// atomic line at most `PIPE_PROMPT_MAX` bytes. Nonblocking: an acp not
/// reading its stdin makes the inbox the route rather than a stalled
/// delivery loop.
fn pipe_prompt(fd: &Path, session_id: &str, message_id: &str, text: &str) -> std::io::Result<()> {
    let id: String = message_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(64)
        .collect();
    let frame = serde_json::json!({
        "jsonrpc": "2.0",
        "id": format!("relay-{id}"),
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": text}],
        },
    });
    let mut line = frame.to_string();
    line.push('\n');
    if line.len() > PIPE_PROMPT_MAX {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "prompt frame exceeds PIPE_BUF",
        ));
    }
    use platform::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(platform::O_NONBLOCK)
        .open(fd)
        .and_then(|mut file| file.write_all(line.as_bytes()))
}

/// Queues `text` for the session: a `session/prompt` straight into the
/// live session's `acp` stdin when its pipe is reachable — an immediate
/// user turn that wakes even an idle session — else its inbox file,
/// renamed into place once written and synced, so a hook boundary never
/// reads a partial message. The pipe's `Delivered` is the session's turn;
/// the inbox's `Accepted` hands the message to the session's own queue,
/// which a lifecycle hook drains when it next fires.
pub fn send(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    send_with_legacy_dev(config, table, uid, session_id, message_id, text, false)
}

pub(crate) fn send_with_legacy_dev(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
    message_id: &str,
    text: &str,
    legacy_dev_runtime: bool,
) -> InjectOutcome {
    // Devin's host, pipes and hooks are Unix tools: refused on Windows.
    if let Some(reason) = platform::unsupported(DEVIN) {
        return InjectOutcome::Refused(reason);
    }
    if !is_session_id(session_id) || message_id.is_empty() {
        return InjectOutcome::Refused("invalid Devin session id".into());
    }
    if text.trim().is_empty() {
        return InjectOutcome::Refused("invalid Devin message size".into());
    }
    if let Some(outcome) = crate::relay::harness::devin::deliver_with_legacy_dev(
        config,
        table,
        session_id,
        message_id,
        text,
        legacy_dev_runtime,
    ) {
        return outcome;
    }
    match std::fs::metadata(&config.data_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return InjectOutcome::Waiting("that Devin session is not running".into())
        }
        Err(_) => return InjectOutcome::Retry("Could not inspect Devin's data root.".into()),
        Ok(meta) if !meta.is_dir() => {
            return InjectOutcome::Retry("Devin's data root is unavailable.".into())
        }
        Ok(_) => {}
    }
    let name = inbox::message_file(session_id, message_id);
    let inbox = config.inbox();
    let target = inbox.join(&name);
    // Route selection and staging share the hook/ACP claim lock. A racing
    // claimant cannot remove a staged file between observation and the pipe
    // fallback and make one delivery take both routes.
    let _route = match inbox::route_lock(&inbox) {
        Ok(lock) => lock,
        Err(_) => return InjectOutcome::Retry("could not lock Devin's inbox".into()),
    };
    if let Some(outcome) = inbox::observe_source_locked(&inbox, table, session_id, &name, text) {
        return outcome;
    }
    // A delivery id hands off exactly once. `Accepted` is retried by the
    // delivery runtime until the delivery leaves its queue, so a repeat
    // `send` for the same id must converge rather than stage again: a
    // tombstone proves the hook already consumed it (the message did reach
    // the session — `Delivered`), a still-staged file is the same handoff
    // waiting for a boundary. Without this the same DM can land repeatedly.
    if inbox.join(DRAINED_DIR).join(&name).exists() {
        return InjectOutcome::Delivered;
    }
    match inbox::recovery::retained(&inbox, &name) {
        Ok(Some(path)) => return InjectOutcome::Refused(format!("This older oversized Devin message is retained for recovery at {}. It was not automatically delivered.",path.display())),
        Err(_) => return InjectOutcome::Retry("Could not inspect Devin's retained message; its delivery remains queued.".into()),
        Ok(None) => {},
    }
    match inbox::recovery::oversized_locked(&inbox, &target) {
        Ok(Some(path)) => return InjectOutcome::Refused(format!("This older oversized Devin message is retained for recovery at {}. It was not automatically delivered.",path.display())),
        Err(_) => return InjectOutcome::Retry("Could not inspect Devin's staged message; its delivery remains queued.".into()),
        Ok(None) => {},
    }
    if target.exists() {
        match inbox::staged_body_matches(&target, text) {
            Ok(true) => {}
            Ok(false) => {
                return InjectOutcome::Refused(
                    "The same Devin message ID was reused with a different body.".into(),
                )
            }
            Err(_) => {
                return InjectOutcome::Retry(
                    "Could not read Devin's staged message; its delivery remains queued.".into(),
                )
            }
        }
        return InjectOutcome::Accepted(
            "in Devin's local inbox; delivery has not yet been confirmed".into(),
        );
    }
    if text.len() as u64 > inbox::MAX_TEXT {
        return InjectOutcome::Refused(
            "The Devin message exceeds the supported size; it was not staged.".into(),
        );
    }
    let Some(held) = held(config, table, uid, session_id) else {
        return InjectOutcome::Waiting("that Devin session is not running".into());
    };
    if let Some(fd) = inject_fd(Path::new("/proc"), table, held.pid) {
        match pipe_prompt(&fd, session_id, message_id, text) {
            Ok(()) => return InjectOutcome::Delivered,
            // An unreachable, over-long or refused frame falls back to the
            // session's durable queue, which loses nothing the pipe would.
            Err(_) => {}
        }
    }
    if let Some(waiting) = inbox::capacity_outcome(&inbox) {
        return waiting;
    }
    let staging = inbox.join(format!(".{name}.tmp"));
    if let Err(error) = std::fs::create_dir_all(&inbox) {
        return InjectOutcome::Retry(format!("could not open the session's inbox: {error}"));
    }
    // One message id stages the same bytes, so a leftover `.tmp` from an
    // interrupted attempt is simply rewritten. The file is private either
    // way: the permissions are set on the inode, not only at creation, so a
    // permissive umask or a reused `.tmp` cannot leave relayed mail
    // world-readable.
    use platform::OpenOptionsExt;
    let write = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staging)
        .and_then(|mut file| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(text.as_bytes())?;
            file.sync_all()
        });
    if let Err(error) = write {
        return InjectOutcome::Retry(format!("could not write the session's inbox: {error}"));
    }
    // A staged file is `Accepted`, not `Delivered`: the session's own queue
    // holds it durably, but no hook boundary has shown it to the session.
    let handed_off = || {
        InjectOutcome::Accepted(
            "in the session's inbox; its next lifecycle hook boundary drains it".into(),
        )
    };
    match std::fs::rename(&staging, &target) {
        Ok(()) => {
            // The rename's directory entry must reach disk as well: without
            // the directory's sync a crash can lose a delivery the relay
            // already settled.
            match std::fs::File::open(&inbox).and_then(|dir| dir.sync_all()) {
                Ok(()) => handed_off(),
                Err(error) => InjectOutcome::Retry(format!(
                    "could not sync the session's inbox directory: {error}"
                )),
            }
        }
        // The delivery was already placed: this duplicate settles too.
        Err(_) if target.exists() => handed_off(),
        Err(error) => {
            InjectOutcome::Retry(format!("could not place the session's inbox file: {error}"))
        }
    }
}

/// The probe subcommand Devin's lifecycle hooks call.
pub const HOOK_SUBCOMMAND: &str = "devin-hook";

/// Lifecycle events the managed hook drains the inbox at. `PostToolUse`
/// delivers mid-turn, `Stop` at the turn's end, `UserPromptSubmit` with
/// the next prompt and `SessionStart` at launch.
pub const HOOK_EVENTS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"];

/// The event and tool Agent Relay's Devin hook hands questions over at:
/// Devin's `ask_user_question`, before it is shown (question escalation,
/// `relay::question`). Devin documents that `{"decision":"block",
/// "reason"}` blocks a tool with the reason shown to the agent, and that a
/// hook that times out, fails or answers what Devin cannot read does not
/// block (docs.devin.ai/cli/extensibility/hooks).
pub const QUESTION_EVENT: &str = "PreToolUse";
pub const QUESTION_TOOL: &str = "ask_user_question";
/// The question hook's matcher: Devin matches a regular expression against
/// the tool's name.
const QUESTION_MATCHER: &str = "^ask_user_question$";
/// How long Devin waits for the question hook, in seconds: past the hook
/// client's own wait (`cli::QUESTION_HOOK_WAIT`).
pub const QUESTION_TIMEOUT_SECS: u64 = 30;
/// The question hook's own flag on `devin-hook`. A build from before the
/// question hook stood apart from delivery counts any plain `devin-hook`
/// command as its delivery hooks being on; it does not know this command,
/// so after a rollback it neither reads delivery on nor takes questions
/// over.
pub const QUESTION_FLAG: &str = "--question";
/// Ends the question hook's command. An older helper rejects
/// `QUESTION_FLAG` with exit code 2, which Devin reads as "block the tool";
/// this turns any failure into 1, which Devin only logs, so after a
/// rollback Devin asks its questions itself. This build's question hook
/// always exits 0 (it blocks through its output).
pub const QUESTION_GUARD: &str = "|| exit 1";

/// Devin's answer for the question hook from `POST /claude/question`'s
/// answer: a block with the reason once the question went to the inbox,
/// and nothing otherwise, so Devin shows it.
pub fn question_hook_output(http_status: u16, body: &[u8]) -> Option<serde_json::Value> {
    let claude = crate::relay::claude::session_hook::question_hook_output(http_status, body);
    let reason = claude["hookSpecificOutput"]["permissionDecisionReason"].as_str()?;
    Some(serde_json::json!({"decision": "block", "reason": reason}))
}

/// The hook's answer to one lifecycle `payload` (what Devin writes on the
/// hook's stdin): pending inbox texts folded into one injection, shaped
/// per event — `additionalContext` while the session keeps working,
/// a `block` decision when it stops. With it come the inbox files the
/// texts were read from, to `settle` only after the answer is written.
/// `None` means say nothing and consume nothing: no pending message, an
/// event that does not inject, or `stop_hook_active` (the message then
/// waits for the next boundary rather than looping).
pub fn hook_answer(
    config: &DevinConfig,
    payload: &serde_json::Value,
) -> Option<(serde_json::Value, Vec<PathBuf>)> {
    hook_answer_in(&config.inbox(), payload)
}

/// [`hook_answer`] draining a specific inbox directory (used by legacy `--dev`
/// hooks to finish draining an unmigrated `inbox-dev.d` without reading
/// production's `inbox.d`).
pub(crate) fn hook_answer_in(
    inbox: &Path,
    payload: &serde_json::Value,
) -> Option<(serde_json::Value, Vec<PathBuf>)> {
    let event = payload["hook_event_name"].as_str()?;
    if !HOOK_EVENTS.contains(&event) {
        return None;
    }
    // A stop hook already answering a block must not block again — and the
    // message stays queued for the next boundary, never drained-and-lost.
    if event == "Stop" && payload["stop_hook_active"].as_bool().unwrap_or(false) {
        return None;
    }
    let session_id = payload["session_id"].as_str().unwrap_or("");
    let consumer = inbox::Consumer::hook().ok()?;
    let drained = inbox::claim_in(inbox, session_id, &consumer, 32).ok()?;
    if drained.is_empty() {
        return None;
    }
    let injected = format!(
        "[via Agent Relay — injected message]\n{}",
        drained
            .iter()
            .map(|pending| pending.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    );
    let output = match event {
        "Stop" => serde_json::json!({"decision": "block", "reason": injected}),
        _ => serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": event,
                "additionalContext": injected,
            }
        }),
    };
    Some((
        output,
        drained.into_iter().map(|pending| pending.path).collect(),
    ))
}

/// The inbox subdirectory `settle` moves consumed files into. A tombstone
/// is the only durable proof a delivery id was consumed — `send` reads it
/// to converge a retried handoff instead of staging a duplicate.
const DRAINED_DIR: &str = "drained";

/// Tombstones past this count are pruned oldest-first, well beyond the
/// lifetime of any delivery still retrying.
const DRAINED_KEPT: usize = 1024;

fn migrated_legacy_inbox(inbox: &Path) -> Option<PathBuf> {
    (inbox.file_name().and_then(|name| name.to_str()) == Some("inbox-dev.d"))
        .then(|| inbox.parent().map(|parent| parent.join("inbox.d")))
        .flatten()
        .filter(|migrated| {
            std::fs::symlink_metadata(migrated).is_ok_and(|meta| {
                meta.file_type().is_dir() && crate::platform::fs::owned_by_current_user(&meta)
            })
        })
}

/// Moves the inbox files a written hook answer consumed into `drained/` —
/// the tombstone `send` dedupes retries against. A file that resists the
/// move is removed outright; a resisted removal delivers again at a later
/// boundary — a possible repeat, never a loss.
pub fn settle(paths: &[PathBuf]) {
    let settle_in = |inbox: &Path, name: &std::ffi::OsStr| -> std::io::Result<()> {
        let src = inbox.join(name);
        if !src.exists() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        let drained = inbox.join(DRAINED_DIR);
        let moved = std::fs::create_dir_all(&drained).and_then(|()| {
            let _ = platform::set_mode(&drained, 0o700);
            std::fs::rename(&src, drained.join(name))
        });
        match moved {
            Ok(()) => {
                prune_drained(&drained);
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(error),
            Err(error) => {
                let _ = std::fs::remove_file(&src);
                prune_drained(&drained);
                Err(error)
            }
        }
    };
    for path in paths {
        if path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some("claimed")
        {
            // A managed consumer and a lifecycle hook share the same durable
            // claim. Only this hook's own positively written answer settles it.
            let _ = inbox::settle_hook(path);
            continue;
        }
        let Some((inbox, name)) = path.parent().zip(path.file_name()) else {
            continue;
        };
        if let Err(error) = settle_in(inbox, name) {
            if error.kind() == std::io::ErrorKind::NotFound {
                if let Some(migrated) = migrated_legacy_inbox(inbox) {
                    let _ = settle_in(&migrated, name);
                }
            }
        }
    }
}

/// Keeps `drained/` bounded: tombstones only need to outlive a delivery's
/// retries, so beyond `DRAINED_KEPT` the oldest go first.
fn prune_drained(drained: &Path) {
    let mut tombstones: Vec<PathBuf> = std::fs::read_dir(drained)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    if tombstones.len() <= DRAINED_KEPT {
        return;
    }
    let stamped = |path: &PathBuf| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    };
    tombstones.sort_by(|a, b| stamped(a).cmp(&stamped(b)).then_with(|| a.cmp(b)));
    for path in tombstones.into_iter().take(DRAINED_KEPT / 2) {
        let _ = std::fs::remove_file(path);
    }
}

/// The store key and `settings.get`/`settings.set` name.
pub const SETTING: &str = "devin_direct_delivery";

/// How long a change to Devin's `config.json` waits for another Agent
/// Relay's (`DevinSettings::config_lock`).
#[cfg(not(test))]
const CONFIG_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
const CONFIG_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// Devin's product name, as its harness descriptor gives it.
const DEVIN: &str = crate::relay::harness::devin::DESCRIPTOR.label;

/// Installs and removes the lifecycle hooks in Devin's `config.json`. The
/// file is the source of truth, so the setting reads on exactly when a
/// hook running this build's subcommand is there; entries for other
/// commands are the user's and are never touched.
pub struct DevinSettings {
    config: DevinConfig,
    command: String,
    lock: std::sync::Mutex<()>,
    /// Whether reclaim puts the question hook in where Devin has run and
    /// nobody turned Devin on (`Self::reclaim`). Off for a core `relay init`
    /// manages: it writes only to the tools the person chose (`--tools`).
    question_hook_unasked: bool,
}

impl DevinSettings {
    pub fn new(config: &DevinConfig, command: String) -> DevinSettings {
        DevinSettings {
            config: config.clone(),
            command,
            lock: std::sync::Mutex::new(()),
            question_hook_unasked: true,
        }
    }

    /// `unasked` false (a core `relay init` manages) leaves Devin's
    /// `config.json` alone until `devin_direct_delivery` is turned on, the
    /// way the other tools' hooks wait for theirs.
    pub fn with_question_hook_unasked(mut self, unasked: bool) -> DevinSettings {
        self.question_hook_unasked = unasked;
        self
    }

    /// The hook command for `executable`.
    pub fn command_for(executable: &Path) -> String {
        format!(
            "{} {HOOK_SUBCOMMAND}",
            crate::relay::outbound::shell_quote(&executable.to_string_lossy())
        )
    }

    /// Devin has run on this computer — its data directory exists, where
    /// sessions and the inbox live. The setting is offered only then, like
    /// the OpenCode plugin's; the configuration directory itself may not
    /// exist yet on an otherwise working install.
    /// Never on Windows, where Devin is not available, so the setting is
    /// not offered there.
    fn installed(&self) -> bool {
        platform::SUPPORTED && self.config.data_dir.is_dir()
    }

    /// Agent Relay's hook: `<relay binary> devin-hook`, where the executable
    /// is one of ours by name. A command that merely ends with the
    /// subcommand's spelling — `echo devin-hook`, a shell wrapper —
    /// is the user's own hook and is never removed.
    fn is_ours(&self, command: &str) -> bool {
        hook_command::is_ours(command)
    }

    fn read_object(&self) -> Result<serde_json::Map<String, serde_json::Value>, String> {
        let path = self.config.config_file();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(serde_json::Map::new())
            }
            Err(_) => return Err("~/.config/devin/config.json cannot be read".into()),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(serde_json::Map::new());
        }
        match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(serde_json::Value::Object(object)) => Ok(object),
            _ => Err(
                "~/.config/devin/config.json is not a JSON object, so it was left unchanged".into(),
            ),
        }
    }

    /// Every command Devin runs at a hook boundary that is this build's,
    /// across all events, the question hook's included.
    fn our_commands<'a>(
        &self,
        hooks: &'a serde_json::Map<String, serde_json::Value>,
    ) -> Vec<&'a str> {
        hooks
            .values()
            .flat_map(|groups| groups.as_array().into_iter().flatten())
            .flat_map(|group| group["hooks"].as_array().into_iter().flatten())
            .filter_map(|hook| hook["command"].as_str())
            .filter(|command| self.is_ours(command))
            .collect()
    }

    /// Whether this build's delivery hooks are in: a command of ours at one
    /// of `HOOK_EVENTS`. The question hook alone is not delivery, so it
    /// never reads the setting on.
    fn hook_enabled(&self) -> bool {
        self.read_object()
            .ok()
            .and_then(|object| {
                object
                    .get("hooks")
                    .and_then(serde_json::Value::as_object)
                    .map(|hooks| {
                        let delivery: serde_json::Map<String, serde_json::Value> = hooks
                            .iter()
                            .filter(|(event, _)| HOOK_EVENTS.contains(&event.as_str()))
                            .map(|(event, groups)| (event.clone(), groups.clone()))
                            .collect();
                        !self.our_commands(&delivery).is_empty()
                    })
            })
            .unwrap_or(false)
    }

    /// Removes this build's hooks from every event's groups, and any group
    /// or event left empty. Whether anything changed.
    fn take_out(&self, object: &mut serde_json::Map<String, serde_json::Value>) -> bool {
        let Some(hooks) = object
            .get_mut("hooks")
            .and_then(serde_json::Value::as_object_mut)
        else {
            return false;
        };
        let mut changed = false;
        let events: Vec<String> = hooks.keys().cloned().collect();
        for event in events {
            let Some(groups) = hooks
                .get_mut(&event)
                .and_then(serde_json::Value::as_array_mut)
            else {
                continue;
            };
            for group in groups.iter_mut() {
                if let Some(entries) = group["hooks"].as_array_mut() {
                    let before = entries.len();
                    entries
                        .retain(|hook| !hook["command"].as_str().is_some_and(|c| self.is_ours(c)));
                    changed |= entries.len() != before;
                }
            }
            groups.retain(|group| {
                group["hooks"]
                    .as_array()
                    .is_none_or(|entries| !entries.is_empty())
            });
            if groups.is_empty() {
                hooks.remove(&event);
            }
        }
        if hooks.is_empty() {
            object.remove("hooks");
        }
        changed
    }

    /// Installs this build's hook on each of `HOOK_EVENTS`, after removing
    /// any stale copies, so exactly one runs per boundary.
    fn install_into(
        &self,
        object: &mut serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        let hooks = object
            .entry("hooks")
            .or_insert_with(|| serde_json::json!({}));
        let Some(hooks) = hooks.as_object_mut() else {
            return Err(
                "~/.config/devin/config.json has a hooks value that is not an object, so it was left unchanged"
                    .into(),
            );
        };
        for event in HOOK_EVENTS {
            let groups = hooks.entry(event).or_insert_with(|| serde_json::json!([]));
            let Some(groups) = groups.as_array_mut() else {
                return Err(format!(
                    "~/.config/devin/config.json has a {event} value that is not a list, so it was left unchanged"
                ));
            };
            groups.push(serde_json::json!({
                "matcher": "",
                "hooks": [{"type": "command", "command": self.command, "timeout": 10}],
            }));
        }
        self.add_question_hook(hooks);
        Ok(())
    }

    /// Adds the question hook to `hooks`, after the person's own PreToolUse
    /// groups. A PreToolUse value that is one group (an object) or `null`
    /// is merged: the person's group is kept as the list's first. Any other
    /// value is left as it is, the other hooks still go in, and Devin asks
    /// its questions itself. Whether it was added.
    fn add_question_hook(&self, hooks: &mut serde_json::Map<String, serde_json::Value>) -> bool {
        let groups = hooks
            .entry(QUESTION_EVENT)
            .or_insert_with(|| serde_json::json!([]));
        match groups {
            serde_json::Value::Null => *groups = serde_json::json!([]),
            serde_json::Value::Object(_) => *groups = serde_json::json!([groups.take()]),
            _ => {}
        }
        let Some(groups) = groups.as_array_mut() else {
            crate::relay::diagnostics::write(format_args!(
                "relay: Devin's {QUESTION_EVENT} hooks are not a list or a group; its questions stay in Devin"
            ));
            return false;
        };
        groups.push(self.question_entry());
        true
    }

    /// Whether `group` is an Agent Relay question hook, this build's or
    /// another's (another Agent Relay on this computer, or an earlier
    /// build's plain `devin-hook` group): one runs, and another build's is
    /// never touched (`SettingsExtension::reclaim`).
    fn is_a_question_hook(&self, group: &serde_json::Value) -> bool {
        group["matcher"] == QUESTION_MATCHER
            && group["hooks"].as_array().is_some_and(|hooks| {
                !hooks.is_empty()
                    && hooks
                        .iter()
                        .all(|hook| hook["command"].as_str().is_some_and(|c| self.is_ours(c)))
            })
    }

    /// The group the question hook is: `ask_user_question` alone, with a
    /// longer timeout.
    fn question_entry(&self) -> serde_json::Value {
        serde_json::json!({
            "matcher": QUESTION_MATCHER,
            "hooks": [{"type": "command", "command": format!("{} {QUESTION_FLAG} {QUESTION_GUARD}", self.command),
                "timeout": QUESTION_TIMEOUT_SECS}],
        })
    }

    /// Whether no Agent Relay question hook is in `config.json` where one
    /// could go: no `hooks`, or a `hooks` object whose PreToolUse is absent,
    /// `null`, one group or a list without one (`is_a_question_hook`: any
    /// build's counts, so two builds never take turns rewriting it). Brought
    /// up to date by [`Self::reclaim`], whether or not the delivery hooks are
    /// on.
    fn missing_question_hook(&self) -> bool {
        self.read_object().ok().is_some_and(|object| {
            let hooks = match object.get("hooks") {
                None => return true,
                Some(serde_json::Value::Object(hooks)) => hooks,
                Some(_) => return false,
            };
            match hooks.get(QUESTION_EVENT) {
                None | Some(serde_json::Value::Null | serde_json::Value::Object(_)) => true,
                Some(serde_json::Value::Array(groups)) => {
                    // None, or copies a profile build used to add on each
                    // refresh: brought back to one.
                    groups
                        .iter()
                        .filter(|group| self.is_a_question_hook(group))
                        .count()
                        != 1
                }
                Some(_) => false,
            }
        })
    }

    /// Applies `enable` to `config.json`, atomically through a backup so an
    /// interrupted write never leaves the file torn.
    ///
    /// The question hook stays when the delivery hooks are turned off: it
    /// only asks, and a question whose answer could not reach its session
    /// is asked in Devin as usual (`Core::answer_reaches`). A core `relay
    /// init` manages takes it out with them, so `relay init --uninstall`
    /// leaves no hook of its own behind.
    fn edit(&self, enable: bool) -> Result<(), String> {
        let _held = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let _file = self.config_lock()?;
        let mut object = self.read_object()?;
        self.take_out(&mut object);
        if enable {
            self.install_into(&mut object)?;
        } else if self.question_hook_unasked {
            if let Some(hooks) = object
                .entry("hooks")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
            {
                self.add_question_hook(hooks);
            }
        }
        self.write_object(&object)
    }

    /// Adds only the question hook to `config.json`: every other hook, the
    /// person's own and this build's, stays where it is.
    fn add_question_hook_to_file(&self) -> Result<(), String> {
        let _held = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let _file = self.config_lock()?;
        // Read again under the lock: another Agent Relay may have put its
        // question hook in, or turned its hooks on, since the check.
        if !self.missing_question_hook() {
            return Ok(());
        }
        // Delivery may have been turned off since reclaim looked; on a core
        // `relay init` manages, the question hook then stays out.
        if !self.question_hook_unasked && !self.hook_enabled() {
            return Ok(());
        }
        let mut object = self.read_object()?;
        let Some(hooks) = object
            .entry("hooks")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
        else {
            return Ok(());
        };
        // Copies beyond the first come out; one goes in when none is left.
        let mut kept = false;
        if let Some(groups) = hooks
            .get_mut(QUESTION_EVENT)
            .and_then(serde_json::Value::as_array_mut)
        {
            groups.retain(|group| {
                if !self.is_a_question_hook(group) {
                    return true;
                }
                !std::mem::replace(&mut kept, true)
            });
        }
        if !kept && !self.add_question_hook(hooks) {
            return Ok(());
        }
        self.write_object(&object)
    }

    /// The lock every Agent Relay on this computer holds across its whole
    /// read, change and write of Devin's `config.json`, so one build's write
    /// never replaces another's with a stale copy.
    fn config_lock(&self) -> Result<std::fs::File, String> {
        crate::platform::fs::lock_exclusive_bounded(
            &self
                .config
                .home
                .join(".agentworkforce/desktop/.devin-config.lock"),
            CONFIG_LOCK_WAIT,
        )
        .map_err(|_| "~/.config/devin/config.json is being changed; try again".to_string())
    }

    /// Writes `object` to `config.json`, atomically through a backup so an
    /// interrupted write never leaves the file torn.
    fn write_object(
        &self,
        object: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), String> {
        let path = self.config.config_file();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|_| "~/.config/devin cannot be created".to_string())?;
        }
        let existing = std::fs::read(&path).ok();
        let mut bytes = serde_json::to_vec_pretty(&serde_json::Value::Object(object.clone()))
            .map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        crate::relay::claude_settings::write_keeping_file(
            &crate::relay::claude_settings::resolve_symlinks(&path),
            existing.as_deref(),
            &bytes,
            ".relay-desktop-backup",
            0o600,
        )
        .map_err(|_| "~/.config/devin/config.json cannot be written".to_string())
    }
}

/// Never turned on by default: where Devin has run and the delivery hooks
/// are off, the apps offer them in Sessions (`devin_direct_delivery`
/// false), and hooks already in place stay as they are. The question hook
/// is not delivery and is not this setting (`DevinSettings::reclaim`).
impl crate::relay::agents::SettingsExtension for DevinSettings {
    fn get(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut settings = serde_json::Map::new();
        if self.installed() {
            settings.insert(SETTING.into(), serde_json::Value::Bool(self.hook_enabled()));
        }
        settings
    }

    fn refuse(&self, key: &str, value: &serde_json::Value) -> Option<String> {
        if key != SETTING {
            return None;
        }
        if let Some(reason) = platform::unsupported(DEVIN) {
            return Some(reason);
        }
        (value.as_bool() == Some(true) && !self.installed())
            .then(|| "Devin has never run on this computer.".into())
    }

    fn set(&self, key: &str, value: &serde_json::Value) -> Option<Result<(), String>> {
        if key != SETTING {
            return None;
        }
        if let Some(reason) = self.refuse(key, value) {
            return Some(Err(reason));
        }
        let Some(enabled) = value.as_bool() else {
            return Some(Err(format!("{SETTING} must be true or false.")));
        };
        Some(self.edit(enabled))
    }

    /// The question hook goes in wherever Devin has run, with the delivery
    /// hooks on or off: Agent Relay hands a question over only from a
    /// session on the relay whose answer can reach it (delivery hooks on,
    /// or a Devin it spawned, answered through its ACP host). The rest are
    /// put back as they were, the person's own entries untouched. Delivery
    /// hooks turned off stay off.
    ///
    /// A core `relay init` manages writes it only while this build's
    /// delivery hooks are on: `relay init --tools` leaves a tool it did not
    /// select as it found it.
    fn reclaim(&self) {
        if self.installed()
            && platform::unsupported(DEVIN).is_none()
            && (self.question_hook_unasked || self.hook_enabled())
            && self.missing_question_hook()
        {
            let _ = self.add_question_hook_to_file();
        }
    }
}

#[cfg(test)]
#[cfg(windows)]
mod windows_tests {
    use super::*;
    use crate::relay::agents::SettingsExtension;

    #[test]
    fn devin_is_not_available_on_windows() {
        let home = tempfile::tempdir().unwrap();
        let config = DevinConfig::from_env(&|_| None, home.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let table = crate::relay::process::FakeProcesses::default();
        assert!(discover(&config, &table, 0).is_empty());
        assert_eq!(
            send(&config, &table, 0, "session", "message", "hi"),
            InjectOutcome::Refused("Devin is not available on Windows.".into())
        );
        let settings = DevinSettings::new(&config, "agent-relay-probe devin-hook".into());
        assert!(settings.get().is_empty());
        assert_eq!(
            settings.set(SETTING, &serde_json::Value::Bool(true)),
            Some(Err("Devin is not available on Windows.".into()))
        );
    }
}

// Devin finds no session on Windows (`held_sessions`), and these tests use
// pipes, `/proc` symlinks and file modes.
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};

    const UID: u32 = 501;

    fn config(home: &Path) -> DevinConfig {
        DevinConfig {
            data_dir: home.join("devin"),
            config_dir: home.join("config").join("devin"),
            home: home.to_path_buf(),
        }
    }

    /// A lock file `<id>.lock` containing `pid`, in the config's lock
    /// directory, returned with its path so a fake process can hold it.
    fn lock(config: &DevinConfig, id: &str, pid: i32) -> PathBuf {
        let dir = config.session_locks();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.lock"));
        std::fs::write(&path, pid.to_string()).unwrap();
        path
    }

    fn devin_process(parent: i32, open_files: Vec<PathBuf>) -> FakeProcess {
        FakeProcess {
            parent,
            uid: UID,
            start: 100,
            executable: Some(PathBuf::from("/opt/devin/bin/devin")),
            open_files,
            ..FakeProcess::default()
        }
    }

    #[test]
    fn session_ids_accept_only_devins_spelling() {
        assert!(is_session_id("real-gallium"));
        assert!(is_session_id("ab"));
        assert!(!is_session_id("a"));
        assert!(!is_session_id("Real-Gallium"));
        assert!(!is_session_id("-real-gallium"));
        assert!(!is_session_id("real-gallium-"));
        assert!(!is_session_id("real_gallium"));
        assert!(!is_session_id("real/gallium"));
        assert!(!is_session_id("a".repeat(129).as_str()));
    }

    #[test]
    fn the_session_is_the_lock_the_process_holds_open() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let lock = lock(&config, "real-gallium", 400);
        let table = FakeProcesses::default();
        table.insert(
            400,
            devin_process(1, vec![lock, PathBuf::from("/tmp/other.log")]),
        );
        assert_eq!(
            held_session(&config, &table, 400).as_deref(),
            Some("real-gallium")
        );
        // A process holding no lock names no session, and a file merely
        // living in the directory does not count either.
        table.insert(401, devin_process(1, Vec::new()));
        assert_eq!(held_session(&config, &table, 401), None);
        table.insert(
            402,
            devin_process(1, vec![config.session_locks().join("not-a-lock")]),
        );
        assert_eq!(held_session(&config, &table, 402), None);
    }

    #[test]
    fn a_replaced_lock_names_no_session() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        // A process opened `real-gallium.lock`, then the file was replaced
        // (new inode, new contents naming the pid). The descriptor still
        // lists the old inode's birth; the directory entry's differs, so
        // the hold proves nothing and no session is named.
        let path = lock(&config, "real-gallium", 400);
        let stale = crate::relay::process::OpenedFile {
            birth_ns: crate::relay::process::file_birth_ns(&path).map(|born| born + 1),
            path: path.clone(),
        };
        table.insert(
            400,
            FakeProcess {
                opened_files: Some(vec![stale]),
                ..devin_process(1, vec![path])
            },
        );
        assert_eq!(held_session(&config, &table, 400), None);
        assert!(held_sessions(&config, &table, UID).is_empty());
    }

    #[test]
    fn discovery_lists_only_locks_a_live_devin_process_proves() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let live = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![live]));
        // A stale lock's recorded pid is dead: nothing.
        lock(&config, "stale-session", 499);
        // A lock whose recorded pid belongs to another user: nothing.
        let foreign = lock(&config, "foreign-session", 410);
        table.insert(
            410,
            FakeProcess {
                uid: 502,
                ..devin_process(1, vec![foreign])
            },
        );
        // A lock whose recorded pid is not a Devin binary at all: nothing.
        let hijacked = lock(&config, "hijacked-session", 420);
        table.insert(
            420,
            FakeProcess {
                uid: UID,
                start: 100,
                executable: Some(PathBuf::from("/usr/bin/python3")),
                open_files: vec![hijacked],
                ..FakeProcess::default()
            },
        );
        // A lock whose recorded pid is Devin but holds nothing open —
        // the file's claim alone never lists a session.
        lock(&config, "unheld-session", 430);
        table.insert(430, devin_process(1, Vec::new()));
        // Malformed contents and an invalid id in the name: skipped.
        let dir = config.session_locks();
        std::fs::write(dir.join("broken-session.lock"), "not-a-pid").unwrap();
        std::fs::write(dir.join("bad_id.lock"), "400").unwrap();
        let listed = held_sessions(&config, &table, UID);
        assert_eq!(
            listed,
            vec![HeldSession {
                session_id: "real-gallium".into(),
                pid: 400
            }]
        );
    }

    #[test]
    fn one_process_holding_many_locks_lists_every_session() {
        // Devin Desktop's one `devin acp` multiplexes every session it
        // runs and holds all their locks; discovery must list each one,
        // not only the first descriptor it happens to enumerate.
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let first = lock(&config, "real-gallium", 400);
        let second = lock(&config, "well-apple", 400);
        let table = FakeProcesses::default();
        table.insert(400, devin_process(1, vec![first, second]));
        let listed = held_sessions(&config, &table, UID);
        assert_eq!(listed.len(), 2);
        assert!(listed
            .iter()
            .any(|held| held.session_id == "real-gallium" && held.pid == 400));
        assert!(listed
            .iter()
            .any(|held| held.session_id == "well-apple" && held.pid == 400));
        // A caller under a multiplexed holder cannot be one session, so
        // it is nobody — never the first lock's wearer.
        assert_eq!(held_session(&config, &table, 400), None);
        // Each named session still proves held for sends.
        for id in ["real-gallium", "well-apple"] {
            assert_eq!(
                self::held(&config, &table, UID, id),
                Some(HeldSession {
                    session_id: id.into(),
                    pid: 400
                })
            );
        }
    }

    #[test]
    fn a_reused_pid_without_the_lock_lists_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        // The lock names a pid a different `devin` process now owns, one
        // holding no file: pid reuse cannot resurrect the ended session.
        lock(&config, "real-gallium", 400);
        let table = FakeProcesses::default();
        table.insert(400, devin_process(1, vec![PathBuf::from("/tmp/unrelated")]));
        assert!(held_sessions(&config, &table, UID).is_empty());
    }

    #[test]
    fn the_database_names_and_places_a_live_session() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let held = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![held]));
        std::fs::create_dir_all(config.cli()).unwrap();
        let database = rusqlite::Connection::open(config.cli().join("sessions.db")).unwrap();
        database
            .execute_batch(
                "create table sessions (id text primary key, working_directory text, \
                 last_activity_at integer, title text)",
            )
            .unwrap();
        database
            .execute(
                "insert into sessions values ('real-gallium', '/work/api', 1700000000, 'Fix it')",
                [],
            )
            .unwrap();
        drop(database);
        let listed = discover(&config, &table, UID);
        assert_eq!(listed.len(), 1);
        let row = &listed[0];
        assert_eq!(row.target, Target::new(SessionKind::Devin, "real-gallium"));
        assert_eq!(row.title, "Fix it");
        assert_eq!(row.directory.as_deref(), Some("/work/api"));
        assert_eq!(row.updated_at_ms, Some(1_700_000_000_000));
        assert!(row.live);
    }

    #[test]
    fn a_missing_database_degrades_to_lock_facts() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let held = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![held]));
        let listed = discover(&config, &table, UID);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].title, "real-gallium");
    }

    #[test]
    fn a_send_places_the_inbox_file_once() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let held = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![held]));
        let outcome = send(&config, &table, UID, "real-gallium", "m-1", "hello");
        assert!(matches!(outcome, InjectOutcome::Accepted(_)));
        let placed = config.inbox().join("real-gallium.m-1.msg");
        assert_eq!(std::fs::read_to_string(&placed).unwrap(), "hello");
        // The staged file is private regardless of the process umask.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&placed).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // The staging file never lingers, and the same message settles a
        // second time without a rewrite.
        assert!(!config.inbox().join(".real-gallium.m-1.msg.tmp").exists());
        let outcome = send(&config, &table, UID, "real-gallium", "m-1", "hello");
        assert!(matches!(outcome, InjectOutcome::Accepted(_)));
        assert_eq!(
            std::fs::read_dir(config.inbox())
                .unwrap()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "msg"))
                .count(),
            1
        );
    }

    #[test]
    fn a_send_to_nobody_waits_and_a_bad_id_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        assert!(matches!(
            send(&config, &table, UID, "real-gallium", "m-1", "hello"),
            InjectOutcome::Waiting(_)
        ));
        assert!(matches!(
            send(&config, &table, UID, "not/an-id", "m-1", "hello"),
            InjectOutcome::Refused(_)
        ));
        assert!(!config.inbox().exists());
    }

    fn place(config: &DevinConfig, name: &str, text: &str) {
        std::fs::create_dir_all(config.inbox()).unwrap();
        std::fs::write(config.inbox().join(name), text).unwrap();
    }

    fn settings(config: &DevinConfig) -> DevinSettings {
        DevinSettings::new(config, "/opt/relay/agent-relay-probe devin-hook".into())
    }

    /// Stamps `name`'s mtime at `seconds` past the epoch, so arrival order
    /// — not the message id in the name — is what a drain sorts on.
    fn place_at(config: &DevinConfig, name: &str, text: &str, seconds: u64) {
        place(config, name, text);
        let path = config.inbox().join(name);
        let times = std::fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds));
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(times)
            .unwrap();
    }

    #[test]
    fn the_hook_drains_the_session_inbox_as_context() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        // Later names arrive earlier: ordering is arrival, not message id.
        place_at(&config, "real-gallium.9.msg", "first", 10);
        place_at(&config, "real-gallium.1.msg", "second", 20);
        // Other sessions' files and staging files are never drained.
        place(&config, "other-session.9.msg", "not yours");
        place(&config, ".real-gallium.3.msg.tmp", "partial");
        let (output, consumed) = hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "PostToolUse", "session_id": "real-gallium"}),
        )
        .unwrap();
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("first"));
        assert!(context.find("first").unwrap() < context.find("second").unwrap());
        // The hook owns a durable claim before printing. It is not delivered
        // until the answer is written and `settle` runs, and a racing ACP
        // consumer must not be able to read the original staged file again.
        assert!(!config.inbox().join("real-gallium.9.msg").exists());
        assert!(config.inbox().join("claimed/real-gallium.9.msg").exists());
        settle(&consumed);
        // Consumed files are tombstoned, not deleted: `drained/` proves to
        // a retried `send` that this message id already reached the session.
        let drained = config.inbox().join("drained");
        assert!(drained.join("real-gallium.9.msg").exists());
        assert!(drained.join("real-gallium.1.msg").exists());
        assert!(!config.inbox().join("real-gallium.9.msg").exists());
        assert!(!config.inbox().join("real-gallium.1.msg").exists());
        assert!(config.inbox().join("other-session.9.msg").exists());
        assert!(config.inbox().join(".real-gallium.3.msg.tmp").exists());
        // The next boundary has nothing to say.
        assert!(hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "PostToolUse", "session_id": "real-gallium"}),
        )
        .is_none());
    }

    #[test]
    fn the_hook_blocks_a_stop_but_never_loops() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        place(&config, "real-gallium.1.msg", "ping");
        let (output, _) = hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "Stop", "session_id": "real-gallium"}),
        )
        .unwrap();
        assert_eq!(output["decision"], "block");
        assert!(output["reason"].as_str().unwrap().contains("ping"));
        // stop_hook_active: nothing is said and the file stays queued, so
        // a stop hook cannot call itself and nothing is drained-and-lost.
        place(&config, "real-gallium.2.msg", "again");
        assert!(hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "Stop", "session_id": "real-gallium", "stop_hook_active": true}),
        )
        .is_none());
        assert!(config.inbox().join("real-gallium.2.msg").exists());
        // A non-inject event, a missing payload and a malformed id: quiet.
        for payload in [
            serde_json::json!({"hook_event_name": "SessionEnd", "session_id": "real-gallium"}),
            serde_json::json!({}),
            serde_json::json!({"hook_event_name": "UserPromptSubmit", "session_id": "../etc"}),
        ] {
            assert!(hook_answer(&config, &payload).is_none());
        }
    }

    #[test]
    fn a_retried_handoff_converges_instead_of_staging_twice() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        // The delivery runtime retries an `Accepted` send until the
        // delivery leaves its queue. Between staging and the retry a hook
        // boundary may consume the file — the repeat must prove that, not
        // stage the same DM again.
        place(&config, "real-gallium.m-1.msg", "hello");
        let (_, consumed) = hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "PostToolUse", "session_id": "real-gallium"}),
        )
        .unwrap();
        settle(&consumed);
        // Drained once: a resend reports `Delivered` — the session did see
        // it — and the inbox gains nothing.
        assert!(matches!(
            send(
                &config,
                &FakeProcesses::default(),
                UID,
                "real-gallium",
                "m-1",
                "hello"
            ),
            InjectOutcome::Delivered
        ));
        assert!(!config.inbox().join("real-gallium.m-1.msg").exists());
        // Still staged but not yet drained: the same handoff, no rewrite.
        place(&config, "real-gallium.m-2.msg", "again");
        assert!(matches!(
            send(
                &config,
                &FakeProcesses::default(),
                UID,
                "real-gallium",
                "m-2",
                "again"
            ),
            InjectOutcome::Accepted(_)
        ));
        assert_eq!(
            std::fs::read_to_string(config.inbox().join("real-gallium.m-2.msg")).unwrap(),
            "again"
        );
    }

    #[test]
    fn sanitised_ids_cannot_share_a_staged_name() {
        // Distinct message ids that sanitise alike must not dedupe
        // together — each stages under its own name.
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let held = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![held]));
        send(&config, &table, UID, "real-gallium", "a/b", "one");
        send(&config, &table, UID, "real-gallium", "a:b", "two");
        let staged: Vec<_> = std::fs::read_dir(config.inbox())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().into_string().unwrap())
            .filter(|name| name.ends_with(".msg"))
            .collect();
        assert_eq!(staged.len(), 2, "{staged:?}");
    }

    /// The question hook: one `ask_user_question` group with a longer
    /// timeout beside the person's own PreToolUse hooks; an install from
    /// before it gains it on reclaim; off takes only ours out.
    #[test]
    fn the_question_hook_comes_with_the_hooks_and_with_an_upgrade() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let theirs = serde_json::json!({"matcher": "exec", "hooks": [{"type": "command",
            "command": "./scripts/check.sh", "timeout": 5}]});
        std::fs::write(
            config.config_file(),
            serde_json::json!({"hooks": {"PreToolUse": [theirs]}}).to_string(),
        )
        .unwrap();
        let settings = settings(&config);
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap()
        };
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        let written = read();
        assert_eq!(
            written["hooks"][QUESTION_EVENT],
            serde_json::json!([theirs, settings.question_entry()])
        );
        assert_eq!(settings.question_entry()["matcher"], "^ask_user_question$");
        assert_eq!(settings.question_entry()["hooks"][0]["timeout"], 30);
        assert!(!settings.missing_question_hook());
        // An install from before the question hook: reclaim adds it and
        // keeps everything else.
        let mut older = written.clone();
        older["hooks"][QUESTION_EVENT] = serde_json::json!([theirs]);
        std::fs::write(config.config_file(), older.to_string()).unwrap();
        assert!(settings.missing_question_hook());
        settings.reclaim();
        let upgraded = read();
        assert_eq!(
            upgraded["hooks"][QUESTION_EVENT],
            written["hooks"][QUESTION_EVENT]
        );
        for event in HOOK_EVENTS {
            assert_eq!(upgraded["hooks"][event], written["hooks"][event], "{event}");
        }
        // Off: the delivery hooks go and the setting reads off, but the
        // question hook stays beside the person's own, and reclaim keeps
        // exactly one.
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        let off = serde_json::json!([theirs, settings.question_entry()]);
        assert_eq!(read()["hooks"][QUESTION_EVENT], off);
        for event in HOOK_EVENTS {
            assert!(read()["hooks"].get(event).is_none(), "{event}");
        }
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
        settings.reclaim();
        assert_eq!(read()["hooks"][QUESTION_EVENT], off);
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
    }

    /// A profile build (`Agent Relay Alpha Helper`) finds its own question
    /// hook: reclaim run again and again keeps exactly one, and a config a
    /// build used to fill with copies is brought back to one, the person's
    /// own groups kept.
    #[test]
    fn a_profile_build_keeps_one_question_hook() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let settings = DevinSettings::new(
            &config,
            "'/Applications/Agent Relay Alpha.app/Contents/Helpers/Agent Relay Alpha Helper' devin-hook"
                .into(),
        );
        let read = || -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(config.config_file()).unwrap()).unwrap()
        };
        for _ in 0..5 {
            settings.reclaim();
        }
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        let theirs = serde_json::json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "echo hi"}]});
        let mut piled = read();
        piled["hooks"][QUESTION_EVENT] = serde_json::json!([
            settings.question_entry(),
            theirs,
            settings.question_entry(),
            settings.question_entry()
        ]);
        std::fs::write(config.config_file(), piled.to_string()).unwrap();
        assert!(settings.missing_question_hook(), "copies are fixed");
        settings.reclaim();
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry(), theirs])
        );
        assert!(!settings.missing_question_hook());
    }

    /// The question hook's command ends in a guard that turns an older
    /// helper's exit 2 (Devin's "block") into 1 (only logged), and stays
    /// ours, so a later build still finds and replaces it.
    #[test]
    fn the_question_hook_cannot_block_devin_after_a_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let settings = settings(&config);
        let entry = settings.question_entry();
        let command = entry["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(
            command,
            format!("/opt/relay/agent-relay-probe devin-hook {QUESTION_FLAG} {QUESTION_GUARD}")
        );
        assert!(settings.is_ours(command));
        assert!(settings.is_a_question_hook(&entry));
        // The unguarded form an earlier build of this change wrote is ours too.
        assert!(settings.is_ours(&format!(
            "/opt/relay/agent-relay-probe devin-hook {QUESTION_FLAG}"
        )));
        // A guard alone does not make a foreign command ours.
        assert!(!settings.is_ours("echo devin-hook || exit 1"));
        #[cfg(unix)]
        {
            // As Devin runs it, through a shell: a helper that exits 2 ends 1.
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("sh -c 'exit 2' {QUESTION_GUARD}"))
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(1));
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("true {QUESTION_GUARD}"))
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(0));
        }
    }

    /// Where Devin has run and its delivery hooks were never turned on,
    /// reclaim puts the question hook alone in its config: the setting still
    /// reads off, and the person's other settings stay.
    #[test]
    fn the_question_hook_goes_in_without_the_delivery_hooks() {
        use crate::relay::agents::SettingsExtension;
        let config_at = config;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let settings = settings(&config);
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap()
        };
        // No config at all.
        assert!(settings.missing_question_hook());
        settings.reclaim();
        assert_eq!(
            read(),
            serde_json::json!({"hooks": {QUESTION_EVENT: [settings.question_entry()]}})
        );
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
        assert!(!settings.missing_question_hook());
        settings.reclaim();
        assert_eq!(read()["hooks"][QUESTION_EVENT].as_array().unwrap().len(), 1);
        // A config with the person's own settings and no hooks.
        std::fs::write(
            config.config_file(),
            serde_json::json!({"devin": {"org_id": "org-1"}}).to_string(),
        )
        .unwrap();
        settings.reclaim();
        assert_eq!(read()["devin"]["org_id"], "org-1");
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        // Turned on, then off: back to the question hook alone.
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(true));
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        assert_eq!(
            read(),
            serde_json::json!({"devin": {"org_id": "org-1"},
                "hooks": {QUESTION_EVENT: [settings.question_entry()]}})
        );
        // Another build's question hook, current or an earlier build's
        // plain `devin-hook` group, counts: reclaim neither joins nor
        // replaces it, so two builds never take turns rewriting the file.
        let other = DevinSettings::new(
            &config,
            DevinSettings::command_for(Path::new("/opt/other/agent-relay-probe")),
        );
        let plain = serde_json::json!({"matcher": QUESTION_MATCHER,
            "hooks": [{"type": "command", "command": other.command, "timeout": 30}]});
        for theirs in [other.question_entry(), plain] {
            let mut file = read();
            file["hooks"][QUESTION_EVENT] = serde_json::json!([theirs]);
            std::fs::write(config.config_file(), file.to_string()).unwrap();
            let before = std::fs::read(config.config_file()).unwrap();
            assert!(!settings.missing_question_hook());
            assert!(!other.missing_question_hook());
            settings.reclaim();
            other.reclaim();
            assert_eq!(std::fs::read(config.config_file()).unwrap(), before);
        }
        // Another Agent Relay holding the config lock holds this one's
        // write back, and the next reclaim, once it is free, still finds one
        // question hook.
        let mut file = read();
        file["hooks"]
            .as_object_mut()
            .unwrap()
            .remove(QUESTION_EVENT);
        std::fs::write(config.config_file(), file.to_string()).unwrap();
        {
            let _other = other.config_lock().unwrap();
            assert!(settings.add_question_hook_to_file().is_err());
            assert!(settings.missing_question_hook());
            other.add_question_hook_to_file().unwrap_err();
        }
        other.add_question_hook_to_file().unwrap();
        settings.add_question_hook_to_file().unwrap();
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([other.question_entry()]),
            "the second write re-read the file under the lock"
        );
        // Turning the delivery hooks on or off is this build's own act: it
        // replaces every Agent Relay hook with its own, as it always has.
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        // Where Devin never ran, nothing is written.
        let elsewhere = tempfile::tempdir().unwrap();
        let never = config_at(elsewhere.path());
        self::settings(&never).reclaim();
        assert!(!never.config_file().exists());
    }

    /// A core `relay init` manages writes Devin's config only once Devin is
    /// chosen: `relay init --tools claude` on a computer where Devin has run
    /// leaves `~/.config/devin` as it was. Turned on, the question hook comes
    /// with the delivery hooks and reclaim keeps it there.
    #[test]
    fn a_cli_managed_core_leaves_devin_alone_until_it_is_chosen() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let settings = settings(&config).with_question_hook_unasked(false);
        settings.reclaim();
        assert!(!config.config_file().exists(), "reclaim wrote config.json");
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));

        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap()
        };
        // Another process took the question hook out: reclaim puts it back.
        let mut file = read();
        let groups = file["hooks"][QUESTION_EVENT].as_array_mut().unwrap();
        groups.retain(|group| !settings.is_a_question_hook(group));
        std::fs::write(config.config_file(), file.to_string()).unwrap();
        assert!(settings.missing_question_hook());
        settings.reclaim();
        assert!(!settings.missing_question_hook());
        // Turned off, every hook of this build's goes, the question hook
        // too, and reclaim does not bring it back.
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        settings.reclaim();
        assert!(!std::fs::read_to_string(config.config_file())
            .unwrap()
            .contains(HOOK_SUBCOMMAND));
        // A reclaim that saw delivery on before it was turned off rechecks
        // under the lock and writes nothing.
        settings.add_question_hook_to_file().unwrap();
        assert!(!std::fs::read_to_string(config.config_file())
            .unwrap()
            .contains(HOOK_SUBCOMMAND));
    }

    /// Reclaim adds the question hook in place: the person's own hooks and
    /// this build's keep their order. A PreToolUse value that is one group
    /// is merged into a list that keeps it first; any other value that is
    /// not a list keeps direct delivery working without the question hook.
    #[test]
    fn the_question_hook_is_best_effort_and_keeps_the_order() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let settings = settings(&config);
        let ours = serde_json::json!({"matcher": "", "hooks": [{"type": "command",
            "command": settings.command, "timeout": 10}]});
        let theirs = serde_json::json!({"matcher": "", "hooks": [{"type": "command",
            "command": "/usr/bin/echo hi"}]});
        let before = serde_json::json!({"hooks": {"Stop": [ours, theirs]}});
        std::fs::write(config.config_file(), before.to_string()).unwrap();
        settings.reclaim();
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap();
        assert_eq!(
            after["hooks"]["Stop"], before["hooks"]["Stop"],
            "order kept"
        );
        assert_eq!(
            after["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap()
        };
        // One group, or null: merged, the person's group kept first.
        let group = serde_json::json!({"matcher": "exec", "hooks": [{"type": "command",
            "command": "./scripts/check.sh"}]});
        for (value, merged) in [
            (
                group.clone(),
                serde_json::json!([group, settings.question_entry()]),
            ),
            (
                serde_json::Value::Null,
                serde_json::json!([settings.question_entry()]),
            ),
        ] {
            std::fs::write(
                config.config_file(),
                serde_json::json!({"hooks": {"PreToolUse": value}}).to_string(),
            )
            .unwrap();
            assert!(settings.missing_question_hook());
            settings.reclaim();
            assert_eq!(read()["hooks"]["PreToolUse"], merged);
            settings
                .set(SETTING, &serde_json::json!(true))
                .unwrap()
                .unwrap();
            assert_eq!(read()["hooks"]["PreToolUse"], merged, "one question hook");
            assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(true));
        }
        // Neither a list nor a group: the hooks still turn on, without the
        // question hook.
        std::fs::write(
            config.config_file(),
            serde_json::json!({"hooks": {"PreToolUse": "odd"}}).to_string(),
        )
        .unwrap();
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        assert_eq!(read()["hooks"]["PreToolUse"], "odd");
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(true));
        assert!(
            !settings.missing_question_hook(),
            "reclaim does not loop on it"
        );
    }

    /// Only a question that went to the inbox blocks the tool, in Devin's
    /// own shape; every other answer lets Devin show it.
    #[test]
    fn only_a_sent_question_blocks_devins_tool() {
        let sent = serde_json::json!({"ok": true, "data": {"escalated": true, "ref": "q1",
            "inbox": "triage", "reason": "Sent to @triage as q1."}});
        assert_eq!(
            question_hook_output(200, sent.to_string().as_bytes()),
            Some(serde_json::json!({"decision": "block", "reason": "Sent to @triage as q1."}))
        );
        for (status, body) in [
            (
                200,
                serde_json::json!({"ok": true, "data": {"escalated": false}}).to_string(),
            ),
            (
                200,
                serde_json::json!({"ok": true, "data": {"escalated": false, "error": "x"}})
                    .to_string(),
            ),
            (
                404,
                serde_json::json!({"ok": false, "error": {"code": "x"}}).to_string(),
            ),
            (400, "not json".to_string()),
        ] {
            assert_eq!(
                question_hook_output(status, body.as_bytes()),
                None,
                "{body}"
            );
        }
    }

    #[test]
    fn the_setting_installs_only_its_own_hooks() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        std::fs::write(
            config.config_file(),
            r#"{"theme_mode":"dark","hooks":{"UserPromptSubmit":[{"matcher":"","hooks":[{"type":"command","command":"/usr/bin/echo hi"},{"type":"command","command":"/usr/bin/echo devin-hook"}]}]}}"#,
        )
        .unwrap();
        let settings = settings(&config);
        // get() reads the file: off before install.
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
        // Offered in Sessions, never turned on silently.
        assert!(settings.default_on().is_empty());
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(true));
        assert!(settings.default_on().is_empty());
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap();
        // Each inject event carries exactly one of our commands, and the
        // user's echo hooks survived on UserPromptSubmit — including the
        // one whose arguments merely spell our subcommand.
        for event in HOOK_EVENTS {
            let commands: Vec<&str> = written["hooks"][event]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|group| group["hooks"].as_array().unwrap().iter())
                .filter_map(|hook| hook["command"].as_str())
                .collect();
            assert_eq!(
                commands
                    .iter()
                    .filter(|command| command.contains("agent-relay-probe"))
                    .count(),
                1,
                "{event}"
            );
        }
        assert!(written["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains("echo devin-hook"));
        assert!(written["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains("echo hi"));
        assert_eq!(written["theme_mode"], "dark");
        // Off keeps the user's hooks, and a second off is a no-op.
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap();
        // Off removes our delivery hooks everywhere; the question hook alone
        // stays.
        for event in HOOK_EVENTS {
            assert!(
                !written["hooks"][event]
                    .to_string()
                    .contains("agent-relay-probe"),
                "{event}"
            );
        }
        assert_eq!(
            written["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        assert!(written["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains("echo hi"));
        // The user's own `echo devin-hook` is foreign, so it stays.
        assert!(written["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains("echo devin-hook"));
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
    }

    #[test]
    fn bundled_mac_helpers_enable_idempotently_and_can_be_turned_off() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let executable = temp
            .path()
            .join("App.app/Contents/Helpers")
            .join("Agent Relay Helper");
        let settings = DevinSettings::new(&config, DevinSettings::command_for(&executable));
        // Existing installs can already contain duplicate hooks from repeated clicks.
        let mut object = serde_json::Map::new();
        settings.install_into(&mut object).unwrap();
        settings.install_into(&mut object).unwrap();
        object.insert("theme_mode".into(), serde_json::json!("dark"));
        std::fs::create_dir_all(&config.config_dir).unwrap();
        std::fs::write(config.config_file(), serde_json::to_vec(&object).unwrap()).unwrap();
        for _ in 0..2 {
            settings
                .set(SETTING, &serde_json::json!(true))
                .unwrap()
                .unwrap();
            assert_eq!(settings.get()[SETTING], true);
            let object = settings.read_object().unwrap();
            for event in HOOK_EVENTS {
                assert_eq!(
                    object["hooks"][event].as_array().unwrap().len(),
                    1,
                    "{event}"
                );
            }
            assert_eq!(object["theme_mode"], "dark");
        }
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        assert_eq!(settings.get()[SETTING], false);
        assert_eq!(
            settings.read_object().unwrap()["hooks"],
            serde_json::json!({QUESTION_EVENT: [settings.question_entry()]}),
            "off keeps the question hook alone"
        );
    }

    #[test]
    fn the_setting_fails_closed_on_an_unreadable_config() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        std::fs::write(config.config_file(), "{ not json").unwrap();
        let settings = settings(&config);
        let error = settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap_err();
        assert!(error.contains("left unchanged"));
        // The file is untouched, and the read reports the hook as off
        // rather than pretending it was installed.
        assert_eq!(
            std::fs::read_to_string(config.config_file()).unwrap(),
            "{ not json"
        );
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
    }

    #[test]
    fn the_setting_ignores_foreign_commands() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let settings = settings(&config);
        assert!(settings.is_ours("/opt/relay/agent-relay-probe devin-hook"));
        assert!(settings.is_ours("'/opt/relay dir/agent-relay-probe' devin-hook"));
        assert!(!settings.is_ours("/home/user/.config/devin/relay-hook.py"));
        // A command whose arguments merely spell the subcommand — an echo,
        // a wrapper script, some other binary — is the user's, never ours.
        assert!(!settings.is_ours("echo devin-hook"));
        assert!(!settings.is_ours("/opt/relay/probe devin-hook"));
        assert!(!settings.is_ours("sh -c 'agent-relay-probe devin-hook'"));
        // The earlier `<executable> relay devin-hook` form is ours, so setup
        // replaces it; a foreign command spelling it is still the user's.
        assert!(settings.is_ours("/opt/relay/agent-relay-probe relay devin-hook"));
        assert!(settings.is_ours(
            "'/Applications/Agent Relay.app/Contents/Helpers/Agent Relay Helper' relay devin-hook"
        ));
        assert!(!settings.is_ours("echo relay devin-hook"));
        // Legacy pre-upgrade `--dev` and `Agent Relay Dev Helper` commands are
        // still recognized so turning hooks off or reinstalling cleans them up.
        assert!(settings.is_ours("/opt/relay/agent-relay-probe devin-hook --dev"));
        assert!(settings.is_ours(
            "'/Applications/Agent Relay Dev.app/Contents/Helpers/Agent Relay Dev Helper' devin-hook --dev"
        ));
        assert!(!settings.is_ours("/opt/probe devin-hook --dev"));
        // The question hook's own command is ours; a build from before it
        // (which matched `devin-hook` alone) does not count it as delivery.
        let question = settings.question_entry()["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            question.ends_with(" devin-hook --question || exit 1"),
            "{question}"
        );
        assert!(settings.is_ours(&question));
        assert!(!hook_command::is_ours_running(&question, HOOK_SUBCOMMAND));
        assert!(!settings.is_ours("echo devin-hook --question"));
        assert!(!settings.is_ours("/opt/relay/agent-relay-probe devin-hook--question"));
        assert!(!settings.is_ours("/opt/relay/agent-relay-probe devin-hook --dev --dev"));
    }

    #[test]
    fn turning_off_or_reinstalling_cleans_up_legacy_dev_hooks() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let legacy = "'/Applications/Agent Relay Dev.app/Contents/Helpers/Agent Relay Dev Helper' devin-hook --dev";
        let mut hooks = serde_json::Map::new();
        for event in HOOK_EVENTS {
            hooks.insert(
                (*event).into(),
                serde_json::json!([{"hooks": [{"type": "command", "command": legacy}]}]),
            );
        }
        std::fs::write(
            config.config_file(),
            serde_json::to_vec(&serde_json::json!({"hooks": hooks, "theme_mode": "dark"})).unwrap(),
        )
        .unwrap();
        let settings = settings(&config);
        assert_eq!(settings.get()[SETTING], true);
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        let replaced = settings.read_object().unwrap();
        for event in HOOK_EVENTS {
            let entries = replaced["hooks"][event].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{event}");
            assert_eq!(entries[0]["hooks"][0]["command"], settings.command);
        }
        // Turning off removes a legacy entry directly too.
        std::fs::write(
            config.config_file(),
            serde_json::to_vec(&serde_json::json!({"hooks": hooks, "theme_mode": "dark"})).unwrap(),
        )
        .unwrap();
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        assert_eq!(settings.get()[SETTING], false);
        assert_eq!(
            settings.read_object().unwrap()["hooks"],
            serde_json::json!({QUESTION_EVENT: [settings.question_entry()]}),
            "off keeps the question hook alone"
        );
    }

    /// A symlink whose target is a `pipe:[N]` name, like `/proc/pid/fd`
    /// entries give `readlink` on Linux.
    fn pipe_link(dir: &Path, name: &str, inode: u64) {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(format!("pipe:[{inode}]"), &path).unwrap();
    }

    #[test]
    fn inject_fd_finds_the_parents_write_end_by_pipe_inode() {
        let temp = tempfile::tempdir().unwrap();
        let proc = temp.path().join("proc");
        pipe_link(&proc, "50/fd/0", 1234);
        pipe_link(&proc, "40/fd/7", 1234);
        pipe_link(&proc, "40/fd/9", 9999);
        let table = FakeProcesses::default();
        table.insert(50, devin_process(40, Vec::new()));
        assert_eq!(inject_fd(&proc, &table, 50), Some(proc.join("40/fd/7")));
    }

    #[test]
    fn inject_fd_yields_nothing_without_a_matching_parent_fd() {
        let temp = tempfile::tempdir().unwrap();
        let proc = temp.path().join("proc");
        pipe_link(&proc, "50/fd/0", 1234);
        pipe_link(&proc, "40/fd/7", 9999);
        let table = FakeProcesses::default();
        table.insert(50, devin_process(40, Vec::new()));
        assert_eq!(inject_fd(&proc, &table, 50), None);
        // stdin that is not a pipe, a vanished parent and a parentless acp
        // all take the inbox route.
        std::fs::remove_file(proc.join("50/fd/0")).unwrap();
        std::fs::write(proc.join("50/fd/0"), "x").unwrap();
        assert_eq!(inject_fd(&proc, &table, 50), None);
        table.insert(51, devin_process(0, Vec::new()));
        assert_eq!(inject_fd(&proc, &table, 51), None);
    }

    #[test]
    fn pipe_prompt_writes_one_framed_prompt_under_pipe_buf() {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);
        let path = PathBuf::from(format!("/dev/fd/{write_fd}"));
        pipe_prompt(&path, "tested-cardboard", "msg-1", "wake up").unwrap();
        unsafe { libc::close(write_fd) };
        let mut frame = String::new();
        use std::io::Read;
        use std::os::unix::io::FromRawFd;
        unsafe { std::fs::File::from_raw_fd(read_fd) }
            .read_to_string(&mut frame)
            .unwrap();
        assert!(frame.len() <= PIPE_PROMPT_MAX);
        let value: serde_json::Value = serde_json::from_str(frame.trim_end()).unwrap();
        assert_eq!(value["method"], "session/prompt");
        assert_eq!(value["id"], "relay-msg-1");
        assert_eq!(value["params"]["sessionId"], "tested-cardboard");
        assert_eq!(value["params"]["prompt"][0]["text"], "wake up");

        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let path = PathBuf::from(format!("/dev/fd/{}", fds[1]));
        let long = "x".repeat(PIPE_PROMPT_MAX);
        assert!(pipe_prompt(&path, "s", "m", &long).is_err());
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn settle_handles_legacy_inbox_migrated_to_inbox_d() {
        let home = tempfile::tempdir().unwrap();
        let config = DevinConfig::from_env(&|_| None, home.path());
        let legacy_inbox = config.data_dir.join("relay").join("inbox-dev.d");
        std::fs::create_dir_all(&legacy_inbox).unwrap();
        let session = "tested-cardboard";
        let file_name = format!("{session}.msg-1.msg");
        std::fs::write(legacy_inbox.join(&file_name), "hello from dev").unwrap();

        let payload = serde_json::json!({
            "hook_event_name": "Stop",
            "session_id": session,
        });
        let (output, consumed) = hook_answer_in(&legacy_inbox, &payload).unwrap();
        assert_eq!(output["decision"], "block");
        assert_eq!(
            consumed,
            vec![legacy_inbox.join("claimed").join(&file_name)]
        );

        // Simulate Dev startup migrating `inbox-dev.d` -> `inbox.d` while the
        // hook still holds the pre-migration path to settle.
        let current_inbox = config.inbox();
        std::fs::rename(&legacy_inbox, &current_inbox).unwrap();

        settle(&consumed);

        assert!(!legacy_inbox.exists());
        assert!(!current_inbox.join(&file_name).exists());
        assert!(current_inbox.join(DRAINED_DIR).join(&file_name).is_file());
        assert!(hook_answer(&config, &payload).is_none());
    }
}
