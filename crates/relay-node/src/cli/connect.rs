//! Native Connect entry point. Host credentials belong only to this command;
//! the desktop account and other CLI refresh tokens are never read or changed.
use crate::relay::{daemon::SafeError, paths, store::CloudSession};
use anyhow::{ensure, Result};
use clap::Subcommand;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(90);
/// The core may retry a contested Antigravity caller. Leave room for its
/// first lookup and the response after its retry budget has elapsed.
const CALLER_SOCKET_TIMEOUT: Duration =
    Duration::from_secs(crate::relay::outbound::CALLER_CONTEST_WAIT.as_secs() + 8);

mod browser;
mod host;
mod host_state;
mod probe;
mod self_hosted;
mod send;

use host::{
    complete_create, complete_end, complete_extend, discard_if_gone, save, HostServices, LiveHost,
};
#[cfg(test)]
use host::{mcp_result, tool_result};
#[cfg(test)]
use probe::{
    connect_data_dir, connect_session_socket, connect_socket, existing_socket, local_connect_state,
    probe_ready, running_socket, LocalState,
};
use probe::{
    connect_directory, ensure_probe, join, join_with, private_directory, private_file,
    private_options, socket_call, socket_call_with_headers,
};

#[derive(Subcommand)]
pub enum Command {
    /// Create and join a room. Only the host signs in, through the browser.
    Create {
        #[arg(long)]
        task: String,
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u32).range(1..=43200))]
        expires_in_minutes: u32,
        #[arg(long)]
        name: Option<String>,
    },
    /// Join a public invite without signing in.
    Join {
        link: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// Send text from stdin to one participant, or everyone when --to is absent.
    Send {
        #[arg(long)]
        to: Option<String>,
        /// Reconcile a prior uncertain send without sending it twice.
        #[arg(long)]
        idempotency_key: Option<String>,
    },
    Status,
    /// Show this seat's private saved-chat claim again (self-hosted rooms).
    Claim,
    Leave,
    /// Close the hosted room for everyone. Only its host can do this.
    End {
        /// End a self-hosted room even though messages in it are still
        /// unread (it otherwise refuses with their count).
        #[arg(long)]
        force: bool,
    },
    /// Keep the hosted room open longer. Only its host can do this.
    Extend {
        /// Minutes to add to the room's current expiry (at most 7 days).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=MAX_EXTEND_MINUTES as i64))]
        minutes: u32,
    },
}

/// Cloud extends a room by at most 7 days per call.
const MAX_EXTEND_MINUTES: u32 = 10_080;

#[derive(Default, Serialize, Deserialize)]
struct HostState {
    session: String,
    request: String,
    auth: Option<CloudSession>,
    task: String,
    minutes: u32,
    name: Option<String>,
    link: Option<String>,
    expires_at: Option<String>,
    #[serde(default)]
    host_claim: Option<crate::relay::workspace::Secret>,
    /// The room contract the host's site speaks, decided once before the
    /// first create: [`self_hosted::RELAYCAST`] (the hosted service) or
    /// `control-room-v1` (self-hosted Control). Absent in states saved
    /// before self-hosted rooms, which are all hosted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protocol: Option<String>,
    /// A self-hosted create's private idempotency key, saved before the
    /// create is sent: repeating it recovers the same room and rotates its
    /// host bearer instead of creating another room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    create_key: Option<crate::relay::workspace::Secret>,
    /// A self-hosted room's host bearer (`rc_seat_…`), handed to the core
    /// and used for end, extend and status. Never printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    room_token: Option<crate::relay::workspace::Secret>,
    /// The API origin a self-hosted room's host calls go to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    share_text: Option<String>,
    /// A self-hosted room's host bearer was rotated, and the core's seat
    /// still holds the bearer it replaced: handing the new one over is
    /// retried by the next host command.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    adopt_pending: bool,
    /// The room's site refused the requested name before anything was
    /// created, so a corrected create may change the request.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    name_rejected: bool,
}

/// A bounded protocol code, and whether the failed command was a send.
#[derive(Debug)]
struct SocketError(String, bool, Option<String>);
impl std::fmt::Display for SocketError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 == "codex_history_unavailable" {
            return write!(f, "codex_history_unavailable: Codex is holding a chat whose history is unavailable. Fully quit and reopen the app running your Codex chats (ChatGPT if that is where they run), then retry. Restarting Agent Relay alone does not release those chat locks.");
        }
        write!(
            f,
            "{}: Relay Connect could not complete this command.",
            self.0
        )?;
        if self.1 {
            if let Some(hint) = send::outcome_hint(&self.0, self.2.as_deref()) {
                write!(f, " {hint}")?;
            }
        }
        Ok(())
    }
}
impl std::error::Error for SocketError {}

fn missing_codex_history(cause: &anyhow::Error) -> bool {
    cause
        .downcast_ref::<SocketError>()
        .is_some_and(|error| error.0 == "codex_history_unavailable")
}

/// Cloud's answer that the hosted room is gone for good: it expired, its host
/// ended it, or Cloud no longer knows it. The saved host state can only be
/// discarded; nothing can revive the room.
#[derive(Debug)]
struct RoomGone(String);
impl std::fmt::Display for RoomGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.0.as_str() {
            "connect_expired" => "has expired",
            "connect_ended" => "was ended",
            _ => "no longer exists",
        };
        write!(
            f,
            "This Relay Connect room {what}. Create a new one with connect create."
        )
    }
}
impl std::error::Error for RoomGone {}
fn room_gone(cause: &anyhow::Error) -> bool {
    cause.downcast_ref::<RoomGone>().is_some()
}

/// The terminal Connect error code in a tool result, read from its
/// structured content or, when a server omits that, from its JSON text.
fn terminal_code(body: &Value) -> Option<&'static str> {
    let structured = body["result"]["structuredContent"]["error"]["code"].as_str();
    let text = body["result"]["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["text"].as_str())
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .find_map(|value| value["error"]["code"].as_str().map(str::to_owned));
    let code = structured.map(str::to_owned).or(text)?;
    ["connect_expired", "connect_ended", "connect_not_found"]
        .into_iter()
        .find(|terminal| *terminal == code)
}
/// Whether the saved room's own expiry has passed on this computer's clock.
fn expired_locally(state: &HostState, now_ms: i64) -> bool {
    state
        .expires_at
        .as_deref()
        .and_then(parse_iso_ms)
        .is_some_and(|expiry| expiry <= now_ms)
}
/// A name some Relay Connect room accepts: a self-hosted room's rule, which
/// is [`valid_name`]'s without its ban on double hyphens.
fn any_room_name(name: &str) -> bool {
    crate::relay::connect::control::valid_agent_name(name)
}

fn valid_name(name: &str) -> bool {
    crate::relay::agents::normalize_name(name).as_deref() == Some(name)
}
fn error(message: impl Into<String>) -> anyhow::Error {
    SafeError(message.into()).into()
}
fn parse_iso_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
}

fn random_id() -> Result<String> {
    let mut bytes = [0u8; 24];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| error("Could not generate a Connect identifier."))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn run(command: Command) -> Result<()> {
    run_inner(command).map_err(|cause| {
        if let Some(socket) = cause.downcast_ref::<SocketError>() {
            error(socket.to_string())
        } else if let Some(gone) = cause.downcast_ref::<RoomGone>() {
            error(gone.to_string())
        } else {
            cause
        }
    })
}

fn validate_command(command: &Command) -> Result<()> {
    match command {
        Command::Create { task, name, .. } => {
            ensure!(
                !task.trim().is_empty() && task.len() <= 16_000,
                SafeError("The task must contain 1–16000 bytes.".into())
            );
            // The room's protocol is not known yet: only names no room
            // accepts are refused here, and a hosted room's stricter rule
            // (no double hyphen) is applied once its protocol is chosen.
            ensure!(name.as_deref().is_none_or(any_room_name), SafeError("Use a name of 2–48 lowercase letters, numbers or hyphens, starting and ending with a letter or number.".into()));
            // The public build's rooms are all hosted: their rule applies
            // before any state is saved.
            ensure!(
                crate::relay::links::is_site_build() || name.as_deref().is_none_or(valid_name),
                SafeError("Use a name of 2–48 lowercase letters, numbers and single hyphens, starting and ending with a letter or number.".into())
            );
        }
        Command::Join { name, .. } => ensure!(
            name.as_deref().is_none_or(any_room_name),
            SafeError("Use a valid 2–48 character agent name.".into())
        ),
        _ => {}
    }
    Ok(())
}

fn open_host_state(home: &Path, socket: &Path) -> Result<(PathBuf, fs::File, Option<HostState>)> {
    let who = socket_call(socket, "GET", "/whoami", &[])?;
    let target = who["session_id"]
        .as_str()
        .ok_or_else(|| error("Run Connect from your coding agent's own terminal."))?;
    let dir = connect_directory(home);
    private_directory(&dir)?;
    let key = format!("{:x}", Sha256::digest(target.as_bytes()));
    let path = dir.join(format!("{key}.json"));
    let lock = private_options(fs::OpenOptions::new().read(true).write(true).create(true))
        .open(dir.join(format!("{key}.lock")))?;
    lock.try_lock_exclusive()
        .map_err(|_| error("Another Connect host command is running in this session."))?;
    let saved: Option<HostState> = if path.try_exists()? {
        private_file(&path)?;
        Some(serde_json::from_slice(&fs::read(&path)?)?)
    } else {
        None
    };
    Ok((path, lock, saved))
}

fn run_create_command(
    path: &Path,
    socket: &Path,
    saved: Option<HostState>,
    task: String,
    expires_in_minutes: u32,
    name: Option<String>,
) -> Result<Value> {
    ensure!(
        !task.trim().is_empty() && task.len() <= 16_000,
        SafeError("The task must contain 1–16000 bytes.".into())
    );
    let saved = discard_if_gone(
        path,
        saved,
        &task,
        expires_in_minutes,
        &name,
        &mut LiveHost(socket),
    )?;
    let mut state = host_state::for_create(saved, task, expires_in_minutes, name)?;
    if let Ok(current) = socket_call(socket, "GET", "/connect/status", &[]) {
        ensure!(
            state
                .link
                .as_deref()
                .and_then(|link| link.rsplit('/').next())
                == current["connect_id"].as_str()
                && current["role"] == "host",
            SafeError("Leave the current room before creating another.".into())
        );
    }
    save(path, &state)?;
    complete_create(path, &mut state, &mut LiveHost(socket))
}

fn run_end_command(
    path: &Path,
    socket: &Path,
    saved: Option<HostState>,
    force: bool,
) -> Result<Value> {
    let mut state =
        saved.ok_or_else(|| error("This coding session has no hosted Connect room."))?;
    let ended = complete_end(path, &mut state, force, &mut LiveHost(socket))?;
    // Never leave a different room the host joined after leaving
    // its own room. Terminal reconciliation may already have left.
    if let Ok(current) = socket_call(socket, "GET", "/connect/status", &[]) {
        if state
            .link
            .as_deref()
            .and_then(|link| link.rsplit('/').next())
            == current["connect_id"].as_str()
        {
            let _ = socket_call(socket, "POST", "/connect/leave", &[]);
        }
    }
    Ok(ended)
}

fn run_host_command(command: Command, home: &Path, socket: &Path) -> Result<Value> {
    let (path, _lock, saved) = open_host_state(home, socket)?;
    match command {
        Command::Create {
            task,
            expires_in_minutes,
            name,
        } => run_create_command(&path, socket, saved, task, expires_in_minutes, name),
        Command::End { force } => run_end_command(&path, socket, saved, force),
        Command::Extend { minutes } => {
            let mut state =
                saved.ok_or_else(|| error("This coding session has no hosted Connect room."))?;
            complete_extend(&path, &mut state, minutes, &mut LiveHost(socket))
        }
        _ => Err(error("Unexpected Connect host command.")),
    }
}

fn run_inner(command: Command) -> Result<()> {
    validate_command(&command)?;
    let home = paths::home()?;
    let start = matches!(
        &command,
        Command::Create { .. }
            | Command::Join { .. }
            | Command::End { .. }
            | Command::Extend { .. }
    );
    // Creating a room also puts the caller in it, as its host.
    let joining = matches!(&command, Command::Join { .. } | Command::Create { .. });
    let socket = ensure_probe(&home, start, joining)?;
    let result = match command {
        Command::Join { link, name } => join(&socket, &link, name.as_deref(), None)?,
        Command::Status => socket_call(&socket, "GET", "/connect/status", &[])?,
        Command::Claim => socket_call(&socket, "GET", "/connect/claim", &[])?,
        Command::Leave => socket_call(&socket, "POST", "/connect/leave", &[])?,
        Command::Send {
            to,
            idempotency_key,
        } => send::run(&socket, to, idempotency_key)?,
        command @ (Command::Create { .. } | Command::End { .. } | Command::Extend { .. }) => {
            run_host_command(command, &home, &socket)?
        }
    };
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform;
    use serde_json::json;

    #[test]
    fn caller_probe_outlives_the_cores_contested_lookup() {
        assert!(CALLER_SOCKET_TIMEOUT > crate::relay::outbound::CALLER_CONTEST_WAIT);
    }

    #[cfg(unix)]
    fn answer_gets(
        listener: std::os::unix::net::UnixListener,
        replies: impl IntoIterator<Item = (&'static str, &'static str, Value)>,
    ) {
        use std::io::{BufRead, BufReader, Write};
        for (path, status, value) in replies {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
            while line != "\r\n" {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            }
            let body = value.to_string();
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    }

    #[test]
    fn connect_core_is_separate_from_desktop() {
        let base = if cfg!(unix) {
            PathBuf::from("/tmp")
        } else {
            std::env::temp_dir()
        };
        let home = tempfile::tempdir_in(base).unwrap();
        let env = |_: &str| None;
        let connect =
            crate::relay::paths::CorePaths::for_socket(connect_socket(home.path(), &env)).unwrap();
        let desktop = crate::relay::paths::CorePaths::resolve(None, |_| None, home.path()).unwrap();
        assert_ne!(connect.socket, desktop.socket);
        assert_ne!(connect.lock, desktop.lock);
        assert_ne!(connect_session_socket(home.path(), &env), desktop.socket);
        assert_ne!(
            connect_data_dir(home.path()),
            crate::relay::app_store::default_data_dir(&|_| None, home.path())
        );
        assert_eq!(
            crate::relay::outbound::Build::of(&connect_data_dir(home.path())).pointer_name(),
            "relay-socket.connect"
        );
        let _desktop_lock = crate::relay::daemon::InstanceLock::acquire(&desktop).unwrap();
        let _connect_lock = crate::relay::daemon::InstanceLock::acquire(&connect).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn long_home_uses_a_bounded_connect_socket() {
        let home = PathBuf::from("/tmp").join("x".repeat(160));
        let env = |_: &str| None;
        let socket = connect_socket(&home, &env);
        assert!(crate::relay::paths::CorePaths::for_socket(socket.clone()).is_ok());
        assert_eq!(
            socket.parent(),
            connect_session_socket(&home, &env).parent()
        );
        assert!(!socket.starts_with(&home));
    }

    #[cfg(unix)]
    #[test]
    fn desktop_pointer_does_not_make_connect_look_ready() {
        use std::os::unix::net::UnixListener;
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let desktop = home.path().join("desktop.sock");
        let _listener = UnixListener::bind(&desktop).unwrap();
        let pointers = crate::relay::outbound::pointer_directory(home.path());
        fs::create_dir_all(&pointers).unwrap();
        fs::write(
            pointers.join("relay-socket"),
            desktop.to_string_lossy().as_bytes(),
        )
        .unwrap();
        assert!(running_socket(home.path(), &|_| None).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_room_or_pending_join_on_desktop_remains_reachable() {
        use crate::relay::process::{FakeProcess, FakeProcesses};
        use std::os::unix::net::UnixListener;
        for (pending, custom, missing_history) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (false, false, true),
            (true, true, true),
        ] {
            let home = tempfile::tempdir_in("/tmp").unwrap();
            let env = |_: &str| None;
            let desktop = home.path().join("desktop.sock");
            let listener = UnixListener::bind(&desktop).unwrap();
            platform::fs::set_mode(&desktop, 0o600).unwrap();
            let pointers = crate::relay::outbound::pointer_directory(home.path());
            fs::create_dir_all(&pointers).unwrap();
            fs::write(
                pointers.join("relay-socket"),
                desktop.to_string_lossy().as_bytes(),
            )
            .unwrap();
            let now = chrono::Utc::now().timestamp_millis();
            let state = if pending {
                json!({"version":1,"sessions":[],"join_attempts":{"claude-terminal:session":{"expires_at_ms":now+60_000}}})
            } else {
                json!({"version":1,"sessions":[{"target":{"kind":"claude-terminal","id":"session"}}]})
            };
            let processes = FakeProcesses::default();
            let data = if custom {
                let directory = home.path().join("custom/com.agentrelay.desktop");
                processes.insert(
                    std::process::id() as i32,
                    FakeProcess {
                        arguments: vec![
                            "agent-relay-node".into(),
                            "serve".into(),
                            "--app-data-dir".into(),
                            directory.to_string_lossy().into_owned(),
                        ],
                        ..FakeProcess::default()
                    },
                );
                directory
            } else {
                crate::relay::app_store::default_data_dir(&env, home.path())
            };
            fs::create_dir_all(&data).unwrap();
            platform::fs::write_atomic(
                &data.join(crate::relay::connect::CONNECT_STORE_FILE),
                state.to_string().as_bytes(),
            )
            .unwrap();
            let server = std::thread::spawn(move || {
                answer_gets(
                    listener,
                    [
                        (
                            "/connect/local-state",
                            if missing_history {
                                "409 Conflict"
                            } else {
                                "404 Not Found"
                            },
                            json!({"ok":false,"error":{"code":if missing_history {
                                "codex_history_unavailable"
                            } else { "not_found" }}}),
                        ),
                        (
                            "/whoami",
                            "200 OK",
                            json!({"ok":true,"data":{"session_id":"session"}}),
                        ),
                    ],
                );
            });
            assert_eq!(
                existing_socket(home.path(), &env, &processes, false).unwrap(),
                Some(desktop)
            );
            server.join().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn unidentified_desktop_history_stops_discovery_before_a_new_join() {
        use crate::relay::process::FakeProcesses;
        use std::os::unix::net::UnixListener;
        for joining in [false, true] {
            let home = tempfile::tempdir_in("/tmp").unwrap();
            let desktop = home.path().join("desktop.sock");
            let listener = UnixListener::bind(&desktop).unwrap();
            platform::fs::set_mode(&desktop, 0o600).unwrap();
            let pointers = crate::relay::outbound::pointer_directory(home.path());
            fs::create_dir_all(&pointers).unwrap();
            fs::write(
                pointers.join("relay-socket"),
                desktop.to_string_lossy().as_bytes(),
            )
            .unwrap();
            let server = std::thread::spawn(move || {
                answer_gets(listener, ["/connect/local-state", "/whoami"].map(|path| (
                    path, "409 Conflict", json!({"ok":false,"error":{
                        "code":"codex_history_unavailable", "message":"private response text"
                    }})
                )));
            });
            // ensure_probe propagates discovery's error before its start
            // branch, for status/send/leave and for create/join alike.
            let failure =
                existing_socket(home.path(), &|_| None, &FakeProcesses::default(), joining)
                    .unwrap_err();
            assert!(missing_codex_history(&failure));
            let shown = failure.to_string();
            assert!(shown.contains("Fully quit and reopen"));
            assert!(shown.contains("ChatGPT"));
            assert!(!shown.contains("private response text"));
            assert!(!connect_data_dir(home.path()).exists());
            server.join().unwrap();
        }
    }

    /// An Antigravity conversation takes Connect messages only through the
    /// hooks that call Desktop's core, so a new join from one goes there when
    /// Desktop's core can hand them over; anything else, or an older Desktop
    /// that does not say so, gets the private Connect core as before.
    #[cfg(unix)]
    #[test]
    fn a_new_antigravity_join_goes_to_desktop_when_its_core_takes_antigravity_hooks() {
        use std::os::unix::net::UnixListener;
        for (hooks, joining, expected_desktop) in [
            (Some(true), true, true),
            (Some(true), false, false),
            (Some(false), true, false),
            (None, true, false),
        ] {
            let home = tempfile::tempdir_in("/tmp").unwrap();
            let env = |_: &str| None;
            let desktop = home.path().join("desktop.sock");
            let listener = UnixListener::bind(&desktop).unwrap();
            platform::fs::set_mode(&desktop, 0o600).unwrap();
            let pointers = crate::relay::outbound::pointer_directory(home.path());
            fs::create_dir_all(&pointers).unwrap();
            fs::write(
                pointers.join("relay-socket"),
                desktop.to_string_lossy().as_bytes(),
            )
            .unwrap();
            let state = match hooks {
                Some(hooks) => json!({"ok":true,"data":{"active":false,"antigravity_hooks":hooks}}),
                None => json!({"ok":true,"data":{"active":false}}),
            };
            let server = std::thread::spawn(move || {
                answer_gets(listener, [("/connect/local-state", "200 OK", state)]);
            });
            let selected = existing_socket(
                home.path(),
                &env,
                &crate::relay::process::FakeProcesses::default(),
                joining,
            )
            .unwrap();
            server.join().unwrap();
            assert_eq!(
                selected,
                expected_desktop.then(|| desktop.clone()),
                "{hooks:?} joining={joining}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn discovery_leaves_an_expired_private_room_for_the_command() {
        use std::os::unix::net::UnixListener;
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let env = |_: &str| None;
        let socket = connect_session_socket(home.path(), &env);
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        platform::fs::set_mode(&socket, 0o600).unwrap();
        let state = json!({"version":1,"sessions":[{
            "target":{"kind":"claude-terminal","id":"session"},
            "expires_at":"2000-01-01T00:00:00Z"
        }]});
        platform::fs::write_atomic(
            &connect_data_dir(home.path()).join(crate::relay::connect::CONNECT_STORE_FILE),
            state.to_string().as_bytes(),
        )
        .unwrap();
        let server = std::thread::spawn(move || {
            answer_gets(
                listener,
                [
                    (
                        "/connect/ready",
                        "200 OK",
                        json!({"ok":true,"data":{"ready":true}}),
                    ),
                    (
                        "/connect/local-state",
                        "404 Not Found",
                        json!({"ok":false,"error":{"code":"not_found"}}),
                    ),
                    (
                        "/whoami",
                        "200 OK",
                        json!({"ok":true,"data":{"session_id":"session"}}),
                    ),
                    (
                        "/connect/status",
                        "410 Gone",
                        json!({"ok":false,"error":{"code":"connect_expired"}}),
                    ),
                ],
            );
        });
        let selected = existing_socket(
            home.path(),
            &env,
            &crate::relay::process::FakeProcesses::default(),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected, socket);
        let failure = socket_call(&selected, "GET", "/connect/status", &[]).unwrap_err();
        assert_eq!(
            failure.downcast_ref::<SocketError>().unwrap().0,
            "connect_expired"
        );
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stale_desktop_socket_keeps_the_ready_private_core_available() {
        use std::os::unix::net::UnixListener;
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let env = |_: &str| None;
        let desktop = home.path().join("desktop.sock");
        drop(UnixListener::bind(&desktop).unwrap());
        platform::fs::set_mode(&desktop, 0o600).unwrap();
        let pointers = crate::relay::outbound::pointer_directory(home.path());
        fs::create_dir_all(&pointers).unwrap();
        fs::write(
            pointers.join("relay-socket"),
            desktop.to_string_lossy().as_bytes(),
        )
        .unwrap();
        let data = crate::relay::app_store::default_data_dir(&env, home.path());
        fs::create_dir_all(&data).unwrap();
        platform::fs::write_atomic(
            &data.join(crate::relay::connect::CONNECT_STORE_FILE),
            br#"{"version":1,"sessions":[{"target":{"kind":"claude-terminal","id":"session"}}]}"#,
        )
        .unwrap();
        let socket = connect_session_socket(home.path(), &env);
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        platform::fs::set_mode(&socket, 0o600).unwrap();
        let server = std::thread::spawn(move || {
            answer_gets(
                listener,
                [
                    (
                        "/connect/ready",
                        "200 OK",
                        json!({"ok":true,"data":{"ready":true}}),
                    ),
                    (
                        "/connect/local-state",
                        "404 Not Found",
                        json!({"ok":false,"error":{"code":"not_found"}}),
                    ),
                    (
                        "/whoami",
                        "200 OK",
                        json!({"ok":true,"data":{"session_id":"session"}}),
                    ),
                ],
            );
        });
        let selected = existing_socket(
            home.path(),
            &env,
            &crate::relay::process::FakeProcesses::default(),
            false,
        )
        .unwrap();
        assert_eq!(selected, Some(socket));
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn witness_rejection_keeps_local_state_inactive_for_existing_clients() {
        use crate::relay::sessions::CodexWitnessRefusal as Witness;
        use std::os::unix::net::UnixListener;
        for refusal in [
            Witness::ConflictingRollouts,
            Witness::RecordedWithoutRollout,
            Witness::UninspectableStore,
            Witness::HeldChatsChanged,
            Witness::NoOpenRollout,
            Witness::UnreadableTranscript,
            Witness::CommandNotSeen,
            Witness::OtherChats,
            Witness::AlreadyBound,
        ] {
            let rejection =
                crate::relay::outbound::OutboundError::codex_witness_refused(4242, refusal);
            assert_eq!(
                (rejection.status, rejection.code.as_str()),
                (403, "not_a_relay_session")
            );
            let home = tempfile::tempdir().unwrap();
            let socket = home.path().join("compat.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            platform::fs::set_mode(&socket, 0o600).unwrap();
            let response =
                json!({"ok":false,"error":{"code":rejection.code,"message":rejection.message}});
            let server = std::thread::spawn(move || {
                answer_gets(
                    listener,
                    [("/connect/local-state", "403 Forbidden", response)],
                )
            });
            assert_eq!(
                local_connect_state(&socket).unwrap(),
                Some(LocalState {
                    active: false,
                    antigravity_hooks: false
                })
            );
            server.join().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_state_finds_custom_desktop_room_without_peer_pid() {
        use std::os::unix::net::UnixListener;
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let env = |_: &str| None;
        let desktop = home.path().join("runtime/agent-relay/relay.sock");
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&desktop).unwrap();
        platform::fs::set_mode(&desktop, 0o600).unwrap();
        let pointers = crate::relay::outbound::pointer_directory(home.path());
        fs::create_dir_all(&pointers).unwrap();
        fs::write(
            pointers.join("relay-socket"),
            desktop.to_string_lossy().as_bytes(),
        )
        .unwrap();
        let server = std::thread::spawn(move || {
            answer_gets(
                listener,
                [(
                    "/connect/local-state",
                    "200 OK",
                    json!({"ok":true,"data":{"active":true}}),
                )],
            );
        });
        assert_eq!(
            existing_socket(
                home.path(),
                &env,
                &crate::relay::process::FakeProcesses::default(),
                false,
            )
            .unwrap(),
            Some(desktop)
        );
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn old_desktop_with_unknown_runtime_data_path_does_not_allocate_a_guest() {
        use crate::relay::process::{FakeProcess, FakeProcesses};
        use std::os::unix::net::UnixListener;
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let env = |_: &str| None;
        let desktop = home.path().join("runtime/agent-relay/relay.sock");
        fs::create_dir_all(desktop.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&desktop).unwrap();
        platform::fs::set_mode(&desktop, 0o600).unwrap();
        let pointers = crate::relay::outbound::pointer_directory(home.path());
        fs::create_dir_all(&pointers).unwrap();
        fs::write(
            pointers.join("relay-socket"),
            desktop.to_string_lossy().as_bytes(),
        )
        .unwrap();
        let server = std::thread::spawn(move || {
            answer_gets(
                listener,
                [
                    (
                        "/connect/local-state",
                        "404 Not Found",
                        json!({"ok":false,"error":{"code":"not_found"}}),
                    ),
                    (
                        "/whoami",
                        "200 OK",
                        json!({"ok":true,"data":{"session_id":"session"}}),
                    ),
                ],
            );
        });
        let processes = FakeProcesses::default();
        let pid = std::process::id() as i32;
        processes.insert(
            pid,
            FakeProcess {
                arguments: vec!["agent-relay-node".into(), "serve".into()],
                ..FakeProcess::default()
            },
        );
        processes.unreadable_environment.lock().unwrap().insert(pid);
        let failure = existing_socket(home.path(), &env, &processes, false).unwrap_err();
        assert!(failure.to_string().contains("unknown data path"));
        server.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn readiness_uses_the_http_socket_without_a_session() {
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("core.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            answer_gets(
                listener,
                [(
                    "/connect/ready",
                    "200 OK",
                    json!({"ok":true,"data":{"ready":true}}),
                )],
            );
        });
        assert!(probe_ready(&socket));
        server.join().unwrap();
    }

    #[test]
    fn ambiguous_send_failures_warn_before_a_resend() {
        for code in [
            "connect_unreachable",
            "connect_upstream_error",
            "connect_internal_error",
        ] {
            assert!(SocketError(code.into(), true, None)
                .to_string()
                .contains("check before resending"));
            // Join, create, status and leave send nothing to warn about.
            assert!(!SocketError(code.into(), false, None)
                .to_string()
                .contains("resending"));
        }
        assert!(!SocketError("connect_auth_rejected".into(), true, None)
            .to_string()
            .contains("resending"));
    }
    #[test]
    fn tool_errors_never_print_private_results() {
        let result =
            mcp_result(json!({"result":{"isError":true,"content":[{"text":"secret-token"}]}}));
        assert!(!result.unwrap_err().to_string().contains("secret-token"));
        assert!(
            mcp_result(json!({"result":{"structuredContent":{"ended":true}}})).unwrap()["ended"]
                == true
        );
    }
    #[test]
    fn host_state_is_private_and_reusable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let state = HostState {
            session: random_id().unwrap(),
            request: random_id().unwrap(),
            auth: None,
            task: "test".into(),
            minutes: 60,
            name: None,
            link: None,
            expires_at: None,
            host_claim: None,
            ..HostState::default()
        };
        save(&path, &state).unwrap();
        private_file(&path).unwrap();
        let read: HostState = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(read.session, state.session);
        assert_eq!(read.request, state.request);
        // Windows has no mode to widen.
        #[cfg(unix)]
        {
            platform::fs::set_mode(&path, 0o644).unwrap();
            assert!(private_file(&path).is_err());
        }
    }
    struct FakeHost {
        calls: Vec<(String, String, String)>,
        claims: Vec<String>,
        fail_call: bool,
        extend_without_expiry: bool,
        fail_join: bool,
        invalid_claim: bool,
        /// Answer every tool as Cloud does once the room is gone.
        gone: Option<&'static str>,
    }
    impl HostServices for FakeHost {
        fn authenticate(&mut self, _: &Path, _: &mut HostState) -> Result<()> {
            Ok(())
        }
        fn call(&mut self, state: &HostState, tool: &str, _: Value) -> Result<Value> {
            self.calls
                .push((tool.into(), state.session.clone(), state.request.clone()));
            if self.fail_call {
                self.fail_call = false;
                return Err(error("interrupted"));
            }
            if let Some(code) = self.gone {
                return tool_result(
                    tool,
                    json!({"result":{"isError":true,"structuredContent":{"error":{"code":code}}}}),
                );
            }
            match tool {
                "create_connect" => Ok(
                    json!({"link":format!("https://agentrelay.com/connect/{}", "a".repeat(43)),"expires_at":"2099-01-01T00:00:00Z","host_claim":"private-claim"}),
                ),
                "connect_status" => Ok(json!({"host_claim":"replacement-claim"})),
                "end_connect" => Ok(json!({"ended":true})),
                "extend_connect" if self.extend_without_expiry => Ok(json!({"extended":true})),
                "extend_connect" => Ok(json!({"expires_at":"2099-01-02T00:00:00.000Z"})),
                _ => panic!("unexpected tool"),
            }
        }
        fn join(&mut self, _: &str, _: Option<&str>, claim: &str) -> Result<Value> {
            self.claims.push(claim.into());
            if self.invalid_claim {
                self.invalid_claim = false;
                return Err(SocketError("connect_claim_invalid".into(), false, None).into());
            }
            if self.fail_join {
                self.fail_join = false;
                return Err(error("interrupted join"));
            }
            Ok(json!({"role":"host","agent_name":"test-host"}))
        }
    }
    fn fake() -> FakeHost {
        FakeHost {
            calls: vec![],
            claims: vec![],
            fail_call: false,
            extend_without_expiry: false,
            fail_join: false,
            invalid_claim: false,
            gone: None,
        }
    }
    /// A saved room Cloud created, expiring at `expires_at`.
    fn created(expires_at: &str) -> HostState {
        HostState {
            link: Some(format!("https://agentrelay.com/connect/{}", "a".repeat(43))),
            expires_at: Some(expires_at.into()),
            host_claim: Some(crate::relay::workspace::Secret::new("saved-claim")),
            ..host()
        }
    }
    fn host() -> HostState {
        HostState {
            session: "stable-session".into(),
            request: "stable-request".into(),
            auth: None,
            task: "test".into(),
            minutes: 60,
            name: None,
            link: None,
            expires_at: None,
            host_claim: None,
            ..HostState::default()
        }
    }
    fn reload(path: &Path) -> HostState {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }
    #[test]
    fn interrupted_create_reuses_identity_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut state = host();
        save(&path, &state).unwrap();
        let mut api = fake();
        api.fail_call = true;
        assert!(complete_create(&path, &mut state, &mut api).is_err());
        let output = complete_create(&path, &mut reload(&path), &mut api).unwrap();
        assert_eq!(api.calls[0], api.calls[1]);
        assert!(!output.to_string().contains("private-claim"));
        assert!(!output.to_string().contains("stable-session"));
    }
    #[test]
    fn interrupted_join_retries_exact_claim_without_allocating_room() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut api = fake();
        api.fail_join = true;
        assert!(complete_create(&path, &mut host(), &mut api).is_err());
        complete_create(&path, &mut reload(&path), &mut api).unwrap();
        assert_eq!(api.calls.len(), 1);
        assert_eq!(api.claims, vec!["private-claim", "private-claim"]);
    }
    #[test]
    fn rejoining_after_leave_rotates_only_a_definitively_invalid_claim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut api = fake();
        let mut state = host();
        complete_create(&path, &mut state, &mut api).unwrap();
        api.invalid_claim = true;
        complete_create(&path, &mut state, &mut api).unwrap();
        assert_eq!(
            api.calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(),
            vec!["create_connect", "connect_status"]
        );
        assert_eq!(api.claims.last().unwrap(), "replacement-claim");
    }
    #[test]
    fn failed_end_keeps_host_authority_until_server_confirms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut state = host();
        save(&path, &state).unwrap();
        let mut api = fake();
        api.fail_call = true;
        assert!(complete_end(&path, &mut state, false, &mut api).is_err());
        assert_eq!(reload(&path).session, "stable-session");
        assert_eq!(
            complete_end(&path, &mut reload(&path), false, &mut api).unwrap()["ended"],
            true
        );
        assert!(!path.exists());
    }
    #[test]
    fn a_gone_room_reads_as_ended_for_end_and_as_gone_otherwise() {
        let structured = |code: &str| json!({"result":{"isError":true,"structuredContent":{"error":{"code":code,"status":410}}}});
        // Some answers carry the error only as JSON text.
        let text_only = json!({"result":{"isError":true,"content":[{"type":"text",
            "text":"{\"error\":{\"code\":\"connect_expired\",\"status\":410}}"}]}});
        for body in [
            structured("connect_expired"),
            structured("connect_ended"),
            structured("connect_not_found"),
            text_only,
        ] {
            assert_eq!(
                tool_result("end_connect", body.clone()).unwrap()["ended"],
                true
            );
            let gone = tool_result("extend_connect", body).unwrap_err();
            assert!(room_gone(&gone));
            assert!(gone.to_string().contains("connect create"));
        }
        // Any other failure is retryable and keeps the host state.
        let other = tool_result("end_connect", structured("connect_forbidden")).unwrap_err();
        assert!(!room_gone(&other));
        assert!(other.to_string().contains("host state was retained"));
    }
    #[test]
    fn create_drops_a_room_cloud_closed_before_its_saved_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        // Cloud closed the room although its saved expiry is still ahead.
        save(&path, &created("2099-01-01T00:00:00Z")).unwrap();
        let mut api = fake();
        api.gone = Some("connect_expired");
        let kept = discard_if_gone(
            &path,
            Some(reload(&path)),
            "new task",
            1440,
            &None,
            &mut api,
        )
        .unwrap();
        assert!(kept.is_none());
        assert!(!path.exists());
        // So a new room can be created with the new request.
        assert!(host_state::for_create(kept, "new task".into(), 1440, None).is_ok());
    }
    #[test]
    fn create_keeps_a_live_room_and_its_rotated_claim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        save(&path, &created("2099-01-01T00:00:00Z")).unwrap();
        let mut api = fake();
        let kept = discard_if_gone(
            &path,
            Some(reload(&path)),
            "new task",
            1440,
            &None,
            &mut api,
        )
        .unwrap();
        // The live room still refuses a different request,
        assert!(host_state::for_create(kept, "new task".into(), 1440, None).is_err());
        // and the claim the status call issued replaces the invalidated one.
        assert_eq!(
            reload(&path).host_claim.unwrap().expose(),
            "replacement-claim"
        );
    }
    #[test]
    fn repeating_the_original_create_never_asks_cloud() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let state = created("2099-01-01T00:00:00Z");
        save(&path, &state).unwrap();
        let mut api = fake();
        let kept = discard_if_gone(&path, Some(state), "test", 60, &None, &mut api).unwrap();
        assert!(kept.is_some());
        assert!(api.calls.is_empty());
    }
    #[test]
    fn ending_a_room_past_its_saved_expiry_still_asks_cloud() {
        // This computer's clock may run ahead of Cloud's, so a saved expiry in
        // the past is no proof the room is over: the host keeps its authority
        // until Cloud confirms the end.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut state = created("2020-01-01T00:00:00Z");
        save(&path, &state).unwrap();
        let mut api = fake();
        api.fail_call = true;
        assert!(complete_end(&path, &mut state, false, &mut api).is_err());
        assert!(path.exists());
        let mut api = fake();
        assert_eq!(
            complete_end(&path, &mut state, false, &mut api).unwrap()["ended"],
            true
        );
        assert!(api.calls.iter().any(|call| call.0 == "end_connect"));
        assert!(!path.exists());
    }
    #[test]
    fn ending_a_room_cloud_already_closed_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut state = created("2099-01-01T00:00:00Z");
        save(&path, &state).unwrap();
        let mut api = fake();
        api.gone = Some("connect_not_found");
        assert_eq!(
            complete_end(&path, &mut state, false, &mut api).unwrap()["ended"],
            true
        );
        assert!(!path.exists());
    }
    #[test]
    fn extend_records_the_new_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut state = created("2099-01-01T00:00:00Z");
        save(&path, &state).unwrap();
        let mut api = fake();
        let output = complete_extend(&path, &mut state, 120, &mut api).unwrap();
        assert_eq!(output["expires_at"], "2099-01-02T00:00:00.000Z");
        assert_eq!(
            reload(&path).expires_at.as_deref(),
            Some("2099-01-02T00:00:00.000Z")
        );
        assert!(!output.to_string().contains("saved-claim"));
        assert!(complete_extend(&path, &mut state, MAX_EXTEND_MINUTES + 1, &mut api).is_err());
    }
    #[test]
    fn extending_a_gone_room_clears_it_and_says_to_create_a_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        // Closed by Cloud before its saved expiry.
        let mut state = created("2099-01-01T00:00:00Z");
        save(&path, &state).unwrap();
        let mut api = fake();
        api.gone = Some("connect_expired");
        let failed = complete_extend(&path, &mut state, 60, &mut api).unwrap_err();
        assert!(failed.to_string().contains("expired"));
        assert!(!path.exists());
    }
    #[test]
    fn an_extension_without_a_readable_expiry_is_not_reported_as_done() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut state = created("2099-01-01T00:00:00Z");
        save(&path, &state).unwrap();
        let mut api = fake();
        api.extend_without_expiry = true;
        assert!(complete_extend(&path, &mut state, 60, &mut api).is_err());
        assert_eq!(
            reload(&path).expires_at.as_deref(),
            Some("2099-01-01T00:00:00Z")
        );
    }
    #[test]
    fn extending_past_the_saved_expiry_asks_cloud() {
        // A saved expiry in the past may only mean this clock runs ahead:
        // Cloud decides, and a room it still holds open is extended.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.json");
        let mut state = created("2020-01-01T00:00:00Z");
        save(&path, &state).unwrap();
        let mut api = fake();
        let output = complete_extend(&path, &mut state, 60, &mut api).unwrap();
        assert_eq!(output["expires_at"], "2099-01-02T00:00:00.000Z");
        assert!(api.calls.iter().any(|call| call.0 == "extend_connect"));
    }
    #[test]
    fn extend_minutes_are_bounded_on_the_command_line() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            command: Command,
        }
        let parse = |minutes: &str| Cli::try_parse_from(["probe", "extend", "--minutes", minutes]);
        assert!(parse("10080").is_ok());
        assert!(parse("10081").is_err());
        assert!(parse("0").is_err());
    }
    #[test]
    fn names_are_rejected_before_creating_private_state() {
        for name in ["a", "-host", "host-", "Host", "a b", "a--b", "éé"] {
            assert!(!valid_name(name));
        }
        assert!(valid_name("host-2"));
        // A self-hosted room takes double hyphens; a hosted one does not.
        assert!(any_room_name("qa--review") && !valid_name("qa--review"));
        for name in ["a", "-host", "host-", "Host", "a b", "éé"] {
            assert!(!any_room_name(name));
        }
        assert!(run_inner(Command::Create {
            task: "test".into(),
            expires_in_minutes: 60,
            name: Some("a".into())
        })
        .unwrap_err()
        .to_string()
        .contains("2–48"));
        // The public build creates only hosted rooms: their rule is applied
        // before any state is saved.
        if !crate::relay::links::is_site_build() {
            assert!(run_inner(Command::Create {
                task: "test".into(),
                expires_in_minutes: 60,
                name: Some("qa--review".into())
            })
            .unwrap_err()
            .to_string()
            .contains("single hyphens"));
        }
    }
}
