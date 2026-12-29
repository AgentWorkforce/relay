//! The process table on Windows.
//!
//! - **pid, parent, start**: the kernel (`K32EnumProcesses`,
//!   `NtQueryInformationProcess` and `GetProcessTimes`). For a process this
//!   one may not open (another account's, an elevated one), the kernel's
//!   whole process list (`NtQuerySystemInformation`), read at most once per
//!   `TABLE_TTL` and shared by every pid. Windows never reparents:
//!   a parent that exited leaves its pid free for reuse, so a "parent" that
//!   started after its child is a stranger and is reported as no parent
//!   (0), which ends every ancestry walk there.
//! - **owner**: `peer::process_uid`, the uid the process token's user SID
//!   maps to (the scheme `peer::current_uid` uses for this person); a
//!   process whose token cannot be read reports `u32::MAX`, which matches
//!   no one.
//! - **executable**: `QueryFullProcessImageNameW`, the kernel's image path.
//! - **arguments**: the kernel's command line, split with
//!   `CommandLineToArgvW`. **Environment and folder** still use sysinfo,
//!   which reads them from the process's PEB, for every process in one
//!   refresh per `TABLE_TTL`: on Windows sysinfo snapshots every process and
//!   thread of the computer to refresh even one, so a refresh per pid made a
//!   scan cost the process count times that snapshot. They can be up to
//!   `TABLE_TTL` old (a folder may lag a `cd` by that much). An entry answers
//!   only for a process created before the entry was read (this one keeps a
//!   handle to it meanwhile, so the pid cannot be reused); any other pid is
//!   read afresh, the whole table again when it is `REBUILD_AFTER_MISS` old,
//!   else that pid alone.
//! - **open files**: a fresh snapshot of the process's handles. Handles are
//!   duplicated into this one; only disk files are named (`GetFileType`
//!   first, so a pipe, whose name query can block, is never asked), and
//!   their creation time is read from the duplicated handle, so a path
//!   replaced since cannot change it. The walk runs on a thread of its own
//!   within a shared concurrency limit and is abandoned after `OPEN_FILES_TIMEOUT`.
//! - **TCP listeners**: `GetExtendedTcpTable`.
//! - **terminal**: see `has_terminal`.

use super::*;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStringExt;
use std::sync::{mpsc, Condvar, Mutex};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
use windows_sys::Wdk::System::SystemInformation::NtQuerySystemInformation;
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, LocalFree, DUPLICATE_SAME_ACCESS, ERROR_NO_MORE_ITEMS,
    ERROR_SUCCESS, FILETIME, HANDLE, UNICODE_STRING, WAIT_OBJECT_0,
};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID,
    MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileTime, GetFileType, GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, FILE_TYPE_DISK,
    SYNCHRONIZE, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::Diagnostics::ProcessSnapshotting::{
    PssCaptureSnapshot, PssFreeSnapshot, PssWalkMarkerCreate, PssWalkMarkerFree, PssWalkSnapshot,
    HPSS, HPSSWALK, PSS_CAPTURE_HANDLES, PSS_HANDLE_ENTRY, PSS_WALK_HANDLES,
};
use windows_sys::Win32::System::ProcessStatus::K32EnumProcesses;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
    WaitForSingleObject, PROCESS_DUP_HANDLE, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

/// How long a caller can wait for a slot and a walk of a process's handles.
const OPEN_FILES_TIMEOUT: Duration = Duration::from_secs(5);
/// A file-name query can still block in a filesystem driver after its caller
/// times out. Keep its slot occupied until the worker actually exits.
const MAX_OPEN_FILES_WALKS: usize = 8;
static OPEN_FILES_WALKS: OpenFilesWalks = OpenFilesWalks {
    active: Mutex::new(0),
    available: Condvar::new(),
};

#[derive(Default)]
struct OpenFilesWalks {
    active: Mutex<usize>,
    available: Condvar,
}

struct OpenFilesSlot<'a>(&'a OpenFilesWalks);

impl OpenFilesWalks {
    fn acquire(&self, deadline: Instant) -> Result<OpenFilesSlot<'_>, OpenFilesError> {
        let mut active = self.active.lock().expect("holders only count and wait");
        while *active >= MAX_OPEN_FILES_WALKS {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(OpenFilesError::Saturated)?;
            active = self
                .available
                .wait_timeout(active, remaining)
                .expect("holders only count and wait")
                .0;
        }
        if Instant::now() >= deadline {
            // We may be the only waiter a finished walk woke. Pass that
            // wake to another waiter while the slot is still free.
            self.available.notify_one();
            return Err(OpenFilesError::TimedOut);
        }
        *active += 1;
        Ok(OpenFilesSlot(self))
    }
}

impl Drop for OpenFilesSlot<'_> {
    fn drop(&mut self) {
        *self.0.active.lock().expect("holders only count and wait") -= 1;
        self.0.available.notify_one();
    }
}

/// `OpenProcess`'s error for a process this one may not open.
const ERROR_ACCESS_DENIED: i32 = windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED as i32;

/// `OpenProcess`'s error for a pid no process has.
const ERROR_INVALID_PARAMETER: i32 = windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER as i32;

/// 100-nanosecond intervals from 1601-01-01 (a `FILETIME`'s origin) to the
/// Unix epoch.
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

/// `SystemProcessInformation`, the kernel's list of every process.
const SYSTEM_PROCESS_INFORMATION: i32 = 5;

/// How long a whole-computer table (processes, their facts) answers before
/// it is read again.
const TABLE_TTL: Duration = Duration::from_secs(1);

/// How old a table must be for a pid it misses to rebuild it, rather than
/// read that pid alone (bounds the rebuilds under process churn).
const REBUILD_AFTER_MISS: Duration = Duration::from_millis(250);

/// pid to its parent pid and creation time (microseconds since the Unix
/// epoch).
type KernelList = HashMap<u32, (u32, Option<u64>)>;

/// What sysinfo reads from a process's PEB.
#[derive(Clone)]
struct Facts {
    /// Wall-clock microseconds since the Unix epoch taken just before the
    /// sysinfo refresh that read this entry.
    read_at: u64,
    /// sysinfo's start time of the process, in whole seconds since the Unix
    /// epoch.
    started: u64,
    arguments: Vec<String>,
    environment: Option<Vec<String>>,
    cwd: Option<PathBuf>,
}

type Table<T> = Mutex<Option<(Instant, T)>>;

/// The whole-computer tables, each rebuilt at most once per `TABLE_TTL`:
/// `kernel`, parent and start of every process; `facts`, their arguments,
/// environments and folders.
#[derive(Default)]
pub struct Cache {
    kernel: Table<KernelList>,
    facts: Table<HashMap<u32, Facts>>,
}

/// `lookup` in the table in `slot`, built first when missing or `TABLE_TTL`
/// old. A miss rebuilds a table `REBUILD_AFTER_MISS` old and looks again. A
/// failed build leaves the slot empty, so the next call tries again.
fn cached<T, R>(
    slot: &Table<T>,
    build: impl Fn() -> Option<T>,
    lookup: impl Fn(&T) -> Option<R>,
) -> Option<R> {
    let mut slot = slot.lock().unwrap_or_else(|error| error.into_inner());
    let age = |slot: &Option<(Instant, T)>| slot.as_ref().map(|(taken, _)| taken.elapsed());
    if age(&slot).is_none_or(|age| age >= TABLE_TTL) {
        *slot = build().map(|table| (Instant::now(), table));
    }
    if let Some(found) = slot.as_ref().and_then(|(_, table)| lookup(table)) {
        return Some(found);
    }
    if age(&slot).is_some_and(|age| age >= REBUILD_AFTER_MISS) {
        *slot = build().map(|table| (Instant::now(), table));
        return slot.as_ref().and_then(|(_, table)| lookup(table));
    }
    None
}

/// Where Antigravity's Windows installer puts it: the one-click per-user
/// install folder its NSIS script names, `%LOCALAPPDATA%\Programs\antigravity`,
/// or the same name under Program Files for a machine-wide install.
fn antigravity_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(local).join("Programs").join("antigravity"));
    }
    for variable in ["ProgramW6432", "ProgramFiles"] {
        if let Some(programs) = std::env::var_os(variable).filter(|v| !v.is_empty()) {
            roots.push(PathBuf::from(programs).join("antigravity"));
        }
    }
    roots
}

/// A handle this module opened, closed on drop.
struct Owned(HANDLE);

impl Owned {
    fn process(pid: u32, access: u32) -> Option<Owned> {
        Owned::open(pid, access).ok()
    }

    /// Like `process`, with the Windows error code of a failed open.
    fn open(pid: u32, access: u32) -> Result<Owned, i32> {
        // SAFETY: plain integers in; the handle is checked before use.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        Ok(Owned(handle))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: a handle this value owns, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn filetime_ticks(time: &FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

fn empty_filetime() -> FILETIME {
    FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    }
}

/// When `pid` was created, in microseconds since the Unix epoch.
fn creation_micros(pid: u32) -> Option<u64> {
    let process = Owned::process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    creation_micros_on(&process)
}

fn creation_micros_on(process: &Owned) -> Option<u64> {
    let (mut created, mut exited, mut kernel, mut user) = (
        empty_filetime(),
        empty_filetime(),
        empty_filetime(),
        empty_filetime(),
    );
    // SAFETY: four valid out pointers and a live process handle.
    let read =
        unsafe { GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user) };
    if read == 0 {
        return None;
    }
    filetime_ticks(&created)
        .checked_sub(FILETIME_UNIX_EPOCH)
        .map(|ticks| ticks / 10)
}

/// Layout returned by `NtQueryInformationProcess(ProcessBasicInformation)`.
#[repr(C)]
struct BasicInformation {
    exit_status: i32,
    peb: *mut std::ffi::c_void,
    affinity_mask: usize,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
}

fn parent_pid(process: &Owned) -> Option<u32> {
    // SAFETY: all fields are integers or a nullable pointer.
    let mut info: BasicInformation = unsafe { std::mem::zeroed() };
    // SAFETY: the caller owns the handle and the buffer has the required layout and size.
    let status = unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessBasicInformation,
            (&mut info as *mut BasicInformation).cast(),
            std::mem::size_of::<BasicInformation>() as u32,
            std::ptr::null_mut(),
        )
    };
    if status < 0 {
        return None;
    }
    u32::try_from(info.inherited_from_unique_process_id).ok()
}

fn command_line_arguments(pid: u32) -> Option<Vec<String>> {
    let process = Owned::process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let header = std::mem::size_of::<UNICODE_STRING>();
    let mut needed = 0u32;
    // SAFETY: a null buffer asks the kernel to report the required size.
    unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessCommandLineInformation,
            std::ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    let needed = usize::try_from(needed).ok()?;
    if needed < header {
        return None;
    }
    // The storage must be aligned for the UNICODE_STRING header.
    let mut buffer = vec![0u64; needed.div_ceil(std::mem::size_of::<u64>())];
    // SAFETY: `buffer` holds at least `needed` writable bytes.
    let status = unsafe {
        NtQueryInformationProcess(
            process.0,
            ProcessCommandLineInformation,
            buffer.as_mut_ptr().cast(),
            u32::try_from(needed).ok()?,
            std::ptr::null_mut(),
        )
    };
    if status < 0 {
        return None;
    }
    // SAFETY: the successful kernel query wrote the header into an aligned buffer.
    let info = unsafe { &*buffer.as_ptr().cast::<UNICODE_STRING>() };
    let bytes = usize::from(info.Length);
    if bytes == 0 {
        return Some(Vec::new());
    }
    let offset = (info.Buffer as usize).checked_sub(buffer.as_ptr() as usize)?;
    if offset < header || offset.checked_add(bytes)? > needed || offset % 2 != 0 || bytes % 2 != 0 {
        return None;
    }
    // SAFETY: the bounds and alignment checks show that the UTF-16 units are in our buffer.
    let text = unsafe {
        std::slice::from_raw_parts(
            buffer.as_ptr().cast::<u8>().add(offset).cast::<u16>(),
            bytes / 2,
        )
    };
    let terminated: Vec<u16> = text.iter().copied().chain([0]).collect();
    let mut count = 0i32;
    // SAFETY: the input is NUL-terminated and count is a valid out pointer.
    let argv = unsafe { CommandLineToArgvW(terminated.as_ptr(), &mut count) };
    if argv.is_null() {
        return None;
    }
    // SAFETY: Shell32 returned count NUL-terminated strings in a single allocation.
    let arguments = unsafe {
        let strings = std::slice::from_raw_parts(argv, usize::try_from(count).unwrap_or(0));
        let arguments = strings
            .iter()
            .map(|&argument| {
                let length = (0..).take_while(|&at| *argument.add(at) != 0).count();
                lossy(&OsString::from_wide(std::slice::from_raw_parts(
                    argument, length,
                )))
            })
            .collect();
        LocalFree(argv.cast());
        arguments
    };
    Some(arguments)
}

/// The leading fields of `SYSTEM_PROCESS_INFORMATION`, which is all that is
/// read; the entry is longer, `next_entry_offset` leads to the next one.
#[repr(C)]
struct ProcessEntry {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private_size: i64,
    hard_fault_count: u32,
    number_of_threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name: UNICODE_STRING,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::offset_of!(ProcessEntry, inherited_from_unique_process_id) == 88);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::offset_of!(ProcessEntry, inherited_from_unique_process_id) == 72);

/// The largest process list read; past it the read gives up.
const MAX_PROCESS_LIST: usize = 64 << 20;

/// Every process of the computer: pid to its parent pid and creation time,
/// in one kernel call.
fn kernel_process_list() -> Option<KernelList> {
    let mut size: usize = 1 << 20;
    loop {
        let mut buffer = vec![0u64; size / 8];
        let mut needed = 0u32;
        // SAFETY: the buffer holds `size` bytes, aligned for the list.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_INFORMATION,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut needed,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            size = (size * 2).max(needed as usize + (256 << 10));
            if size > MAX_PROCESS_LIST {
                return None;
            }
            continue;
        }
        if status < 0 {
            return None;
        }
        let byte_len = buffer.len() * 8;
        let base = buffer.as_ptr() as *const u8;
        let mut list = KernelList::new();
        let mut offset = 0usize;
        while offset + std::mem::size_of::<ProcessEntry>() <= byte_len {
            // SAFETY: the entry lies inside the buffer the kernel filled
            // (checked above); the read makes no alignment assumption.
            let entry =
                unsafe { std::ptr::read_unaligned(base.add(offset) as *const ProcessEntry) };
            if let (Ok(pid), Ok(parent)) = (
                u32::try_from(entry.unique_process_id),
                u32::try_from(entry.inherited_from_unique_process_id),
            ) {
                if pid != 0 {
                    let created = (entry.create_time as u64)
                        .checked_sub(FILETIME_UNIX_EPOCH)
                        .map(|ticks| ticks / 10);
                    list.insert(pid, (parent, created));
                }
            }
            if entry.next_entry_offset == 0 {
                break;
            }
            offset += entry.next_entry_offset as usize;
        }
        return Some(list);
    }
}

fn lossy<S: AsRef<OsStr> + ?Sized>(value: &S) -> String {
    value.as_ref().to_string_lossy().into_owned()
}

/// `\\?\C:\…` as `C:\…` and `\\?\UNC\server\…` as `\\server\…`, the forms
/// every other path in the core has.
fn without_verbatim_prefix(path: String) -> PathBuf {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    PathBuf::from(
        path.strip_prefix(r"\\?\")
            .map(str::to_string)
            .unwrap_or(path),
    )
}

/// `codex.exe` in any case: the CLI (npm's native binary, the standalone
/// install) and the desktop app's bundled copy all have that name.
fn is_codex_image_name(executable: &Path) -> bool {
    executable
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("codex.exe"))
}

/// Whether `path` is inside a packaged app's install folder,
/// `<drive>:\Program Files\WindowsApps\<package>\…`, in any case.
fn in_windows_apps(path: &Path) -> bool {
    use std::path::Component;
    let mut parts = path.components().filter_map(|part| match part {
        Component::Normal(name) => name.to_str(),
        _ => None,
    });
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(program), Some(apps), Some(_package))
            if program.eq_ignore_ascii_case("Program Files")
                && apps.eq_ignore_ascii_case("WindowsApps")
    ) && path.is_absolute()
}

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
fn process_handles(process: &Owned, deadline: Instant) -> Result<Vec<usize>, OpenFilesError> {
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
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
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
fn open_disk_files(pid: u32, deadline: Instant) -> Result<Vec<OpenedFile>, OpenFilesError> {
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

/// The listening TCP sockets of `family` (`AF_INET` or `AF_INET6`) as the
/// raw table `GetExtendedTcpTable` returns.
fn listener_table(family: u16) -> Option<Vec<u64>> {
    let mut size = 0u32;
    for _ in 0..4 {
        let mut buffer = vec![0u64; (size as usize).div_ceil(8).max(1)];
        let mut room = (buffer.len() * 8) as u32;
        // SAFETY: the buffer holds `room` bytes, aligned for the table.
        let status = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &mut room,
                0,
                u32::from(family),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status == 0 {
            return Some(buffer);
        }
        // ERROR_INSUFFICIENT_BUFFER: `room` now says how much it needs.
        if status != 122 {
            return None;
        }
        size = room + 1024;
    }
    None
}

/// The processes listening on 127.0.0.1:`port`, from one read of the table
/// `owns_tcp_listener` describes.
fn ipv4_loopback_listeners(port: u16) -> Vec<u32> {
    let Some(buffer) = listener_table(2) else {
        return Vec::new();
    };
    let loopback = u32::from_ne_bytes([127, 0, 0, 1]);
    // SAFETY: a table GetExtendedTcpTable wrote; the row count is bounded by
    // the buffer.
    let rows = unsafe {
        let table = buffer.as_ptr() as *const MIB_TCPTABLE_OWNER_PID;
        let room = (buffer.len() * 8).saturating_sub(std::mem::size_of::<u32>())
            / std::mem::size_of::<MIB_TCPROW_OWNER_PID>();
        let count = ((*table).dwNumEntries as usize).min(room);
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*table).table).cast::<MIB_TCPROW_OWNER_PID>(),
            count,
        )
    };
    rows.iter()
        .filter(|row| {
            row.dwLocalAddr == loopback && u16::from_be((row.dwLocalPort & 0xffff) as u16) == port
        })
        .map(|row| row.dwOwningPid)
        .collect()
}

/// What sysinfo read of one process, stamped `read_at`; `None` for a
/// process without a start time (sysinfo lists it but read nothing).
fn facts_of(process: &sysinfo::Process, read_at: u64) -> Option<Facts> {
    (process.start_time() != 0).then(|| Facts {
        read_at,
        started: process.start_time(),
        arguments: process.cmd().iter().map(lossy).collect(),
        environment: (!process.environ().is_empty())
            .then(|| process.environ().iter().map(lossy).collect()),
        cwd: process.cwd().map(Path::to_path_buf),
    })
}

/// Now, in microseconds since the Unix epoch, the clock `creation_micros`
/// uses.
fn now_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_micros()).ok())
        .unwrap_or(0)
}

/// The facts of the processes `which` names, from one sysinfo refresh. The
/// `System` is dropped before returning: it holds a handle per process,
/// which the cache must not keep.
fn read_facts(which: ProcessesToUpdate<'_>) -> HashMap<u32, Facts> {
    let read_at = now_micros();
    let kind = ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::Always)
        .with_environ(UpdateKind::Always)
        .with_cwd(UpdateKind::Always);
    let mut system = System::new();
    system.refresh_processes_specifics(which, true, kind);
    system
        .processes()
        .iter()
        .filter_map(|(pid, process)| Some((pid.as_u32(), facts_of(process, read_at)?)))
        .collect()
}

impl SystemProcesses {
    /// The kernel list's parent and creation time of `pid`, for a process
    /// this one may not open. The list can be `TABLE_TTL` old.
    fn kernel_entry(&self, pid: u32) -> Option<(u32, u64)> {
        cached(&self.windows.kernel, kernel_process_list, |list| {
            let (parent, created) = *list.get(&pid)?;
            Some((parent, created?))
        })
    }

    /// `read` of `pid`'s facts, at most `TABLE_TTL` old, for a process this
    /// one can open (one it cannot has an unreadable PEB anyway). An entry
    /// answers only if the process was created before it was read: the
    /// handle held here keeps the pid from being reused meanwhile, so the
    /// entry is then this process's own. A pid the table misses, or whose
    /// entry fails that check, rebuilds a table `REBUILD_AFTER_MISS` old, and
    /// failing that is read on its own.
    fn facts<T>(&self, pid: i32, read: impl FnOnce(&Facts) -> T) -> Option<T> {
        let raw = u32::try_from(pid).ok().filter(|pid| *pid > 0)?;
        let handle = Owned::process(raw, PROCESS_QUERY_LIMITED_INFORMATION)?;
        let created = creation_micros_on(&handle)?;
        // The wall clock can step back, which alone would let a later process
        // pass, so the entry's own start must also be this process's
        // (sysinfo keeps whole seconds).
        let current = |facts: &Facts| {
            created < facts.read_at && facts.started.abs_diff(created / 1_000_000) <= 1
        };
        let found = cached(
            &self.windows.facts,
            || Some(read_facts(ProcessesToUpdate::All)),
            |table| table.get(&raw).filter(|facts| current(facts)).cloned(),
        );
        if let Some(facts) = found {
            return Some(read(&facts));
        }
        let pid = Pid::from_u32(raw);
        // Read while the handle is held, so this is that process's own
        // whatever the clock says.
        let facts = read_facts(ProcessesToUpdate::Some(&[pid])).remove(&raw)?;
        let result = read(&facts);
        let mut slot = self
            .windows
            .facts
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((_, table)) = slot.as_mut() {
            table.insert(raw, facts);
        }
        Some(result)
    }

    /// Whether the kernel's image path for `pid` is `executable`.
    fn runs(&self, pid: i32, executable: &Path) -> bool {
        self.executable(pid)
            .is_some_and(|image| super::windows_signing::same_path(&image, executable))
    }

    /// When `pid` started, in microseconds since the epoch: the process's
    /// own creation time; for a process this one may not open, the kernel
    /// list's. A pid that cannot be opened for any other reason is gone.
    fn start_micros(&self, pid: u32) -> Option<u64> {
        match Owned::open(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
            Ok(process) => creation_micros_on(&process),
            Err(ERROR_ACCESS_DENIED) => self.kernel_entry(pid).map(|(_, start)| start),
            Err(_) => None,
        }
    }
}

impl ProcessTable for SystemProcesses {
    fn process(&self, pid: i32) -> Option<ProcessInfo> {
        let raw = u32::try_from(pid).ok().filter(|pid| *pid > 0)?;
        // Keep the handle while reading the owner, so the child PID cannot
        // be recycled between the kernel's ancestry and token queries.
        let process = Owned::open(raw, PROCESS_QUERY_LIMITED_INFORMATION);
        let (start, parent) = match &process {
            Ok(process) => (creation_micros_on(process)?, parent_pid(process)?),
            // A process this one may not open: the kernel's list. Any other
            // failure, a pid that no longer exists first, is no process.
            Err(ERROR_ACCESS_DENIED) => {
                let (parent, start) = self.kernel_entry(raw)?;
                (start, parent)
            }
            Err(_) => return None,
        };
        // A parent pid reused by a process that started later is not the
        // parent; neither is one whose start cannot be read.
        let parent = match parent {
            0 => 0,
            parent => match self.start_micros(parent) {
                Some(born) if born <= start && parent != raw => parent as i32,
                _ => 0,
            },
        };
        // A process whose token cannot be read matches no one.
        let uid = crate::relay::peer::process_uid(raw).unwrap_or(u32::MAX);
        Some(ProcessInfo {
            pid,
            parent,
            uid,
            start,
        })
    }

    fn process_gone(&self, pid: i32) -> bool {
        let Some(raw) = u32::try_from(pid).ok().filter(|pid| *pid > 0) else {
            return true;
        };
        match Owned::process(raw, PROCESS_QUERY_LIMITED_INFORMATION) {
            Some(_) => false,
            None => std::io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER),
        }
    }

    /// An exited process whose object another handle keeps: its pid and
    /// start time stay until the last handle closes, like a Unix zombie.
    fn zombie(&self, pid: i32) -> bool {
        let Some(raw) = u32::try_from(pid).ok().filter(|pid| *pid > 0) else {
            return false;
        };
        let Some(process) = Owned::process(raw, SYNCHRONIZE) else {
            return false;
        };
        // SAFETY: the handle grants SYNCHRONIZE. A zero timeout never blocks.
        unsafe { WaitForSingleObject(process.0, 0) == WAIT_OBJECT_0 }
    }

    fn all_pids(&self) -> Vec<i32> {
        let mut pids = vec![0u32; 4096];
        loop {
            let mut used = 0u32;
            let bytes = (pids.len() * std::mem::size_of::<u32>()) as u32;
            // SAFETY: the buffer holds `bytes` bytes of pids.
            if unsafe { K32EnumProcesses(pids.as_mut_ptr(), bytes, &mut used) } == 0 {
                return Vec::new();
            }
            if used < bytes {
                pids.truncate(used as usize / std::mem::size_of::<u32>());
                return pids
                    .into_iter()
                    .filter(|pid| *pid > 0)
                    .filter_map(|pid| i32::try_from(pid).ok())
                    .collect();
            }
            // A full buffer may have been cut short; ask again with more.
            pids = vec![0u32; pids.len() * 2];
        }
    }

    fn executable(&self, pid: i32) -> Option<PathBuf> {
        let raw = u32::try_from(pid).ok().filter(|pid| *pid > 0)?;
        let process = Owned::process(raw, PROCESS_QUERY_LIMITED_INFORMATION)?;
        let mut buffer = vec![0u16; 32_768];
        let mut length = buffer.len() as u32;
        // SAFETY: the buffer holds `length` UTF-16 units.
        let read = unsafe {
            QueryFullProcessImageNameW(
                process.0,
                PROCESS_NAME_WIN32,
                buffer.as_mut_ptr(),
                &mut length,
            )
        };
        if read == 0 || length == 0 {
            return None;
        }
        let path = OsString::from_wide(&buffer[..length as usize]);
        Some(without_verbatim_prefix(lossy(&path)))
    }

    /// A Codex binary: `codex.exe` (the npm package's native binary, the
    /// standalone install and the desktop app's all have that name) that is
    /// a regular file. Unlike Linux, ownership and modes are not checked:
    /// Windows has no mode bits, and a binary inside this person's profile
    /// or Program Files is writable only by them or an administrator.
    ///
    /// A Microsoft Store (MSIX) install runs from
    /// `Program Files\WindowsApps`, whose folders a person may be refused a
    /// look into; a running image there that cannot be read is still the
    /// installed package's (only the system writes that folder).
    fn is_trusted_codex(&self, executable: &Path) -> bool {
        is_codex_image_name(executable)
            && match std::fs::metadata(executable) {
                Ok(metadata) => metadata.is_file(),
                Err(error) => {
                    error.kind() == std::io::ErrorKind::PermissionDenied
                        && in_windows_apps(executable)
                }
            }
    }

    /// VS Code (`Code.exe`, signed by Microsoft) or the Copilot SDK runtime
    /// it bundles (signed by GitHub), still the image `pid` runs. See
    /// `windows_signing` for what this does and does not prove on Windows.
    fn is_trusted_vscode(&self, pid: i32, executable: &Path) -> bool {
        self.runs(pid, executable) && self.windows_signatures.trusted_vscode(executable)
    }

    /// A VS Code install folder: the one holding its signed `Code.exe`.
    fn is_trusted_vscode_bundle(&self, bundle: &Path) -> bool {
        self.windows_signatures
            .trusted_vscode(&bundle.join("Code.exe"))
    }

    /// The GitHub-signed running image, used only with the exact desktop
    /// host or versioned CLI path checked by `copilot::desktop`.
    fn is_trusted_copilot(&self, pid: i32, executable: &Path) -> bool {
        self.runs(pid, executable) && self.windows_signatures.trusted_copilot(executable)
    }

    fn is_trusted_copilot_bundle(&self, bundle: &Path) -> bool {
        crate::relay::paths::home().is_ok_and(|home| {
            crate::relay::antigravity::proof::windows_key(bundle)
                == crate::relay::antigravity::proof::windows_key(
                    &home.join("AppData/Local/Programs/GitHub Copilot"),
                )
        }) && self
            .windows_signatures
            .trusted_copilot(&bundle.join("github.exe"))
    }

    /// A copy of this program: unsigned on Windows, so the same file or the
    /// same bytes as the running core's own executable.
    fn is_trusted_relay_helper(&self, pid: i32, executable: &Path) -> bool {
        self.runs(pid, executable) && self.windows_signatures.trusted_helper(executable)
    }

    fn is_trusted_hook_shell(&self, pid: i32, executable: &Path) -> bool {
        self.runs(pid, executable) && self.windows_signatures.trusted_shell(executable)
    }

    /// Antigravity's own `Antigravity.exe` or `language_server.exe`: the
    /// running image of `pid`, inside Antigravity's install folder, and
    /// Authenticode-signed by Google LLC.
    fn is_trusted_antigravity(&self, pid: i32, executable: &Path) -> bool {
        let named = executable
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("Antigravity.exe")
                    || name.eq_ignore_ascii_case("language_server.exe")
            });
        named
            && crate::relay::antigravity::proof::windows_in_install(
                executable,
                &antigravity_roots(),
            )
            && self.executable(pid).is_some_and(|running| {
                crate::relay::antigravity::proof::windows_key(&running)
                    == crate::relay::antigravity::proof::windows_key(executable)
            })
            && self.windows_signatures.trusted_antigravity(executable)
    }

    /// Google's `agy.exe` CLI: the running image of `pid`, at
    /// `%LOCALAPPDATA%\agy\bin\agy.exe` where Google's installer
    /// (`install.ps1`) puts it, and Authenticode-signed by Google LLC. The
    /// signature does not name the program, so the location is what tells
    /// the CLI from another Google-signed program renamed `agy.exe`. An
    /// install moved elsewhere with `--dir` is not recognized.
    fn is_trusted_antigravity_cli(&self, pid: i32, executable: &Path) -> bool {
        crate::relay::antigravity::proof::cli_named(
            crate::relay::antigravity::proof::Platform::Windows,
            executable,
        ) && std::env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .is_some_and(|local| {
                crate::relay::antigravity::proof::windows_agy_install(executable, Path::new(&local))
            })
            && self.executable(pid).is_some_and(|running| {
                crate::relay::antigravity::proof::windows_key(&running)
                    == crate::relay::antigravity::proof::windows_key(executable)
            })
            && self.windows_signatures.trusted_antigravity(executable)
    }

    /// The running image of `pid`, Authenticode-signed by Aside's developer.
    /// The signature does not name the program, so `relay::aside` also asks
    /// that it hold the address Aside's daemon answers on.
    fn is_trusted_aside_daemon(&self, pid: i32, executable: &Path) -> bool {
        self.runs(pid, executable) && self.windows_signatures.trusted_aside(executable)
    }

    fn is_trusted_antigravity_bundle(&self, bundle: &Path) -> bool {
        let key = crate::relay::antigravity::proof::windows_key(bundle);
        antigravity_roots()
            .iter()
            .any(|root| crate::relay::antigravity::proof::windows_key(root) == key)
            && std::fs::symlink_metadata(bundle).is_ok_and(|m| m.is_dir())
    }

    fn command_line(&self, pid: i32) -> CommandLine {
        self.facts(pid, |facts| CommandLine {
            arguments: facts.arguments.clone(),
            environment: facts.environment.clone(),
        })
        .unwrap_or_default()
    }

    fn arguments(&self, pid: i32) -> Vec<String> {
        if let Some(arguments) = u32::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .and_then(command_line_arguments)
        {
            return arguments;
        }
        self.facts(pid, |facts| facts.arguments.clone())
            .unwrap_or_default()
    }

    fn open_files(&self, pid: i32) -> Vec<PathBuf> {
        self.scan_open_files(pid).unwrap_or_default()
    }

    fn opened_files(&self, pid: i32) -> Vec<OpenedFile> {
        self.scan_opened_files(pid).unwrap_or_default()
    }

    fn scan_open_files(&self, pid: i32) -> Result<Vec<PathBuf>, OpenFilesError> {
        Ok(self
            .scan_opened_files(pid)?
            .into_iter()
            .map(|file| file.path)
            .collect())
    }

    fn scan_opened_files(&self, pid: i32) -> Result<Vec<OpenedFile>, OpenFilesError> {
        self.scan_opened_files_before(pid, Instant::now() + OPEN_FILES_TIMEOUT)
    }

    fn scan_opened_files_before(
        &self,
        pid: i32,
        deadline: Instant,
    ) -> Result<Vec<OpenedFile>, OpenFilesError> {
        let raw = u32::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .ok_or(OpenFilesError::Unavailable)?;
        let deadline = deadline.min(Instant::now() + OPEN_FILES_TIMEOUT);
        let slot = OPEN_FILES_WALKS.acquire(deadline)?;
        let (send, receive) = mpsc::channel();
        let _worker = std::thread::Builder::new()
            .name("process-open-files".into())
            .spawn(move || {
                let _slot = slot;
                let _ = send.send(open_disk_files(raw, deadline));
            })
            .map_err(|_| OpenFilesError::Unavailable)?;
        receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => OpenFilesError::TimedOut,
                mpsc::RecvTimeoutError::Disconnected => OpenFilesError::Unavailable,
            })?
    }

    fn cwd(&self, pid: i32) -> Option<PathBuf> {
        self.facts(pid, |facts| facts.cwd.clone()).flatten()
    }

    /// One read of the listener table, not one for each process.
    fn tcp_listener(&self, host: &str, port: u16) -> Option<i32> {
        if host != "127.0.0.1" {
            return self
                .all_pids()
                .into_iter()
                .find(|pid| self.owns_tcp_listener(*pid, host, port));
        }
        ipv4_loopback_listeners(port)
            .into_iter()
            .find_map(|pid| i32::try_from(pid).ok())
    }

    fn owns_tcp_listener(&self, pid: i32, host: &str, port: u16) -> bool {
        let Ok(pid) = u32::try_from(pid) else {
            return false;
        };
        // GetExtendedTcpTable is queried with OWNER_PID_LISTENER, so every
        // returned row is a listener. Do not re-filter dwState: Windows 11
        // can return zero or unrelated states even in this listener-only
        // table. Ownership and the exact loopback endpoint still must match.
        // The table keeps ports in network byte order in the low 16 bits.
        let port_of = |raw: u32| u16::from_be((raw & 0xffff) as u16);
        match host {
            "127.0.0.1" => ipv4_loopback_listeners(port).contains(&pid),
            "::1" => {
                let Some(buffer) = listener_table(23) else {
                    return false;
                };
                let mut loopback = [0u8; 16];
                loopback[15] = 1;
                // SAFETY: as above, for the IPv6 table.
                let rows = unsafe {
                    let table = buffer.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID;
                    let room = (buffer.len() * 8).saturating_sub(std::mem::size_of::<u32>())
                        / std::mem::size_of::<MIB_TCP6ROW_OWNER_PID>();
                    let count = ((*table).dwNumEntries as usize).min(room);
                    std::slice::from_raw_parts(
                        std::ptr::addr_of!((*table).table).cast::<MIB_TCP6ROW_OWNER_PID>(),
                        count,
                    )
                };
                rows.iter().any(|row| {
                    row.dwOwningPid == pid
                        && row.ucLocalAddr == loopback
                        && port_of(row.dwLocalPort) == port
                })
            }
            _ => false,
        }
    }

    /// Any running process. Windows cannot tell from outside whether another
    /// process's input is a console or a pipe (its console is reachable
    /// only by attaching to it, which a background core with threads cannot
    /// do safely), so the command line decides alone: `claude -p`,
    /// `--print` and the structured JSON pipes are excluded before this is
    /// asked (`claude::is_interactive_process`), and Agent SDK sessions by
    /// their `sdk-` name.
    fn has_terminal(&self, pid: i32) -> bool {
        u32::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .is_some_and(|pid| creation_micros(pid).is_some())
    }

    fn start_clock(&self) -> StartClock {
        StartClock::Windows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exited_shell_remains_a_link_in_the_ancestry() {
        // Child retains a handle after waiting. MSYS2 can likewise leave an
        // exited shell in the process chain between Claude and its hook.
        let mut shell = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "exit", "259"])
            .spawn()
            .unwrap();
        let pid = shell.id() as i32;
        // 259 is also the code Windows reports for an active process.
        assert_eq!(shell.wait().unwrap().code(), Some(259));

        let table = SystemProcesses::default();
        assert!(table.zombie(pid));
        let process = table.process(pid).expect("kernel still holds the shell");
        assert_eq!(process.parent, std::process::id() as i32);
        assert_eq!(process.uid, crate::relay::peer::current_uid());
    }

    #[test]
    fn loopback_listener_ownership_uses_the_listener_only_table() {
        use std::net::{TcpListener, TcpStream};
        let table = SystemProcesses::default();
        let pid = std::process::id() as i32;
        for host in ["127.0.0.1", "::1"] {
            let listener = TcpListener::bind((host, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            assert!(table.owns_tcp_listener(pid, host, port), "{host}:{port}");
            assert_eq!(table.tcp_listener(host, port), Some(pid));
            assert!(!table.owns_tcp_listener(0, host, port));
            let client = TcpStream::connect((host, port)).unwrap();
            let (accepted, _) = listener.accept().unwrap();
            let client_port = client.local_addr().unwrap().port();
            assert!(!table.owns_tcp_listener(pid, host, client_port));
            drop(listener);
            assert!(!table.owns_tcp_listener(pid, host, port));
            drop((client, accepted));
        }
    }

    #[test]
    fn native_arguments_match_the_existing_windows_parser() {
        let pid = std::process::id() as i32;
        let expected = read_facts(ProcessesToUpdate::Some(&[Pid::from_u32(pid as u32)]))
            .remove(&(pid as u32))
            .unwrap()
            .arguments;
        let arguments = command_line_arguments(pid as u32).unwrap();
        assert!(!arguments.is_empty());
        assert_eq!(arguments, expected);
    }

    #[test]
    fn verbatim_paths_lose_their_prefix() {
        assert_eq!(
            without_verbatim_prefix(r"\\?\C:\Users\a\.codex\x.lock".into()),
            PathBuf::from(r"C:\Users\a\.codex\x.lock")
        );
        assert_eq!(
            without_verbatim_prefix(r"\\?\UNC\server\share\x".into()),
            PathBuf::from(r"\\server\share\x")
        );
        assert_eq!(
            without_verbatim_prefix(r"C:\plain".into()),
            PathBuf::from(r"C:\plain")
        );
    }

    #[test]
    fn windows_codex_images_are_named_codex_exe_in_any_case() {
        assert!(is_codex_image_name(Path::new(r"C:\a\codex.exe")));
        assert!(is_codex_image_name(Path::new(r"C:\a\Codex.EXE")));
        assert!(!is_codex_image_name(Path::new(r"C:\a\codex.cmd")));
        assert!(!is_codex_image_name(Path::new(r"C:\a\codex")));
        assert!(!is_codex_image_name(Path::new(r"C:\a\not-codex.exe")));
    }

    #[test]
    fn windows_store_install_folders_are_recognized() {
        for path in [
            r"C:\Program Files\WindowsApps\OpenAI.Codex_1.0.0.0_x64__abc\app\resources\codex.exe",
            r"D:\program files\windowsapps\OpenAI.Codex_1\codex.exe",
        ] {
            assert!(in_windows_apps(Path::new(path)), "{path}");
        }
        for path in [
            r"C:\Program Files\OpenAI\codex.exe",
            r"C:\Users\a\AppData\Local\Program Files\WindowsApps\x\codex.exe",
            r"Program Files\WindowsApps\x\codex.exe",
            r"C:\Program Files\WindowsApps",
        ] {
            assert!(!in_windows_apps(Path::new(path)), "{path}");
        }
        // A missing file outside the store folder is never trusted.
        let table = SystemProcesses::default();
        assert!(!table.is_trusted_codex(Path::new(r"C:\nowhere\codex.exe")));
    }

    const FAKE_CODEX_LOCK: &str = "RELAY_TEST_FAKE_CODEX_LOCK";
    const FAKE_CODEX_THREAD: &str = "01A0E91E-DA81-7632-8367-789D27AF58BD";

    #[test]
    fn a_timed_out_handle_walk_holds_its_slot_until_it_exits() {
        let walks = OpenFilesWalks::default();
        let deadline = || Instant::now() + OPEN_FILES_TIMEOUT;
        let _other_slots: Vec<_> = (1..MAX_OPEN_FILES_WALKS)
            .map(|_| walks.acquire(deadline()).unwrap())
            .collect();
        std::thread::scope(|scope| {
            let (entered, ready) = mpsc::channel();
            let (release, finish) = mpsc::channel();
            let (done, complete) = mpsc::channel();
            let walks = &walks;
            scope.spawn(move || {
                let slot = walks.acquire(deadline()).unwrap();
                entered.send(()).unwrap();
                let _ = finish.recv();
                drop(slot);
                let _ = done.send(());
            });
            ready.recv_timeout(OPEN_FILES_TIMEOUT).unwrap();
            assert_eq!(
                complete.recv_timeout(Duration::ZERO),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            assert!(matches!(
                walks.acquire(Instant::now() + Duration::from_millis(20)),
                Err(OpenFilesError::Saturated)
            ));
            release.send(()).unwrap();
            complete.recv_timeout(OPEN_FILES_TIMEOUT).unwrap();
            assert!(walks.acquire(deadline()).is_ok());
        });
    }

    #[test]
    fn a_process_snapshot_includes_its_open_file_handle() {
        use std::os::windows::io::AsRawHandle;

        let process = Owned::process(
            std::process::id(),
            PROCESS_DUP_HANDLE | PROCESS_QUERY_INFORMATION,
        )
        .expect("the test process can be queried");
        let file = tempfile::tempfile().unwrap();
        let handles = process_handles(&process, Instant::now() + OPEN_FILES_TIMEOUT)
            .expect("per-process snapshot");
        assert!(handles.contains(&(file.as_raw_handle() as usize)));
    }

    /// relay#2239: a real process image named `codex.exe` (this test binary,
    /// copied under a mixed-case folder with a space) holding a Codex writer
    /// lock is found by the handle scan, trusted, owned by this person, and
    /// its thread reported open and live.
    #[test]
    fn windows_a_codex_exe_holding_a_writer_lock_is_seen() {
        if let Some(lock) = std::env::var_os(FAKE_CODEX_LOCK) {
            // Release the handle before the process exits, as a retained
            // app-server does when its last subscriber unloads the thread.
            let lock = PathBuf::from(lock);
            let mut held = Some(
                std::fs::File::options()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(&lock)
                    .unwrap(),
            );
            let folder = lock.parent().unwrap();
            let _witness = std::fs::File::create(folder.join("held-witness")).unwrap();
            std::fs::write(folder.join("ready"), b"").unwrap();
            let stop = folder.join("stop");
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            while !stop.exists() && std::time::Instant::now() < deadline {
                if held.is_some() && folder.join("release").exists() {
                    drop(held.take());
                    std::fs::write(folder.join("released"), b"").unwrap();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            return;
        }
        let scratch = tempfile::tempdir().unwrap();
        let bin = scratch.path().join(r"Fake Codex\Bin");
        std::fs::create_dir_all(&bin).unwrap();
        let image = bin.join("CODEX.EXE");
        std::fs::copy(std::env::current_exe().unwrap(), &image).unwrap();
        let locks = scratch.path().join(r".codex\Thread-Writer-Locks");
        std::fs::create_dir_all(&locks).unwrap();
        let lock = locks.join(format!("{FAKE_CODEX_THREAD}.Lock"));
        let mut child = std::process::Command::new(&image)
            .args([
                "--exact",
                "relay::process::windows::tests::windows_a_codex_exe_holding_a_writer_lock_is_seen",
                "--test-threads=1",
            ])
            .env(FAKE_CODEX_LOCK, &lock)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !locks.join("ready").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "fake codex never started"
            );
            assert!(child.try_wait().unwrap().is_none(), "fake codex exited");
            std::thread::sleep(Duration::from_millis(20));
        }
        let pid = child.id() as i32;
        let table = SystemProcesses::default();
        let uid = crate::relay::peer::current_uid();
        let thread = FAKE_CODEX_THREAD.to_lowercase();
        // The kernel reports final long paths; a temp folder can be handed
        // out in its 8.3 short form (`RUNNER~1`), so compare final paths.
        let fin = |path: &Path| {
            without_verbatim_prefix(lossy(std::fs::canonicalize(path).unwrap().as_os_str()))
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let executable = table.executable(pid).expect("image path");
            assert!(
                !executable.to_string_lossy().starts_with(r"\\?\"),
                "{executable:?}"
            );
            assert!(fin(&executable)
                .to_string_lossy()
                .eq_ignore_ascii_case(&fin(&image).to_string_lossy()));
            assert!(table.is_trusted_codex(&executable));
            assert_eq!(table.process(pid).map(|info| info.uid), Some(uid));
            let open = table.open_files(pid);
            let expected = fin(&lock);
            assert!(
                open.iter().any(|path| path
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&expected.to_string_lossy())),
                "{open:?} has no {expected:?}"
            );
            assert_eq!(
                crate::relay::process::codex_locked_threads(&table, pid),
                std::collections::BTreeSet::from([thread.clone()])
            );
            assert!(crate::relay::codex::processes::open_threads(&table, uid).contains(&thread));
            assert!(crate::relay::codex::processes::thread_is_live(
                &table, uid, &thread
            ));
            std::fs::write(locks.join("release"), b"").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !locks.join("released").exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "writer did not unload"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(table.process(pid).is_some(), "the host stays alive");
            assert!(lock.exists(), "the on-disk lock can remain after unload");
            let files = table.open_files(pid);
            assert!(
                files
                    .iter()
                    .any(|file| file.file_name().is_some_and(|name| name == "held-witness")),
                "the handle scan still sees the child's other held file"
            );
            assert!(files
                .iter()
                .all(|file| crate::relay::process::codex_thread_of_lock(file).is_none()));
        }));
        std::fs::write(locks.join("stop"), b"").unwrap();
        let _ = child.wait();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn this_process_runs_as_this_person_and_is_not_gone() {
        let table = SystemProcesses::default();
        let me = std::process::id() as i32;
        assert_eq!(
            table.process(me).map(|info| info.uid),
            Some(crate::relay::peer::current_uid())
        );
        assert!(!table.process_gone(me));
        assert!(!table.zombie(me));
        assert!(table.has_terminal(me));
        // The System Idle Process's pid 0 is never a process here.
        assert!(table.process(0).is_none());
    }

    #[test]
    fn an_exited_child_is_a_zombie_until_its_handle_closes() {
        let mut child = std::process::Command::new("cmd.exe")
            .args(["/C", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        // `child` still holds its process handle.
        let table = SystemProcesses::default();
        assert!(table.zombie(pid));
        assert!(!table.process_gone(pid));
        drop(child);
    }

    /// A `ping.exe` child that is killed and reaped when dropped.
    struct Pinger(std::process::Child);

    impl Pinger {
        fn start() -> Pinger {
            Pinger(
                std::process::Command::new("ping.exe")
                    .args(["-n", "30", "127.0.0.1"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        }

        fn pid(&self) -> i32 {
            self.0.id() as i32
        }
    }

    impl Drop for Pinger {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_running_child_names_this_process_as_its_parent() {
        let child = Pinger::start();
        let table = SystemProcesses::default();
        let parent = table.process(child.pid()).map(|info| info.parent);
        assert_eq!(parent, Some(std::process::id() as i32));
    }

    #[test]
    fn the_kernel_list_agrees_with_this_process_handle() {
        let me = std::process::id();
        let list = kernel_process_list().unwrap();
        let (parent, created) = *list.get(&me).expect("this process is listed");
        assert_eq!(created, creation_micros(me));
        let handle = Owned::process(me, PROCESS_QUERY_LIMITED_INFORMATION).unwrap();
        assert_eq!(parent_pid(&handle), Some(parent));
        let table = SystemProcesses::default();
        assert_eq!(table.kernel_entry(me), Some((parent, created.unwrap())));
    }

    #[test]
    fn facts_of_this_process_and_of_a_new_child() {
        let table = SystemProcesses::default();
        let me = std::process::id() as i32;
        let environment = table.command_line(me).environment.unwrap();
        assert!(environment
            .iter()
            .any(|entry| entry.to_ascii_uppercase().starts_with("PATH=")));
        assert!(table.cwd(me).is_some());
        // Started after the cached table was read: read on its own.
        let child = Pinger::start();
        assert!(table
            .command_line(child.pid())
            .arguments
            .iter()
            .any(|argument| argument == "127.0.0.1"));
    }
}
