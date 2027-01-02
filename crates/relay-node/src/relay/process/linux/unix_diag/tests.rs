use super::*;

#[test]
fn unix_socket_paths_discard_a_partial_descriptor_scan() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    symlink("socket:[123]", dir.path().join("1")).unwrap();
    symlink("/some/regular-file", dir.path().join("2")).unwrap();
    assert_eq!(socket_inodes(dir.path()), Some(BTreeSet::from([123])));
    // A descriptor whose link cannot be read must not leave a seemingly
    // unique socket from the rest of the list.
    fs::write(dir.path().join("3"), b"unreadable as a descriptor link").unwrap();
    assert_eq!(socket_inodes(dir.path()), None);
    let paths = socket_paths(dir.path());
    assert!(paths.listening.is_empty() && paths.connected_to.is_empty());
}

fn route(inode: u32) -> UnixSocket {
    UnixSocket {
        address: Some(PathBuf::from(format!("/tmp/daemon-{inode}.sock"))),
        peer: Some(inode + 10),
        listening: true,
        ..UnixSocket::default()
    }
}

#[test]
fn unix_socket_paths_discard_routes_if_a_later_socket_query_fails() {
    let complete = collect_paths(BTreeSet::from([1, 2]), |inode| Ok(Some(route(inode)))).unwrap();
    assert_eq!(complete.listening.len(), 2);
    assert_eq!(complete.connected_to.len(), 2);

    let mut queried = Vec::new();
    let partial = collect_paths(BTreeSet::from([1, 2]), |inode| {
        queried.push(inode);
        if inode == 2 {
            Err(())
        } else {
            Ok(Some(route(inode)))
        }
    });
    assert_eq!(queried, [1, 11, 2]);
    assert!(
        partial.is_err(),
        "earlier routes must not survive a failed query"
    );
    let paths = partial.unwrap_or_default();
    assert!(paths.listening.is_empty() && paths.connected_to.is_empty());
}

#[test]
fn unix_socket_paths_discard_routes_if_a_later_peer_query_fails() {
    let mut queried = Vec::new();
    let partial = collect_paths(BTreeSet::from([1, 2]), |inode| {
        queried.push(inode);
        if inode == 12 {
            Err(())
        } else {
            Ok(Some(route(inode)))
        }
    });
    assert_eq!(queried, [1, 11, 2, 12]);
    assert!(
        partial.is_err(),
        "a failed peer lookup is not an absent address"
    );
    let paths = partial.unwrap_or_default();
    assert!(paths.listening.is_empty() && paths.connected_to.is_empty());
}

#[test]
fn unix_socket_paths_skip_irrelevant_sockets_and_cache_successful_peer_queries() {
    let mut queried = Vec::new();
    let paths = collect_paths(BTreeSet::from([1, 2, 3]), |inode| {
        queried.push(inode);
        Ok(match inode {
            2 => None,
            1 | 3 => Some(UnixSocket {
                peer: Some(11),
                ..route(inode)
            }),
            _ => Some(route(inode)),
        })
    })
    .unwrap();
    assert_eq!(queried, [1, 11, 2, 3]);
    assert_eq!(paths.listening.len(), 2);
    assert_eq!(
        paths.connected_to,
        vec![PathBuf::from("/tmp/daemon-11.sock"); 2]
    );
}

fn error_reply(inode: u32, error: i32) -> Vec<u8> {
    let mut reply = vec![0; 36];
    reply[..4].copy_from_slice(&36u32.to_ne_bytes());
    reply[4..6].copy_from_slice(&NLMSG_ERROR.to_ne_bytes());
    reply[8..12].copy_from_slice(&inode.to_ne_bytes());
    reply[16..20].copy_from_slice(&error.to_ne_bytes());
    // nlmsgerr includes the original request header.
    reply[20..24].copy_from_slice(&40u32.to_ne_bytes());
    reply[24..26].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    reply[28..32].copy_from_slice(&inode.to_ne_bytes());
    reply
}

#[test]
fn unix_diag_only_treats_kernel_enoent_as_an_absent_socket() {
    assert!(decode(&error_reply(7, -libc::ENOENT), 7).unwrap().is_none());
    for error in [-libc::EPERM, -libc::EAGAIN, -libc::ENOMEM, -libc::EINTR, 0] {
        assert!(decode(&error_reply(7, error), 7).is_err());
    }
    assert!(decode(&error_reply(7, -libc::ENOENT), 8).is_err());
    let mut wrong_request = error_reply(7, -libc::ENOENT);
    wrong_request[28..32].copy_from_slice(&8u32.to_ne_bytes());
    assert!(decode(&wrong_request, 7).is_err());
    let mut truncated = error_reply(7, -libc::ENOENT);
    truncated.truncate(20);
    truncated[..4].copy_from_slice(&20u32.to_ne_bytes());
    assert!(decode(&truncated, 7).is_err());
}

fn stream_reply(inode: u32) -> Vec<u8> {
    let mut reply = vec![0; 32];
    reply[..4].copy_from_slice(&32u32.to_ne_bytes());
    reply[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    reply[8..12].copy_from_slice(&inode.to_ne_bytes());
    reply[16] = libc::AF_UNIX as u8;
    reply[17] = libc::SOCK_STREAM as u8;
    reply[18] = TCP_LISTEN;
    reply[20..24].copy_from_slice(&inode.to_ne_bytes());
    reply
}

#[test]
fn unix_diag_distinguishes_nonstream_sockets_from_invalid_replies() {
    let mut reply = stream_reply(7);
    assert!(decode(&reply, 7).unwrap().unwrap().listening);
    reply[17] = libc::SOCK_DGRAM as u8;
    assert!(decode(&reply, 7).unwrap().is_none());
    reply[16] = libc::AF_INET as u8;
    assert!(decode(&reply, 7).is_err());
    assert!(decode(&stream_reply(7), 8).is_err());
    let mut malformed = stream_reply(7);
    malformed.extend_from_slice(&[1, 0, 0, 0]);
    malformed[..4].copy_from_slice(&36u32.to_ne_bytes());
    assert!(decode(&malformed, 7).is_err());
    for end in 0..32 {
        assert!(decode(&stream_reply(7)[..end], 7).is_err());
    }
}

#[test]
fn unix_diag_query_ignores_tcp_without_losing_a_unix_listener() {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixListener;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let inode = |fd| {
        fs::read_link(format!("/proc/self/fd/{fd}"))
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("socket:[")
            .unwrap()
            .strip_suffix(']')
            .unwrap()
            .parse::<u32>()
            .unwrap()
    };
    let diag = diag_socket().unwrap();
    assert!(query(&diag, inode(tcp.as_raw_fd())).unwrap().is_none());
    let found = query(&diag, inode(listener.as_raw_fd())).unwrap().unwrap();
    assert!(found.listening);
    assert_eq!(found.address.as_ref(), Some(&path));
}

#[test]
fn unix_socket_paths_keep_listener_after_an_accepted_peer_closes() {
    use std::os::unix::net::{UnixListener, UnixStream};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("still-listening.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let client = UnixStream::connect(&path).unwrap();
    let _accepted = listener.accept().unwrap();
    drop(client);
    let paths = socket_paths(Path::new(&format!("/proc/{}/fd", std::process::id())));
    assert!(
        paths.listening.contains(&path),
        "a closed peer hid the listener"
    );
}

#[test]
fn unix_socket_paths_only_skip_a_zero_inode_peer_when_fully_shut_down() {
    for shutdown in [None, Some(0), Some(1), Some(2), Some(FULL_SHUTDOWN)] {
        let mut queried = Vec::new();
        let paths = collect_paths(BTreeSet::from([1, 2]), |inode| {
            queried.push(inode);
            assert_ne!(inode, 0, "zero is never a queryable socket inode");
            Ok(Some(if inode == 2 {
                UnixSocket {
                    peer: Some(0),
                    shutdown,
                    ..UnixSocket::default()
                }
            } else {
                route(inode)
            }))
        });
        assert_eq!(queried, [1, 11, 2]);
        if shutdown == Some(FULL_SHUTDOWN) {
            let paths = paths.unwrap();
            assert_eq!(paths.listening, [PathBuf::from("/tmp/daemon-1.sock")]);
            assert_eq!(paths.connected_to, [PathBuf::from("/tmp/daemon-11.sock")]);
        } else {
            assert!(paths.is_err(), "an unresolved peer cannot prove uniqueness");
        }
    }
}

#[test]
fn unix_diag_decodes_shutdown_and_rejects_a_malformed_shutdown_attribute() {
    let mut reply = stream_reply(7);
    reply.extend_from_slice(&5u16.to_ne_bytes());
    reply.extend_from_slice(&UNIX_DIAG_SHUTDOWN.to_ne_bytes());
    reply.extend_from_slice(&[FULL_SHUTDOWN, 0, 0, 0]);
    reply[..4].copy_from_slice(&40u32.to_ne_bytes());
    assert_eq!(
        decode(&reply, 7).unwrap().unwrap().shutdown,
        Some(FULL_SHUTDOWN)
    );
    reply[32..34].copy_from_slice(&6u16.to_ne_bytes());
    assert!(decode(&reply, 7).is_err());
}
