use super::{default_leader_socket, grok_home, is_leader, open_leader_pids, socket_peer_matches};
use crate::relay::grok::is_unified_client;
use crate::relay::process::ProcessTable;
use std::path::{Path, PathBuf};

/// A malformed or repeated option must never fall back to a default socket.
pub(crate) fn explicit_socket(arguments: &[String]) -> Result<Option<PathBuf>, ()> {
    let mut socket = None;
    for (index, argument) in arguments.iter().enumerate() {
        let value = if argument == "--leader-socket" {
            Some(arguments.get(index + 1).ok_or(())?.as_str())
        } else {
            argument.strip_prefix("--leader-socket=")
        };
        if let Some(value) = value {
            let path = PathBuf::from(value);
            if !path.is_absolute() || socket.replace(path).is_some() {
                return Err(());
            }
        }
    }
    Ok(socket)
}

/// Explicit sockets take precedence. For a unified leader that names none,
/// the kernel supplies the listening path, including hashed runtime paths.
/// The binding still verifies socket ownership, identity and credentials.
pub(crate) fn leader_socket_paths(
    table: &dyn ProcessTable,
    pid: i32,
    allow_default: bool,
) -> Vec<PathBuf> {
    let args = table.arguments(pid);
    if !is_leader(&args) {
        return Vec::new();
    }
    match explicit_socket(&args) {
        Ok(Some(path)) => return vec![path],
        Err(()) => return Vec::new(),
        Ok(None) => {}
    }
    if !allow_default || !is_unified_client(table, pid) {
        let default = allow_default
            .then(|| default_leader_socket(table, pid))
            .flatten();
        return super::leader_socket(&args, default.as_deref())
            .into_iter()
            .collect();
    }

    let default = default_leader_socket(table, pid);
    table
        .unix_socket_paths(pid)
        .listening
        .into_iter()
        .filter(|path| default.as_ref() == Some(path) || is_daemon_leader(path))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// A unified TUI may use its own daemon even when it asked to share one.
/// Match its connected peer with a proven leader for that exact daemon.
pub(crate) fn socket_for_client(table: &dyn ProcessTable, pid: i32) -> Option<PathBuf> {
    let arguments = table.arguments(pid);
    if arguments.iter().any(|arg| arg == "--no-leader") {
        return None;
    }
    let explicit = explicit_socket(&arguments).ok()?;
    if !is_unified_client(table, pid) {
        return explicit.or_else(|| default_leader_socket(table, pid));
    }

    let client = table.process(pid)?;
    let peers = table.unix_socket_paths(pid).connected_to;
    if peers.is_empty() {
        return None;
    }
    let home = grok_home(table, pid)?;
    let mut sockets = open_leader_pids(table, client.uid)
        .into_iter()
        .filter(|leader| {
            is_unified_client(table, *leader) && grok_home(table, *leader).as_ref() == Some(&home)
        })
        .flat_map(|leader| {
            leader_socket_paths(table, leader, true)
                .into_iter()
                .map(move |path| (leader, path))
        })
        .filter(|(leader, path)| {
            explicit.as_ref().is_none_or(|explicit| explicit == path)
                && peers.iter().any(|peer| peer_matches_leader(peer, path))
                && socket_peer_matches(path, client.uid, *leader)
        });
    let (_, socket) = sockets.next()?;
    (sockets.next().is_none() && table.process(pid) == Some(client)).then_some(socket)
}

fn is_daemon_leader(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".sock.leader.sock"))
}

fn peer_matches_leader(peer: &Path, leader: &Path) -> bool {
    let mut leader_for_peer = peer.as_os_str().to_owned();
    leader_for_peer.push(".leader.sock");
    let mut daemon_for_leader = leader.as_os_str().to_owned();
    daemon_for_leader.push(".daemon");
    peer == leader || leader == Path::new(&leader_for_peer) || peer == Path::new(&daemon_for_leader)
}
