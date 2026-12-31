//! Cached whole-computer process tables and open-file walk throttling.

use super::super::OpenFilesError;
use super::trust::lossy;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// How long a caller can wait for a slot and a walk of a process's handles.
pub(super) const OPEN_FILES_TIMEOUT: Duration = Duration::from_secs(5);
/// A file-name query can still block in a filesystem driver after its caller
/// times out. Keep its slot occupied until the worker actually exits.
pub(super) const MAX_OPEN_FILES_WALKS: usize = 8;
pub(super) static OPEN_FILES_WALKS: OpenFilesWalks = OpenFilesWalks {
    active: Mutex::new(0),
    available: Condvar::new(),
};

#[derive(Default)]
pub(super) struct OpenFilesWalks {
    active: Mutex<usize>,
    available: Condvar,
}

pub(super) struct OpenFilesSlot<'a>(&'a OpenFilesWalks);

impl OpenFilesWalks {
    pub(super) fn acquire(&self, deadline: Instant) -> Result<OpenFilesSlot<'_>, OpenFilesError> {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *active >= MAX_OPEN_FILES_WALKS {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or(OpenFilesError::Saturated)?;
            active = self
                .available
                .wait_timeout(active, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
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
        *self
            .0
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) -= 1;
        self.0.available.notify_one();
    }
}

/// How long a whole-computer table (processes, their facts) answers before
/// it is read again.
const TABLE_TTL: Duration = Duration::from_secs(1);

/// How old a table must be for a pid it misses to rebuild it, rather than
/// read that pid alone (bounds the rebuilds under process churn).
const REBUILD_AFTER_MISS: Duration = Duration::from_millis(250);

/// pid to its parent pid and creation time (microseconds since the Unix
/// epoch).
pub(super) type KernelList = HashMap<u32, (u32, Option<u64>)>;

/// What sysinfo reads from a process's PEB.
#[derive(Clone)]
pub(super) struct Facts {
    /// Wall-clock microseconds since the Unix epoch taken just before the
    /// sysinfo refresh that read this entry.
    pub(super) read_at: u64,
    /// sysinfo's start time of the process, in whole seconds since the Unix
    /// epoch.
    pub(super) started: u64,
    pub(super) arguments: Vec<String>,
    pub(super) environment: Option<Vec<String>>,
    pub(super) cwd: Option<PathBuf>,
}

type Table<T> = Mutex<Option<(Instant, T)>>;

/// The whole-computer tables, each rebuilt at most once per `TABLE_TTL`:
/// `kernel`, parent and start of every process; `facts`, their arguments,
/// environments and folders.
#[derive(Default)]
pub struct Cache {
    pub(super) kernel: Table<KernelList>,
    pub(super) facts: Table<HashMap<u32, Facts>>,
}

/// `lookup` in the table in `slot`, built first when missing or `TABLE_TTL`
/// old. A miss rebuilds a table `REBUILD_AFTER_MISS` old and looks again. A
/// failed build leaves the slot empty, so the next call tries again.
pub(super) fn cached<T, R>(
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
pub(super) fn read_facts(which: ProcessesToUpdate<'_>) -> HashMap<u32, Facts> {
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
