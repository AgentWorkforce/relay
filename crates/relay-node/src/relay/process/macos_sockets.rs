//! Kernel Unix socket paths through libproc's safe descriptor reader.
use super::macos_listener::{
    i32_at, unix_address, SOCKINFO_UN, SOI_KIND, SOI_OPTIONS, SOI_TYPE, UNIX_LOCAL_ADDRESS,
    UNIX_PEER_ADDRESS,
};
use super::{ProcessTable, UnixSocketPaths};
use libproc::libproc::bsd_info::BSDInfo;
use libproc::libproc::file_info::{
    pidfdinfo, ListFDs, PIDFDInfo, PIDFDInfoFlavor, ProcFDInfo, ProcFDType,
};
use libproc::libproc::proc_pid::{listpidinfo, pidinfo};

// Plain initialized bytes avoid reading an inactive Rust union member. The
// Darwin socket_fdinfo layout is decoded with bounded offsets, as for TCP.
#[repr(C, align(8))]
struct SocketBytes([u8; 1024]);
impl Default for SocketBytes {
    fn default() -> Self {
        Self([0; 1024])
    }
}
impl PIDFDInfo for SocketBytes {
    fn flavor() -> PIDFDInfoFlavor {
        PIDFDInfoFlavor::SocketInfo
    }
}

pub(super) fn paths(table: &dyn ProcessTable, pid: i32) -> UnixSocketPaths {
    let Some(process) = table.process(pid) else {
        return UnixSocketPaths::default();
    };
    let Ok(info) = pidinfo::<BSDInfo>(pid, 0) else {
        return UnixSocketPaths::default();
    };
    let capacity = info.pbi_nfiles as usize + 16;
    let Ok(fds) = listpidinfo::<ListFDs>(pid, capacity) else {
        return UnixSocketPaths::default();
    };
    let Some(mut paths) =
        collect_paths(&fds, capacity, |fd| pidfdinfo::<SocketBytes>(pid, fd).ok())
    else {
        return UnixSocketPaths::default();
    };
    if table.process(pid) != Some(process) {
        return UnixSocketPaths::default();
    }
    paths.listening.sort();
    paths.listening.dedup();
    paths.connected_to.sort();
    paths.connected_to.dedup();
    paths
}

// A full list may have been truncated while descriptors were opening. One
// unreadable socket may be the route we need, so neither case yields proof.
fn collect_paths(
    fds: &[ProcFDInfo],
    capacity: usize,
    mut read: impl FnMut(i32) -> Option<SocketBytes>,
) -> Option<UnixSocketPaths> {
    if fds.len() >= capacity {
        return None;
    }
    let mut paths = UnixSocketPaths::default();
    for fd in fds {
        if matches!(ProcFDType::from(fd.proc_fdtype), ProcFDType::Socket) {
            append(&read(fd.proc_fd)?.0, &mut paths);
        }
    }
    Some(paths)
}

fn append(info: &[u8], paths: &mut UnixSocketPaths) {
    if i32_at(info, SOI_KIND) != Some(SOCKINFO_UN)
        || i32_at(info, SOI_TYPE) != Some(libc::SOCK_STREAM)
    {
        return;
    }
    if info.get(SOI_OPTIONS..SOI_OPTIONS + 2).is_some_and(|bytes| {
        i16::from_ne_bytes([bytes[0], bytes[1]]) & libc::SO_ACCEPTCONN as i16 != 0
    }) {
        paths
            .listening
            .extend(unix_address(info, UNIX_LOCAL_ADDRESS));
    }
    paths
        .connected_to
        .extend(unix_address(info, UNIX_PEER_ADDRESS));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptors() -> [ProcFDInfo; 2] {
        [1, 2].map(|fd| ProcFDInfo {
            proc_fd: fd,
            proc_fdtype: ProcFDType::Socket as u32,
        })
    }

    fn route() -> SocketBytes {
        let mut bytes = SocketBytes::default();
        bytes.0[SOI_KIND..SOI_KIND + 4].copy_from_slice(&SOCKINFO_UN.to_ne_bytes());
        bytes.0[SOI_TYPE..SOI_TYPE + 4].copy_from_slice(&libc::SOCK_STREAM.to_ne_bytes());
        let path = b"/tmp/daemon.sock";
        bytes.0[UNIX_PEER_ADDRESS] = (path.len() + 2) as u8;
        bytes.0[UNIX_PEER_ADDRESS + 1] = libc::AF_UNIX as u8;
        bytes.0[UNIX_PEER_ADDRESS + 2..UNIX_PEER_ADDRESS + 2 + path.len()].copy_from_slice(path);
        bytes
    }

    #[test]
    fn unix_socket_paths_reject_a_full_descriptor_buffer_without_reading_it() {
        let mut reads = 0;
        assert!(collect_paths(&descriptors(), 2, |_| {
            reads += 1;
            Some(route())
        })
        .is_none());
        assert_eq!(reads, 0);
    }

    #[test]
    fn unix_socket_paths_discard_routes_if_a_later_descriptor_read_fails() {
        let fds = descriptors();
        let complete = collect_paths(&fds, 3, |_| Some(route())).unwrap();
        assert_eq!(complete.connected_to.len(), 2);
        let partial = collect_paths(&fds, 3, |fd| (fd == 1).then(route));
        assert!(partial.is_none());
    }
}
