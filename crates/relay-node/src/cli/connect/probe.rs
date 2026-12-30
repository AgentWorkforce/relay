//! Socket discovery, privacy checks, local Connect routing state, and probe startup.
use super::{error, missing_codex_history, SocketError, CALLER_SOCKET_TIMEOUT, TIMEOUT};
use crate::platform;
use crate::relay::{
    cli,
    daemon::SafeError,
    process::{ProcessTable, SystemProcesses},
};
use anyhow::{ensure, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
    time::Duration,
};

/// Owned by this user and with no bits in `mask` for anyone else. On
/// Windows both hold for files in the profile (see `platform::fs`).
pub(super) fn owned_and_private(meta: &fs::Metadata, mask: u32) -> bool {
    platform::fs::owned_by_current_user(meta) && platform::fs::private_to_owner(meta, mask)
}

pub(super) fn private_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && owned_and_private(&meta, 0o022),
        SafeError("Connect directory must be owned by you and not writable by others.".into())
    );
    platform::fs::set_mode(path, 0o700)?;
    Ok(())
}

pub(super) fn private_file(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && owned_and_private(&meta, 0o077),
        SafeError("Connect state must be a private file owned by you.".into())
    );
    Ok(())
}

/// `options` creating a private file, refusing a symbolic link (Unix).
pub(super) fn private_options(options: &mut fs::OpenOptions) -> &mut fs::OpenOptions {
    platform::fs::no_follow(platform::fs::private(options))
}

/// Whether the core's socket at `socket` is one this user may trust: a
/// socket file this user owns that no one else may write. On Windows the
/// core listens on a named pipe derived from that path, not a file there;
/// the pipe's access list admits only this user, so the path itself is not
/// checked and the call decides.
#[cfg(unix)]
fn trusted_socket(socket: &Path) -> Result<Option<PathBuf>> {
    use std::os::unix::fs::FileTypeExt;
    if !socket.try_exists()? {
        return Ok(None);
    }
    let m = fs::symlink_metadata(socket)?;
    ensure!(
        m.file_type().is_socket() && owned_and_private(&m, 0o022),
        SafeError("Unsafe Agent Relay socket.".into())
    );
    Ok(Some(socket.to_path_buf()))
}

#[cfg(windows)]
fn trusted_socket(socket: &Path) -> Result<Option<PathBuf>> {
    Ok(Some(socket.to_path_buf()))
}

pub(super) fn connect_directory(home: &Path) -> PathBuf {
    home.join(".agentworkforce/connect-cli")
}

pub(super) fn connect_socket(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    // Keep the core beside its HTTP socket. Its socket resolver already
    // selects a bounded runtime or temporary directory for long home paths.
    connect_session_socket(home, env).with_file_name("core.sock")
}

pub(super) fn connect_data_dir(home: &Path) -> PathBuf {
    connect_directory(home).join("com.agentrelay.desktop.connect")
}

pub(super) fn connect_session_socket(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    crate::relay::outbound::default_socket(
        env,
        &connect_data_dir(home),
        crate::relay::peer::current_uid(),
    )
}

pub(super) fn running_socket(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<PathBuf>> {
    trusted_socket(&connect_session_socket(home, env))
}

fn legacy_socket(home: &Path) -> Result<Option<PathBuf>> {
    // Older Connect CLIs joined through Desktop's production session socket.
    // Keep those memberships reachable until the session leaves its room.
    let build = crate::relay::outbound::Build::Production;
    let pointer = crate::relay::outbound::pointer_directory(home).join(build.pointer_name());
    if !pointer.try_exists()? {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(&pointer)?;
    ensure!(
        metadata.is_file() && owned_and_private(&metadata, 0o022),
        SafeError("Unsafe Agent Relay socket pointer.".into())
    );
    trusted_socket(&cli::pointed_socket(home, &build)?)
}

/// Read only the routing fields of the local Connect store. Status is a
/// Cloud operation and can consume the terminal outcome of an expired room.
/// A pending join stays with the core that durably saved its idempotency key.
fn has_connect_state(data: &Path, id: &str) -> Result<bool> {
    #[derive(Deserialize)]
    struct Discovery {
        version: u8,
        sessions: Vec<Membership>,
        #[serde(default)]
        join_attempts: HashMap<String, Attempt>,
    }
    #[derive(Deserialize)]
    struct Membership {
        target: crate::relay::store::Target,
    }
    #[derive(Deserialize)]
    struct Attempt {
        expires_at_ms: i64,
    }

    let path = data.join(crate::relay::connect::CONNECT_STORE_FILE);
    if !path.try_exists()? {
        return Ok(false);
    }
    private_file(&path)?;
    let file = private_options(fs::OpenOptions::new().read(true)).open(path)?;
    let state: Discovery = serde_json::from_reader(file)
        .map_err(|_| error("Could not read local Connect routing state."))?;
    ensure!(
        state.version == 1,
        SafeError("Unsupported Connect routing state.".into())
    );
    let now = chrono::Utc::now().timestamp_millis();
    Ok(state.sessions.iter().any(|session| session.target.id == id)
        || state.join_attempts.iter().any(|(key, attempt)| {
            attempt.expires_at_ms > now
                && key.split_once(':').is_some_and(|(_, target)| target == id)
        }))
}

fn connect_caller(socket: &Path) -> Result<(String, Option<i32>)> {
    let (status, reply, peer) =
        cli::socket_response_with_peer(socket, "GET", "/whoami", &[], CALLER_SOCKET_TIMEOUT, &[])?;
    let identity = decode_socket_reply(status, &reply)?;
    let id = identity["session_id"]
        .as_str()
        .ok_or_else(|| error("Could not identify the local Connect session."))?;
    Ok((id.to_owned(), peer.pid))
}

/// What a core says about the caller (`GET /connect/local-state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LocalState {
    /// The caller has a room, or a pending join, on that core.
    pub(super) active: bool,
    /// The caller is an Antigravity conversation this core hands Relay
    /// Connect messages to through its hooks. Antigravity's hooks call
    /// Desktop's core, never the private Connect core. Older cores leave it
    /// out.
    pub(super) antigravity_hooks: bool,
}

/// The current core knows its own membership and pending join attempts. This
/// also works when a runtime socket does not reveal its app data directory.
pub(super) fn local_connect_state(socket: &Path) -> Result<Option<LocalState>> {
    let (status, body) = cli::socket_response_with_headers(
        socket,
        "GET",
        "/connect/local-state",
        &[],
        CALLER_SOCKET_TIMEOUT,
        &[],
    )?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|_| error("Could not read local Connect routing state."))?;
    match status {
        200 if value["ok"] == true => {
            let active = value["data"]["active"]
                .as_bool()
                .ok_or_else(|| error("Could not read local Connect routing state."))?;
            Ok(Some(LocalState {
                active,
                antigravity_hooks: value["data"]["antigravity_hooks"] == true,
            }))
        }
        404 => Ok(None),
        _ if value["ok"] == false && value["error"]["code"] == "codex_history_unavailable" => {
            Err(SocketError("codex_history_unavailable".into(), false, None).into())
        }
        403 if value["error"]["code"] == "not_a_relay_session" => Ok(Some(LocalState {
            active: false,
            antigravity_hooks: false,
        })),
        _ => Err(error("Could not confirm the local Connect session.")),
    }
}

fn legacy_data_dir(
    socket: &Path,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    core: &crate::relay::process::CommandLine,
) -> Option<PathBuf> {
    use crate::relay::app_store;
    let core_env = |key: &str| {
        if core.environment.is_some() {
            core.var(key)
        } else {
            env(key)
        }
    };
    // When the socket is in XDG_RUNTIME_DIR or a short temporary path,
    // its location does not identify the production core's app data.
    let explicit = core
        .arguments
        .iter()
        .enumerate()
        .find_map(|(index, argument)| {
            if argument == "--app-data-dir" {
                core.arguments.get(index + 1).map(String::as_str)
            } else {
                argument.strip_prefix("--app-data-dir=")
            }
        });
    let explicit = explicit.map(Path::new);
    if let Some(dir) = explicit.filter(|dir| dir.is_absolute()) {
        return Some(dir.to_path_buf());
    }
    if let Some(dir) = socket
        .parent()
        .filter(|dir| dir.ends_with("run"))
        .and_then(Path::parent)
        .filter(|dir| dir.ends_with(app_store::APP_ID))
    {
        return Some(dir.to_path_buf());
    }
    let opaque_runtime = socket
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name.to_string_lossy().starts_with("agent-relay"));
    if opaque_runtime && (core.arguments.is_empty() || core.environment.is_none()) {
        return None;
    }
    Some(app_store::resolve_data_dir(explicit, &core_env, home))
}

enum ProbeDecision {
    Use(PathBuf),
    Retry(Option<anyhow::Error>),
}

fn missing_history_error(state: Result<Option<LocalState>>) -> Option<anyhow::Error> {
    match state {
        Err(cause) if missing_codex_history(&cause) => Some(cause),
        _ => None,
    }
}

fn check_private_socket(home: &Path, private: Option<&PathBuf>) -> Result<ProbeDecision> {
    let Some(socket) = private else {
        return Ok(ProbeDecision::Retry(None));
    };
    let state = local_connect_state(socket);
    if matches!(&state, Ok(Some(LocalState { active: true, .. }))) {
        return Ok(ProbeDecision::Use(socket.clone()));
    }
    if matches!(&state, Ok(Some(_))) {
        return Ok(ProbeDecision::Retry(None));
    }
    if let Ok((id, _)) = connect_caller(socket) {
        if has_connect_state(&connect_data_dir(home), &id)? {
            return Ok(ProbeDecision::Use(socket.clone()));
        }
    }
    Ok(ProbeDecision::Retry(missing_history_error(state)))
}

fn legacy_caller_has_state(
    legacy: &Path,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    processes: &dyn ProcessTable,
) -> Result<bool> {
    let Ok((id, pid)) = connect_caller(legacy) else {
        return Ok(false);
    };
    let core = pid
        .map(|pid| processes.command_line(pid))
        .unwrap_or_default();
    let data = legacy_data_dir(legacy, home, env, &core).ok_or_else(|| {
        error("Agent Relay Desktop has a Connect session at an unknown data path. Update Desktop or retry from its session; no new join was started.")
    })?;
    has_connect_state(&data, &id)
}

fn check_legacy_socket(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    processes: &dyn ProcessTable,
    joining: bool,
) -> Result<ProbeDecision> {
    // An unsafe optional legacy pointer is never used, but must not prevent
    // a new room on the private core.
    let Some(legacy) = legacy_socket(home).ok().flatten() else {
        return Ok(ProbeDecision::Retry(None));
    };
    let state = local_connect_state(&legacy);
    if matches!(&state, Ok(Some(LocalState { active: true, .. }))) {
        return Ok(ProbeDecision::Use(legacy));
    }
    if joining
        && matches!(
            &state,
            Ok(Some(LocalState {
                antigravity_hooks: true,
                ..
            }))
        )
    {
        return Ok(ProbeDecision::Use(legacy));
    }
    if matches!(&state, Ok(Some(_))) {
        return Ok(ProbeDecision::Retry(None));
    }
    if legacy_caller_has_state(&legacy, home, env, processes)? {
        return Ok(ProbeDecision::Use(legacy));
    }
    Ok(ProbeDecision::Retry(missing_history_error(state)))
}

/// The core that holds the caller's room or pending join. With `joining`
/// (`connect join` or `connect create`), where the caller's new room goes: the private Connect core, except that an
/// Antigravity conversation joins through Desktop's core when that core
/// hands it Connect messages.
pub(super) fn existing_socket(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    processes: &dyn ProcessTable,
    joining: bool,
) -> Result<Option<PathBuf>> {
    let private = running_socket(home, env)?.filter(|socket| probe_ready(socket));
    let mut recovery = match check_private_socket(home, private.as_ref())? {
        ProbeDecision::Use(socket) => return Ok(Some(socket)),
        ProbeDecision::Retry(cause) => cause,
    };
    match check_legacy_socket(home, env, processes, joining)? {
        ProbeDecision::Use(socket) => return Ok(Some(socket)),
        ProbeDecision::Retry(Some(cause)) => recovery = Some(cause),
        ProbeDecision::Retry(None) => {}
    }
    // Unknown membership must not be turned into a new join on another
    // core. An independently identified active membership above wins.
    match recovery {
        Some(cause) => Err(cause),
        None => Ok(private),
    }
}

pub(super) fn socket_call(socket: &Path, method: &str, path: &str, body: &[u8]) -> Result<Value> {
    socket_call_with_headers(socket, method, path, body, &[])
}

pub(super) fn socket_call_with_headers(
    socket: &Path,
    method: &str,
    path: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) -> Result<Value> {
    let (status, bytes) =
        cli::socket_response_with_headers(socket, method, path, body, TIMEOUT, headers)?;
    decode_socket_reply(status, &bytes)
}

fn decode_socket_reply(status: u16, bytes: &[u8]) -> Result<Value> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| error("Unreadable Connect response."))?;
    if !(200..300).contains(&status) || value["ok"] != true {
        let code = value["error"]["code"]
            .as_str()
            .unwrap_or("connect_unavailable");
        // Only a bounded protocol code is printed, never a response body/token.
        let code = if code.len() <= 80 && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        {
            code
        } else {
            "connect_unavailable"
        };
        return Err(SocketError(code.to_owned(), false, None).into());
    }
    Ok(value["data"].clone())
}

pub(super) fn probe_ready(socket: &Path) -> bool {
    // A session route such as /setup/status requires an identified coding
    // session. The private HTTP socket exposes a bounded readiness route that
    // neither identifies a session nor permanently adopts the temporary core.
    cli::socket_response_with_headers(
        socket,
        "GET",
        "/connect/ready",
        &[],
        Duration::from_secs(2),
        &[],
    )
    .ok()
    .is_some_and(|(status, body)| {
        status == 200
            && serde_json::from_slice::<Value>(&body)
                .is_ok_and(|value| value["ok"] == true && value["data"]["ready"] == true)
    })
}

pub(super) fn ensure_probe(home: &Path, start: bool, joining: bool) -> Result<PathBuf> {
    let env = |key: &str| std::env::var(key).ok();
    if let Some(socket) = existing_socket(home, &env, &SystemProcesses::default(), joining)? {
        return Ok(socket);
    }
    ensure!(
        start,
        SafeError("No running relay. Use connect create or connect join first.".into())
    );
    let dir = connect_directory(home);
    private_directory(&dir)?;
    let log = private_options(fs::OpenOptions::new().append(true).create(true))
        .open(dir.join("probe.log"))?;
    let mut command = Process::new(std::env::current_exe()?);
    command
        .args(["serve", "--headless", "--connect-ephemeral"])
        .arg("--socket")
        .arg(connect_socket(home, &env))
        .arg("--app-data-dir")
        .arg(connect_data_dir(home))
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // This child owns only its new session; existing cores are never signalled.
    platform::process::new_session(&mut command);
    let mut child = command.spawn()?;
    // Never kill an existing daemon or delete its socket. Its instance lock
    // arbitrates a stale socket against a concurrently starting core.
    for _ in 0..100 {
        if let Some(socket) = running_socket(home, &env)? {
            if probe_ready(&socket) {
                return Ok(socket);
            }
        }
        let _ = child.try_wait()?; // a competing core may own the lock
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(error(
        "The headless probe did not become ready. Check ~/.agentworkforce/connect-cli/probe.log.",
    ))
}

pub(super) fn join(
    socket: &Path,
    link: &str,
    name: Option<&str>,
    claim: Option<&str>,
) -> Result<Value> {
    join_with(socket, link, name, claim.map(|claim| ("host_claim", claim)))
}

/// A join that hands the core `credential`: a hosted room's `host_claim`,
/// or a self-hosted room's already-issued `seat_token`.
pub(super) fn join_with(
    socket: &Path,
    link: &str,
    name: Option<&str>,
    credential: Option<(&str, &str)>,
) -> Result<Value> {
    let mut body = json!({"link":link});
    if let Some(name) = name {
        body["name"] = json!(name);
    }
    if let Some((field, value)) = credential {
        body[field] = json!(value);
    }
    socket_call(socket, "POST", "/connect/join", &serde_json::to_vec(&body)?)
}
