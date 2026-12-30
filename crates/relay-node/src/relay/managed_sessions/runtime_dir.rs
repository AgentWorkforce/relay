//! Private runtime directory, socket path, and detached process helpers for
//! managed provider launches.

use crate::relay::existing_session::platform::{
    DirBuilderExt, FileTypeExt, MetadataExt, UnixStream,
};
use crate::relay::peer::current_uid;
use crate::relay::store::{random_hex, SessionKind};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Starts a provider in a new process session (`detach::start`). Managed
/// providers must outlive a core restart; reparenting alone leaves the
/// provider in the core's process session, where a supervisor can still tear
/// it down with the core.
pub(super) fn spawn_detached(
    executable: &Path,
    arguments: &[OsString],
    directory: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<i32, ()> {
    let log = Path::new(if cfg!(windows) { "NUL" } else { "/dev/null" });
    crate::relay::detach::start(None, executable, arguments, log, directory, environment)
        .map_err(|_| ())
}

#[cfg(unix)]
pub(super) fn unix_socket_path_fits(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    // Unix-domain socket paths must leave room for their terminating NUL.
    // Darwin's sun_path is 104 bytes; Linux's is 108.
    let capacity = std::mem::size_of::<libc::sockaddr_un>()
        - std::mem::offset_of!(libc::sockaddr_un, sun_path);
    path.as_os_str().as_bytes().len() < capacity
}

/// No path fits a Unix socket on Windows, where managed Grok leaders are
/// not available.
#[cfg(windows)]
pub(super) fn unix_socket_path_fits(_path: &Path) -> bool {
    false
}

pub(super) fn short_runtime_dir() -> PathBuf {
    #[cfg(unix)]
    let base = PathBuf::from("/tmp");
    #[cfg(windows)]
    let base = std::env::temp_dir();
    base.join(format!("agent-relay-managed-{}", current_uid()))
}

/// The harness a managed launch of `kind` starts, as Settings names it.
pub(super) fn managed_label(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::Grok => "Grok",
        _ => "OpenCode",
    }
}

/// Signals `pid` to end.
#[cfg(unix)]
pub(super) fn terminate_pid(pid: i32) {
    if pid > 0 {
        crate::platform::process::terminate(pid as u32);
    }
}

/// Never reached on Windows: managed providers are not available there, so
/// no managed process exists to end.
#[cfg(windows)]
pub(super) fn terminate_pid(_pid: i32) {}

pub(crate) fn private_short_runtime_dir() -> Result<PathBuf, ()> {
    // Fallback socket names are random and therefore never intentionally
    // reused. A same-uid (or root) process that pre-creates this private
    // directory can only deny service, and every ownership/mode mismatch
    // fails closed.
    prepare_private_runtime_dir(short_runtime_dir())
}

fn is_private_runtime_dir(directory: &Path) -> bool {
    fs::symlink_metadata(directory).is_ok_and(|metadata| {
        metadata.is_dir() && metadata.uid() == current_uid() && metadata.mode() & 0o077 == 0
    })
}

/// The random id of a probe-created Grok socket path, `grok-<id>.sock`.
pub(super) fn grok_socket_id(path: &Path) -> Option<&str> {
    grok_runtime_entry_id(path.file_name()?.to_str()?)
}

/// The id of `grok-<24 hex>.sock` or of the lock Grok keeps beside it
/// (`grok-<id>.lock` or `grok-<id>.sock.lock`). Nothing else is a Grok
/// runtime entry.
fn grok_runtime_entry_id(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("grok-")?;
    let id = [".sock.lock", ".sock", ".lock"]
        .into_iter()
        .find_map(|suffix| rest.strip_suffix(suffix))?;
    (id.len() == 24
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(id)
}

fn group_grok_runtime_entries(directory: &Path) -> Option<BTreeMap<String, Vec<PathBuf>>> {
    let entries = fs::read_dir(directory).ok()?;
    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(id) = name.to_str().and_then(grok_runtime_entry_id) {
            groups.entry(id.to_owned()).or_default().push(entry.path());
        }
    }
    Some(groups)
}

fn collect_removable_entries(paths: Vec<PathBuf>) -> Vec<(PathBuf, fs::Metadata)> {
    paths
        .into_iter()
        .filter_map(|path| {
            let metadata = fs::symlink_metadata(&path).ok()?;
            let file_type = metadata.file_type();
            (metadata.uid() == current_uid()
                && (file_type.is_file() || FileTypeExt::is_socket(&file_type)))
            .then_some((path, metadata))
        })
        .collect()
}

fn grok_socket_is_stale(directory: &Path, id: &str) -> bool {
    let socket = directory.join(format!("grok-{id}.sock"));
    match fs::symlink_metadata(&socket) {
        Err(error) => error.kind() == ErrorKind::NotFound,
        Ok(metadata) if FileTypeExt::is_socket(&metadata.file_type()) => {
            matches!(
                UnixStream::connect(&socket),
                Err(error) if error.kind() == ErrorKind::ConnectionRefused
            )
        }
        Ok(_) => false,
    }
}

/// Removes the socket and lock files of Grok leaders that no longer listen.
/// An id in `keep` belongs to a registry record whose leader is not known to
/// be gone, and an entry modified at or after `cutoff` may belong to a launch
/// still in progress; both stay. Otherwise the id is stale only on kernel
/// evidence: its socket is absent, or a connection to it is refused because
/// nothing listens on it. Only sockets and regular files of this uid are
/// removed. Best effort: anything left waits for the next sweep.
pub(super) fn sweep_grok_runtime_dir(directory: &Path, keep: &HashSet<String>, cutoff: SystemTime) {
    if !is_private_runtime_dir(directory) {
        return;
    }
    let Some(groups) = group_grok_runtime_entries(directory) else {
        return;
    };
    for (id, paths) in groups {
        if keep.contains(&id) {
            continue;
        }
        let removable = collect_removable_entries(paths);
        let recently_modified = removable.iter().any(|(_, metadata)| {
            metadata
                .modified()
                .map_or(true, |modified| modified >= cutoff)
        });
        if recently_modified || !grok_socket_is_stale(directory, &id) {
            continue;
        }
        for (path, _) in removable {
            let _ = fs::remove_file(path);
        }
    }
}

pub(super) fn prepare_private_runtime_dir(directory: PathBuf) -> Result<PathBuf, ()> {
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(_) => return Err(()),
    }
    let metadata = fs::symlink_metadata(&directory).map_err(|_| ())?;
    if !metadata.is_dir() || metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
        return Err(());
    }
    Ok(directory)
}

pub(crate) fn grok_socket_path(runtime_dir: &Path) -> Result<PathBuf, ()> {
    let name = format!("grok-{}.sock", random_hex(24));
    let preferred = runtime_dir.join(&name);
    if unix_socket_path_fits(&preferred) {
        return Ok(preferred);
    }
    let fallback = private_short_runtime_dir()?.join(name);
    unix_socket_path_fits(&fallback)
        .then_some(fallback)
        .ok_or(())
}

pub(super) fn grok_leader_arguments(socket_path: &Path) -> [OsString; 5] {
    [
        OsString::from("agent"),
        OsString::from("leader"),
        OsString::from("--no-exit-on-disconnect"),
        OsString::from("--leader-socket"),
        socket_path.as_os_str().to_owned(),
    ]
}
