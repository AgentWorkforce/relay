//! Pure-Rust Darwin libproc socket/vnode layout definitions and parsing
//! helpers used by `process::macos`.

use super::OpenFilesError;
use std::ffi::c_int;
use std::mem::size_of;
use std::path::PathBuf;

pub(super) const PROC_ALL_PIDS: u32 = 1;
pub(super) const PROC_PIDVNODEPATHINFO: c_int = 9;
pub(super) const PROC_PIDFDVNODEPATHINFO: c_int = 2;
pub(super) const PROC_PIDFDSOCKETINFO: c_int = 3;
const SOCKINFO_TCP: i32 = 2;
const TSI_S_LISTEN: i32 = 1;

// Darwin's public `socket_fdinfo` ABI. We deliberately read only the
// documented scalar fields at their stable offsets; the buffer is larger
// than the current structure on both supported macOS architectures.
pub(super) const SOCKET_INFO_SIZE: usize = 1024;
pub(super) const SOI_TYPE: usize = 176;
const SOI_PROTOCOL: usize = 180;
const SOI_FAMILY: usize = 184;
pub(super) const SOI_KIND: usize = 256;
const TCP_LOCAL_PORT: usize = 268;
const TCP_VFLAG: usize = 288;
const TCP_LOCAL_ADDRESS: usize = 312;
pub(super) const TCP_STATE: usize = 344;

pub(super) fn i32_at(bytes: &[u8], offset: usize) -> Option<i32> {
    Some(i32::from_ne_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

pub(super) fn macos_listener(bytes: &[u8], host: &str, port: u16) -> bool {
    if i32_at(bytes, SOI_PROTOCOL) != Some(libc::IPPROTO_TCP)
        || !matches!(
            i32_at(bytes, SOI_FAMILY),
            Some(libc::AF_INET | libc::AF_INET6)
        )
        || i32_at(bytes, SOI_KIND) != Some(SOCKINFO_TCP)
        || i32_at(bytes, TCP_STATE) != Some(TSI_S_LISTEN)
    {
        return false;
    }
    let raw_port = i32_at(bytes, TCP_LOCAL_PORT).unwrap_or_default() as u32;
    if u16::from_be(raw_port as u16) != port {
        return false;
    }
    let vflag = bytes.get(TCP_VFLAG).copied().unwrap_or_default();
    match host {
        "127.0.0.1" => {
            vflag & 1 != 0
                && bytes.get(TCP_LOCAL_ADDRESS + 12..TCP_LOCAL_ADDRESS + 16)
                    == Some(&[127, 0, 0, 1])
        }
        "::1" => {
            vflag & 2 != 0
                && bytes.get(TCP_LOCAL_ADDRESS..TCP_LOCAL_ADDRESS + 16)
                    == Some(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
        }
        _ => false,
    }
}

#[repr(C)]
pub(super) struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

#[repr(C)]
pub(super) struct VnodeFdInfoWithPath {
    pub(super) pfi: ProcFileInfo,
    pub(super) pvip: libc::vnode_info_path,
}

pub(super) fn fd_list_count(
    read: c_int,
    errno: c_int,
    capacity: usize,
) -> Result<usize, OpenFilesError> {
    let bytes = usize::try_from(read).map_err(|_| OpenFilesError::Unavailable)?;
    let size = size_of::<libc::proc_fdinfo>();
    if (bytes == 0 && errno != 0) || bytes % size != 0 || bytes / size > capacity {
        return Err(OpenFilesError::Unavailable);
    }
    Ok(bytes / size)
}

pub(super) const SOI_OPTIONS: usize = 188;
pub(super) const SOCKINFO_UN: i32 = 3;
pub(super) const UNIX_LOCAL_ADDRESS: usize = 280;
pub(super) const UNIX_PEER_ADDRESS: usize = 535;
pub(super) fn unix_address(bytes: &[u8], offset: usize) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let length = usize::from(*bytes.get(offset)?);
    if length <= 2 || bytes.get(offset + 1).copied()? != libc::AF_UNIX as u8 {
        return None;
    }
    let address = bytes.get(offset + 2..offset + length)?;
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(
        address.split(|b| *b == 0).next()?,
    ));
    path.is_absolute().then_some(path)
}
