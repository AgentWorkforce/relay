//! Linux's SOCK_DIAG asks for the address and connected peer of a socket
//! inode. procfs supplies the inodes actually held by the target process.
use super::UnixSocketPaths;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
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
    let Ok(entries) = fs::read_dir(fd_dir) else {
        return UnixSocketPaths::default();
    };
    let inodes: BTreeSet<u32> = entries
        .flatten()
        .filter_map(|entry| {
            let link = fs::read_link(entry.path()).ok()?;
            link.to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse()
                .ok()
        })
        .collect();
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

fn diag_socket() -> Option<OwnedFd> {
    // SAFETY: socket returns a uniquely owned descriptor on success.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_SOCK_DIAG,
        )
    };
    if fd < 0 {
        return None;
    }
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    let timeout = libc::timeval {
        tv_sec: 0,
        tv_usec: 25_000,
    };
    let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    // This is a kernel-only connection, with a receive timeout if a query
    // loses its reply. No packet is sent to a userspace recipient.
    let status = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&timeout as *const libc::timeval).cast(),
            std::mem::size_of_val(&timeout) as libc::socklen_t,
        )
    };
    if status != 0 {
        return None;
    }
    let status = unsafe {
        libc::connect(
            fd,
            (&address as *const libc::sockaddr_nl).cast(),
            std::mem::size_of_val(&address) as libc::socklen_t,
        )
    };
    (status == 0).then_some(socket)
}

fn query(socket: &OwnedFd, inode: u32) -> Option<UnixSocket> {
    // nlmsghdr (16 bytes), then unix_diag_req (24 bytes).
    let mut request = [0u8; 40];
    request[..4].copy_from_slice(&40u32.to_ne_bytes());
    request[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    request[6..8].copy_from_slice(&NLM_F_REQUEST.to_ne_bytes());
    request[8..12].copy_from_slice(&inode.to_ne_bytes());
    request[16] = libc::AF_UNIX as u8;
    request[20..24].copy_from_slice(&u32::MAX.to_ne_bytes()); // all states
    request[24..28].copy_from_slice(&inode.to_ne_bytes());
    request[28..32].copy_from_slice(&UDIAG_SHOW_NAME_AND_PEER.to_ne_bytes());
    request[32..].fill(0xff); // any socket cookie
    let fd = socket.as_raw_fd();
    let sent = unsafe { libc::send(fd, request.as_ptr().cast(), request.len(), 0) };
    if sent != request.len() as isize {
        return None;
    }
    let mut reply = [0u8; 1024];
    let mut sender: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    let mut sender_len = std::mem::size_of_val(&sender) as libc::socklen_t;
    let read = unsafe {
        libc::recvfrom(
            fd,
            reply.as_mut_ptr().cast(),
            reply.len(),
            0,
            (&mut sender as *mut libc::sockaddr_nl).cast(),
            &mut sender_len,
        )
    };
    let reply = reply.get(..usize::try_from(read).ok()?)?;
    (sender.nl_pid == 0).then_some(())?;
    decode(reply, inode)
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
    let mut attrs = reply.get(32..)?; // past nlmsghdr and unix_diag_msg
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
    Some(socket)
}
