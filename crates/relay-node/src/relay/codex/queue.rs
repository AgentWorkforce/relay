//! Codex's own per-thread queue: `codex queue` hands it a message, and
//! `queue_1.sqlite` under Codex home holds it until a terminal Codex that
//! has the thread open runs it as a user turn.
//!
//! ```text
//! codex queue --thread <thread id> --message=<text>
//! ```
//!
//! Only a live terminal TUI drains the queue, so an item there is a handoff,
//! never a delivery: delivery is observed in the thread's rollout. The
//! relay's items carry the attribution line with the message reference;
//! that pair is what scopes every read and deletion to the relay's own.

use super::CodexConfig;
use crate::relay::delivery::policy::MessageRef;
use rusqlite::{Connection, OpenFlags};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Arguments for queueing `text` on `thread`. The text is attached with `=`
/// so a message starting with a dash is never read as a flag.
pub fn arguments(thread: &str, text: &str) -> Vec<String> {
    vec![
        "queue".into(),
        "--thread".into(),
        thread.into(),
        format!("--message={text}"),
    ]
}

/// Whether `value` is a thread id. `codex queue` also accepts a session
/// name; an id from the network must never be matched that way, or a
/// crafted value could land in whichever thread bears it.
pub fn is_thread_id(value: &str) -> bool {
    crate::relay::store::is_uuid(value)
}

/// What one run of `codex queue` amounted to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Codex stored the message; `item` is its id in Codex's queue.
    Queued { item: Option<String> },
    /// Codex ran and refused. Nothing was queued.
    Failed(String),
}

/// Only exit code zero and Codex's own confirmation count as queued.
pub fn outcome(exit_code: i32, stdout: &str, stderr: &str) -> Outcome {
    const CONFIRMATION: &str = "Queued message ";
    if exit_code == 0 {
        if let Some(at) = stdout.find(CONFIRMATION) {
            let item: String = stdout[at + CONFIRMATION.len()..]
                .chars()
                .take_while(|c| !c.is_whitespace())
                .collect();
            return Outcome::Queued {
                item: (!item.is_empty()).then_some(item),
            };
        }
    }
    let source = if stderr.is_empty() { stdout } else { stderr };
    let line = source
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if line.is_empty() {
        Outcome::Failed(format!("codex exited with code {exit_code}"))
    } else {
        Outcome::Failed(line.chars().take(300).collect())
    }
}

fn queue_path(config: &CodexConfig) -> PathBuf {
    config.sqlite_home.join("queue_1.sqlite")
}

fn is_message_ref(value: &str) -> bool {
    value.len() == 12
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether a relay message carrying `message_ref` is still in Codex's queue
/// for `thread`: handed over, not yet picked up. No queue database means
/// nothing is queued; `None` when it exists but cannot be read, so callers
/// fail closed.
pub fn is_waiting(config: &CodexConfig, thread: &str, message_ref: &str) -> Option<bool> {
    is_waiting_at(&queue_path(config), thread, message_ref)
}

fn is_waiting_at(path: &Path, thread: &str, message_ref: &str) -> Option<bool> {
    let Some(connection) = read_only(path)? else {
        return Some(false);
    };
    let items = owned_items(
        &connection,
        "select id, payload_json from queued_items where thread_id = ?1 collate nocase and instr(payload_json, ?2) > 0",
        (thread, format!("ref {message_ref}]")),
    )?;
    Some(items.iter().any(|(_, owned)| owned == message_ref))
}

/// Whether any relay message is still in Codex's queue for `thread`, from
/// this probe or another one sharing the queue; `None` when the queue
/// cannot be read.
pub fn relay_waiting(config: &CodexConfig, thread: &str) -> Option<bool> {
    relay_waiting_at(&queue_path(config), thread)
}

fn relay_waiting_at(path: &Path, thread: &str) -> Option<bool> {
    let Some(connection) = read_only(path)? else {
        return Some(false);
    };
    let items = owned_items(
        &connection,
        "select id, payload_json from queued_items where thread_id = ?1 collate nocase",
        [thread],
    )?;
    Some(!items.is_empty())
}

/// The queue opened for reading: `Some(None)` when there is no queue
/// database (nothing is queued), `None` when it cannot be read.
fn read_only(path: &Path) -> Option<Option<Connection>> {
    match std::fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    }
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    connection.busy_timeout(Duration::from_secs(2)).ok()?;
    Some(Some(connection))
}

/// The reference of a relay-created queue item: one whose text opens with
/// the relay's attribution line. A prompt of the person's that merely
/// quotes such a line elsewhere is not the relay's.
pub fn owned_ref(payload_json: &str) -> Option<String> {
    fn find(value: &serde_json::Value) -> Option<String> {
        match value {
            serde_json::Value::String(text) => MessageRef::in_text(text),
            serde_json::Value::Array(values) => values.iter().find_map(find),
            serde_json::Value::Object(fields) => fields.values().find_map(find),
            _ => None,
        }
    }
    match serde_json::from_str::<serde_json::Value>(payload_json) {
        Ok(value) => find(&value),
        Err(_) => MessageRef::in_text(payload_json),
    }
}

/// The `(id, reference)` of each relay-created item `sql` selects as
/// `(id, payload_json)`; `None` when the queue cannot be read.
fn owned_items(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Option<Vec<(String, String)>> {
    let mut statement = connection.prepare(sql).ok()?;
    let rows = statement
        .query_map(params, |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some(
        rows.into_iter()
            .filter_map(|(id, payload)| owned_ref(&payload).map(|owned| (id, owned)))
            .collect(),
    )
}

// One absolute budget for selection, capture and DELETE/retry. The SQLite
// VM checks this clock during execution; no idle one-shot interrupt can be
// lost before a later statement starts. The caller retains all local work.
// rusqlite exposes a function-pointer busy handler. Cleanup is synchronous
// on one thread and uses a private connection; scope its absolute deadline
// to that thread, restoring an outer cleanup's deadline on nested calls.
thread_local! {
    static CLEANUP_DEADLINE: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}
struct CleanupClock(Option<std::time::Instant>);
impl CleanupClock {
    fn enter() -> Self {
        Self(CLEANUP_DEADLINE.with(|clock| clock.replace(None)))
    }
}
impl Drop for CleanupClock {
    fn drop(&mut self) {
        CLEANUP_DEADLINE.with(|clock| clock.set(self.0));
    }
}
fn cleanup_busy_wait(_: i32) -> bool {
    #[cfg(test)]
    cleanup_busy_probe::absolute_busy_hit();
    let Some(deadline) = CLEANUP_DEADLINE.with(std::cell::Cell::get) else {
        return false;
    };
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return false;
    }
    std::thread::sleep(remaining.min(Duration::from_millis(1)));
    // Observe the absolute clock again after sleeping; an overrun cannot
    // authorize another SQLite retry. This is not an OS scheduling guarantee.
    std::time::Instant::now() < deadline
}
fn cleanup_budget(deadline: std::time::Instant) -> bool {
    if std::time::Instant::now() >= deadline {
        return false;
    }
    CLEANUP_DEADLINE.with(|clock| clock.set(Some(deadline)));
    true
}
fn cleanup_selection_sql(max_scan_rows: usize) -> String {
    format!(
        "SELECT id,thread_id,payload_json,created_at_ms,_rowid_ AS relay_scan_row,
        CASE WHEN ?4 IS NULL THEN thread_id = ?2 COLLATE NOCASE AND instr(payload_json, ?3) > 0
        ELSE created_at_ms < ?4 AND (instr(payload_json, '[via Agent Relay ') > 0
            OR instr(payload_json, '[Relay Connect ') > 0) END
        FROM queued_items WHERE _rowid_ >= ?1 ORDER BY _rowid_ LIMIT {max_scan_rows}"
    )
}
/// The original SQL filters are evaluated for each bounded raw-row page.
/// Paging raw rows (rather than only SQL matches) also advances past quoted,
/// oversized and unrelated rows. This is the ordinary rowid queue schema;
/// an unsupported schema is left unchanged when preparation fails.
enum RemovalScope<'a> {
    Reference { thread: &'a str, marker: String },
    Expiry { before_ms: i64 },
}

// Progress is an availability hint, never deletion authority. Bound the number
// of remembered paths; eviction merely restarts scanning. No SQLite operation
// runs under this mutex. Reuse a cursor only with known physical file identity;
// unsupported/unknown identity starts each pass at the beginning instead.
#[cfg(unix)]
type ExpiryQueueIdentity = (u64, u64);
#[cfg(windows)]
type ExpiryQueueIdentity = (u64, [u8; 16]);
#[cfg(not(any(unix, windows)))]
type ExpiryQueueIdentity = ();

#[derive(Clone, PartialEq, Eq)]
struct ExpiryQueueKey {
    path: PathBuf,
    physical: ExpiryQueueIdentity,
}
fn expiry_queue_key(path: &Path) -> Option<ExpiryQueueKey> {
    Some(ExpiryQueueKey {
        path: path.to_path_buf(),
        physical: expiry_queue_identity(path)?,
    })
}
#[cfg(unix)]
fn expiry_queue_identity(path: &Path) -> Option<ExpiryQueueIdentity> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::metadata(path).ok()?;
    metadata.is_file().then(|| (metadata.dev(), metadata.ino()))
}
#[cfg(windows)]
fn expiry_queue_identity(path: &Path) -> Option<ExpiryQueueIdentity> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    // Query the opened file, retaining the full ID (the legacy 64-bit index
    // does not uniquely identify all ReFS files). No path-only fallback.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return None;
    }
    checked_expiry_windows_identity(info.VolumeSerialNumber, info.FileId.Identifier)
}
#[cfg(any(windows, test))]
fn checked_expiry_windows_identity(volume: u64, file_id: [u8; 16]) -> Option<(u64, [u8; 16])> {
    // Zero is unsupported; all ones is unknown. Neither is a reusable key.
    (file_id != [0; 16] && file_id != [u8::MAX; 16]).then_some((volume, file_id))
}
#[cfg(not(any(unix, windows)))]
fn expiry_queue_identity(_: &Path) -> Option<ExpiryQueueIdentity> {
    None
}
fn expiry_cursors() -> &'static std::sync::Mutex<std::collections::VecDeque<(ExpiryQueueKey, i64)>>
{
    static CURSORS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::VecDeque<(ExpiryQueueKey, i64)>>,
    > = std::sync::OnceLock::new();
    CURSORS.get_or_init(Default::default)
}
fn expiry_cursor(key: &ExpiryQueueKey) -> i64 {
    expiry_cursors()
        .try_lock()
        .ok()
        .and_then(|cursors| {
            cursors
                .iter()
                .find(|(known, _)| known == key)
                .map(|(_, next)| *next)
        })
        .unwrap_or(i64::MIN)
}
fn advance_expiry_cursor(key: &ExpiryQueueKey, expected: i64, next: Option<i64>) {
    let Ok(mut cursors) = expiry_cursors().try_lock() else {
        return;
    };
    let next = next.unwrap_or(i64::MIN);
    if let Some((_, current)) = cursors.iter_mut().find(|(known, _)| known == key) {
        // A concurrent pass may have progressed already. Do not overwrite it
        // with this pass's older observation. Lost/evicted hints are harmless.
        if *current == expected {
            *current = next;
        }
    } else {
        if cursors.len() >= 64 {
            cursors.pop_front();
        }
        cursors.push_back((key.clone(), next));
    }
}

/// Deletes only fresh full rows whose captured attribution `keep` accepts.
/// Each page releases its SELECT before exact-row DELETE. The selection phase
/// leaves a quarter of the original absolute budget for capture publication/
/// DELETE; SQLite also interrupts the selection at that earlier cutoff. A
/// captured page survives that selection cutoff rather than being discarded.
/// Expiry deletes at most one captured batch per invocation, retaining bounded
/// in-memory continuation across rejected pages/calls and wrapping at the end.
/// Cancellation continues fresh pages within its same four seconds, with at
/// most ONE BUSY retry in total, always against the unchanged captured batch.
/// Unsupported individual fields stay untouched. Stable queues and available
/// budgets are required for progress; arbitrarily many copies, concurrent
/// rewrites, restarts or memory-hint eviction do not have an eventual guarantee.
fn remove(path: &Path, scope: RemovalScope<'_>, keep: impl Fn(&str) -> bool) {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    const MAX_ROWS: usize = 4096;
    const MAX_SCAN_ROWS: usize = MAX_ROWS + 1;
    const MAX_CAPTURE: usize = 8 * 1024 * 1024;
    const MAX_FIELD: usize = 1_000_000;
    let (thread, marker, before_ms) = match &scope {
        RemovalScope::Reference { thread, marker } => (Some(*thread), Some(marker.as_str()), None),
        RemovalScope::Expiry { before_ms } => (None, None, Some(*before_ms)),
    };
    let retry_busy = before_ms.is_none();
    let budget = Duration::from_secs(if retry_busy { 4 } else { 2 });
    let deadline = std::time::Instant::now() + budget;
    let selection_deadline = deadline - budget / 4;
    // Drop the private connection before restoring the enclosing clock.
    let _cleanup_clock = CleanupClock::enter();
    let Ok(mut connection) = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return;
    };
    let expiry_key = if retry_busy {
        None
    } else {
        expiry_queue_key(path)
    };
    let mut next = Some(expiry_key.as_ref().map_or(i64::MIN, expiry_cursor));
    let selecting = Arc::new(AtomicBool::new(false));
    let at_step = selecting.clone();
    // Install once on this private connection. Later budget updates change
    // only its thread-scoped deadline, including while a prepared statement
    // borrows the connection. No other connection uses this handler.
    if connection.busy_handler(Some(cleanup_busy_wait)).is_err()
        || !cleanup_budget(deadline)
        || connection
            .progress_handler(
                1000,
                Some(move || {
                    #[cfg(test)]
                    {
                        cleanup_busy_probe::during_delete(deadline);
                        if at_step.load(Ordering::Relaxed) {
                            cleanup_busy_probe::during_selection(selection_deadline);
                        }
                    }
                    let cutoff = if at_step.load(Ordering::Relaxed) {
                        selection_deadline
                    } else {
                        deadline
                    };
                    let expired = std::time::Instant::now() >= cutoff;
                    #[cfg(test)]
                    if expired {
                        cleanup_busy_probe::vm_deadline_hit();
                    }
                    expired
                }),
            )
            .is_err()
    {
        return;
    }
    // Connection-private data only; no persistent schema mutation. The BINARY
    // index keeps full-row candidate matching from rescanning the entire batch.
    if connection
        .execute_batch(
            "CREATE TEMP TABLE relay_cleanup_selection (id, thread, payload, created);
        CREATE INDEX temp.relay_cleanup_selection_id ON relay_cleanup_selection(id COLLATE BINARY)",
        )
        .is_err()
    {
        return;
    }
    let sql = cleanup_selection_sql(MAX_SCAN_ROWS);
    let delete = "DELETE FROM queued_items AS q WHERE q.id IN (SELECT id FROM temp.relay_cleanup_selection) AND EXISTS (
        SELECT 1 FROM temp.relay_cleanup_selection AS s WHERE
        typeof(q.id)=typeof(s.id) AND q.id COLLATE BINARY IS s.id COLLATE BINARY AND
        typeof(q.thread_id)=typeof(s.thread) AND q.thread_id COLLATE BINARY IS s.thread COLLATE BINARY AND
        typeof(q.payload_json)=typeof(s.payload) AND q.payload_json COLLATE BINARY IS s.payload COLLATE BINARY AND
        typeof(q.created_at_ms)=typeof(s.created) AND q.created_at_ms COLLATE BINARY IS s.created COLLATE BINARY)";
    let mut busy_retries = usize::from(retry_busy);
    while let Some(page_start) = next {
        if std::time::Instant::now() >= selection_deadline || !cleanup_budget(selection_deadline) {
            return;
        }
        selecting.store(true, Ordering::Relaxed);
        let Ok(mut statement) = connection.prepare(&sql) else {
            return;
        };
        let Ok(mut rows) =
            statement.query(rusqlite::params![page_start, thread, marker, before_ms])
        else {
            return;
        };
        let mut captured = Vec::<Vec<rusqlite::types::Value>>::new();
        let mut captured_bytes = 0usize;
        let mut scanned = 0usize;
        let mut interrupted = false;
        'capture: loop {
            if std::time::Instant::now() >= selection_deadline {
                interrupted = true;
                break;
            }
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => {
                    if scanned < MAX_SCAN_ROWS {
                        next = None;
                    }
                    break;
                }
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if error.code == rusqlite::ErrorCode::OperationInterrupted =>
                {
                    interrupted = true;
                    break;
                }
                Err(_) => return,
            };
            let Ok(rowid) = row.get::<_, i64>(4) else {
                return;
            };
            if rowid < page_start {
                return;
            }
            let previous_next = next;
            next = rowid.checked_add(1);
            scanned += 1;
            // The same original SQL predicates, evaluated only inside this
            // bounded raw-row page. NULL/non-boolean unknowns never select.
            if !row.get::<_, bool>(5).unwrap_or(false) {
                continue;
            }
            let mut bytes = 0usize;
            for index in 0..4 {
                let Ok(value) = row.get_ref(index) else {
                    continue 'capture;
                };
                let count = match value {
                    rusqlite::types::ValueRef::Text(v) | rusqlite::types::ValueRef::Blob(v) => {
                        v.len()
                    }
                    _ => 8,
                };
                if count > MAX_FIELD {
                    continue 'capture;
                }
                bytes = bytes.saturating_add(count);
            }
            let Ok(rusqlite::types::ValueRef::Text(id)) = row.get_ref(0) else {
                continue;
            };
            if std::str::from_utf8(id).is_err() {
                continue;
            }
            let Ok(rusqlite::types::ValueRef::Text(payload)) = row.get_ref(2) else {
                continue;
            };
            let Ok(payload) = std::str::from_utf8(payload) else {
                continue;
            };
            if owned_ref(payload).is_some_and(|owned| keep(&owned)) {
                if captured.len() >= MAX_ROWS || captured_bytes.saturating_add(bytes) > MAX_CAPTURE
                {
                    #[cfg(test)]
                    cleanup_busy_probe::capture_limit();
                    // This selected row belongs to the NEXT fresh page, not
                    // the frozen batch being retried. Do not skip it.
                    next = previous_next;
                    break;
                }
                let Ok(values) = (0..4)
                    .map(|index| row.get::<_, rusqlite::types::Value>(index))
                    .collect::<Result<Vec<_>, _>>()
                else {
                    continue;
                };
                captured_bytes += bytes;
                captured.push(values);
                #[cfg(test)]
                cleanup_busy_probe::selection_captured(selection_deadline);
            }
        }
        drop(rows);
        drop(statement);
        selecting.store(false, Ordering::Relaxed);
        if captured.is_empty() {
            if let Some(key) = &expiry_key {
                advance_expiry_cursor(key, page_start, next);
            }
            #[cfg(test)]
            cleanup_busy_probe::page_captured(false, selection_deadline, deadline);
            if interrupted || next.is_none() || next == Some(page_start) {
                return;
            }
            continue;
        }
        #[cfg(test)]
        cleanup_busy_probe::page_captured(true, selection_deadline, deadline);
        if !cleanup_budget(deadline)
            || connection
                .execute("DELETE FROM temp.relay_cleanup_selection", [])
                .is_err()
        {
            return;
        }
        let Ok(mut insert) =
            connection.prepare("INSERT INTO temp.relay_cleanup_selection VALUES (?1,?2,?3,?4)")
        else {
            return;
        };
        for values in &captured {
            if !cleanup_budget(deadline)
                || insert
                    .execute(rusqlite::params_from_iter(values.iter()))
                    .is_err()
            {
                return;
            }
        }
        drop(insert);
        loop {
            if !cleanup_budget(deadline) {
                return;
            }
            #[cfg(test)]
            cleanup_busy_probe::before_delete(deadline);
            #[cfg(test)]
            if cleanup_busy_probe::install_controlled_busy(&mut connection).is_err() {
                return;
            }
            // No idle timeout relies on a later SQLite progress callback.
            if std::time::Instant::now() >= deadline {
                return;
            }
            #[cfg(test)]
            cleanup_busy_probe::delete_started();
            let result = connection.execute(delete, []);
            #[cfg(test)]
            cleanup_busy_probe::delete_finished();
            match result {
                Ok(_) => {
                    #[cfg(test)]
                    cleanup_busy_probe::after_delete();
                    break;
                }
                Err(rusqlite::Error::SqliteFailure(error, _))
                    if matches!(
                        error.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
                {
                    #[cfg(test)]
                    cleanup_busy_probe::hit();
                    if busy_retries == 0 {
                        return;
                    }
                    busy_retries -= 1;
                }
                Err(_) => return,
            }
        }
        if let Some(key) = &expiry_key {
            advance_expiry_cursor(key, page_start, next);
        }
        if !retry_busy || interrupted || next.is_none() || next == Some(page_start) {
            return;
        }
    }
}

#[cfg(test)]
mod cleanup_busy_probe {
    use std::cell::RefCell;
    thread_local! {
        static CALLBACK:RefCell<Option<Box<dyn FnOnce()>>>=RefCell::new(None);
        static SELECTION_VM:RefCell<Option<Box<dyn FnOnce(std::time::Instant)>>>=RefCell::new(None);
        static CAPTURED:std::cell::Cell<bool>=const {std::cell::Cell::new(false)};
        static ABSOLUTE_BUSY:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static ABSOLUTE_RELEASE:RefCell<Option<std::sync::mpsc::Sender<()>>>=RefCell::new(None);
        static LIMIT_HITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static VM_HITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static BUSY_HITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static CONTROLLED_BUSY:std::cell::Cell<bool>=const {std::cell::Cell::new(false)};
        static BUSY_CALLBACK_HITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static BEFORE_DELETE:RefCell<Option<Box<dyn FnOnce(std::time::Instant)>>>=RefCell::new(None);
        static DURING_DELETE:RefCell<Option<Box<dyn FnOnce(std::time::Instant)>>>=RefCell::new(None);
        static DELETE_ACTIVE:std::cell::Cell<bool>=const {std::cell::Cell::new(false)};
        static DELETE_STARTS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static PAGE_CALLBACK:RefCell<Option<Box<dyn FnOnce(bool,std::time::Instant,std::time::Instant)>>>=RefCell::new(None);
        static AFTER_DELETE:RefCell<Option<Box<dyn FnOnce()>>>=RefCell::new(None);
    }
    pub(super) fn absolute_busy_hit() {
        ABSOLUTE_BUSY.with(|hits| hits.set(hits.get() + 1));
        let release = ABSOLUTE_RELEASE.with(|slot| slot.borrow_mut().take());
        if let Some(release) = release {
            let _ = release.send(());
        }
    }
    pub(super) fn arm_absolute_release(release: Option<std::sync::mpsc::Sender<()>>) -> Guard {
        ABSOLUTE_RELEASE.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = release;
        });
        Guard
    }
    pub(super) fn absolute_busy_hits() -> usize {
        ABSOLUTE_BUSY.with(std::cell::Cell::get)
    }
    pub(super) fn arm_selection_vm(callback: impl FnOnce(std::time::Instant) + 'static) -> Guard {
        CAPTURED.with(|captured| captured.set(false));
        SELECTION_VM.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(Box::new(callback));
        });
        Guard
    }
    pub(super) fn during_selection(deadline: std::time::Instant) {
        if !CAPTURED.with(std::cell::Cell::get) {
            return;
        }
        let callback = SELECTION_VM.with(|slot| slot.borrow_mut().take());
        if let Some(callback) = callback {
            callback(deadline);
        }
    }
    pub(super) fn selection_captured(deadline: std::time::Instant) {
        CAPTURED.with(|captured| captured.set(true));
        let _ = deadline;
    }
    pub(super) fn arm_page_captured(
        callback: impl FnOnce(bool, std::time::Instant, std::time::Instant) + 'static,
    ) -> Guard {
        PAGE_CALLBACK.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(Box::new(callback));
        });
        Guard
    }
    pub(super) fn page_captured(
        captured: bool,
        selection: std::time::Instant,
        deadline: std::time::Instant,
    ) {
        let callback = PAGE_CALLBACK.with(|slot| slot.borrow_mut().take());
        if let Some(callback) = callback {
            callback(captured, selection, deadline);
        }
    }
    pub(super) fn arm_after_delete(callback: impl FnOnce() + 'static) -> Guard {
        AFTER_DELETE.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(Box::new(callback));
        });
        Guard
    }
    pub(super) fn after_delete() {
        let callback = AFTER_DELETE.with(|slot| slot.borrow_mut().take());
        if let Some(callback) = callback {
            callback();
        }
    }
    pub(super) fn arm_during_delete(callback: impl FnOnce(std::time::Instant) + 'static) -> Guard {
        DURING_DELETE.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(Box::new(callback));
        });
        Guard
    }
    pub(super) fn delete_started() {
        DELETE_ACTIVE.with(|active| active.set(true));
        DELETE_STARTS.with(|starts| starts.set(starts.get() + 1));
    }
    pub(super) fn delete_finished() {
        DELETE_ACTIVE.with(|active| active.set(false));
    }
    pub(super) fn delete_starts() -> usize {
        DELETE_STARTS.with(std::cell::Cell::get)
    }
    pub(super) fn during_delete(deadline: std::time::Instant) {
        if DELETE_ACTIVE.with(std::cell::Cell::get) {
            let callback = DURING_DELETE.with(|slot| slot.borrow_mut().take());
            if let Some(callback) = callback {
                callback(deadline);
            }
        }
    }
    pub(super) fn vm_deadline_hit() {
        VM_HITS.with(|hits| hits.set(hits.get() + 1));
    }
    pub(super) fn vm_hits() -> usize {
        VM_HITS.with(std::cell::Cell::get)
    }
    pub(super) fn arm_before_delete(callback: impl FnOnce(std::time::Instant) + 'static) -> Guard {
        BEFORE_DELETE.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(Box::new(callback));
        });
        Guard
    }
    pub(super) fn before_delete(deadline: std::time::Instant) {
        let callback = BEFORE_DELETE.with(|slot| slot.borrow_mut().take());
        if let Some(callback) = callback {
            callback(deadline);
        }
    }
    pub(super) fn capture_limit() {
        LIMIT_HITS.with(|hits| hits.set(hits.get() + 1));
    }
    pub(super) fn limit_hits() -> usize {
        LIMIT_HITS.with(std::cell::Cell::get)
    }
    pub(super) struct Guard;
    pub(super) fn arm(callback: impl FnOnce() + 'static) -> Guard {
        CALLBACK.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(Box::new(callback));
        });
        Guard
    }
    /// A real SQLite lock conflict returns BUSY immediately in these attempt/
    /// retry tests. Do not spend the production busy timeout before exercising
    /// the retry: its absolute VM deadline still runs unchanged. Arming is
    /// scoped to this test thread and the actual DELETE connection only.
    pub(super) fn arm_controlled_busy(callback: impl FnOnce() + 'static) -> Guard {
        CONTROLLED_BUSY.with(|armed| assert!(!armed.get()));
        let guard = arm(callback);
        CONTROLLED_BUSY.with(|armed| armed.set(true));
        guard
    }
    pub(super) fn install_controlled_busy(
        connection: &mut rusqlite::Connection,
    ) -> rusqlite::Result<()> {
        if CONTROLLED_BUSY.with(std::cell::Cell::get) {
            // Production uses its absolute busy handler. Override
            // only this armed fixture, after that call, with SQLite's actual
            // BUSY callback; never synthesize an execute error or change time.
            connection.busy_handler(Some(|_| {
                BUSY_CALLBACK_HITS.with(|hits| hits.set(hits.get() + 1));
                false
            }))?;
        }
        Ok(())
    }
    pub(super) fn busy_callback_hits() -> usize {
        BUSY_CALLBACK_HITS.with(std::cell::Cell::get)
    }
    pub(super) fn busy_hits() -> usize {
        BUSY_HITS.with(std::cell::Cell::get)
    }
    pub(super) fn hit() {
        BUSY_HITS.with(|hits| hits.set(hits.get() + 1));
        let callback = CALLBACK.with(|slot| slot.borrow_mut().take());
        if let Some(callback) = callback {
            callback();
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            ABSOLUTE_RELEASE.with(|slot| {
                slot.borrow_mut().take();
            });
            SELECTION_VM.with(|slot| {
                slot.borrow_mut().take();
            });
            CAPTURED.with(|captured| captured.set(false));
            CONTROLLED_BUSY.with(|armed| armed.set(false));
            DELETE_ACTIVE.with(|active| active.set(false));
            PAGE_CALLBACK.with(|slot| {
                slot.borrow_mut().take();
            });
            AFTER_DELETE.with(|slot| {
                slot.borrow_mut().take();
            });
            DURING_DELETE.with(|slot| {
                slot.borrow_mut().take();
            });
            CALLBACK.with(|slot| {
                slot.borrow_mut().take();
            });
            BEFORE_DELETE.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
}

/// Removes the relay's queue copy of a message Codex recorded through
/// another host, scoped to the exact thread and reference.
pub fn remove_owned(config: &CodexConfig, thread: &str, message_ref: &str) {
    if !is_thread_id(thread) || !is_message_ref(message_ref) {
        return;
    }
    remove(
        &queue_path(config),
        RemovalScope::Reference {
            thread,
            marker: format!("ref {message_ref}]"),
        },
        |owned| owned == message_ref,
    );
}

/// How long a relay queue item can still be a useful handoff: Relaycast's
/// delivery lifetime.
pub const OWNED_LIFETIME_MS: i64 = 24 * 60 * 60 * 1_000;

/// Removes relay-created items older than `OWNED_LIFETIME_MS` at `now_ms`;
/// the person's own queue items are never touched.
pub fn cleanup_expired_owned(config: &CodexConfig, now_ms: i64) {
    cleanup_expired_at(&queue_path(config), now_ms);
}

fn cleanup_expired_at(path: &Path, now_ms: i64) {
    remove(
        path,
        RemovalScope::Expiry {
            before_ms: now_ms - OWNED_LIFETIME_MS,
        },
        |_| true,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::codex::threads::tests::config;

    const THREAD: &str = "01a0bcd4-0b35-7d42-8d7d-6375f7732587";
    const REF: &str = "abcdef123456";

    // CodexQueueCommandTests.testTheTextIsAttachedSoALeadingDashIsNeverAFlag
    // and test_codex_queue_validates_thread_and_uses_message_as_one_argument.
    #[test]
    fn the_text_is_attached_so_a_leading_dash_is_never_a_flag() {
        assert_eq!(
            arguments(THREAD, "--dangerously-bypass-approvals-and-sandbox"),
            [
                "queue",
                "--thread",
                THREAD,
                "--message=--dangerously-bypass-approvals-and-sandbox"
            ]
        );
    }

    // CodexQueueCommandTests.testOnlyUUIDsAreThreadIDs.
    #[test]
    fn only_uuids_are_thread_ids() {
        assert!(is_thread_id(THREAD));
        for value in [
            "",
            "my session name",
            "--remote",
            &format!("{THREAD} "),
            "01a0bcd4",
        ] {
            assert!(!is_thread_id(value), "accepted {value:?}");
        }
    }

    // CodexQueueCommandTests.testReadsCodexsConfirmation.
    #[test]
    fn reads_codexs_confirmation() {
        let output =
            format!("Queued message 01a0bd9b-5bf2-7d03-880c-8e608ff88827 for thread {THREAD}.\n");
        assert_eq!(
            outcome(0, &output, ""),
            Outcome::Queued {
                item: Some("01a0bd9b-5bf2-7d03-880c-8e608ff88827".into())
            }
        );
    }

    // CodexQueueCommandTests.testAnythingElseIsAFailure.
    #[test]
    fn anything_else_is_a_failure() {
        assert_eq!(
            outcome(0, "", ""),
            Outcome::Failed("codex exited with code 0".into())
        );
        assert_eq!(
            outcome(1, "Queued message x", "\nerror: no session found\nmore"),
            Outcome::Failed("error: no session found".into())
        );
        // test_injectable: a successful exit without the confirmation is not queued.
        assert_eq!(outcome(0, "queued", ""), Outcome::Failed("queued".into()));
        assert_eq!(
            outcome(2, "", &"x".repeat(400)),
            Outcome::Failed("x".repeat(300))
        );
    }

    fn queue(home: &Path) -> Connection {
        let db = Connection::open(home.join("queue_1.sqlite")).unwrap();
        db.execute_batch(
            "create table queued_items (id text, thread_id text, payload_json text, created_at_ms integer)",
        )
        .unwrap();
        db
    }

    fn insert(db: &Connection, id: &str, thread: &str, payload: &str, created: i64) {
        db.execute(
            "insert into queued_items values (?1, ?2, ?3, ?4)",
            (id, thread, payload, created),
        )
        .unwrap();
    }

    fn ids(db: &Connection) -> Vec<String> {
        let mut statement = db
            .prepare("select id from queued_items order by id")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    // CodexQueueCleanupTests.testExpiredCleanupOnlyDeletesRelayAttributedItems
    // and test_expired_cleanup_preserves_user_queue_items.
    #[test]
    fn expired_cleanup_only_deletes_relay_attributed_items() {
        let home = tempfile::tempdir().unwrap();
        let db = queue(home.path());
        let relay = "[via Agent Relay — from @alice · ref abcdef123456]";
        let connect = "[Relay Connect — from @alice · ref 111111222222]";
        insert(&db, "old-relay", THREAD, relay, 1);
        insert(&db, "old-connect", THREAD, connect, 1);
        insert(&db, "old-user", THREAD, "my own queued prompt", 1);
        insert(&db, "fresh-relay", THREAD, relay, 2_000_000_000_000);
        cleanup_expired_owned(&config(home.path()), 2_000_000_000_000);
        assert_eq!(ids(&db), ["fresh-relay", "old-user"]);
    }

    // CodexQueueBridge.isWaiting / removeOwned and _codex_queue_waiting /
    // _remove_owned_codex_queue_item.
    #[test]
    fn waiting_and_removal_are_scoped_to_the_thread_and_ref() {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        // No queue database: nothing is queued.
        assert_eq!(is_waiting(&config, THREAD, REF), Some(false));
        let db = queue(home.path());
        let other = "11111111-2222-3333-4444-555555555555";
        insert(
            &db,
            "a",
            THREAD,
            &format!("[via Agent Relay — ref {REF}]\n\nhi"),
            1,
        );
        insert(
            &db,
            "b",
            other,
            &format!("[via Agent Relay — ref {REF}]\n\nhi"),
            1,
        );
        insert(&db, "c", THREAD, &format!("my note about ref {REF}]"), 1);
        assert_eq!(is_waiting(&config, THREAD, REF), Some(true));
        assert_eq!(is_waiting(&config, THREAD, "000000000000"), Some(false));
        remove_owned(&config, THREAD, "ABCDEF123456");
        remove_owned(&config, "not-a-thread", REF);
        assert_eq!(ids(&db), ["a", "b", "c"]);
        remove_owned(&config, THREAD, REF);
        assert_eq!(ids(&db), ["b", "c"]);
        assert_eq!(is_waiting(&config, THREAD, REF), Some(false));
        // A queue that exists but cannot be read is unknown, not empty.
        drop(db);
        std::fs::write(
            home.path().join("queue_1.sqlite"),
            b"not a database at all, not at all",
        )
        .unwrap();
        assert_eq!(is_waiting(&config, THREAD, REF), None);
    }

    #[test]
    fn queue_observation_uses_the_isolated_sqlite_home() {
        let home = tempfile::tempdir().unwrap();
        let sqlite_home = tempfile::tempdir().unwrap();
        let mut config = config(home.path());
        config.sqlite_home = sqlite_home.path().to_path_buf();
        let db = queue(sqlite_home.path());
        insert(
            &db,
            "fleet-item",
            THREAD,
            &format!("[Relay Connect — from host · ref {REF}]\n\nhello"),
            1,
        );

        assert_eq!(is_waiting(&config, THREAD, REF), Some(true));
        assert!(!home.path().join("queue_1.sqlite").exists());
        remove_owned(&config, THREAD, REF);
        assert!(ids(&db).is_empty());
    }

    // Review: a prompt of the person's that quotes a relay header is never
    // the relay's, for waiting, removal or cleanup.
    #[test]
    fn only_an_item_opening_with_the_attribution_is_the_relays() {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        let db = queue(home.path());
        let header = format!("[via Agent Relay — from @alice · ref {REF}]");
        let quoted = format!("Why did I get this?\n{header}\n\nhi");
        insert(
            &db,
            "quoted",
            THREAD,
            &serde_json::json!({"text": quoted}).to_string(),
            1,
        );
        let owned =
            serde_json::json!({"input": [{"type": "text", "text": format!("{header}\n\nhi")}]});
        insert(&db, "relay", THREAD, &owned.to_string(), 1);
        assert_eq!(owned_ref(&owned.to_string()).as_deref(), Some(REF));
        assert_eq!(
            owned_ref(&serde_json::json!({"text": quoted}).to_string()),
            None
        );
        assert_eq!(is_waiting(&config, THREAD, REF), Some(true));
        cleanup_expired_owned(&config, 2_000_000_000_000);
        assert_eq!(ids(&db), ["quoted"]);
        assert_eq!(is_waiting(&config, THREAD, REF), Some(false));
        remove_owned(&config, THREAD, REF);
        assert_eq!(ids(&db), ["quoted"]);
    }

    #[test]
    fn connect_queue_items_are_recognized_and_cancellable() {
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        let db = queue(home.path());
        let connect = format!("[Relay Connect — from host · ref {REF}]\n\nhello");
        insert(
            &db,
            "connect",
            THREAD,
            &serde_json::json!({"text": connect}).to_string(),
            1,
        );
        assert_eq!(is_waiting(&config, THREAD, REF), Some(true));
        remove_owned(&config, THREAD, REF);
        assert!(ids(&db).is_empty());
    }

    // Review: a queue whose metadata cannot be read is unknown, not absent.
    // Windows has no mode bits to lock a folder with.
    #[cfg(unix)]
    #[test]
    fn an_uninspectable_queue_is_unknown() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let config = config(home.path());
        drop(queue(home.path()));
        let locked = std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(home.path(), locked).unwrap();
        let readable = std::fs::metadata(home.path().join("queue_1.sqlite")).is_ok();
        let waiting = is_waiting(&config, THREAD, REF);
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        if !readable {
            assert_eq!(waiting, None);
        }
    }
}

#[cfg(test)]
#[test]
fn expired_queue_cleanup_stops_after_one_contended_write_and_retries_later() {
    use std::sync::Arc;
    let home = Arc::new(tempfile::tempdir().unwrap());
    let path = home.path().join("queue.sqlite");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "create table queued_items(id text, thread_id text, payload_json text, created_at_ms integer)",
        )
        .unwrap();
    let now = OWNED_LIFETIME_MS + 10;
    for index in 0..30 {
        let payload = format!("[via Agent Relay — from @alice · ref abcdef123456]\n\nold {index}");
        assert_eq!(
            owned_ref(&payload).as_deref(),
            Some("abcdef123456"),
            "actual cleanup selection recognizes fixture ownership"
        );
        writer
            .execute(
                "insert into queued_items values(?1,'01a0bcd4-0b35-7d42-8d7d-6375f7732587',?2,0)",
                (index.to_string(), payload),
            )
            .unwrap();
    }
    writer
        .execute(
            "insert into queued_items values('person','01a0bcd4-0b35-7d42-8d7d-6375f7732587','personal input',0)",
            [],
        )
        .unwrap();
    writer.execute("insert into queued_items values('fresh','01a0bcd4-0b35-7d42-8d7d-6375f7732587','[via Agent Relay — from @alice · ref abcdef123456]\n\nfresh',?1)", [now]).unwrap();
    // RESERVED permits the reader but prevents another connection's writes.
    writer.execute_batch("begin immediate").unwrap();
    let before_busy = cleanup_busy_probe::busy_hits();
    let before_callbacks = cleanup_busy_probe::busy_callback_hits();
    let hook = cleanup_busy_probe::arm_controlled_busy(|| {});
    // The separate connection retains its real RESERVED lock throughout this
    // synchronous call. There is no observer timeout starting before a worker
    // has even been scheduled, and SQLite itself must report the contention.
    cleanup_expired_at(&path, now);
    drop(hook);
    let actual_busy = cleanup_busy_probe::busy_hits() - before_busy;
    let actual_callbacks = cleanup_busy_probe::busy_callback_hits() - before_callbacks;
    let retained_while_held: i64 = writer
        .query_row("select count(*) from queued_items", [], |row| row.get(0))
        .unwrap();
    let rolled_back = writer.execute_batch("rollback");
    drop(writer);
    // Release the real owner before the regression assertions.
    assert!(rolled_back.is_ok());
    assert_eq!(actual_callbacks, 1, "actual SQLite lock-conflict callback");
    assert_eq!(
        actual_busy, 1,
        "expiry finishes exactly one real BUSY attempt while the writer remains held"
    );
    assert_eq!(
        retained_while_held, 32,
        "contention never deletes or relabels another producer's rows"
    );
    cleanup_expired_at(&path, now);
    let check = Connection::open(&path).unwrap();
    let mut query = check
        .prepare("select id from queued_items order by id")
        .unwrap();
    let ids: Vec<String> = query
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        ids,
        ["fresh", "person"],
        "later healthy pass removes only expired relay-owned rows"
    );
}

#[cfg(test)]
mod one_shot_cleanup_tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    const THREAD: &str = "01a0bcd4-0b35-7d42-8d7d-6375f7732587";
    const REF: &str = "abcdef123456";
    fn setup(path: &Path) -> Connection {
        let db = Connection::open(path).unwrap();
        db.execute_batch("create table queued_items (id text,thread_id text,payload_json text,created_at_ms integer)").unwrap();
        db
    }
    #[test]
    fn one_shot_queue_cleanup_retries_once_and_keeps_rewritten_rows() {
        for change in ["none", "payload", "thread", "created", "nullable"] {
            let home = Arc::new(tempfile::tempdir().unwrap());
            let config = crate::relay::codex::threads::tests::config(home.path());
            let path = queue_path(&config);
            let db = setup(&path);
            for i in 0..64 {
                let text = format!("[via Agent Relay — from @alice · ref {REF}]\n\ncopy {i}");
                let payload = if i % 2 == 0 {
                    serde_json::json!({"text":text}).to_string()
                } else {
                    text
                };
                assert_eq!(owned_ref(&payload).as_deref(), Some(REF));
                db.execute(
                    "insert into queued_items values (?1,?2,?3,?4)",
                    rusqlite::params![
                        format!("copy-{i}"),
                        THREAD,
                        payload,
                        if change == "nullable" {
                            None
                        } else {
                            Some(1_i64)
                        }
                    ],
                )
                .unwrap();
            }
            db.execute(
                "insert into queued_items values ('foreign',?1,?2,1)",
                (
                    "11111111-2222-3333-4444-555555555555",
                    format!("[via Agent Relay — ref {REF}]\n\nforeign"),
                ),
            )
            .unwrap();
            db.execute("insert into queued_items values ('other',?1,'[via Agent Relay — ref 000000000000]\n\nother',1)",[THREAD]).unwrap();
            db.execute(
                "insert into queued_items values ('person',?1,?2,1)",
                (THREAD, format!("my note about ref {REF}]")),
            )
            .unwrap();
            drop(db);
            let writer = Connection::open(&path).unwrap();
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            let hit = Arc::new(AtomicBool::new(false));
            let seen = hit.clone();
            let acknowledged = Arc::new(AtomicBool::new(false));
            let ack = acknowledged.clone();
            let hook = cleanup_busy_probe::arm_controlled_busy(move || {
                // The real DELETE has already returned SQLITE_BUSY. Rewrite
                // synchronously on the other real connection: a scheduler
                // handoff must not consume the unchanged four-second budget.
                seen.store(true, Ordering::SeqCst);
                let edited = if change == "payload" {
                    writer.execute("update queued_items set payload_json='person replacement' where id='copy-0'",[]).is_ok()
                } else if change == "thread" {
                    writer
                        .execute(
                            "update queued_items set thread_id='another-thread' where id='copy-0'",
                            [],
                        )
                        .is_ok()
                } else if change == "created" {
                    writer
                        .execute(
                            "update queued_items set created_at_ms=NULL where id='copy-0'",
                            [],
                        )
                        .is_ok()
                } else {
                    true
                };
                let committed = writer.execute_batch("COMMIT").is_ok();
                ack.store(edited && committed, Ordering::SeqCst);
            });
            let busy = cleanup_busy_probe::busy_hits();
            let callbacks = cleanup_busy_probe::busy_callback_hits();
            let start = std::time::Instant::now();
            remove_owned(&config, THREAD, REF);
            let elapsed = start.elapsed();
            drop(hook);
            let check = Connection::open(&path).unwrap();
            let remaining: i64 = check
                .query_row(
                    "select count(*) from queued_items where id like 'copy-%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let untouched: i64 = check
                .query_row(
                    "select count(*) from queued_items where id in ('foreign','other','person')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                hit.load(Ordering::SeqCst) && acknowledged.load(Ordering::SeqCst),
                "real first SQL BUSY precedes the synchronous writer rewrite and commit"
            );
            assert_eq!(
                cleanup_busy_probe::busy_hits(),
                busy + 1,
                "one real BUSY precedes retry of the same frozen identities"
            );
            assert_eq!(
                cleanup_busy_probe::busy_callback_hits(),
                callbacks + 1,
                "actual SQLite contention, not a synthetic execute error"
            );
            assert!(
                elapsed < Duration::from_secs(5),
                "one4s budget independent of64copies: {elapsed:?}"
            );
            assert_eq!(
                remaining,
                if matches!(change, "none" | "nullable") {
                    0
                } else {
                    1
                },
                "full captured identity is never adopted across retry: {change}"
            );
            assert_eq!(untouched, 3);
            // Healthy later cleanup owns fresh selection, not cached authority.
            remove_owned(&config, THREAD, REF);
            let still: i64 = check
                .query_row(
                    "select count(*) from queued_items where id like 'copy-%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                still,
                if matches!(change, "payload" | "thread") {
                    1
                } else {
                    0
                }
            );
        }
    }
    #[test]
    fn bounded_capture_removes_one_exact_batch_and_later_passes_finish() {
        // Both real public callers must progress beyond both aggregate caps.
        for expiry in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let config = crate::relay::codex::threads::tests::config(home.path());
            let path = queue_path(&config);
            let mut db = setup(&path);
            let tx = db.transaction().unwrap();
            for i in 0..4097 {
                tx.execute(
                    "insert into queued_items values (?1,?2,?3,1)",
                    (
                        i.to_string(),
                        THREAD,
                        format!("[via Agent Relay — ref {REF}]\n\nowned"),
                    ),
                )
                .unwrap();
            }
            tx.commit().unwrap();
            let pass = || {
                if expiry {
                    cleanup_expired_owned(&config, 2_000_000_000_000);
                } else {
                    remove_owned(&config, THREAD, REF);
                }
            };
            let count = || {
                db.query_row("select count(*) from queued_items", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
            };
            let hits = cleanup_busy_probe::limit_hits();
            pass();
            assert_eq!(
                count(),
                i64::from(expiry),
                "expiry={expiry}: expiry removes one batch; cancellation continues within its original budget"
            );
            assert_eq!(
                cleanup_busy_probe::limit_hits(),
                hits + 1,
                "actual row cap was reached"
            );
            pass();
            assert_eq!(
                count(),
                0,
                "expiry={expiry}: fresh later pass removes remainder"
            );
            assert_eq!(cleanup_busy_probe::limit_hits(), hits + 1);

            let payload = format!("[via Agent Relay — ref {REF}]\n\n{}", "x".repeat(990_000));
            for i in 0..9 {
                db.execute(
                    "insert into queued_items values (?1,?2,?3,1)",
                    (i.to_string(), THREAD, &payload),
                )
                .unwrap();
            }
            let hits = cleanup_busy_probe::limit_hits();
            pass();
            assert_eq!(
                count(),
                i64::from(expiry),
                "expiry={expiry}: byte-limited expiry retains one; cancellation captures a fresh remainder page"
            );
            assert_eq!(
                cleanup_busy_probe::limit_hits(),
                hits + 1,
                "actual aggregate byte cap was reached"
            );
            pass();
            assert_eq!(
                count(),
                0,
                "expiry={expiry}: later byte-limited remainder progresses"
            );
            assert_eq!(cleanup_busy_probe::limit_hits(), hits + 1);
        }
    }

    #[test]
    fn unrepresentable_and_foreign_queue_rows_do_not_block_valid_cleanup() {
        use rusqlite::types::Value;
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let path = queue_path(&config);
        let db = setup(&path);
        let owned = format!("[via Agent Relay — ref {REF}]\n\nowned");
        let oversized = format!("[via Agent Relay — ref {REF}]\n\n{}", "x".repeat(1_000_001));
        // All of these satisfy expiry's coarse attribution substring. The
        // first is too large to copy/parse; the others are unknown or foreign.
        db.execute(
            "insert into queued_items values ('oversized',?1,?2,1)",
            (THREAD, &oversized),
        )
        .unwrap();
        db.execute(
            "insert into queued_items values (?1,?2,?3,1)",
            rusqlite::params![Value::Blob(vec![0x80]), THREAD, &owned],
        )
        .unwrap();
        db.execute(
            "insert into queued_items values ('blob-payload',?1,?2,1)",
            rusqlite::params![THREAD, Value::Blob(owned.as_bytes().to_vec())],
        )
        .unwrap();
        db.execute(
            "insert into queued_items values ('bad-utf8-id',?1,?2,1)",
            (THREAD, &owned),
        )
        .unwrap();
        db.execute(
            "update queued_items set id=CAST(x'80' AS TEXT) where id='bad-utf8-id'",
            [],
        )
        .unwrap();
        db.execute(
            "insert into queued_items values ('foreign',?1,?2,1)",
            (
                THREAD,
                format!("a person's quote, not relay attribution: {owned}"),
            ),
        )
        .unwrap();
        let snapshot = |db: &Connection| {
            db.prepare(
                "select id,thread_id,payload_json,created_at_ms from queued_items order by rowid",
            )
            .unwrap()
            .query_map([], |row| {
                (0..4)
                    .map(|i| row.get::<_, Value>(i))
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
        };
        // Invalid UTF8 cannot be materialized as Value::Text: compare the
        // exact SQLite storage class and bytes for every retained row instead.
        let raw_snapshot = |db: &Connection| {
            db.prepare("select typeof(id),hex(id),typeof(thread_id),hex(thread_id),typeof(payload_json),hex(payload_json),typeof(created_at_ms),hex(created_at_ms) from queued_items order by rowid").unwrap()
                .query_map([], |row| (0..8).map(|i| row.get::<_, String>(i)).collect::<Result<Vec<_>, _>>()).unwrap()
                .collect::<Result<Vec<_>, _>>().unwrap()
        };
        assert!(
            snapshot(&db).is_err(),
            "fixture really contains invalidUTF8, not a representable surrogate"
        );
        let unknown = raw_snapshot(&db);
        db.execute(
            "insert into queued_items values ('valid-json',?1,?2,1)",
            (THREAD, serde_json::json!({"text":owned}).to_string()),
        )
        .unwrap();
        db.execute(
            "insert into queued_items values ('valid-raw',?1,?2,1)",
            (
                THREAD,
                format!("[via Agent Relay — ref {REF}]\n\nraw fallback"),
            ),
        )
        .unwrap();
        cleanup_expired_owned(&config, 2_000_000_000_000);
        assert_eq!(
            raw_snapshot(&db),
            unknown,
            "unknown/oversized/foreign full rows retained; both later valid rows deleted"
        );
        cleanup_expired_owned(&config, 2_000_000_000_000);
        assert_eq!(
            raw_snapshot(&db),
            unknown,
            "later passes never acquire authority over skipped rows"
        );
    }

    #[test]
    fn a_capped_batch_retry_keeps_rewritten_rows_and_does_not_reselect_the_tail() {
        let home = Arc::new(tempfile::tempdir().unwrap());
        let config = crate::relay::codex::threads::tests::config(home.path());
        let path = queue_path(&config);
        let mut db = setup(&path);
        let tx = db.transaction().unwrap();
        for i in 0..4097 {
            tx.execute(
                "insert into queued_items values (?1,?2,?3,1)",
                (
                    format!("{i:04}"),
                    THREAD,
                    format!("[via Agent Relay — ref {REF}]\n\ncopy{i}"),
                ),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        drop(db);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let hit = Arc::new(AtomicBool::new(false));
        let seen = hit.clone();
        let acknowledged = Arc::new(AtomicBool::new(false));
        let ack = acknowledged.clone();
        let hook = cleanup_busy_probe::arm_controlled_busy(move || {
            // This runs only AFTER the actual DELETE returned SQLITE_BUSY.
            // Rewrite/commit on the other real connection synchronously, so
            // OS-thread handoff does not consume the remaining four-second
            // selection/retry budget. The captured TEMP rows stay untouched.
            seen.store(true, Ordering::SeqCst);
            let changed = writer.execute("update queued_items set payload_json='person replacement, quoting ref abcdef123456]' where id='0000'", []).is_ok();
            let committed = writer.execute_batch("COMMIT").is_ok();
            ack.store(changed && committed, Ordering::SeqCst);
        });
        let first_batch = Arc::new(std::sync::Mutex::new(None));
        let first = first_batch.clone();
        let after_path = path.clone();
        let after_hook = cleanup_busy_probe::arm_after_delete(move || {
            let check = Connection::open(&after_path).unwrap();
            let rows = check
                .prepare("select id,payload_json from queued_items order by id")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            *first.lock().unwrap() = Some(rows);
        });
        let caps = cleanup_busy_probe::limit_hits();
        let busy = cleanup_busy_probe::busy_hits();
        let callbacks = cleanup_busy_probe::busy_callback_hits();
        let start = std::time::Instant::now();
        // Deterministic fixture ordering proves4096 was NOT captured. The
        // same production remove primitive still owns the frozen selection.
        remove(
            &path,
            RemovalScope::Reference {
                thread: THREAD,
                marker: format!("ref {REF}]"),
            },
            |r| r == REF,
        );
        let elapsed = start.elapsed();
        drop((after_hook, hook));
        let first_batch = first_batch.lock().unwrap().take().unwrap();
        let check = Connection::open(&path).unwrap();
        let rows = || {
            check
                .prepare("select id,payload_json from queued_items order by id")
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let after = rows();
        assert!(
            hit.load(Ordering::SeqCst) && acknowledged.load(Ordering::SeqCst),
            "real BUSY precedes the synchronous exact-row rewrite and commit"
        );
        assert_eq!(
            cleanup_busy_probe::limit_hits(),
            caps + 1,
            "actual cap before actual SQLcontention"
        );
        assert_eq!(
            cleanup_busy_probe::busy_hits(),
            busy + 1,
            "one real BUSY, then retry same captured batch"
        );
        assert_eq!(
            cleanup_busy_probe::busy_callback_hits(),
            callbacks + 1,
            "actual SQLite lock conflict, not a synthetic error or early return"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "existing4s total budget retained: {elapsed:?}"
        );
        assert_eq!(
            first_batch.len(),
            2,
            "the BUSY retry used only its frozen original batch"
        );
        assert_eq!(
            first_batch[1].0, "4096",
            "uncaptured tail still exists after actual successful retry"
        );
        assert_eq!(
            after.len(),
            1,
            "a later fresh capture within the same cancellation call removes the tail"
        );
        assert_eq!(
            after[0],
            (
                "0000".into(),
                "person replacement, quoting ref abcdef123456]".into()
            )
        );
        assert_eq!(
            first_batch[0], after[0],
            "full replacement retained during retry and every later page"
        );
        remove_owned(&config, THREAD, REF);
        assert_eq!(
            rows(),
            vec![after[0].clone()],
            "fresh later call still never owns the foreign replacement"
        );
    }
    #[test]
    fn n42_an_expired_single_row_delete_never_starts_after_its_hook() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let db = setup(&queue_path(&config));
        let payload = format!("[via Agent Relay — ref {REF}]\n\nowned");
        db.execute(
            "insert into queued_items values ('one',?1,?2,1)",
            (THREAD, &payload),
        )
        .unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let seen = entered.clone();
        let hook = cleanup_busy_probe::arm_before_delete(move |deadline| {
            seen.store(true, Ordering::SeqCst);
            std::thread::sleep(
                deadline.saturating_duration_since(std::time::Instant::now())
                    + Duration::from_millis(10),
            );
        });
        let starts = cleanup_busy_probe::delete_starts();
        let vm_hits = cleanup_busy_probe::vm_hits();
        remove_owned(&config, THREAD, REF);
        drop(hook);
        let retained: (String, String, String, i64) = db
            .query_row(
                "select id,thread_id,payload_json,created_at_ms from queued_items",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert!(
            entered.load(Ordering::SeqCst),
            "actual pre-dispatch hook reached"
        );
        assert_eq!(
            cleanup_busy_probe::delete_starts(),
            starts,
            "one-row DELETE was never dispatched"
        );
        assert_eq!(
            cleanup_busy_probe::vm_hits(),
            vm_hits,
            "idle refusal did not depend on VM progress"
        );
        assert_eq!(retained, ("one".into(), THREAD.into(), payload, 1));
        remove_owned(&config, THREAD, REF);
        assert_eq!(
            db.query_row("select count(*) from queued_items", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0,
            "a fresh healthy call removes the unchanged exact row"
        );
    }
    #[test]
    fn expired_sql_vm_is_interrupted_during_actual_delete_execution() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let mut db = setup(&queue_path(&config));
        let tx = db.transaction().unwrap();
        for i in 0..4096 {
            tx.execute(
                "insert into queued_items values (?1,?2,?3,1)",
                (
                    i.to_string(),
                    THREAD,
                    format!("[via Agent Relay — ref {REF}]\n\nowned"),
                ),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let seen = entered.clone();
        let hook = cleanup_busy_probe::arm_during_delete(move |deadline| {
            seen.store(true, Ordering::SeqCst);
            std::thread::sleep(
                deadline.saturating_duration_since(std::time::Instant::now())
                    + Duration::from_millis(10),
            );
        });
        let hits = cleanup_busy_probe::vm_hits();
        remove_owned(&config, THREAD, REF);
        drop(hook);
        let count: i64 = db
            .query_row("select count(*) from queued_items", [], |r| r.get(0))
            .unwrap();
        assert!(
            entered.load(Ordering::SeqCst),
            "actual SQLite progress callback reached during DELETE"
        );
        assert!(
            cleanup_busy_probe::vm_hits() > hits,
            "in-progress DELETE interrupted by the unchanged SQLite VM deadline"
        );
        assert_eq!(
            count, 4096,
            "interrupted atomic DELETE does not partially commit"
        );
    }
    #[test]
    fn n42_expiry_keeps_a_captured_page_when_the_selection_slice_is_spent_on_quotes() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let mut db = setup(&queue_path(&config));
        let owned = format!("[via Agent Relay — ref {REF}]\n\nowned");
        let quoted = format!("a person's quoted header: {owned}");
        assert_eq!(owned_ref(&owned).as_deref(), Some(REF));
        assert_eq!(owned_ref(&quoted), None);
        let tx = db.transaction().unwrap();
        tx.execute(
            "insert into queued_items values ('early',?1,?2,1)",
            (THREAD, &owned),
        )
        .unwrap();
        for i in 0..4096 {
            tx.execute(
                "insert into queued_items values (?1,?2,?3,1)",
                (format!("quote-{i}"), THREAD, &quoted),
            )
            .unwrap();
        }
        tx.execute(
            "insert into queued_items values ('later',?1,?2,1)",
            (THREAD, &owned),
        )
        .unwrap();
        tx.commit().unwrap();
        let saw_captured = Arc::new(AtomicBool::new(false));
        let seen = saw_captured.clone();
        let hook =
            cleanup_busy_probe::arm_page_captured(move |captured, selection_deadline, deadline| {
                seen.store(captured && selection_deadline < deadline, Ordering::SeqCst);
                // This is AFTER a real bounded raw page containing one actual
                // owned row and4096 rejected quotes, not a synthesized SQL error.
                std::thread::sleep(
                    selection_deadline.saturating_duration_since(std::time::Instant::now())
                        + Duration::from_millis(10),
                );
            });
        let starts = cleanup_busy_probe::delete_starts();
        cleanup_expired_owned(&config, 2_000_000_000_000);
        drop(hook);
        let rows: Vec<(String, String)> = db
            .prepare("select id,payload_json from queued_items order by rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            saw_captured.load(Ordering::SeqCst),
            "actual captured page reached independent selection cutoff"
        );
        assert_eq!(
            cleanup_busy_probe::delete_starts(),
            starts + 1,
            "reserved budget dispatches the captured page"
        );
        assert_eq!(rows.len(), 4097);
        assert!(rows[..4096]
            .iter()
            .enumerate()
            .all(|(i, (id, payload))| id == &format!("quote-{i}") && payload == &quoted));
        assert_eq!(rows[4096], ("later".into(), owned));
        cleanup_expired_owned(&config, 2_000_000_000_000);
        assert_eq!(db.query_row("select count(*) from queued_items",[],|r|r.get::<_,i64>(0)).unwrap(),4096,
            "fresh expiry continuation reaches later owned work without acquiring the rejected quotes");
    }

    #[test]
    fn n42_expiry_continues_past_a_rejected_page_across_calls_and_wraps() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let mut db = setup(&queue_path(&config));
        let owned = format!("[via Agent Relay — ref {REF}]\n\nowned");
        let quoted = format!("a person's quoted header: {owned}");
        let tx = db.transaction().unwrap();
        for i in 0..4097 {
            tx.execute(
                "insert into queued_items values (?1,?2,?3,1)",
                (format!("quote-{i}"), THREAD, &quoted),
            )
            .unwrap();
        }
        tx.execute(
            "insert into queued_items values ('later',?1,?2,1)",
            (THREAD, &owned),
        )
        .unwrap();
        tx.commit().unwrap();
        let saw_empty = Arc::new(AtomicBool::new(false));
        let seen = saw_empty.clone();
        let hook = cleanup_busy_probe::arm_page_captured(move |captured, _, deadline| {
            seen.store(!captured, Ordering::SeqCst);
            // Consume the REAL unchanged invocation budget only after the
            // actual rejected page was examined and its continuation saved.
            std::thread::sleep(
                deadline.saturating_duration_since(std::time::Instant::now())
                    + Duration::from_millis(10),
            );
        });
        let starts = cleanup_busy_probe::delete_starts();
        cleanup_expired_owned(&config, 2_000_000_000_000);
        drop(hook);
        let first_count: i64 = db
            .query_row("select count(*) from queued_items", [], |r| r.get(0))
            .unwrap();
        assert!(saw_empty.load(Ordering::SeqCst));
        assert_eq!(cleanup_busy_probe::delete_starts(), starts);
        assert_eq!(
            first_count, 4098,
            "an expired empty page never dispatches DELETE"
        );
        cleanup_expired_owned(&config, 2_000_000_000_000);
        let retained: Vec<(String, String)> = db
            .prepare("select id,payload_json from queued_items order by rowid")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(retained.len(), 4097);
        assert!(retained
            .iter()
            .enumerate()
            .all(|(i, (id, payload))| id == &format!("quote-{i}") && payload == &quoted));
        // End-of-queue wrapped the hint. An independently replaced low rowid
        // is not permanent invisibility, even though the quote page is stable.
        db.execute(
            "update queued_items set payload_json=?1 where id='quote-0'",
            [&owned],
        )
        .unwrap();
        cleanup_expired_owned(&config, 2_000_000_000_000);
        assert_eq!(
            db.query_row(
                "select count(*) from queued_items where id='quote-0'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            db.query_row("select count(*) from queued_items", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            4096
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn n42_a_replaced_physical_queue_starts_with_its_own_low_rowids() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let path = queue_path(&config);
        let mut db = setup(&path);
        let owned = format!("[via Agent Relay — ref {REF}]\n\nowned");
        let quoted = format!("a person's quoted header: {owned}");
        let tx = db.transaction().unwrap();
        for i in 0..4097 {
            tx.execute(
                "insert into queued_items values (?1,?2,?3,1)",
                (format!("quote-{i}"), THREAD, &quoted),
            )
            .unwrap();
        }
        tx.execute(
            "insert into queued_items values ('old-later',?1,?2,1)",
            (THREAD, &owned),
        )
        .unwrap();
        tx.commit().unwrap();
        let hook = cleanup_busy_probe::arm_page_captured(|captured, _, deadline| {
            assert!(!captured);
            std::thread::sleep(
                deadline.saturating_duration_since(std::time::Instant::now())
                    + Duration::from_millis(10),
            );
        });
        cleanup_expired_owned(&config, 2_000_000_000_000);
        drop(hook);
        let original_key = expiry_queue_key(&path).unwrap();
        let next = expiry_cursor(&original_key);
        let same_file_key = expiry_queue_key(&path).unwrap();
        let stable_progress =
            same_file_key == original_key && expiry_cursor(&same_file_key) == next;
        drop(db);
        let retained = home.path().join("previous.sqlite");
        std::fs::rename(&path, &retained).unwrap();
        let replacement = setup(&path);
        replacement
            .execute(
                "insert into queued_items values ('new-low',?1,?2,1)",
                (THREAD, &owned),
            )
            .unwrap();
        let replacement_key = expiry_queue_key(&path).unwrap();
        let physically_different = original_key != replacement_key;
        let replacement_start = expiry_cursor(&replacement_key);
        cleanup_expired_owned(&config, 2_000_000_000_000);
        assert!(
            next > 1 && stable_progress && physically_different && replacement_start == i64::MIN,
            "real stable-file continuation and independently replaced physical file"
        );
        assert_eq!(
            replacement
                .query_row("select count(*) from queued_items", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        let old = Connection::open(&retained).unwrap();
        assert_eq!(
            old.query_row("select count(*) from queued_items", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            4098,
            "new queue scan neither deletes nor overwrites the retained old physical queue"
        );
    }

    #[test]
    fn n44_windows_expiry_identity_retains_full_values_and_rejects_unknown_sentinels() {
        assert_eq!(checked_expiry_windows_identity(7, [0; 16]), None);
        assert_eq!(checked_expiry_windows_identity(7, [u8::MAX; 16]), None);
        let mut first = [0; 16];
        first[0] = 3;
        let mut high = first;
        high[15] = 1;
        assert_eq!(
            checked_expiry_windows_identity(1 << 40, first),
            Some((1 << 40, first))
        );
        assert_ne!(
            checked_expiry_windows_identity(7, first),
            checked_expiry_windows_identity(7, high)
        );
        assert_ne!(
            checked_expiry_windows_identity(7, first),
            checked_expiry_windows_identity(8, first)
        );
        let home = tempfile::tempdir().unwrap();
        assert!(expiry_queue_key(&home.path().join("missing.sqlite")).is_none());
        assert!(expiry_queue_key(home.path()).is_none());
    }

    #[test]
    fn n42_cancellation_has_only_one_busy_retry_across_fresh_pages() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let path = queue_path(&config);
        let mut db = setup(&path);
        let tx = db.transaction().unwrap();
        for i in 0..4097 {
            tx.execute(
                "insert into queued_items values (?1,?2,?3,1)",
                (
                    format!("{i:04}"),
                    THREAD,
                    format!("[via Agent Relay — ref {REF}]\n\nowned"),
                ),
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let first_committed = Arc::new(AtomicBool::new(false));
        let first = first_committed.clone();
        let busy_hook = cleanup_busy_probe::arm_controlled_busy(move || {
            first.store(writer.execute_batch("COMMIT").is_ok(), Ordering::SeqCst);
        });
        let second_writer = Arc::new(std::sync::Mutex::new(None));
        let second = second_writer.clone();
        let next_path = path.clone();
        let after_hook = cleanup_busy_probe::arm_after_delete(move || {
            let writer = Connection::open(&next_path).unwrap();
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            *second.lock().unwrap() = Some(writer);
        });
        let busy = cleanup_busy_probe::busy_hits();
        let callbacks = cleanup_busy_probe::busy_callback_hits();
        let starts = cleanup_busy_probe::delete_starts();
        remove_owned(&config, THREAD, REF);
        drop((after_hook, busy_hook));
        let second_held = second_writer.lock().unwrap().take();
        let second_committed = second_held
            .map(|writer| writer.execute_batch("COMMIT").is_ok())
            .unwrap_or(false);
        let remaining: Vec<String> = db
            .prepare("select id from queued_items order by id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(first_committed.load(Ordering::SeqCst) && second_committed);
        assert_eq!(
            cleanup_busy_probe::busy_hits(),
            busy + 2,
            "first batch BUSY+retry; later fresh batch BUSY with no retry left"
        );
        assert_eq!(
            cleanup_busy_probe::busy_callback_hits(),
            callbacks + 2,
            "two actual SQLite lock conflicts"
        );
        assert_eq!(cleanup_busy_probe::delete_starts(), starts + 3);
        assert_eq!(remaining, vec!["4096".to_owned()]);
        remove_owned(&config, THREAD, REF);
        assert_eq!(
            db.query_row("select count(*) from queued_items", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    #[test]
    fn n48_absolute_sqlite_busy_deadline_keeps_predeadline_commit_and_refuses_late_lock() {
        for clears in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("absolute.sqlite");
            let mut reader = setup(&path);
            let transaction = reader.transaction().unwrap();
            for i in 0..4096 {
                transaction
                    .execute(
                        "insert into queued_items values (?1,?2,?3,1)",
                        (i.to_string(), THREAD, "owned fixture bytes"),
                    )
                    .unwrap();
            }
            transaction.commit().unwrap();
            // A real SHARED reader permits DELETE execution, then blocks its commit.
            reader
                .execute_batch("BEGIN; SELECT count(*) FROM queued_items;")
                .unwrap();
            let (release, released) = std::sync::mpsc::channel();
            struct ReaderOwner {
                release: std::sync::mpsc::Sender<()>,
                task: Option<std::thread::JoinHandle<rusqlite::Result<()>>>,
            }
            impl Drop for ReaderOwner {
                fn drop(&mut self) {
                    let _ = self.release.send(());
                    if let Some(task) = self.task.take() {
                        let _ = task.join();
                    }
                }
            }
            let mut owner = ReaderOwner {
                release: release.clone(),
                task: Some(std::thread::spawn(move || {
                    let _ = released.recv_timeout(Duration::from_secs(5));
                    reader.execute_batch("ROLLBACK")
                })),
            };
            // The healthy owner releases only after SQLite itself observes
            // actual commit contention; scheduler delay cannot remove the witness.
            let _busy_release =
                cleanup_busy_probe::arm_absolute_release(clears.then(|| release.clone()));
            let _clock = CleanupClock::enter();
            let mut connection = Connection::open(&path).unwrap();
            let started = std::time::Instant::now();
            let deadline = started + Duration::from_millis(650);
            connection.busy_handler(Some(cleanup_busy_wait)).unwrap();
            assert!(cleanup_budget(deadline));
            let executed = Arc::new(AtomicBool::new(false));
            let witness = executed.clone();
            connection
                .progress_handler(
                    1000,
                    Some(move || {
                        if !witness.swap(true, Ordering::SeqCst) {
                            // Spend most of the remaining budget INSIDE actual DELETE,
                            // before SQLite reaches the reader-blocked commit.
                            std::thread::sleep(
                                (deadline - Duration::from_millis(220))
                                    .saturating_duration_since(std::time::Instant::now()),
                            );
                        }
                        false
                    }),
                )
                .unwrap();
            let busy_before = cleanup_busy_probe::absolute_busy_hits();
            // A bare DELETE may use SQLite's truncate optimization, which
            // performs no row-by-row VM work. Production cleanup has a WHERE
            // predicate; require real row execution here before commit waits.
            let result = connection.execute("DELETE FROM queued_items WHERE id IS NOT NULL", []);
            let elapsed = started.elapsed();
            let callbacks = cleanup_busy_probe::absolute_busy_hits() - busy_before;
            let _ = release.send(());
            let released = owner.task.take().unwrap().join().unwrap();
            // Remove the callback before the verification query and assert only
            // after the actual lock owner has joined.
            connection
                .progress_handler(0, None::<fn() -> bool>)
                .unwrap();
            let left: i64 = connection
                .query_row("SELECT count(*) FROM queued_items", [], |r| r.get(0))
                .unwrap();
            assert!(
                released.is_ok() && executed.load(Ordering::SeqCst) && callbacks > 0,
                "actual DELETE VM and SQLite commit contention were observed: clears={clears} executed={} callbacks={callbacks} released={released:?} result={result:?}", executed.load(Ordering::SeqCst)
            );
            assert!(
                elapsed < Duration::from_millis(850),
                "absolute budget cannot restart after VM processing: {elapsed:?}"
            );
            if clears {
                assert_eq!(result.unwrap(), 4096);
                assert_eq!(left, 0);
            } else {
                assert!(
                    matches!(result,Err(rusqlite::Error::SqliteFailure(e,_)) if e.code==rusqlite::ErrorCode::DatabaseBusy)
                );
                assert_eq!(left, 4096);
            }
        }
    }

    #[test]
    fn n48_streamed_expiry_select_keeps_prefix_when_actual_vm_crosses_cutoff() {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::codex::threads::tests::config(home.path());
        let mut db = setup(&queue_path(&config));
        let owned = format!("[via Agent Relay — ref {REF}]\n\nowned");
        let quoted = format!("personal quote of {owned}");
        let transaction = db.transaction().unwrap();
        transaction
            .execute(
                "insert into queued_items values ('early',?1,?2,1)",
                (THREAD, &owned),
            )
            .unwrap();
        for i in 0..4096 {
            transaction
                .execute(
                    "insert into queued_items values (?1,?2,?3,1)",
                    (format!("quote-{i}"), THREAD, &quoted),
                )
                .unwrap();
        }
        transaction
            .execute(
                "insert into queued_items values ('later',?1,?2,1)",
                (THREAD, &owned),
            )
            .unwrap();
        transaction.commit().unwrap();
        // The production query streams rowid order, without sorting payloads
        // in a derived page before exposing its first row.
        let plan: Vec<String> = db
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                cleanup_selection_sql(4097)
            ))
            .unwrap()
            .query_map(
                rusqlite::params![
                    i64::MIN,
                    None::<String>,
                    None::<String>,
                    2_000_000_000_000i64
                ],
                |r| r.get(3),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let witness = entered.clone();
        let hook = cleanup_busy_probe::arm_selection_vm(move |cutoff| {
            witness.store(true, Ordering::SeqCst);
            std::thread::sleep(
                cutoff.saturating_duration_since(std::time::Instant::now())
                    + Duration::from_millis(10),
            );
        });
        let interrupted = cleanup_busy_probe::vm_hits();
        cleanup_expired_owned(&config, 2_000_000_000_000);
        drop(hook);
        let first: Vec<String> = db
            .prepare("SELECT id FROM queued_items ORDER BY rowid")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            entered.load(Ordering::SeqCst) && cleanup_busy_probe::vm_hits() > interrupted,
            "actual SELECT VM crossed its cutoff after capturing the prefix"
        );
        assert!(
            !plan.iter().any(|detail| detail.contains("TEMP B-TREE")),
            "streaming rowid plan: {plan:?}"
        );
        assert_eq!(first.len(), 4097);
        assert!(!first.iter().any(|id| id == "early"));
        assert!(first.iter().any(|id| id == "later"));
        cleanup_expired_owned(&config, 2_000_000_000_000);
        let left: i64 = db
            .query_row("SELECT count(*) FROM queued_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            left, 4096,
            "fresh pass progresses past every quoted row and removes later owned work"
        );
    }
}
