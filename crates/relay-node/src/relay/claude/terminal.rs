//! Claude Code terminal sessions, their registry, and inbox frame delivery.

use super::{clear, inbox_socket, is_paseo_chat, ClaudeConfig};
use crate::relay::contract::agents::SessionHolder;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::{claude_start_matches, ProcessTable};
use crate::relay::sessions::UnreadableSessionFile;
use crate::relay::store::{is_uuid, random_uuid};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

/// The inbox wire version this core speaks. A session advertising anything
/// else is left alone rather than guessed at.
pub const KNOWN_PEER_PROTOCOL: i64 = 1;

/// Claude Code refuses an inbox line past about a million characters; this
/// is kept a little under and applies to the whole serialized line.
pub const MAX_LINE_BYTES: usize = 1_000_000;

/// How long a write to an inbox socket may block.
pub(super) const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the session gets to read both lines before the socket closes.
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// A Claude Code session running in a terminal, as its registry entry
/// records it. The session id outlives the process; the pid and socket are
/// looked up again at delivery time, so a resumed session still receives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalSession {
    pub session_id: String,
    pub pid: i32,
    pub socket_path: PathBuf,
    /// The inbox wire version; only `KNOWN_PEER_PROTOCOL` is spoken.
    pub peer_protocol: i64,
    /// When the process started, as Claude Code recorded it: clock ticks
    /// since boot on Linux, a UTC `ctime` string on macOS.
    pub proc_start: Option<String>,
    pub cwd: Option<String>,
    pub name: Option<String>,
    /// `idle`, `shell` or `busy`, when the session records it (`status`).
    pub status: Option<String>,
    /// Who started the session, such as `claude-desktop` for a Claude app chat.
    pub entrypoint: Option<String>,
    /// `interactive` for a chat a person types in.
    pub kind: Option<String>,
    /// When the registry entry was last written.
    pub updated_at_ms: Option<i64>,
    /// The registry the entry is in, where its `<pid>.<hash>.key` is too:
    /// `None` for the configured one (`ClaudeConfig::registry`).
    pub registry: Option<PathBuf>,
}

impl TerminalSession {
    /// Decodes one `<pid>.json` registry record. Lenient, since the file is
    /// Claude Code's: bytes after the record are ignored (see
    /// `first_value`), unknown fields are ignored, and a record without
    /// what a delivery needs (a UUID session id, a pid, a socket) is `None`.
    pub fn decode(data: &[u8]) -> Option<TerminalSession> {
        TerminalSession::decode_value(&first_value(data).ok()?)
    }

    fn decode_value(record: &Value) -> Option<TerminalSession> {
        let session_id = record["sessionId"].as_str().filter(|id| is_uuid(id))?;
        let pid = record["pid"]
            .as_i64()
            .filter(|pid| *pid > 0)
            .and_then(|pid| i32::try_from(pid).ok())?;
        let socket_path = record["messagingSocketPath"]
            .as_str()
            .filter(|p| !p.is_empty())?;
        let text = |key: &str| record[key].as_str().map(str::to_string);
        Some(TerminalSession {
            session_id: session_id.to_string(),
            pid,
            socket_path: PathBuf::from(socket_path),
            peer_protocol: record["peerProtocol"].as_i64().unwrap_or(0),
            proc_start: recorded_start(&record["procStart"]),
            cwd: text("cwd"),
            name: text("name"),
            status: text("status"),
            entrypoint: text("entrypoint"),
            kind: text("kind"),
            updated_at_ms: None,
            registry: None,
        })
    }

    /// A start time is recorded, so a caller can be matched to it. Without
    /// one, the relay-send socket can never tell this session from a
    /// recycled pid, so the session is not told how to reply.
    pub fn can_reply(&self) -> bool {
        self.proc_start.is_some()
    }

    pub fn speaks_known_protocol(&self) -> bool {
        self.peer_protocol == KNOWN_PEER_PROTOCOL
    }

    /// A short name for lists: the session's own name, else its directory's
    /// last component, else its id.
    pub fn display_name(&self) -> String {
        if let Some(name) = self.name.as_deref().filter(|n| !n.is_empty()) {
            return name.to_string();
        }
        self.cwd
            .as_deref()
            .and_then(|cwd| Path::new(cwd).file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.session_id.clone())
    }
}

/// `procStart` as text: a string on macOS, and a string or a number of
/// clock ticks on Linux.
fn recorded_start(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Whether the registry entry belongs to a process running now. The pid
/// alone is not enough: pids are reused, and a recycled one would take a
/// teammate's message into an unrelated process. An entry with no recorded
/// start is taken on its pid (and can never be replied from; see
/// `TerminalSession::can_reply`).
pub fn is_alive(table: &dyn ProcessTable, session: &TerminalSession) -> bool {
    let Some(process) = table
        .process(session.pid)
        .filter(|_| !table.zombie(session.pid))
    else {
        return false;
    };
    match &session.proc_start {
        None => true,
        Some(recorded) => claude_start_matches(table.start_clock(), recorded, &process),
    }
}

/// The first JSON value in a file of Claude Code's, ignoring whatever
/// follows it. Claude Code rewrites its registry files in place, so an
/// interrupted write (a full disk, say) can leave stray bytes after a
/// complete record; the record still names its session.
fn first_value(data: &[u8]) -> Result<Value, serde_json::Error> {
    serde_json::Deserializer::from_slice(data)
        .into_iter::<Value>()
        .next()
        .unwrap_or_else(|| serde_json::from_slice(data))
}

/// Claude Code's session registry as read now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Registry {
    /// Live sessions (pid alive and start time matching), newest first.
    pub sessions: Vec<TerminalSession>,
    /// `<pid>.json` files that do not parse although the process they name
    /// is the running session: a `<pid>.<hash>.key` of the same pid records
    /// that process's start time. Such a session is not in `sessions`.
    pub unreadable: Vec<UnreadableSessionFile>,
}

/// Brings a Claude login that joined the watched folders since the last
/// look (a running session's `CLAUDE_CONFIG_DIR`, a folder added or shared
/// again) in line with direct delivery, as the core does at start: without
/// it such a login would hold relayed messages until the next restart.
fn follow_new_logins(config: &ClaudeConfig) {
    static KNOWN: Mutex<Option<HashMap<PathBuf, Vec<PathBuf>>>> = Mutex::new(None);
    let homes = config.dirs.extra_homes(&config.home);
    {
        let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        let known = known.get_or_insert_with(HashMap::new);
        let before = known.insert(config.home.clone(), homes.clone());
        // The first look follows too: the scan just before it may have
        // recorded a folder the core's start did not know.
        if before.is_some_and(|before| homes.iter().all(|home| before.contains(home))) {
            return;
        }
    }
    let _ = crate::relay::claude_settings::ClaudeSettings::new(config).follow_default();
}

/// Reads Claude Code's session registry.
pub fn registry(config: &ClaudeConfig, table: &dyn ProcessTable) -> Registry {
    config.dirs.remember_running(table);
    follow_new_logins(config);
    let registry = read_registry(config, table);
    clear::remember_processes(&registry.sessions);
    registry
}

/// Reads Claude Code's session registry without [`registry`]'s
/// bookkeeping: it records no running login, follows no new one and
/// remembers no process, so a short-lived hook process can read it without
/// changing anything.
pub fn read_registry(config: &ClaudeConfig, table: &dyn ProcessTable) -> Registry {
    let mut registry = Registry::default();
    let configured = config.registry();
    for (directory, path) in config
        .registries()
        .into_iter()
        .flat_map(|directory| {
            sorted_entries(&directory)
                .into_iter()
                .map(move |path| (directory.clone(), path))
        })
        .filter(|(_, path)| path.extension().is_some_and(|e| e == "json"))
    {
        let record = std::fs::read(&path)
            .map_err(|error| error.to_string())
            .and_then(|data| first_value(&data).map_err(|error| error.to_string()));
        match record {
            Ok(record) => {
                let Some(mut session) = TerminalSession::decode_value(&record) else {
                    continue;
                };
                session.updated_at_ms = modified_ms(&path);
                session.registry = (directory != configured).then(|| directory.clone());
                if is_alive(table, &session) {
                    // One entry per process. A stale entry without a start
                    // time passes `is_alive` by pid alone, so one whose start
                    // time matches wins over it, in whichever login it is.
                    match registry
                        .sessions
                        .iter()
                        .position(|other| other.pid == session.pid)
                    {
                        None => registry.sessions.push(session),
                        Some(index)
                            if registry.sessions[index].proc_start.is_none()
                                && session.proc_start.is_some() =>
                        {
                            registry.sessions[index] = session;
                        }
                        Some(_) => {}
                    }
                }
            }
            Err(error) => {
                let Some(pid) = registry_pid(&path) else {
                    continue;
                };
                if key_names_running_process(&directory, table, pid) {
                    registry
                        .unreadable
                        .push(UnreadableSessionFile { path, pid, error });
                }
            }
        }
    }
    registry.sessions.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then(a.pid.cmp(&b.pid))
    });
    registry
}

/// Live Claude Code terminal sessions (pid alive and start time matching),
/// newest first.
pub fn terminal_sessions(config: &ClaudeConfig, table: &dyn ProcessTable) -> Vec<TerminalSession> {
    registry(config, table).sessions
}

/// The pid a `<pid>.json` registry file is named after.
fn registry_pid(path: &Path) -> Option<i32> {
    path.file_stem()?
        .to_str()?
        .parse::<i32>()
        .ok()
        .filter(|pid| *pid > 0)
}

/// The `<pid>.<hash>.key` records of `pid`, each as its JSON value.
fn key_records(registry: &Path, pid: i32) -> Vec<Value> {
    let prefix = format!("{pid}.");
    sorted_entries(registry)
        .into_iter()
        .filter(|path| {
            path.extension().is_some_and(|e| e == "key")
                && path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
        })
        .filter_map(|path| first_value(&std::fs::read(path).ok()?).ok())
        .collect()
}

/// Whether a key of `pid` records the start time of the process running
/// as `pid` now, so a file named after that pid is the running session's
/// and not one left by an earlier process the pid was recycled from.
fn key_names_running_process(registry: &Path, table: &dyn ProcessTable, pid: i32) -> bool {
    let Some(process) = table.process(pid) else {
        return false;
    };
    key_records(registry, pid).iter().any(|record| {
        recorded_start(&record["procStart"])
            .is_some_and(|start| claude_start_matches(table.start_clock(), &start, &process))
    })
}

/// The live session with this id, looked up afresh: its pid and socket
/// change when it is resumed in a new process.
pub fn terminal_session(
    config: &ClaudeConfig,
    table: &dyn ProcessTable,
    session_id: &str,
) -> Option<TerminalSession> {
    terminal_sessions(config, table)
        .into_iter()
        .filter(|s| s.session_id == session_id)
        .min_by_key(|s| s.proc_start.is_none())
}

/// What holds a terminal session's transcript. A registry entry is read
/// only once `is_alive` has proved its process (pid and recorded start),
/// so the entry is the holder; which kind of holder it is, the entry
/// itself records, in the field Claude Code's own handoff reads to decide
/// whether a session is already taken. The process's command cannot
/// answer this: a chat hosted in another app (Conductor, Paseo, Claude
/// Desktop) runs a structured pipe and is still a session a person types
/// in, and records itself `interactive`. An entry too old to record a
/// kind is taken as interactive, so no action that works is hidden on a
/// guess. [`is_interactive_terminal`] answers a different question — may
/// this session be put on the relay without being asked — and keeps its
/// own evidence.
pub fn holder(session: &TerminalSession) -> SessionHolder {
    match session.kind.as_deref().filter(|kind| !kind.is_empty()) {
        Some("interactive") | None => SessionHolder::Interactive,
        Some(_) => SessionHolder::Background,
    }
}

/// Whether a live registry entry is a conversational Claude Code terminal,
/// rather than an Agent SDK, `claude -p`, or structured pipe run. Those
/// automation modes publish the same session records as the interactive UI,
/// so the process command and terminal attachment are the deciding evidence.
pub fn is_interactive_terminal(table: &dyn ProcessTable, session: &TerminalSession) -> bool {
    if session
        .name
        .as_deref()
        .is_some_and(|name| name.to_lowercase().starts_with("sdk-"))
    {
        return false;
    }
    is_interactive_process(table, session.pid)
}

/// Whether the Claude Code process `pid` is one a person is typing in: its
/// command is not `-p`/`--print` or a structured JSON pipe, and it is
/// attached to a terminal. [`is_interactive_terminal`] adds the session-name
/// check for registry entries.
pub fn is_interactive_process(table: &dyn ProcessTable, pid: i32) -> bool {
    let arguments = table.arguments(pid);
    if arguments.is_empty() {
        return false;
    }
    let lowered: Vec<String> = arguments.iter().map(|arg| arg.to_lowercase()).collect();
    if lowered
        .iter()
        .any(|arg| arg == "-p" || arg == "--print" || arg.starts_with("--print="))
    {
        return false;
    }
    for option in ["--input-format", "--output-format"] {
        let structured = lowered.iter().enumerate().any(|(index, argument)| {
            let value = argument.strip_prefix(&format!("{option}=")).or_else(|| {
                (argument == option)
                    .then(|| lowered.get(index + 1))
                    .flatten()
                    .map(String::as_str)
            });
            matches!(value, Some("json" | "stream-json"))
        });
        if structured {
            return false;
        }
    }
    table.has_terminal(pid)
}

/// Whether positive evidence shows that something other than a terminal owns
/// this live session's input: an Agent SDK entrypoint, `-p`/`--print`, or a
/// structured `json`/`stream-json` input pipe, as the Claude desktop app
/// drives its Code chats. Unlike `!is_interactive_terminal`, an unreadable
/// command line or a missing terminal alone is not evidence: `false` then.
pub fn host_owns_input(table: &dyn ProcessTable, session: &TerminalSession) -> bool {
    if session
        .entrypoint
        .as_deref()
        .is_some_and(|entry| entry == "sdk" || entry.starts_with("sdk-"))
    {
        return true;
    }
    let lowered: Vec<String> = table
        .arguments(session.pid)
        .iter()
        .map(|arg| arg.to_lowercase())
        .collect();
    lowered.iter().enumerate().any(|(index, argument)| {
        if argument == "-p" || argument == "--print" || argument.starts_with("--print=") {
            return true;
        }
        let value = argument.strip_prefix("--input-format=").or_else(|| {
            (argument == "--input-format")
                .then(|| lowered.get(index + 1))
                .flatten()
                .map(String::as_str)
        });
        matches!(value, Some("json" | "stream-json"))
    })
}

/// Whether a live registry entry is a chat a person runs in Conductor: in a
/// Conductor workspace and started by this user's Conductor sidecar.
/// Conductor drives every chat as a structured `stream-json` Agent SDK run,
/// which [`is_interactive_terminal`] rightly takes for automation, but a
/// person is typing in it, as in a terminal.
///
/// No other Claude Code session (`sessions`) may sit between the chat and
/// the sidecar: a `claude -p` or SDK run a chat starts from its tools shares
/// the workspace and reaches the sidecar only through that chat, so it stays
/// automation.
pub fn is_conductor_chat(
    table: &dyn ProcessTable,
    uid: u32,
    session: &TerminalSession,
    sessions: &[TerminalSession],
) -> bool {
    crate::relay::conductor::host(session.cwd.as_deref()).is_some()
        && crate::relay::conductor::under_sidecar(table, uid, session.pid, &|pid| {
            sessions.iter().any(|other| other.pid == pid)
        })
}

pub(super) fn terminal_host(
    table: &dyn ProcessTable,
    session: &TerminalSession,
    sessions: &[TerminalSession],
) -> Option<String> {
    if is_paseo_chat(table, session, sessions) {
        Some(crate::relay::paseo::HOST.to_string())
    } else {
        crate::relay::conductor::host(session.cwd.as_deref())
    }
}

pub(super) fn sorted_entries(directory: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(directory)
        .map(|read| read.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    entries.sort();
    entries
}

pub(super) fn modified_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    i64::try_from(modified.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

/// The inbox token from the session's `<pid>.<hash>.key` whose recorded
/// start matches the session's. A key that records no start is used only
/// when it is the pid's one key, so a leftover key from an earlier process
/// with this pid never wins. Never logged or put in an error.
pub fn peer_token(config: &ClaudeConfig, session: &TerminalSession) -> Option<String> {
    let registry = session
        .registry
        .clone()
        .unwrap_or_else(|| config.registry());
    let keys: Vec<(String, Option<String>)> = key_records(&registry, session.pid)
        .into_iter()
        .filter_map(|record| {
            let token = record["peerToken"].as_str().filter(|t| !t.is_empty())?;
            Some((token.to_string(), recorded_start(&record["procStart"])))
        })
        .collect();
    if let Some(start) = &session.proc_start {
        if let Some((token, _)) = keys.iter().find(|(_, key)| key.as_ref() == Some(start)) {
            return Some(token.clone());
        }
    }
    match keys.as_slice() {
        [(token, None)] => Some(token.clone()),
        [(token, Some(_))] if session.proc_start.is_none() => Some(token.clone()),
        _ => None,
    }
}

/// One delivery to an inbox: the auth line, then the user message, as
/// Claude Code's own sessions address each other (peer protocol 1).
/// `message_id` lets a session that sees the same delivery twice recognise
/// it. Nothing comes back on the connection.
#[derive(Debug)]
pub struct PeerFrames {
    pub bytes: Vec<u8>,
    /// The length of the auth line, newline included.
    pub auth_len: usize,
}

/// ```text
/// {"token":"<peerToken>","type":"auth"}
/// {"message":{"content":"…","role":"user"},"msg_id":…,"priority":"next","type":"user","uuid":…}
/// ```
pub fn peer_frames(token: &str, message_id: &str, text: &str) -> Result<PeerFrames, String> {
    let line = |value: Value| -> Result<Vec<u8>, String> {
        let mut bytes = serde_json::to_vec(&value)
            .map_err(|error| format!("could not encode message frame: {error}"))?;
        bytes.push(b'\n');
        Ok(bytes)
    };
    let auth = line(json!({"type": "auth", "token": token}))?;
    let message = line(json!({
        "type": "user",
        "msg_id": message_id,
        "uuid": random_uuid().to_uppercase(),
        "priority": "next",
        "message": {"role": "user", "content": text},
    }))?;
    if auth.len() > MAX_LINE_BYTES {
        return Err("the session's inbox key is too long to send".into());
    }
    if message.len() > MAX_LINE_BYTES {
        return Err(format!(
            "the message is {} bytes, past the {MAX_LINE_BYTES} a session accepts",
            message.len()
        ));
    }
    let auth_len = auth.len();
    Ok(PeerFrames {
        bytes: [auth, message].concat(),
        auth_len,
    })
}

/// Writes `text` into the session's inbox. Blocking. `Delivered` means the
/// bytes were handed over, not that Claude read or ran them.
pub fn send_to_terminal(
    config: &ClaudeConfig,
    table: &dyn ProcessTable,
    session_id: &str,
    message_id: &str,
    text: &str,
) -> InjectOutcome {
    if !is_uuid(session_id) {
        return InjectOutcome::Refused("invalid session id".into());
    }
    let Some(session) = terminal_session(config, table, session_id) else {
        return InjectOutcome::Waiting("that Claude Code session is not running".into());
    };
    if !session.speaks_known_protocol() {
        return InjectOutcome::Retry(format!(
            "that Claude Code session speaks peer protocol {}, which this app does not know",
            session.peer_protocol
        ));
    }
    let Some(token) = peer_token(config, &session) else {
        return InjectOutcome::Retry("could not read that Claude Code session's inbox key".into());
    };
    let frames = match peer_frames(&token, message_id, text) {
        Ok(frames) => frames,
        Err(reason) => return InjectOutcome::Retry(reason),
    };
    inbox_socket::write(&session.socket_path, &frames, session.pid)
}
