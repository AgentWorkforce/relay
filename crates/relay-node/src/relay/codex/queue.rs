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

/// One absolute budget for selection, capture and DELETE/retry. The SQLite
/// VM checks this clock during execution; no idle one-shot interrupt can be
/// lost before a later statement starts. The caller retains all local work.
fn cleanup_budget(connection: &Connection, deadline: std::time::Instant) -> bool {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    !remaining.is_zero()
        && connection
            .busy_timeout(remaining.min(Duration::from_secs(2)))
            .is_ok()
}
/// Deletes only unchanged full rows whose captured attribution `keep` accepts.
/// Aggregate capture limits end this batch, not all cleanup: later calls can
/// remove the remaining rows. Unrepresentable rows stay untouched and do not
/// abort other representable rows. Scanning retains the absolute VM deadline;
/// no fixed raw-prefix cutoff can strand work behind an unchanged foreign row.
/// Expiry gets one attempt; one-shot cleanup may retry BUSY once within4s.
fn remove(
    path: &Path,
    sql: &str,
    params: impl rusqlite::Params,
    keep: impl Fn(&str) -> bool,
    retry_busy: bool,
) {
    const MAX_ROWS: usize = 4096;
    const MAX_CAPTURE: usize = 8 * 1024 * 1024;
    const MAX_FIELD: usize = 1_000_000;
    let deadline = std::time::Instant::now() + Duration::from_secs(if retry_busy { 4 } else { 2 });
    let Ok(mut connection) = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return;
    };
    if !cleanup_budget(&connection, deadline) {
        return;
    }
    if connection
        .progress_handler(
            1000,
            Some(move || {
                let expired = std::time::Instant::now() >= deadline;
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
    if !cleanup_budget(&connection, deadline) {
        return;
    }
    let Ok(mut statement) = connection.prepare(sql) else {
        return;
    };
    if !cleanup_budget(&connection, deadline) {
        return;
    }
    let Ok(mut rows) = statement.query(params) else {
        return;
    };
    let mut captured = Vec::<Vec<rusqlite::types::Value>>::new();
    let mut captured_bytes = 0usize;
    'capture: loop {
        if !cleanup_budget(&connection, deadline) {
            return;
        }
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(_) => return,
        };
        if std::time::Instant::now() >= deadline {
            return;
        }
        let mut bytes = 0usize;
        for index in 0..4 {
            let Ok(value) = row.get_ref(index) else {
                continue 'capture;
            };
            let count = match value {
                rusqlite::types::ValueRef::Text(v) | rusqlite::types::ValueRef::Blob(v) => v.len(),
                _ => 8,
            };
            if count > MAX_FIELD {
                // Do not copy/parse an oversized value or delete this row.
                // It must not prevent later representable rows from progressing.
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
        let selected = owned_ref(payload).is_some_and(|owned| keep(&owned));
        if std::time::Instant::now() >= deadline {
            return;
        }
        if selected {
            if captured.len() >= MAX_ROWS || captured_bytes.saturating_add(bytes) > MAX_CAPTURE {
                #[cfg(test)]
                cleanup_busy_probe::capture_limit();
                // Each individual field is at most MAX_FIELD, so the first
                // representable row fits MAX_CAPTURE. This nonempty captured
                // prefix can be deleted without reselecting across a retry.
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
        }
    }
    drop(rows);
    drop(statement);
    if captured.is_empty() || !cleanup_budget(&connection, deadline) {
        return;
    }
    // No persistent schema or queue mutation while constructing the selection.
    // Untyped columns preserve NULL/storage classes for exact IS comparison.
    // The connection-private BINARY index keeps exact candidate lookup from
    // rescanning all 4096 captured rows per DELETE candidate. Its bounded
    // overhead is additional to MAX_CAPTURE, not part of that data-byte cap.
    if connection
        .execute_batch("CREATE TEMP TABLE relay_cleanup_selection (id, thread, payload, created);
            CREATE INDEX temp.relay_cleanup_selection_id ON relay_cleanup_selection(id COLLATE BINARY)")
        .is_err()
    {
        return;
    }
    if !cleanup_budget(&connection, deadline) {
        return;
    }
    let Ok(mut insert) =
        connection.prepare("INSERT INTO temp.relay_cleanup_selection VALUES (?1,?2,?3,?4)")
    else {
        return;
    };
    for values in &captured {
        if !cleanup_budget(&connection, deadline)
            || insert
                .execute(rusqlite::params_from_iter(values.iter()))
                .is_err()
        {
            return;
        }
    }
    drop(insert);
    let delete="DELETE FROM queued_items AS q WHERE q.id IN (SELECT id FROM temp.relay_cleanup_selection) AND EXISTS (
        SELECT 1 FROM temp.relay_cleanup_selection AS s WHERE
        typeof(q.id)=typeof(s.id) AND q.id COLLATE BINARY IS s.id COLLATE BINARY AND
        typeof(q.thread_id)=typeof(s.thread) AND q.thread_id COLLATE BINARY IS s.thread COLLATE BINARY AND
        typeof(q.payload_json)=typeof(s.payload) AND q.payload_json COLLATE BINARY IS s.payload COLLATE BINARY AND
        typeof(q.created_at_ms)=typeof(s.created) AND q.created_at_ms COLLATE BINARY IS s.created COLLATE BINARY)";
    for attempt in 0..if retry_busy { 2 } else { 1 } {
        if !cleanup_budget(&connection, deadline) {
            return;
        }
        #[cfg(test)]
        cleanup_busy_probe::before_delete(deadline);
        #[cfg(test)]
        if cleanup_busy_probe::install_controlled_busy(&mut connection).is_err() {
            return;
        }
        match connection.execute(delete, []) {
            Ok(_) => return,
            Err(rusqlite::Error::SqliteFailure(error, _))
                if matches!(
                    error.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                #[cfg(test)]
                cleanup_busy_probe::hit();
                if !retry_busy || attempt != 0 {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod cleanup_busy_probe {
    use std::cell::RefCell;
    thread_local! {
        static CALLBACK:RefCell<Option<Box<dyn FnOnce()>>>=RefCell::new(None);
        static LIMIT_HITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static VM_HITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static BUSY_HITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static CONTROLLED_BUSY:std::cell::Cell<bool>=const {std::cell::Cell::new(false)};
        static BUSY_CALLBACK_HITS:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};
        static BEFORE_DELETE:RefCell<Option<Box<dyn FnOnce(std::time::Instant)>>>=RefCell::new(None);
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
            // cleanup_budget installs busy_timeout on each attempt. Override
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
            CONTROLLED_BUSY.with(|armed| armed.set(false));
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
        "select id, thread_id, payload_json, created_at_ms from queued_items where thread_id = ?1 collate nocase and instr(payload_json, ?2) > 0",
        (thread, format!("ref {message_ref}]")),
        |owned| owned == message_ref,
        true,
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
        "select id, thread_id, payload_json, created_at_ms from queued_items where created_at_ms < ?1 and (instr(payload_json, '[via Agent Relay ') > 0 or instr(payload_json, '[Relay Connect ') > 0)",
        [now_ms - OWNED_LIFETIME_MS],
        |_| true,
        false,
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
        mpsc, Arc,
    };
    const THREAD: &str = "01a0bcd4-0b35-7d42-8d7d-6375f7732587";
    const REF: &str = "abcdef123456";
    struct Controller {
        release: Option<mpsc::Sender<()>>,
        join: Option<std::thread::JoinHandle<bool>>,
    }
    impl Controller {
        fn finish(&mut self) -> std::thread::Result<bool> {
            if let Some(tx) = self.release.take() {
                let _ = tx.send(());
            }
            self.join.take().unwrap().join()
        }
    }
    impl Drop for Controller {
        fn drop(&mut self) {
            if let Some(tx) = self.release.take() {
                let _ = tx.send(());
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }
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
            let (release_tx, release_rx) = mpsc::channel();
            let signal = release_tx.clone();
            let (ack_tx, ack_rx) = mpsc::channel();
            let retained = home.clone();
            let mut controller = Controller {
                release: Some(release_tx),
                join: Some(std::thread::spawn(move || {
                    let _retained = retained;
                    let released = release_rx.recv_timeout(Duration::from_secs(6)).is_ok();
                    let edited = if change == "payload" {
                        writer.execute("update queued_items set payload_json='person replacement' where id='copy-0'",[]).is_ok()
                    } else if change == "thread" {
                        writer.execute("update queued_items set thread_id='another-thread' where id='copy-0'",[]).is_ok()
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
                    let _ = ack_tx.send(committed);
                    released && edited && committed
                })),
            };
            let hit = Arc::new(AtomicBool::new(false));
            let seen = hit.clone();
            let acknowledged = Arc::new(AtomicBool::new(false));
            let ack = acknowledged.clone();
            let hook = cleanup_busy_probe::arm(move || {
                seen.store(true, Ordering::SeqCst);
                let _ = signal.send(());
                ack.store(
                    matches!(ack_rx.recv_timeout(Duration::from_secs(2)), Ok(true)),
                    Ordering::SeqCst,
                );
            });
            let start = std::time::Instant::now();
            remove_owned(&config, THREAD, REF);
            let elapsed = start.elapsed();
            drop(hook);
            let joined = controller.finish();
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
                matches!(joined, Ok(true))
                    && hit.load(Ordering::SeqCst)
                    && acknowledged.load(Ordering::SeqCst),
                "real first SQL BUSY precedes explicit writer release"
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
                1,
                "expiry={expiry}: actual4096row batch progresses"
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
                1,
                "expiry={expiry}: eight sub1m fields fit, ninth exceeds8MiB aggregate"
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
        let caps = cleanup_busy_probe::limit_hits();
        let busy = cleanup_busy_probe::busy_hits();
        let callbacks = cleanup_busy_probe::busy_callback_hits();
        let start = std::time::Instant::now();
        // Deterministic fixture ordering proves4096 was NOT captured. The
        // same production remove primitive still owns the frozen selection.
        remove(&path, "select id,thread_id,payload_json,created_at_ms from queued_items where thread_id=?1 and instr(payload_json,?2)>0 order by id collate binary",
            (THREAD, format!("ref {REF}]")), |r| r==REF, true);
        let elapsed = start.elapsed();
        drop(hook);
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
        assert_eq!(after.len(), 2);
        assert_eq!(
            after[0],
            (
                "0000".into(),
                "person replacement, quoting ref abcdef123456]".into()
            )
        );
        assert_eq!(after[1].0, "4096", "uncaptured tail not adopted by retry");
        remove_owned(&config, THREAD, REF);
        assert_eq!(
            rows(),
            vec![after[0].clone()],
            "fresh later call removes owned tail, never foreign replacement"
        );
    }
    #[test]
    fn expired_sql_vm_is_interrupted_even_when_deadline_passes_before_execute() {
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
        let hook = cleanup_busy_probe::arm_before_delete(move |deadline| {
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
            "actual final check→execute gap reached"
        );
        assert!(
            cleanup_busy_probe::vm_hits() > hits,
            "deadline tested in actual SQLite processing after the idle gap"
        );
        assert_eq!(
            count, 4096,
            "interrupted atomic DELETE does not partially commit"
        );
    }
}
