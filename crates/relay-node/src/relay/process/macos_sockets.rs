//! Kernel Unix socket paths through libproc's safe descriptor reader.
use super::macos_listener::{
    i32_at, unix_address, SOCKINFO_UN, SOI_KIND, SOI_OPTIONS, SOI_TYPE, UNIX_LOCAL_ADDRESS,
    UNIX_PEER_ADDRESS,
};
use super::{ProcessTable, UnixSocketPaths};
use libproc::libproc::bsd_info::BSDInfo;
use libproc::libproc::file_info::{pidfdinfo, ListFDs, PIDFDInfo, PIDFDInfoFlavor, ProcFDType};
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
    let Ok(fds) = listpidinfo::<ListFDs>(pid, info.pbi_nfiles as usize + 16) else {
        return UnixSocketPaths::default();
    };
    let mut paths = UnixSocketPaths::default();
    for fd in fds {
        if !matches!(ProcFDType::from(fd.proc_fdtype), ProcFDType::Socket) {
            continue;
        }
        let Ok(info) = pidfdinfo::<SocketBytes>(pid, fd.proc_fd) else {
            continue;
        };
        append(&info.0, &mut paths);
    }
    if table.process(pid) != Some(process) {
        return UnixSocketPaths::default();
    }
    paths.listening.sort();
    paths.listening.dedup();
    paths.connected_to.sort();
    paths.connected_to.dedup();
    paths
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
