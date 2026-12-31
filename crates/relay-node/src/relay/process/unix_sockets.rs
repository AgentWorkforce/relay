#[cfg(test)]
use super::{ProcessTable, SystemProcesses};
use std::path::PathBuf;

/// Filesystem paths from Unix stream descriptors of one process.
#[derive(Clone, Debug, Default)]
pub struct UnixSocketPaths {
    pub listening: Vec<PathBuf>,
    pub connected_to: Vec<PathBuf>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[test]
fn unix_socket_paths_report_the_listener_and_the_connected_peer() {
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let _duplicate_listener = listener.try_clone().unwrap();
    let client = UnixStream::connect(&path).unwrap();
    let _server = listener.accept().unwrap();
    let table = SystemProcesses::default();
    let pid = std::process::id() as i32;
    let paths = table.unix_socket_paths(pid);
    assert_eq!(
        paths
            .listening
            .iter()
            .filter(|found| *found == &path)
            .count(),
        1,
        "{paths:?}"
    );
    assert!(paths.connected_to.contains(&path), "{paths:?}");
    drop(client);
    assert!(!table.unix_socket_paths(pid).connected_to.contains(&path));
}
