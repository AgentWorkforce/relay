//! Safe `SystemProcesses` lookup and open-file scan helpers on Windows.

use super::super::{OpenFilesError, OpenedFile, ProcessInfo, SystemProcesses};
use super::cache::{cached, read_facts, Facts, OPEN_FILES_TIMEOUT, OPEN_FILES_WALKS};
use super::handles::open_disk_files;
use super::{
    creation_micros_on, kernel_process_list, parent_pid, Owned, ERROR_ACCESS_DENIED,
    ERROR_INVALID_PARAMETER,
};
use std::sync::mpsc;
use std::time::Instant;
use sysinfo::{Pid, ProcessesToUpdate};
use windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION;

impl SystemProcesses {
    /// The kernel list's parent and creation time of `pid`, for a process
    /// this one may not open. The list can be `TABLE_TTL` old.
    pub(super) fn kernel_entry(&self, pid: u32) -> Option<(u32, u64)> {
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
    pub(super) fn facts<T>(&self, pid: i32, read: impl FnOnce(&Facts) -> T) -> Option<T> {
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

pub(super) fn process(system: &SystemProcesses, pid: i32) -> Option<ProcessInfo> {
    let raw = u32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    // Keep the handle while reading the owner, so the child PID cannot
    // be recycled between the kernel's ancestry and token queries.
    let process = Owned::open(raw, PROCESS_QUERY_LIMITED_INFORMATION);
    let (start, parent) = match &process {
        Ok(process) => (creation_micros_on(process)?, parent_pid(process)?),
        // A process this one may not open: the kernel's list. Any other
        // failure, a pid that no longer exists first, is no process.
        Err(ERROR_ACCESS_DENIED) => {
            let (parent, start) = system.kernel_entry(raw)?;
            (start, parent)
        }
        Err(_) => return None,
    };
    // A parent pid reused by a process that started later is not the
    // parent; neither is one whose start cannot be read.
    let parent = match parent {
        0 => 0,
        parent => match system.start_micros(parent) {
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

pub(super) fn process_gone(pid: i32) -> bool {
    let Some(raw) = u32::try_from(pid).ok().filter(|pid| *pid > 0) else {
        return true;
    };
    match Owned::process(raw, PROCESS_QUERY_LIMITED_INFORMATION) {
        Some(_) => false,
        None => std::io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER),
    }
}

pub(super) fn scan_opened_files_before(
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
