//! Handle-snapshot and disk-file discovery on Windows.

use super::super::{OpenFilesError, OpenedFile};
use super::trust::{lossy, without_verbatim_prefix};
use super::{
    empty_filetime, filetime_ticks, Owned, FILETIME_UNIX_EPOCH, STATUS_INFO_LENGTH_MISMATCH,
};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    DuplicateHandle, DUPLICATE_SAME_ACCESS, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HANDLE,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileTime, GetFileType, GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, FILE_TYPE_DISK,
    VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::Diagnostics::ProcessSnapshotting::{
    PssCaptureSnapshot, PssFreeSnapshot, PssWalkMarkerCreate, PssWalkMarkerFree, PssWalkSnapshot,
    HPSS, HPSSWALK, PSS_CAPTURE_HANDLES, PSS_HANDLE_ENTRY, PSS_WALK_HANDLES,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, PROCESS_DUP_HANDLE, PROCESS_QUERY_INFORMATION,
};

/// The path a disk-file handle names now.
fn final_path(handle: HANDLE) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 1024];
    for _ in 0..2 {
        // SAFETY: the buffer holds `buffer.len()` UTF-16 units.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                handle,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
            )
        } as usize;
        if length == 0 {
            return None;
        }
        if length < buffer.len() {
            let path = OsString::from_wide(&buffer[..length]);
            return Some(without_verbatim_prefix(lossy(&path)));
        }
        buffer.resize(length + 1, 0);
    }
    None
}

/// The creation time of the file a handle holds, in nanoseconds since the
/// Unix epoch.
fn creation_ns(handle: HANDLE) -> Option<i128> {
    let mut created = empty_filetime();
    // SAFETY: one valid out pointer; the others are optional and null.
    let read = unsafe {
        GetFileTime(
            handle,
            &mut created,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if read == 0 {
        return None;
    }
    filetime_ticks(&created)
        .checked_sub(FILETIME_UNIX_EPOCH)
        .map(|ticks| i128::from(ticks) * 100)
}

struct HandleSnapshot(HPSS);

impl Drop for HandleSnapshot {
    fn drop(&mut self) {
        // SAFETY: the snapshot was captured into the current process.
        unsafe { PssFreeSnapshot(GetCurrentProcess(), self.0) };
    }
}

struct HandleWalk(HPSSWALK);

impl Drop for HandleWalk {
    fn drop(&mut self) {
        // SAFETY: this is the walk marker created for this walk.
        unsafe { PssWalkMarkerFree(self.0) };
    }
}

/// Get just this process's handle values. Do not capture names in the
/// snapshot: the file type must be checked before asking for a name.
pub(super) fn process_handles(
    process: &Owned,
    deadline: Instant,
) -> Result<Vec<usize>, OpenFilesError> {
    let mut snapshot = std::ptr::null_mut();
    // SAFETY: process is live as a handle and snapshot points to writable storage.
    if unsafe { PssCaptureSnapshot(process.0, PSS_CAPTURE_HANDLES, 0, &mut snapshot) }
        != ERROR_SUCCESS
    {
        return Err(OpenFilesError::Unavailable);
    }
    let snapshot = HandleSnapshot(snapshot);

    let mut walk = std::ptr::null_mut();
    // SAFETY: null chooses the default allocator. The output is writable.
    if unsafe { PssWalkMarkerCreate(std::ptr::null(), &mut walk) } != ERROR_SUCCESS {
        return Err(OpenFilesError::Unavailable);
    }
    let walk = HandleWalk(walk);
    let mut handles = Vec::new();
    let mut entry = PSS_HANDLE_ENTRY::default();
    while Instant::now() < deadline {
        // SAFETY: the snapshot and marker are owned for this walk. The buffer
        // is a writable PSS_HANDLE_ENTRY, as required by PSS_WALK_HANDLES.
        let status = unsafe {
            PssWalkSnapshot(
                snapshot.0,
                PSS_WALK_HANDLES,
                walk.0,
                (&mut entry as *mut PSS_HANDLE_ENTRY).cast(),
                std::mem::size_of::<PSS_HANDLE_ENTRY>() as u32,
            )
        };
        match status {
            ERROR_SUCCESS => handles.push(entry.Handle as usize),
            ERROR_NO_MORE_ITEMS => return Ok(handles),
            _ => return Err(OpenFilesError::Unavailable),
        }
    }
    Err(OpenFilesError::TimedOut)
}

/// `SystemExtendedHandleInformation`, the handle table with full-width
/// pids and handle values.
const SYSTEM_EXTENDED_HANDLE_INFORMATION: i32 = 64;
/// The largest handle table read; past it the walk gives up.
const MAX_HANDLE_TABLE: usize = 512 << 20;

/// `SYSTEM_HANDLE_TABLE_ENTRY_INFO_EX`. Only the pid and handle value are
/// read; the rest is there for the layout.
#[repr(C)]
struct HandleEntry {
    object: usize,
    process: usize,
    handle: usize,
    granted_access: u32,
    back_trace_index: u16,
    object_type_index: u16,
    attributes: u32,
    reserved: u32,
}

/// The header of `SYSTEM_HANDLE_INFORMATION_EX`; the entries follow it.
#[repr(C)]
struct HandleTableHeader {
    count: usize,
    reserved: usize,
}

/// The handle values `pid` holds, from the system handle table.
fn system_handles_of(pid: u32, deadline: Instant) -> Result<Vec<usize>, OpenFilesError> {
    let mut size: usize = 4 << 20;
    while Instant::now() < deadline {
        let mut buffer = vec![0u64; size / 8];
        let mut needed = 0u32;
        // SAFETY: the buffer holds `size` bytes, aligned for the table.
        let status = unsafe {
            windows_sys::Wdk::System::SystemInformation::NtQuerySystemInformation(
                SYSTEM_EXTENDED_HANDLE_INFORMATION,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut needed,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            size = (size * 2).max(needed as usize + (1 << 20));
            if size > MAX_HANDLE_TABLE {
                return Err(OpenFilesError::Unavailable);
            }
            continue;
        }
        if status < 0 {
            return Err(OpenFilesError::Unavailable);
        }
        let header = std::mem::size_of::<HandleTableHeader>();
        let room = (buffer.len() * 8).saturating_sub(header) / std::mem::size_of::<HandleEntry>();
        // SAFETY: the kernel wrote a header. Validate its entry count
        // before reading the aligned entries.
        let entries = unsafe {
            let count = (*(buffer.as_ptr() as *const HandleTableHeader)).count;
            if count > room {
                return Err(OpenFilesError::Unavailable);
            }
            let first = (buffer.as_ptr() as *const u8).add(header) as *const HandleEntry;
            std::slice::from_raw_parts(first, count)
        };
        return Ok(entries
            .iter()
            .filter(|entry| entry.process == pid as usize)
            .map(|entry| entry.handle)
            .collect());
    }
    Err(OpenFilesError::TimedOut)
}

/// The disk files `pid` has open, with the creation time of each.
pub(super) fn open_disk_files(
    pid: u32,
    deadline: Instant,
) -> Result<Vec<OpenedFile>, OpenFilesError> {
    let snapshot_process = Owned::process(pid, PROCESS_DUP_HANDLE | PROCESS_QUERY_INFORMATION);
    let native_handles = snapshot_process
        .as_ref()
        .map_or(Err(OpenFilesError::Unavailable), |process| {
            process_handles(process, deadline)
        });
    // Preserve evidence for a process that allows duplication but denies the
    // query right, or if its per-process snapshot cannot be taken.
    let process = snapshot_process
        .or_else(|| Owned::process(pid, PROCESS_DUP_HANDLE))
        .ok_or(OpenFilesError::Unavailable)?;
    let handles = match native_handles {
        Err(OpenFilesError::Unavailable) => system_handles_of(pid, deadline)?,
        result => result?,
    };
    // SAFETY: the pseudo-handle of this process needs no closing.
    let me = unsafe { GetCurrentProcess() };
    let files = handles
        .into_iter()
        .take_while(|_| Instant::now() < deadline)
        .filter_map(|handle| {
            let mut copy: HANDLE = std::ptr::null_mut();
            // SAFETY: duplicating a handle value of a process opened for it
            // into this one; failure (a handle type that cannot be
            // duplicated, a handle closed meanwhile) is checked.
            let duplicated = unsafe {
                DuplicateHandle(
                    process.0,
                    handle as HANDLE,
                    me,
                    &mut copy,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if duplicated == 0 || copy.is_null() {
                return None;
            }
            let copy = Owned(copy);
            // SAFETY: a live handle this function owns. `GetFileType` is
            // answered without the file's lock, so it never blocks.
            if unsafe { GetFileType(copy.0) } != FILE_TYPE_DISK {
                return None;
            }
            let path = final_path(copy.0)?;
            Some(OpenedFile {
                birth_ns: creation_ns(copy.0),
                path,
            })
        })
        .collect();
    // An incomplete list cannot be used to prove a process holds one thread.
    if Instant::now() >= deadline {
        return Err(OpenFilesError::TimedOut);
    }
    Ok(files)
}
