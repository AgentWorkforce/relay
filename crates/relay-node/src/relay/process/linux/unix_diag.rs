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
const NLMSG_ERROR: u16 = 2;
const UDIAG_SHOW_NAME_AND_PEER: u32 = 1 | (1 << 2);
const UNIX_DIAG_NAME: u16 = 0;
const UNIX_DIAG_PEER: u16 = 2;
const UNIX_DIAG_SHUTDOWN: u16 = 6;
const FULL_SHUTDOWN: u8 = 3;
const TCP_LISTEN: u8 = 10;

#[derive(Default)]
struct UnixSocket {
    address: Option<PathBuf>,
    peer: Option<u32>,
    shutdown: Option<u8>,
    listening: bool,
}

pub(super) fn socket_paths(fd_dir: &Path) -> UnixSocketPaths {
    let Some(inodes) = socket_inodes(fd_dir) else {
        return UnixSocketPaths::default();
    };
    if inodes.is_empty() {
        return UnixSocketPaths::default();
    }
    let Some(socket) = diag_socket() else {
        return UnixSocketPaths::default();
    };
    let deadline = Instant::now() + Duration::from_millis(100);
    collect_paths(inodes, |inode| {
        if Instant::now() >= deadline {
            return Err(());
        }
        let info = query(&socket, inode)?;
        if Instant::now() >= deadline {
            return Err(());
        }
        Ok(info)
    })
    .unwrap_or_default()
}

// Only a complete scan can prove that a daemon route is unique. An irrelevant
// socket is a successful query with no stream; unavailable observations abort
// the scan, including peer lookups after an earlier route was already found.
fn collect_paths(
    inodes: BTreeSet<u32>,
    mut query: impl FnMut(u32) -> Result<Option<UnixSocket>, ()>,
) -> Result<UnixSocketPaths, ()> {
    let mut paths = UnixSocketPaths::default();
    let mut peers = HashMap::new();
    for inode in inodes {
        let Some(info) = query(inode)? else {
            continue;
        };
        if info.listening {
            paths.listening.extend(info.address);
        }
        if let Some(peer) = info.peer {
            if peer == 0 {
                // A closed peer has no inode. A live zero-inode peer is
                // unresolved, so it still invalidates the complete scan.
                if info.shutdown == Some(FULL_SHUTDOWN) {
                    continue;
                }
                return Err(());
            }
            let path = match peers.entry(peer) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(query(peer)?.and_then(|info| info.address))
                }
            };
            paths.connected_to.extend(path.clone());
        }
    }
    Ok(paths)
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

fn query(socket: &DiagSocket, inode: u32) -> Result<Option<UnixSocket>, ()> {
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
    let sent = socket::send(socket.0, &request, MsgFlags::empty()).map_err(|_| ())?;
    if sent != request.len() {
        return Err(());
    }
    let mut reply = [0u8; 1024];
    let (read, sender) = socket::recvfrom::<NetlinkAddr>(socket.0, &mut reply).map_err(|_| ())?;
    if sender.ok_or(())?.pid() != 0 {
        return Err(());
    }
    decode(reply.get(..read).ok_or(())?, inode)
}

fn decode(reply: &[u8], inode: u32) -> Result<Option<UnixSocket>, ()> {
    let length = word(reply.get(..4))? as usize;
    let reply = reply.get(..length).ok_or(())?;
    if word(reply.get(8..12))? != inode {
        return Err(());
    }
    let kind = u16::from_ne_bytes(reply.get(4..6).ok_or(())?.try_into().map_err(|_| ())?);
    if kind == NLMSG_ERROR {
        return decode_error(reply, inode);
    }
    if kind != SOCK_DIAG_BY_FAMILY
        || reply.get(16) != Some(&(libc::AF_UNIX as u8))
        || word(reply.get(20..24))? != inode
    {
        return Err(());
    }
    let mut socket = UnixSocket {
        listening: *reply.get(18).ok_or(())? == TCP_LISTEN,
        ..UnixSocket::default()
    };
    decode_attributes(reply.get(32..).ok_or(())?, &mut socket).ok_or(())?;
    Ok((reply[17] == libc::SOCK_STREAM as u8).then_some(socket))
}

fn word(bytes: Option<&[u8]>) -> Result<u32, ()> {
    Ok(u32::from_ne_bytes(
        bytes.ok_or(())?.try_into().map_err(|_| ())?,
    ))
}

fn decode_error(reply: &[u8], inode: u32) -> Result<Option<UnixSocket>, ()> {
    // SOCK_DIAG returns ENOENT for an inode outside AF_UNIX (e.g. TCP)
    // or a socket closed since enumeration. Other errors are not absence.
    let error = word(reply.get(16..20))? as i32;
    if error == -libc::ENOENT
        && reply.get(20..36).is_some()
        && word(reply.get(20..24))? == 40
        && reply.get(24..26) == Some(SOCK_DIAG_BY_FAMILY.to_ne_bytes().as_slice())
        && word(reply.get(28..32))? == inode
    {
        Ok(None)
    } else {
        Err(())
    }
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
            UNIX_DIAG_SHUTDOWN => {
                let [shutdown] = body else { return None };
                socket.shutdown = Some(*shutdown);
            }
            _ => {}
        }
        attrs = attrs.get((len + 3) & !3..)?;
    }
    Some(())
}

#[cfg(test)]
mod tests;
