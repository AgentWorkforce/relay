//! Linux's SOCK_DIAG asks for the address and connected peer of a socket
//! inode. procfs supplies the inodes actually held by the target process.
use super::UnixSocketPaths;
use nix::sys::socket::{
    self, AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType,
};
use nix::sys::time::TimeVal;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SOCK_DIAG_BY_FAMILY: u16 = 20;
const NLM_F_REQUEST: u16 = 1;
const UDIAG_SHOW_NAME_AND_PEER: u32 = 1 | (1 << 2);
const UNIX_DIAG_NAME: u16 = 0;
const UNIX_DIAG_PEER: u16 = 2;
const TCP_LISTEN: u8 = 10;

#[derive(Default)]
struct UnixSocket {
    address: Option<PathBuf>,
    peer: Option<u32>,
    listening: bool,
}

pub(super) fn socket_paths(fd_dir: &Path) -> UnixSocketPaths {
    let Some(inodes) = socket_inodes(fd_dir) else {
        return UnixSocketPaths::default();
    };
    let mut paths = UnixSocketPaths::default();
    if inodes.is_empty() {
        return paths;
    }
    let Some(socket) = diag_socket() else {
        return paths;
    };
    let mut peers = HashMap::new();
    let deadline = Instant::now() + Duration::from_millis(100);
    for inode in inodes {
        if Instant::now() >= deadline {
            return UnixSocketPaths::default();
        }
        let Some(info) = query(&socket, inode) else {
            continue;
        };
        if info.listening {
            paths.listening.extend(info.address);
        }
        if let Some(peer) = info.peer {
            let path = peers
                .entry(peer)
                .or_insert_with(|| query(&socket, peer).and_then(|info| info.address));
            paths.connected_to.extend(path.clone());
        }
    }
    paths
}

// A partial descriptor list cannot prove that a route is unique. A closed
// descriptor may disappear during the walk; other read failures discard it.
fn socket_inodes(fd_dir: &Path) -> Option<BTreeSet<u32>> {
    let mut inodes = BTreeSet::new();
    for entry in fs::read_dir(fd_dir).ok()? {
        let link = match fs::read_link(entry.ok()?.path()) {
            Ok(link) => link,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if let Some(inode) = link.to_str().and_then(|text| {
            text.strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse()
                .ok()
        }) {
            inodes.insert(inode);
        }
    }
    Some(inodes)
}

struct DiagSocket(RawFd);

impl Drop for DiagSocket {
    fn drop(&mut self) {
        let _ = nix::unistd::close(self.0);
    }
}

fn diag_socket() -> Option<DiagSocket> {
    let socket = DiagSocket(
        socket::socket(
            AddressFamily::Netlink,
            SockType::Raw,
            SockFlag::SOCK_CLOEXEC,
            SockProtocol::NetlinkSockDiag,
        )
        .ok()?,
    );
    socket::setsockopt(
        socket.0,
        socket::sockopt::ReceiveTimeout,
        &TimeVal::new(0, 25_000),
    )
    .ok()?;
    // Connect only to the kernel, never a userspace recipient.
    socket::connect(socket.0, &NetlinkAddr::new(0, 0)).ok()?;
    Some(socket)
}

fn query(socket: &DiagSocket, inode: u32) -> Option<UnixSocket> {
    // nlmsghdr (16 bytes), then unix_diag_req (24 bytes).
    let mut request = [0u8; 40];
    request[..4].copy_from_slice(&40u32.to_ne_bytes());
    request[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    request[6..8].copy_from_slice(&NLM_F_REQUEST.to_ne_bytes());
    request[8..12].copy_from_slice(&inode.to_ne_bytes());
    request[16] = libc::AF_UNIX as u8;
    request[20..24].copy_from_slice(&u32::MAX.to_ne_bytes());
    request[24..28].copy_from_slice(&inode.to_ne_bytes());
    request[28..32].copy_from_slice(&UDIAG_SHOW_NAME_AND_PEER.to_ne_bytes());
    request[32..].fill(0xff);
    let sent = socket::send(socket.0, &request, MsgFlags::empty()).ok()?;
    if sent != request.len() {
        return None;
    }
    let mut reply = [0u8; 1024];
    let (read, sender) = socket::recvfrom::<NetlinkAddr>(socket.0, &mut reply).ok()?;
    if sender?.pid() != 0 {
        return None;
    }
    decode(reply.get(..read)?, inode)
}

fn decode(reply: &[u8], inode: u32) -> Option<UnixSocket> {
    let length = u32::from_ne_bytes(reply.get(..4)?.try_into().ok()?) as usize;
    let reply = reply.get(..length)?;
    if u16::from_ne_bytes(reply.get(4..6)?.try_into().ok()?) != SOCK_DIAG_BY_FAMILY
        || u32::from_ne_bytes(reply.get(8..12)?.try_into().ok()?) != inode
        || reply.get(16..18)? != [libc::AF_UNIX as u8, libc::SOCK_STREAM as u8]
        || u32::from_ne_bytes(reply.get(20..24)?.try_into().ok()?) != inode
    {
        return None;
    }

    let mut socket = UnixSocket {
        listening: *reply.get(18)? == TCP_LISTEN,
        ..UnixSocket::default()
    };
    decode_attributes(reply.get(32..)?, &mut socket)?;
    Some(socket)
}

fn decode_attributes(mut attrs: &[u8], socket: &mut UnixSocket) -> Option<()> {
    while !attrs.is_empty() {
        let len = u16::from_ne_bytes(attrs.get(..2)?.try_into().ok()?) as usize;
        let kind = u16::from_ne_bytes(attrs.get(2..4)?.try_into().ok()?);
        let body = attrs.get(4..len)?;
        match kind {
            UNIX_DIAG_NAME if body.first() == Some(&b'/') => {
                let path = body.split(|byte| *byte == 0).next()?;
                socket.address = Some(PathBuf::from(std::ffi::OsStr::from_bytes(path)));
            }
            UNIX_DIAG_PEER => socket.peer = Some(u32::from_ne_bytes(body.try_into().ok()?)),
            _ => {}
        }
        attrs = attrs.get((len + 3) & !3..)?;
    }
    Some(())
}

#[cfg(test)]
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
