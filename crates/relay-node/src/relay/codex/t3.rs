//! T3 owns its Codex server's stdio. Its live backend's catalog binds the
//! native Codex ID to the T3 thread that can reopen it and handle approvals.

use super::app_server::TurnError;
use super::router::T3Handoff;
use super::runner::{RunOutcome, SystemRunner};
use super::{processes, CodexConfig, CodexProcessSession};
use crate::relay::process::{
    codex_runtime_proofs, file_birth_ns, CodexRuntimeProof, ProcessTable, StartClock,
};
use crate::relay::store::is_uuid;
use crate::relay::t3_code::{self, Backend};
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Thread {
    host: Host,
    id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Host {
    backend: Backend,
    base: PathBuf,
}

pub(super) fn verified_thread(
    config: &CodexConfig,
    table: &dyn ProcessTable,
    uid: u32,
    thread: &str,
) -> Option<Thread> {
    if table.start_clock() != StartClock::Windows
        || super::threads::read_one(config, thread).is_none()
    {
        return None;
    }
    let thread = thread.to_ascii_lowercase();
    let ids = BTreeSet::from([thread.clone()]);
    let held = processes::process_sessions(table, uid, &ids);
    threads(config, table, uid, &ids, &held).remove(&thread)
}

pub(super) fn threads(
    config: &CodexConfig,
    table: &dyn ProcessTable,
    uid: u32,
    ids: &BTreeSet<String>,
    held: &[CodexProcessSession],
) -> BTreeMap<String, Thread> {
    if table.start_clock() != StartClock::Windows || ids.is_empty() {
        return BTreeMap::new();
    }
    let scan = table;
    let table = table.uncached().unwrap_or(table);
    let backends = discover_backends(scan, table, uid);
    let mut proofs = None;
    let mut found = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut ambiguous = BTreeSet::new();
    let check = BindingCheck {
        config,
        table,
        uid,
        held,
    };
    for (backend, servers) in backends.into_values() {
        let Some((host, bindings)) = backend_bindings(config, table, ids, backend, &servers) else {
            continue;
        };
        for (native, id, active) in bindings {
            if !seen.insert(native.clone()) {
                ambiguous.insert(native.clone());
            }
            if !check.is_proven(&host, &servers, &native, active, &mut proofs) {
                continue;
            }
            found.insert(
                native,
                Thread {
                    host: host.clone(),
                    id,
                },
            );
        }
    }
    found.retain(|id, _| !ambiguous.contains(id));
    found
}

fn discover_backends(
    scan: &dyn ProcessTable,
    table: &dyn ProcessTable,
    uid: u32,
) -> BTreeMap<i32, (Backend, BTreeSet<i32>)> {
    let mut backends = BTreeMap::<i32, (Backend, BTreeSet<i32>)>::new();
    for pid in scan.all_pids() {
        let Some(process) = scan.process(pid).filter(|p| p.uid == uid) else {
            continue;
        };
        if !scan
            .executable(pid)
            .is_some_and(|exe| table.is_trusted_codex(&exe))
            || !processes::is_stdio_app_server(&scan.arguments(pid))
        {
            continue;
        }
        match t3_code::windows_backend_for_agent(table, uid, pid, &|_| false) {
            Ok(backend) if table.process(pid) == Some(process) && !table.zombie(pid) => {
                backends
                    .entry(backend.process.pid)
                    .or_insert_with(|| (backend, BTreeSet::new()))
                    .1
                    .insert(pid);
            }
            Ok(_) => t3_code::rejected("codex", pid, "agent incarnation changed or exited"),
            Err(reason) => t3_code::rejected("codex", pid, reason),
        }
    }
    backends
}

fn backend_bindings(
    config: &CodexConfig,
    table: &dyn ProcessTable,
    ids: &BTreeSet<String>,
    backend: Backend,
    servers: &BTreeSet<i32>,
) -> Option<(Host, Vec<(String, String, bool)>)> {
    // Provider instances can each have their own Codex homes. There
    // must be one unambiguous local profile for this backend.
    if servers.len() != 1
        || !servers
            .iter()
            .all(|pid| profile_matches(config, table, *pid))
    {
        t3_code::rejected(
            "codex",
            backend.process.pid,
            "ambiguous app-server or profile mismatch",
        );
        return None;
    }
    let Some(database) = database(table, &backend) else {
        t3_code::rejected("codex", backend.process.pid, "no unique live catalog file");
        return None;
    };
    let base = database.parent().and_then(Path::parent)?;
    let Some(bindings) = bindings(&database, ids) else {
        t3_code::rejected(
            "codex",
            backend.process.pid,
            "catalog unavailable or unsupported schema",
        );
        return None;
    };
    let host = Host {
        backend,
        base: base.to_owned(),
    };
    if !host.current_runtime(table) {
        t3_code::rejected(
            "codex",
            host.backend.process.pid,
            "backend runtime or listener proof mismatch",
        );
        return None;
    }
    Some((host, bindings))
}

struct BindingCheck<'a> {
    config: &'a CodexConfig,
    table: &'a dyn ProcessTable,
    uid: u32,
    held: &'a [CodexProcessSession],
}

impl BindingCheck<'_> {
    fn is_proven(
        &self,
        host: &Host,
        servers: &BTreeSet<i32>,
        native: &str,
        active: bool,
        proofs: &mut Option<Vec<CodexRuntimeProof>>,
    ) -> bool {
        // A tool spawned by Codex may appear as a caller-authorizing
        // process for this thread. Only the app-server holds its lock.
        let mut writers = self
            .held
            .iter()
            .filter(|holder| holder.thread == native && !holder.authorizes_callers);
        let first = writers.next();
        if first.is_some_and(|holder| !servers.contains(&holder.pid))
            || writers.any(|holder| !servers.contains(&holder.pid))
        {
            t3_code::rejected(
                "codex",
                host.backend.process.pid,
                "thread writer belongs to another process",
            );
            return false;
        }
        if (active || first.is_some())
            && !proofs
                .get_or_insert_with(|| {
                    codex_runtime_proofs(self.table, self.uid, &self.config.home)
                })
                .iter()
                .any(|proof| {
                    proof.thread() == native
                        && servers.contains(&proof.process_id())
                        && proof.current(self.table, self.uid, &self.config.home)
                })
        {
            t3_code::rejected(
                "codex",
                host.backend.process.pid,
                "active thread lacks current app-server proof",
            );
            return false;
        }
        true
    }
}

/// A profile override applies to the process that T3 launched. Neither a
/// different Codex home nor a different SQLite home can serve this catalog.
fn profile_matches(config: &CodexConfig, table: &dyn ProcessTable, pid: i32) -> bool {
    if !table.environment_readable(pid) {
        return false;
    }
    let effective = |key| {
        table
            .environment_var(pid, key)
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
    };
    let Some(home) = effective("CODEX_HOME").or_else(|| {
        effective("USERPROFILE")
            .or_else(crate::platform::home_dir)
            .map(|home| home.join(".codex"))
    }) else {
        return false;
    };
    let sqlite_home = effective("CODEX_SQLITE_HOME").unwrap_or_else(|| home.clone());
    same_path(&home, &config.home) && same_path(&sqlite_home, &config.sqlite_home)
}

fn same_path(actual: &Path, expected: &Path) -> bool {
    let canonical = |path: &Path| {
        path.canonicalize()
            .ok()
            .map(|path| t3_code::windows_path(&path))
    };
    canonical(actual).is_some_and(|path| Some(path) == canonical(expected))
}

fn database(table: &dyn ProcessTable, backend: &Backend) -> Option<PathBuf> {
    let files = table.opened_files(backend.process.pid);
    let mut databases = files.into_iter().filter(|file| {
        let path = &file.path;
        path.is_absolute()
            && file
                .birth_ns
                .is_some_and(|birth| file_birth_ns(path) == Some(birth))
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("statev2.sqlite"))
            && path
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("userdata"))
    });
    let database = databases.next()?;
    if databases.any(|other| !same_path(&other.path, &database.path)) {
        return None;
    }
    (table.process(backend.process.pid) == Some(backend.process)).then_some(database.path)
}

/// The active provider row is the one T3 will resume, including after its
/// idle unload closes the writer lock. Older or unknown schemas fail closed.
fn read_catalog(path: &Path) -> Option<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    db.busy_timeout(Duration::from_millis(50)).ok()?;
    db.pragma_update(None, "trusted_schema", false).ok()?;
    Some(db)
}

fn bindings(path: &Path, ids: &BTreeSet<String>) -> Option<Vec<(String, String, bool)>> {
    let db = read_catalog(path)?;
    let mut query = db
        .prepare(
            "SELECT lower(json_extract(p.payload_json, '$.nativeThreadRef.nativeId')), t.thread_id, p.status = 'active'
         FROM orchestration_v2_projection_threads t
         JOIN orchestration_v2_projection_provider_threads p
           ON p.provider_thread_id = t.active_provider_thread_id AND p.thread_id = t.thread_id
         WHERE p.driver = 'codex' AND p.status IN ('active', 'idle', 'not_loaded')
           AND json_extract(p.payload_json, '$.nativeThreadRef.driver') = 'codex'
           AND json_extract(p.payload_json, '$.nativeThreadRef.strength') = 'strong'
           AND t.archived_at IS NULL AND t.deleted_at IS NULL
           AND lower(json_extract(p.payload_json, '$.nativeThreadRef.nativeId'))
               IN (SELECT value FROM json_each(?1))",
        )
        .ok()?;
    let rows = query
        .query_map([serde_json::to_string(ids).ok()?], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })
        .ok()?;
    Some(
        rows.collect::<Result<Vec<_>, _>>()
            .ok()?
            .into_iter()
            .filter(|(native, app, _)| is_uuid(native) && valid_app_id(app))
            .collect(),
    )
}

fn valid_app_id(id: &str) -> bool {
    if id.len() > 256 || !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric) {
        return false;
    }
    // T3 includes URI-escaped client IDs in its opaque message IDs, such
    // as `message:mcp:client%3A...:thread-send:...`. Keep them encoded:
    // observation compares the exact ID with bound SQLite parameters.
    let mut bytes = id.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            if !bytes.next().is_some_and(|byte| byte.is_ascii_hexdigit())
                || !bytes.next().is_some_and(|byte| byte.is_ascii_hexdigit())
            {
                return false;
            }
        } else if !byte.is_ascii_alphanumeric() && !b"-_:.".contains(&byte) {
            return false;
        }
    }
    true
}

#[derive(serde::Deserialize)]
struct Runtime {
    version: u8,
    pid: i32,
    port: u16,
    origin: String,
}

impl Thread {
    /// Only invoke the packaged CLI against its own live loopback backend.
    /// It manages its own local authentication and dispatches in queue mode.
    pub(super) fn send(
        &self,
        table: &dyn ProcessTable,
        text: &str,
        admit: &mut dyn FnMut() -> bool,
    ) -> Result<Option<T3Handoff>, TurnError> {
        if !self.host.current_runtime(table) {
            return Err(TurnError::Refused(
                "The T3 Code backend changed before delivery".into(),
            ));
        }
        if !admit() {
            return Ok(None);
        }
        let outcome = SystemRunner.run_t3_thread(
            &self.host.backend.executable,
            &[
                self.host.backend.entry.to_string_lossy().into_owned(),
                "thread".into(),
                "send".into(),
                "--base-dir".into(),
                self.host.base.to_string_lossy().into_owned(),
                "--json".into(),
                "--".into(),
                self.id.clone(),
                "-".into(),
            ],
            Duration::from_secs(20),
            text,
        );
        self.sent(outcome)
    }

    fn sent(&self, outcome: RunOutcome) -> Result<Option<T3Handoff>, TurnError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Receipt {
            thread_id: String,
            message_id: String,
            run_id: String,
            delivery: String,
        }
        match outcome {
            RunOutcome::Exited {
                code: 0, stdout, ..
            } => {
                if let Ok(receipt) = serde_json::from_str::<Receipt>(&stdout) {
                    if receipt.thread_id == self.id
                        && valid_app_id(&receipt.message_id)
                        && valid_app_id(&receipt.run_id)
                        && matches!(receipt.delivery.as_str(), "queued" | "started")
                    {
                        return Ok(Some(T3Handoff {
                            thread: receipt.thread_id,
                            message: receipt.message_id,
                            run: receipt.run_id,
                        }));
                    }
                }
            }
            RunOutcome::NotStarted(_) => {
                return Err(TurnError::Refused(
                    "Agent Relay could not start the installed T3 Code command".into(),
                ))
            }
            _ => {}
        }
        // The CLI may have already handed off the message. Never fall back
        // to another route or repeat the dispatch on an uncertain response.
        Err(TurnError::InDoubt(
            "T3 Code did not confirm the turn handoff".into(),
        ))
    }

    /// T3 can take ownership before Codex writes its rollout. An exact
    /// terminal run with no rollout receipt leaves delivery uncertain.
    pub(super) fn run_ended(&self, table: &dyn ProcessTable, handoff: &T3Handoff) -> bool {
        if handoff.thread != self.id {
            return false;
        }
        let Some(path) = database(table, &self.host.backend) else {
            return false;
        };
        let Some(db) = read_catalog(&path) else {
            return false;
        };
        db.query_row(
            "SELECT r.status IN ('completed', 'failed', 'cancelled', 'interrupted', 'rolled_back')
             FROM orchestration_v2_projection_runs r
             JOIN orchestration_v2_projection_messages m
               ON m.run_id = r.run_id AND m.thread_id = r.thread_id
             WHERE r.thread_id = ?1 AND r.run_id = ?2 AND m.message_id = ?3
               AND m.role = 'user' AND json_extract(r.payload_json, '$.userMessageId') = ?3",
            params![handoff.thread, handoff.run, handoff.message],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
    }
}

impl Host {
    fn current_runtime(&self, table: &dyn ProcessTable) -> bool {
        let record = self.base.join("userdata").join("server-runtime.json");
        let mut bytes = Vec::new();
        if std::fs::File::open(record)
            .and_then(|file| file.take(8193).read_to_end(&mut bytes))
            .is_err()
            || bytes.len() > 8192
        {
            return false;
        }
        let Ok(runtime) = serde_json::from_slice::<Runtime>(&bytes) else {
            return false;
        };
        let origin = format!("http://127.0.0.1:{}", runtime.port);
        runtime.version == 1
            && runtime.pid == self.backend.process.pid
            && runtime.origin == origin
            && table.owns_tcp_listener(runtime.pid, "127.0.0.1", runtime.port)
            && t3_code::windows_backend(table, self.backend.process.uid, runtime.pid).as_ref()
                == Some(&self.backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};

    const NATIVE: &str = "01a0e91e-da81-7632-8367-789d27af58bd";
    const SIBLING: &str = "01a0e91e-da81-7632-8367-789d27af58be";
    const HOST: &str = r"C:\Users\me\AppData\Local\Programs\t3code\T3 Code (Beta).exe";
    const ENTRY: &str =
        r"C:\Users\me\AppData\Local\Programs\t3code\resources\server.asar\apps\server\dist\bin.mjs";

    struct Fixture {
        _temp: tempfile::TempDir,
        state: PathBuf,
        config: CodexConfig,
        table: FakeProcesses,
        server: FakeProcess,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let state = temp.path().join("userdata");
            let home = temp.path().join("codex-home");
            let sqlite_home = temp.path().join("codex-sqlite");
            for dir in [&state, &home, &sqlite_home] {
                std::fs::create_dir(dir).unwrap();
            }
            let path = state.join("statev2.sqlite");
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE orchestration_v2_projection_threads (
                    thread_id TEXT, active_provider_thread_id TEXT,
                    archived_at TEXT, deleted_at TEXT);
                 CREATE TABLE orchestration_v2_projection_provider_threads (
                    provider_thread_id TEXT, thread_id TEXT, driver TEXT, status TEXT, payload_json TEXT);",
            ).unwrap();
            for (id, app, provider) in [
                (NATIVE, "thread:mcp:one", "p1"),
                (SIBLING, "thread:two", "p2"),
            ] {
                db.execute(
                    "INSERT INTO orchestration_v2_projection_threads VALUES (?1,?2,NULL,NULL)",
                    [app, provider],
                )
                .unwrap();
                let payload = serde_json::json!({"nativeThreadRef":{"driver":"codex","nativeId":id,"strength":"strong"}});
                db.execute("INSERT INTO orchestration_v2_projection_provider_threads VALUES (?1,?2,'codex','idle',?3)",
                    [provider, app, &payload.to_string()]).unwrap();
            }
            std::fs::write(
                state.join("server-runtime.json"),
                r#"{"version":1,"pid":11,"port":4321,"origin":"http://127.0.0.1:4321"}"#,
            )
            .unwrap();

            let codex = temp.path().join("codex.exe");
            let table = FakeProcesses {
                clock: Some(StartClock::Windows),
                ..Default::default()
            };
            table.trust(&codex);
            table.insert(
                10,
                FakeProcess {
                    parent: 1,
                    start: 10,
                    uid: 42,
                    executable: Some(HOST.into()),
                    ..Default::default()
                },
            );
            table.insert(
                11,
                FakeProcess {
                    parent: 10,
                    start: 11,
                    uid: 42,
                    executable: Some(HOST.into()),
                    arguments: [
                        HOST,
                        "--require",
                        r"C:\Users\me\AppData\Local\Programs\t3code\resources\app.asar\apps\desktop\dist-electron\compileCache.cjs",
                        ENTRY,
                        "--bootstrap-fd",
                        "3",
                    ]
                    .map(str::to_owned)
                    .to_vec(),
                    open_files: vec![path],
                    tcp_listeners: vec![("127.0.0.1".into(), 4321)],
                    ..Default::default()
                },
            );
            let server = FakeProcess {
                parent: 11,
                start: 12,
                uid: 42,
                executable: Some(codex),
                arguments: [
                    "codex.exe",
                    "app-server",
                    "-c",
                    "thread_unload_delay_secs=0",
                ]
                .map(str::to_owned)
                .to_vec(),
                environment: [
                    ("CODEX_HOME".into(), home.to_string_lossy().into_owned()),
                    (
                        "CODEX_SQLITE_HOME".into(),
                        sqlite_home.to_string_lossy().into_owned(),
                    ),
                ]
                .into(),
                open_files: Vec::new(),
                ..Default::default()
            };
            table.insert(12, server.clone());
            Self {
                _temp: temp,
                state,
                table,
                server,
                config: CodexConfig {
                    home,
                    sqlite_home,
                    startup_executable: None,
                    executable: None,
                    ipc_socket: PathBuf::new(),
                },
            }
        }

        fn targets(&self) -> BTreeMap<String, Thread> {
            let ids = BTreeSet::from([NATIVE.into(), SIBLING.into()]);
            let held = processes::process_sessions(&self.table, 42, &ids);
            threads(&self.config, &self.table, 42, &ids, &held)
        }
    }

    #[test]
    fn windows_t3_wrapper_ancestry_preserves_thread_proofs() {
        for (wrappers, accepted) in [
            (vec![], true),
            (vec!["cmd.exe"], true),
            (vec!["node.exe", "cmd.exe"], true),
            (vec!["cmd.exe"; 4], true),
            (vec!["cmd.exe"; 5], false),
            (vec!["foreign.exe"], false),
        ] {
            let mut fixture = Fixture::new();
            let mut parent = 11;
            for (index, wrapper) in wrappers.iter().rev().enumerate() {
                let pid = 20 + index as i32;
                fixture.table.insert(
                    pid,
                    FakeProcess {
                        parent,
                        uid: 42,
                        start: 11,
                        executable: Some(format!(r"C:\Program Files\nodejs\{wrapper}").into()),
                        arguments: vec![
                            (*wrapper).into(),
                            r"C:\npm\node_modules\.bin\..\@openai\codex\bin\codex.js".into(),
                            "app-server".into(),
                        ],
                        ..Default::default()
                    },
                );
                parent = pid;
            }
            fixture.server.parent = parent;
            fixture.table.insert(12, fixture.server.clone());
            assert_eq!(!fixture.targets().is_empty(), accepted, "{wrappers:?}");
            if !wrappers.is_empty() && accepted {
                fixture.table.insert(99, fixture.server.clone());
                assert!(
                    fixture.targets().is_empty(),
                    "two app-servers behind wrappers"
                );
                fixture.table.processes.lock().unwrap().remove(&99);
                fixture
                    .table
                    .processes
                    .lock()
                    .unwrap()
                    .get_mut(&parent)
                    .unwrap()
                    .uid = 99;
                assert!(fixture.targets().is_empty(), "different wrapper uid");
            }
        }
    }

    #[test]
    fn two_stdio_chats_keep_separate_routes_after_immediate_idle_unload() {
        let mut fixture = Fixture::new();
        let lock = fixture
            .config
            .home
            .join("thread-writer-locks")
            .join(format!("{NATIVE}.lock"));
        let rollout = fixture
            .config
            .home
            .join(format!("rollout-test-{NATIVE}.jsonl"));
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
        std::fs::write(
            &rollout,
            format!(
                "{}\n",
                serde_json::json!({
                    "type":"session_meta", "payload":{"id":NATIVE,"thread_source":"user"}
                })
            ),
        )
        .unwrap();
        fixture.server.open_files = vec![lock, rollout];
        Connection::open(fixture.state.join("statev2.sqlite")).unwrap().execute(
            "UPDATE orchestration_v2_projection_provider_threads SET status='active' WHERE provider_thread_id='p1'", [],
        ).unwrap();
        assert!(
            !fixture.targets().contains_key(NATIVE),
            "an active row needs a writer proof"
        );
        fixture.table.insert(12, fixture.server.clone());
        assert_eq!(
            crate::relay::process::codex_locked_threads(&fixture.table, 12),
            BTreeSet::from([NATIVE.into()])
        );
        let ids = BTreeSet::from([NATIVE.into(), SIBLING.into()]);
        let mut held = processes::process_sessions(&fixture.table, 42, &ids);
        held.push(CodexProcessSession {
            thread: NATIVE.into(),
            pid: 13,
            start: 13,
            authorizes_callers: true,
        });
        let active = threads(&fixture.config, &fixture.table, 42, &ids, &held);
        assert_eq!(active[NATIVE].id, "thread:mcp:one");
        assert_eq!(active[SIBLING].id, "thread:two");

        fixture.server.open_files.clear();
        fixture.table.insert(12, fixture.server.clone());
        assert!(crate::relay::process::codex_locked_threads(&fixture.table, 12).is_empty());
        Connection::open(fixture.state.join("statev2.sqlite")).unwrap().execute(
            "UPDATE orchestration_v2_projection_provider_threads SET status='not_loaded' WHERE provider_thread_id='p1'", [],
        ).unwrap();
        assert_eq!(
            fixture.targets(),
            active,
            "T3 still owns the exact unloaded thread"
        );
    }

    #[test]
    fn unloaded_t3_chats_can_get_reply_instructions_only_with_visible_codex_rows() {
        let fixture = Fixture::new();
        let db = Connection::open(fixture.config.sqlite_home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT, cwd TEXT, archived INTEGER, source TEXT);
             CREATE INDEX threads_source ON threads (source);",
        ).unwrap();
        for (id, archived) in [(NATIVE, false), (SIBLING, true)] {
            db.execute(
                "INSERT INTO threads VALUES (?1,'Chat',NULL,?2,'vscode')",
                params![id, archived],
            )
            .unwrap();
        }
        assert_eq!(
            super::super::live_threads(&fixture.config, &fixture.table, 42, [NATIVE, SIBLING]),
            BTreeSet::from([NATIVE.into()])
        );
    }

    #[test]
    fn distinct_sqlite_home_and_stale_backend_cannot_claim_threads() {
        let mut fixture = Fixture::new();
        fixture.server.environment.remove("CODEX_SQLITE_HOME");
        fixture.table.insert(12, fixture.server.clone());
        assert!(fixture.targets().is_empty());

        fixture.server.environment.insert(
            "CODEX_SQLITE_HOME".into(),
            fixture.config.sqlite_home.to_string_lossy().into_owned(),
        );
        fixture.table.insert(12, fixture.server.clone());
        let targets = fixture.targets();
        assert_eq!(targets.len(), 2);
        for pid in [10, 11, 12] {
            let set_zombie = |zombie| {
                fixture
                    .table
                    .processes
                    .lock()
                    .unwrap()
                    .get_mut(&pid)
                    .unwrap()
                    .zombie = zombie;
            };
            set_zombie(true);
            assert!(fixture.targets().is_empty(), "process {pid} exited");
            set_zombie(false);
        }
        std::fs::write(
            fixture.state.join("server-runtime.json"),
            r#"{"version":1,"pid":11,"port":4321,"origin":"https://example.invalid"}"#,
        )
        .unwrap();
        assert!(fixture.targets().is_empty());
        assert!(matches!(
            targets[NATIVE].send(&fixture.table, "unused", &mut || true),
            Err(TurnError::Refused(_))
        ));
    }

    #[test]
    fn ambiguous_and_archived_bindings_are_excluded() {
        let fixture = Fixture::new();
        let db = Connection::open(fixture.state.join("statev2.sqlite")).unwrap();
        db.execute("UPDATE orchestration_v2_projection_provider_threads SET payload_json =
            (SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id='p1')
            WHERE provider_thread_id='p2'", []).unwrap();
        assert!(fixture.targets().is_empty());
        db.execute("UPDATE orchestration_v2_projection_threads SET archived_at='today' WHERE thread_id='thread:two'", []).unwrap();
        assert_eq!(fixture.targets()[NATIVE].id, "thread:mcp:one");
    }

    #[test]
    fn only_the_exact_t3_run_and_message_can_end_handoff_observation() {
        let fixture = Fixture::new();
        let target = &fixture.targets()[NATIVE];
        let db = Connection::open(fixture.state.join("statev2.sqlite")).unwrap();
        db.execute_batch(
            r#"CREATE TABLE orchestration_v2_projection_runs (
                run_id TEXT, thread_id TEXT, status TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_messages (
                message_id TEXT, run_id TEXT, thread_id TEXT, role TEXT);
             INSERT INTO orchestration_v2_projection_runs
                VALUES ('run:1', 'thread:mcp:one', 'queued', '{"userMessageId":"message:1"}');
             INSERT INTO orchestration_v2_projection_messages
                VALUES ('message:1', 'run:1', 'thread:mcp:one', 'user');"#,
        )
        .unwrap();
        let mut handoff = T3Handoff {
            thread: target.id.clone(),
            message: "message:1".into(),
            run: "run:1".into(),
        };
        assert!(!target.run_ended(&fixture.table, &handoff));
        db.execute(
            "UPDATE orchestration_v2_projection_runs SET status='failed'",
            [],
        )
        .unwrap();
        assert!(target.run_ended(&fixture.table, &handoff));
        handoff.message = "message:2".into();
        assert!(!target.run_ended(&fixture.table, &handoff));
    }

    #[test]
    fn only_t3s_exact_queue_receipt_confirms_handoff() {
        let fixture = Fixture::new();
        let routes = fixture.targets();
        let receipt = |thread: &str| {
            RunOutcome::Exited {
            code: 0,
            stdout: serde_json::json!({"threadId":thread,"messageId":"m","runId":"r","delivery":"queued"}).to_string(),
            stderr: String::new(),
        }
        };
        assert!(matches!(
            routes[NATIVE].sent(receipt("thread:mcp:one")),
            Ok(Some(_))
        ));
        let message = "message:mcp:client%3Aabc-def:thread-send:123";
        let run = "run:thread:abc-def:ordinal:5";
        assert_eq!(
            routes[NATIVE]
                .sent(RunOutcome::Exited {
                    code: 0,
                    stdout: serde_json::json!({
                        "threadId": "thread:mcp:one", "messageId": message,
                        "runId": run, "delivery": "queued"
                    })
                    .to_string(),
                    stderr: String::new(),
                })
                .unwrap(),
            Some(T3Handoff {
                thread: "thread:mcp:one".into(),
                message: message.into(),
                run: run.into(),
            })
        );
        assert!(matches!(
            routes[NATIVE].sent(receipt("thread:two")),
            Err(TurnError::InDoubt(_))
        ));
        assert!(matches!(
            routes[NATIVE].sent(RunOutcome::TimedOut),
            Err(TurnError::InDoubt(_))
        ));
    }

    #[test]
    fn app_ids_accept_complete_percent_escapes_without_decoding_them() {
        assert!(valid_app_id("message:mcp:client%3Aabc:thread-send:123"));
        assert!(valid_app_id("message:client%3aabc"));
        for id in [
            "",
            "%3Aabc",
            "message:%",
            "message:%3",
            "message:%GG",
            "message:bad id",
            "message:/bad",
        ] {
            assert!(!valid_app_id(id), "{id}");
        }
        assert!(!valid_app_id(&"a".repeat(257)));
    }
}
