//! Paseo-hosted `grok agent stdio` discovery and leader-socket attachment checks.

use super::{active_sessions, is_grok_process, ActiveSession, GrokConfig};
use crate::relay::existing_session::platform;
use crate::relay::process::ProcessTable;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Whether `arguments` are a `grok agent stdio` client, including
/// `grok agent --no-leader stdio`. A leader is not one: it serves clients
/// and does not itself name a session. `--no-leader` still matches here;
/// that client is listed and is not deliverable.
fn is_stdio_agent(arguments: &[String]) -> bool {
    let Some(agent) = arguments.iter().position(|argument| argument == "agent") else {
        return false;
    };
    let rest = &arguments[agent + 1..];
    rest.iter().any(|argument| argument == "stdio")
        && !rest.iter().any(|argument| argument == "leader")
}

/// The leader socket `pid` is attached to. `--no-leader` is attached to
/// none. One `--leader-socket` names that socket; two name none, the same
/// rule as a leader's own argv. Otherwise the socket is `leader.sock` in
/// this process's Grok home. This is the Paseo deliverability check. A TUI
/// keeps [`preferred_leader_socket`], which does not treat `--no-leader` as
/// detachment.
pub(crate) fn attached_leader_socket(table: &dyn ProcessTable, pid: i32) -> Option<PathBuf> {
    let arguments = table.arguments(pid);
    if arguments.iter().any(|argument| argument == "--no-leader") {
        return None;
    }
    let mut named = arguments
        .windows(2)
        .filter(|pair| pair[0] == "--leader-socket")
        .map(|pair| PathBuf::from(&pair[1]));
    match named.next() {
        Some(socket) => named.next().is_none().then_some(socket),
        None => crate::relay::existing_session::grok::default_leader_socket(table, pid),
    }
}

/// The socket registration prefers for a Grok client already listed as
/// deliverable: the first `--leader-socket` in its argv, else `leader.sock`
/// in its own Grok home. `--no-leader` does not change this. A Paseo client
/// started that way is left out of `open_sessions` before this is asked, so
/// a TUI that passes the flag still prefers its own home.
pub(crate) fn preferred_leader_socket(table: &dyn ProcessTable, pid: i32) -> Option<PathBuf> {
    let arguments = table.arguments(pid);
    let named = arguments
        .windows(2)
        .find(|pair| pair[0] == "--leader-socket")
        .map(|pair| PathBuf::from(&pair[1]));
    named.or_else(|| crate::relay::existing_session::grok::default_leader_socket(table, pid))
}

/// Whether a leader of `uid` is serving the socket `pid` is attached to.
/// A `--no-leader` client, or a client whose socket no leader has, is not.
pub(super) fn client_reaches_leader(table: &dyn ProcessTable, uid: u32, pid: i32) -> bool {
    let Some(socket) = attached_leader_socket(table, pid) else {
        return false;
    };
    use crate::relay::existing_session::grok::{
        default_leader_socket, leader_socket, open_leader_pids,
    };
    open_leader_pids(table, uid).into_iter().any(|leader| {
        let default = default_leader_socket(table, leader);
        leader_socket(&table.arguments(leader), default.as_deref())
            .is_some_and(|served| served == socket)
    })
}

fn paseo_session_for_pid(table: &dyn ProcessTable, uid: u32, pid: i32) -> Option<ActiveSession> {
    let process = table.process(pid).filter(|process| process.uid == uid)?;
    if !is_grok_process(table, pid)
        || !is_stdio_agent(&table.arguments(pid))
        || !crate::relay::paseo::under_daemon_excluding(table, uid, pid, &|ancestor| {
            is_grok_process(table, ancestor)
        })
        || !table.environment_readable(pid)
    {
        return None;
    }
    let agent_id = table.environment_var(pid, "PASEO_AGENT_ID")?;
    let cwd =
        crate::relay::paseo::normalize_directory(&table.environment_var(pid, "PASEO_AGENT_CWD")?);
    if !Path::new(&cwd).is_absolute() {
        return None;
    }
    let paseo_home = crate::relay::paseo::home_of(table, pid)?;
    let session_id = crate::relay::paseo::grok_session_id(&paseo_home, &agent_id, &cwd)?;
    let grok_home = crate::relay::existing_session::grok::grok_home(table, pid)?;
    let store = GrokConfig { home: grok_home };
    if !store.session_dir(&cwd, &session_id).is_dir() {
        return None;
    }
    // A pid recycled while this was read is not the session.
    if table.process(pid) != Some(process) {
        return None;
    }
    Some(ActiveSession {
        session_id,
        pid,
        cwd: Some(cwd),
        opened_at_ms: None,
    })
}

/// Grok sessions Paseo is driving. Each is a `grok agent stdio` of this user
/// under the packaged Paseo helper, with no other Grok process between it
/// and that helper, and the session id is the one that helper's agent record
/// names for `PASEO_AGENT_ID`, accepted only when
/// that process's own Grok session directory for `PASEO_AGENT_CWD` exists.
/// The home is the process's `GROK_HOME` or `~/.grok`, never the probe's.
/// The pid is the stdio client. A client that shares no running leader is
/// still returned: listing it is separate from delivering to it.
pub fn paseo_sessions(table: &dyn ProcessTable, uid: u32) -> Vec<ActiveSession> {
    // Paseo and Grok's leader are not available on Windows.
    if !platform::SUPPORTED {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for pid in table.all_pids() {
        let Some(session) = paseo_session_for_pid(table, uid, pid) else {
            continue;
        };
        if seen.insert(session.session_id.clone()) {
            found.push(session);
        }
    }
    found
}

/// Why `session_id` must not be bound to a leader. `None` when it is not a
/// Paseo-only session, or when its stdio client is attached to a leader that
/// is running. Binding anything else would prompt a different Grok process
/// than the chat Paseo is showing.
pub fn paseo_unbindable(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
) -> Option<String> {
    let client = paseo_sessions(table, uid)
        .into_iter()
        .find(|session| session.session_id == session_id)?;
    if active_sessions(config, table, uid)
        .iter()
        .any(|session| session.session_id == session_id)
    {
        return None;
    }
    if attached_leader_socket(table, client.pid).is_none() {
        return Some(
            "This Grok session is running without a shared leader, so a message would not reach the chat in Paseo."
                .into(),
        );
    }
    if !client_reaches_leader(table, uid, client.pid) {
        return Some(
            "No Grok leader is running for this session. Turn on Grok leader mode in Settings, then restart Grok."
                .into(),
        );
    }
    None
}

/// Why a message must not be sent through an already-bound leader on
/// `socket`. `None` when no Paseo-only client is driving the session, or
/// when that client is attached to `socket`. A client that has since started
/// with `--no-leader`, or attached to another socket, would not show the
/// message in Paseo's chat. A client that has exited leaves the leader, as a
/// closed TUI does.
pub fn paseo_delivery_block(
    config: &GrokConfig,
    table: &dyn ProcessTable,
    uid: u32,
    session_id: &str,
    socket: &Path,
) -> Option<String> {
    let client = paseo_sessions(table, uid)
        .into_iter()
        .find(|session| session.session_id == session_id)?;
    if active_sessions(config, table, uid)
        .iter()
        .any(|session| session.session_id == session_id)
    {
        return None;
    }
    match attached_leader_socket(table, client.pid) {
        None => Some(
            "This Grok session is running without a shared leader, so a message would not reach the chat in Paseo."
                .into(),
        ),
        Some(attached) if attached == socket => None,
        Some(_) => Some(
            "This Grok session is attached to a different leader, so a message would not reach the chat in Paseo."
                .into(),
        ),
    }
}
