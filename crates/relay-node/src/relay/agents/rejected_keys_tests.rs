//! A registration stranded on a rotated workspace key: removal proves the
//! rotation with the current key and leaves, or leaves this computer when
//! the current workspace holds no such agent.

use super::*;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::store::{CleanupKind, PendingCleanup, Registration};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const OLD: &str = "rk_live_old";
const CURRENT: &str = "rk_live_current";

/// A private fault fixture's backup is restored normally with an observed
/// Result. Unwind cleanup is best effort and never erases an unexpected file.
struct FaultStoreRestore {
    path: std::path::PathBuf,
    backup: std::path::PathBuf,
}
impl FaultStoreRestore {
    fn restore(&self) -> std::io::Result<()> {
        if !self.backup.try_exists()? {
            return Ok(());
        }
        match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) if metadata.file_type().is_dir() => std::fs::remove_dir(&self.path)?,
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "fault fixture path is no longer its temporary directory",
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        std::fs::rename(&self.backup, &self.path)
    }
}
impl Drop for FaultStoreRestore {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// One request as Relaycast saw it: method, path, and the bearer key.
type Seen = (String, String, String);

// Maintenance schedules the tracked absent-teardown pass; returning from the
// scheduling call alone does not witness harness release or memo retirement.
async fn retry_gate_cleanup_and_settle_owned_work(core: &Core) -> bool {
    core.retry_gate_cleanups().await;
    matches!(
        crate::relay::daemon::lifecycle_probe::within(
            Duration::from_secs(5),
            core.blocking_writes_stopped(),
        )
        .await,
        Ok(true)
    )
}

/// Owns this case's worker/listener; intentionally not Clone.
struct OwnedServerGuard {
    accepted: Arc<std::sync::atomic::AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    received: Arc<std::sync::atomic::AtomicUsize>,
    blocked_after: Arc<std::sync::atomic::AtomicUsize>,
    finished: Arc<std::sync::atomic::AtomicBool>,
    controlled_expiry: Option<Arc<std::sync::atomic::AtomicBool>>,
    exchanges: Arc<Mutex<Vec<Result<(), std::io::ErrorKind>>>>,
    worker: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl OwnedServerGuard {
    fn accepted_count(&self) -> usize {
        self.accepted.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for OwnedServerGuard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // Stop wins in check(). Also expire the controlled fake so a broken
        // stop check cannot hang this fixture's owned join indefinitely.
        if let Some(clock) = &self.controlled_expiry {
            clock.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let Some(worker) = self.worker.take() else {
            return;
        };
        // Nonblocking accept and I/O both park this same owned thread.
        worker.thread().unpark();
        let result = worker.join();
        if !std::thread::panicking() {
            match result {
                Ok(result) => result.expect("owned Relaycast fixture worker failed"),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    }
}

/// Absolute accepted-I/O deadline, also interruptible by guard teardown.
struct FixtureStream {
    stream: std::net::TcpStream,
    stop: Arc<std::sync::atomic::AtomicBool>,
    received: Arc<std::sync::atomic::AtomicUsize>,
    blocked_after: Arc<std::sync::atomic::AtomicUsize>,
    deadline: std::time::Instant,
    controlled_expiry: Option<Arc<std::sync::atomic::AtomicBool>>,
}
impl FixtureStream {
    fn stopped(&self) -> bool {
        self.stop.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn check(&self) -> std::io::Result<()> {
        if self.stopped() {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        let expired = self.controlled_expiry.as_ref().map_or_else(
            || std::time::Instant::now() >= self.deadline,
            |clock| clock.load(std::sync::atomic::Ordering::SeqCst),
        );
        if expired {
            // Drop may publish stop+controlled expiry after the initial stop
            // read. Prefer the now-published stop over a scheduling timeout.
            return Err(if self.stopped() {
                std::io::ErrorKind::ConnectionAborted
            } else {
                std::io::ErrorKind::TimedOut
            }
            .into());
        }
        Ok(())
    }
    fn pause(&self) {
        if self.controlled_expiry.is_some() {
            std::thread::park_timeout(Duration::from_millis(5));
            return;
        }
        std::thread::park_timeout(
            self.deadline
                .saturating_duration_since(std::time::Instant::now())
                .min(Duration::from_millis(5)),
        );
    }
}
impl Read for FixtureStream {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        loop {
            self.check()?;
            match self.stream.read(bytes) {
                Ok(n) => {
                    self.received
                        .fetch_add(n, std::sync::atomic::Ordering::SeqCst);
                    return Ok(n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    self.blocked_after.store(
                        self.received.load(std::sync::atomic::Ordering::SeqCst),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    self.pause();
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}
impl Write for FixtureStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        loop {
            self.check()?;
            match self.stream.write(bytes) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => self.pause(),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn fixture_exchange(
    stream: std::net::TcpStream,
    stop: Arc<std::sync::atomic::AtomicBool>,
    received: Arc<std::sync::atomic::AtomicUsize>,
    blocked_after: Arc<std::sync::atomic::AtomicUsize>,
    controlled_expiry: Option<Arc<std::sync::atomic::AtomicBool>>,
    log: &Mutex<Vec<Seen>>,
    answer: &impl Fn(&str, &str, &str) -> (u16, String),
) -> std::io::Result<()> {
    stream.set_nonblocking(true)?;
    let mut reader = BufReader::new(FixtureStream {
        stream,
        stop,
        received,
        blocked_after,
        deadline: std::time::Instant::now() + Duration::from_secs(2),
        controlled_expiry,
    });
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut remaining = 16 * 1024;
    let mut line = String::new();
    let mut read_header = |reader: &mut BufReader<FixtureStream>, line: &mut String| {
        line.clear();
        let n = reader.by_ref().take(remaining as u64).read_line(line)?;
        remaining -= n;
        if n == 0 || !line.ends_with("\r\n") {
            return Err(invalid());
        }
        Ok::<_, std::io::Error>(())
    };
    read_header(&mut reader, &mut line)?;
    let mut parts = line.trim_end_matches("\r\n").split(' ');
    let method = parts.next().ok_or_else(invalid)?.to_string();
    let path = parts.next().ok_or_else(invalid)?.to_string();
    let version = parts.next().ok_or_else(invalid)?;
    if method.is_empty()
        || !method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        || !path.starts_with('/')
        || path.bytes().any(|b| b.is_ascii_control() || b == b' ')
        || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
        || parts.next().is_some()
    {
        return Err(invalid());
    }
    let (mut key, mut length) = (String::new(), None);
    loop {
        read_header(&mut reader, &mut line)?;
        if line == "\r\n" {
            break;
        }
        let header = line.strip_suffix("\r\n").ok_or_else(invalid)?;
        let (field, value) = header.split_once(':').ok_or_else(invalid)?;
        if value.bytes().any(|b| (b < 32 && b != b'\t') || b == 127) {
            return Err(invalid());
        }
        if field.is_empty()
            || !field
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        {
            return Err(invalid());
        }
        let lower = header.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("authorization: bearer ") {
            key = header[header.len() - value.len()..].to_string();
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                if length.is_some() {
                    return Err(invalid());
                }
                let value = value.trim_matches([' ', '\t']);
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(invalid());
                }
                let n = value.parse::<usize>().map_err(|_| invalid())?;
                if n > 64 * 1024 {
                    return Err(invalid());
                }
                length = Some(n);
            }
        }
        if lower.starts_with("transfer-encoding:") {
            return Err(invalid());
        }
    }
    let mut body = vec![0; length.unwrap_or(0)];
    reader.read_exact(&mut body)?;
    reader.get_ref().check()?;
    // Complete input is evidence even when a strict responder panics.
    log.lock()
        .unwrap()
        .push((method.clone(), path.clone(), key.clone()));
    let (status, body) = answer(&method, &path, &key);
    if body.len() > 64 * 1024 {
        return Err(invalid());
    }
    let reply = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()
    );
    reader.get_mut().deadline = std::time::Instant::now() + Duration::from_secs(2);
    reader.get_mut().write_all(reply.as_bytes())
}

/// Every complete request is recorded and answered. Retain the third value
/// for the entire test/loop iteration, including failures and unwind.
fn relaycast(
    answer: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
) -> (String, Arc<Mutex<Vec<Seen>>>, OwnedServerGuard) {
    relaycast_with_clock(answer, None)
}

// Partial-stop controls freeze only this private fake's expiry; production-like
// default fixtures keep the ordinary absolute deadline. Stop is checked first.
fn relaycast_with_clock(
    answer: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
    controlled_expiry: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> (String, Arc<Mutex<Vec<Seen>>>, OwnedServerGuard) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let worker_accepted = accepted.clone();
    let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_stop = stop.clone();
    let worker_received = received.clone();
    let blocked_after = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let worker_blocked_after = blocked_after.clone();
    let worker_finished = finished.clone();
    let exchanges = Arc::new(Mutex::new(Vec::new()));
    let worker_exchanges = exchanges.clone();
    let guard_expiry = controlled_expiry.clone();
    let worker = std::thread::spawn(move || {
        let result = (|| -> std::io::Result<()> {
            while !worker_stop.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Count transport admission before parsing anything.
                        worker_accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        // Malformed, unfinished and closed requests are local
                        // failures; their socket is always dropped on return.
                        let exchange = fixture_exchange(
                            stream,
                            worker_stop.clone(),
                            worker_received.clone(),
                            worker_blocked_after.clone(),
                            controlled_expiry.clone(),
                            &log,
                            &answer,
                        )
                        .map_err(|e| e.kind());
                        worker_exchanges.lock().unwrap().push(exchange);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::park_timeout(Duration::from_millis(10));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        })();
        worker_finished.store(true, std::sync::atomic::Ordering::SeqCst);
        result
    });
    (
        base,
        seen,
        OwnedServerGuard {
            accepted,
            stop,
            received,
            blocked_after,
            finished,
            controlled_expiry: guard_expiry,
            exchanges,
            worker: Some(worker),
        },
    )
}

#[test]
fn an_owned_relaycast_fixture_joins_idle_and_incomplete_request_workers() {
    use std::net::TcpStream;
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    const POSITIVE: &[u8] = b"GET /guard-positive HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer MiXeD_fixture\r\n\r\n";
    fn positive(address: std::net::SocketAddr, request: &[u8]) {
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream.write_all(request).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 "));
        assert!(response.ends_with(r#"{"ok":true,"data":[]}"#));
    }
    for phase in [
        "idle",
        "partial-header",
        "partial-body",
        "partial-body-tight",
        "invalid-length",
        "missing-version",
        "duplicate-tight-length",
        "whitespace-before-colon",
        "signed-length",
        "whitespace-only-header",
        "nul-value",
        "cr-value",
        "deadline-expired",
    ] {
        let malformed = matches!(
            phase,
            "invalid-length"
                | "missing-version"
                | "duplicate-tight-length"
                | "whitespace-before-colon"
                | "signed-length"
                | "whitespace-only-header"
                | "nul-value"
                | "cr-value"
        );
        let clock = matches!(
            phase,
            "partial-header" | "partial-body" | "partial-body-tight" | "deadline-expired"
        )
        .then(|| Arc::new(std::sync::atomic::AtomicBool::new(false)));
        let (base, seen, server) = relaycast_with_clock(
            |method, path, key| {
                assert_eq!(key, "MiXeD_fixture");
                assert!(matches!(
                    (method, path),
                    ("GET", "/guard-positive") | ("POST", "/guard-body")
                ));
                (200, r#"{"ok":true,"data":[]}"#.into())
            },
            clock.clone(),
        );
        let address = base.strip_prefix("http://").unwrap().parse().unwrap();
        // Same server first proves actual response framing and request capture.
        positive(address, POSITIVE);
        positive(address, b"POST /guard-body HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer MiXeD_fixture\r\nContent-Length:9\r\n\r\n123456789");
        positive(address, b"POST /guard-body HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer MiXeD_fixture\r\ncOnTeNt-LeNgTh:\t9 \t\r\nX-Fixture: a \tb\r\n\r\n123456789");
        assert_eq!(seen.lock().unwrap().len(), 3, "phase={phase}");
        let finished = server.finished.clone();
        let exchanges = server.exchanges.clone();
        let mut held = None;
        if phase != "idle" {
            let bytes: &[u8] = match phase {
                "partial-header" => b"POST /partial HTTP/1.1\r\nContent-Length: 9\r\n",
                "partial-body" => b"POST /partial HTTP/1.1\r\nContent-Length: 9\r\n\r\nx",
                "deadline-expired" => b"POST /partial HTTP/1.1\r\nContent-Length:9\r\n\r\nx",
                "whitespace-before-colon" => b"POST /partial HTTP/1.1\r\nContent-Length :9\r\n\r\n",
                "signed-length" => b"POST /partial HTTP/1.1\r\nContent-Length:+9\r\n\r\n123456789",
                "whitespace-only-header" => {
                    b"POST /partial HTTP/1.1\r\n \r\nContent-Length:9\r\n\r\n123456789"
                }
                "nul-value" => b"GET /guard-positive HTTP/1.1\r\nX-Fixture: a\0b\r\n\r\n",
                "cr-value" => b"GET /guard-positive HTTP/1.1\r\nX-Fixture: a\rb\r\n\r\n",
                "partial-body-tight" => b"POST /partial HTTP/1.1\r\nContent-Length:9\r\n\r\nx",
                "invalid-length" => b"POST /partial HTTP/1.1\r\nContent-Length: 65537\r\n\r\n",
                "missing-version" => b"GET /guard-positive\r\nHost: localhost\r\nAuthorization: Bearer MiXeD_fixture\r\n\r\n",
                "duplicate-tight-length" => {
                    b"POST /partial HTTP/1.1\r\nContent-Length:9\r\nContent-Length: 9\r\n\r\n"
                }
                _ => unreachable!(),
            };
            let before = server.received.load(Ordering::SeqCst);
            let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream.write_all(bytes).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while !malformed && server.blocked_after.load(Ordering::SeqCst) < before + bytes.len() {
                assert!(
                    Instant::now() < deadline,
                    "phase={phase}: worker never read partial request"
                );
                std::thread::park_timeout(Duration::from_millis(1));
            }
            // The parser requested another read after consuming all partial input.
            // Stop/expiry cannot race ahead of the framing decision.
            assert!(!finished.load(Ordering::SeqCst), "phase={phase}");
            if malformed {
                match stream.read(&mut [0u8; 1]) {
                    Ok(0) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::ConnectionAborted
                                | std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::NotConnected
                        ) => {}
                    other => panic!("invalid request was not closed: {other:?}"),
                }
                // Rejection may occur before the trailing terminator is read.
                let end = Instant::now() + Duration::from_secs(2);
                while exchanges.lock().unwrap().len() < 4 {
                    assert!(Instant::now() < end, "malformed exchange not observed");
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                assert_eq!(
                    exchanges.lock().unwrap().last(),
                    Some(&Err(std::io::ErrorKind::InvalidData)),
                    "phase={phase}"
                );
                positive(address, POSITIVE); // one bad connection must not kill the server
            }
            if phase == "deadline-expired" {
                // Expire only AFTER the actual unfinished read witness. The
                // stop cases never expire, regardless of test-thread preemption.
                clock.as_ref().unwrap().store(true, Ordering::SeqCst);
                server.worker.as_ref().unwrap().thread().unpark();
                let deadline = Instant::now() + Duration::from_secs(3);
                while exchanges.lock().unwrap().len() < 4 {
                    assert!(
                        Instant::now() < deadline,
                        "absolute timeout outcome never observed"
                    );
                    std::thread::park_timeout(Duration::from_millis(1));
                }
                assert_eq!(
                    exchanges.lock().unwrap().last(),
                    Some(&Err(std::io::ErrorKind::TimedOut))
                );
            }
            held = Some(stream);
        }
        assert_eq!(
            seen.lock().unwrap().len(),
            if malformed { 4 } else { 3 },
            "phase={phase}"
        );
        assert!(!finished.load(Ordering::SeqCst), "phase={phase}");
        drop(server); // signals, unparks and joins while partial client stays open
        assert!(
            finished.load(Ordering::SeqCst),
            "phase={phase}: worker was detached"
        );
        assert!(
            TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err(),
            "phase={phase}: listener survived guard"
        );
        if matches!(
            phase,
            "partial-header" | "partial-body" | "partial-body-tight"
        ) {
            assert_eq!(
                exchanges.lock().unwrap().last(),
                Some(&Err(std::io::ErrorKind::ConnectionAborted)),
                "phase={phase}: finished alone does not prove stop interruption"
            );
        } else if phase == "deadline-expired" {
            assert_eq!(
                exchanges.lock().unwrap().last(),
                Some(&Err(std::io::ErrorKind::TimedOut))
            );
        } else if phase != "idle" {
            assert!(exchanges
                .lock()
                .unwrap()
                .contains(&Err(std::io::ErrorKind::InvalidData)));
        }
        drop(held);
    }
}

fn rejected() -> (u16, String) {
    (
        401,
        r#"{"ok":false,"error":{"code":"unauthorized","message":"Invalid API key"}}"#.into(),
    )
}

fn not_found() -> (u16, String) {
    (
        404,
        r#"{"ok":false,"error":{"code":"agent_not_found","message":"Agent not found"}}"#.into(),
    )
}

fn agent(id: &str, name: &str) -> (u16, String) {
    (
        200,
        format!(
            r#"{{"ok":true,"data":{{"id":"{id}","name":"{name}","type":"agent","status":"offline"}}}}"#
        ),
    )
}

fn registration(name: &str, id: &str, base: &str) -> Registration {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "agentID": format!("agent-{name}"),
        "target": {"kind": "codex", "id": id},
        "baseURL": base,
        "registeredAt": "2026-10-14T00:00:00Z",
        "workspaceKey": OLD,
        "missingSince": "2026-10-20T00:00:00Z",
        // These fixtures model automatic cleanup candidates, not live manual rows.
        "autoActivated": true,
    }))
    .unwrap()
}

fn core(base: &str) -> (Arc<Core>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::relay::daemon::Config {
        paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock")).unwrap(),
        home: temp.path().into(),
        app_data_dir: temp.path().join("app-data"),
        env: std::collections::BTreeMap::new(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: crate::relay::push::PushTiming::default(),
        delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
    };
    let (core, _signals) = Core::new(config);
    *core.workspace.lock().unwrap() = Some(crate::relay::workspace::Workspace {
        key: Secret::new(CURRENT),
        base_url: base.into(),
        workspace_id: None,
        source: crate::relay::workspace::WorkspaceSource::Cloud,
        control_url: None,
        gate_url: None,
    });
    (core, temp)
}

fn stranded(core: &Core, base: &str) {
    core.store
        .update(|store| {
            for (name, id) in [
                ("gone", "01a0c221-6806-7210-af25-97e104b15049"),
                ("kept", "01a0c221-6806-7210-af25-97e104b15050"),
            ] {
                store.registrations.push(registration(name, id, base));
                store
                    .tokens
                    .insert(name.into(), Secret::new(format!("at_{name}")));
            }
            store.add_pending_cleanup(PendingCleanup {
                kind: CleanupKind::Agent,
                name: "old-alias".into(),
                base_url: base.into(),
                workspace_key: Secret::new(OLD),
            });
        })
        .unwrap();
}

fn names(core: &Core) -> Vec<String> {
    core.store
        .read(|s| s.registrations.iter().map(|r| r.name.clone()).collect())
}

#[tokio::test]
async fn a_rotated_key_is_proved_by_agent_id_and_every_saved_copy_moves() {
    let (base, seen, _server) = relaycast(|method, path, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", CURRENT) if path == "/v1/agents/gone" => agent("agent-gone", "gone"),
        ("DELETE", CURRENT) => (204, String::new()),
        _ => not_found(),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);

    core.unregister_archived("gone").await.unwrap();

    assert_eq!(names(&core), ["kept"]);
    let deletes: Vec<Seen> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, _)| method == "DELETE")
        .cloned()
        .collect();
    assert_eq!(
        deletes,
        [
            ("DELETE".into(), "/v1/agents/gone".into(), OLD.into()),
            ("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into()),
        ]
    );
    // The other registration and the pending cleanup on the same rotated
    // key now carry the current one, so their writes stop failing too.
    let kept = core
        .store
        .read(|s| s.registrations[0].workspace_key.clone());
    assert_eq!(kept, Some(Secret::new(CURRENT)));
    let cleanup = core.store.read(|s| s.pending_cleanups.clone().unwrap());
    assert_eq!(cleanup[0].workspace_key, Secret::new(CURRENT));
}

#[tokio::test]
async fn an_agent_the_current_workspace_does_not_hold_leaves_this_computer_only() {
    // The current workspace has a different agent under that name: nothing
    // is deleted with the current key, and the stranded registration stops
    // costing writes here.
    let (base, seen, _server) = relaycast(|method, _, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", CURRENT) => agent("someone-else", "gone"),
        _ => (204, String::new()),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);

    core.unregister_archived("gone").await.unwrap();

    assert_eq!(names(&core), ["kept"]);
    assert!(core.store.read(|s| !s.tokens.contains_key("gone")));
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|(method, _, key)| method == "DELETE" && key == CURRENT),
        "another workspace's agent must never be deleted"
    );
    let kept = core
        .store
        .read(|s| s.registrations[0].workspace_key.clone());
    assert_eq!(kept, Some(Secret::new(OLD)), "nothing proved a rotation");
}

#[tokio::test]
async fn a_rejection_the_current_key_cannot_settle_keeps_the_registration() {
    // The current key is rejected too (the core itself needs to sign in
    // again): nothing is proved, the registration stays for a later pass.
    let (base, _seen, _server) = relaycast(|_, _, _| rejected());
    let (core, _temp) = core(&base);
    stranded(&core, &base);

    let error = core.unregister_archived("gone").await.unwrap_err();

    assert!(error.message.contains("HTTP 401"), "{}", error.message);
    assert_eq!(names(&core), ["gone", "kept"]);
}

#[tokio::test]
async fn a_forbidden_write_is_never_retried_with_another_key() {
    let (base, seen, _server) = relaycast(|_, _, _| {
        (
            403,
            r#"{"ok":false,"error":{"code":"forbidden","message":"no"}}"#.into(),
        )
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);

    assert!(core.unregister_archived("gone").await.is_err());

    assert_eq!(names(&core), ["gone", "kept"]);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            "DELETE".to_owned(),
            "/v1/agents/gone".to_owned(),
            OLD.to_owned()
        )],
        "the actual forbidden DELETE occurs once, without proof GET or another-key retry"
    );
}

#[test]
fn only_an_invalid_key_is_a_rejected_key() {
    let api = |status| relaycast::RelayError::Api {
        code: "x".into(),
        message: "x".into(),
        status,
        request_id: None,
        attempts: 1,
        retry_after_ms: None,
        details: None,
    };
    assert!(rejects_the_key(&api(401)));
    assert!(!rejects_the_key(&api(403)));
    assert!(!rejects_the_key(&api(503)));
}

#[tokio::test]
async fn a_presence_write_on_a_rotated_key_lands_with_the_current_one_and_one_out_of_reach_stops() {
    let (base, seen, _server) = relaycast(|method, path, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", CURRENT) if path == "/v1/agents/gone" => agent("agent-gone", "gone"),
        ("GET", CURRENT) => not_found(),
        _ => agent("agent-gone", "gone"),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    let gone = core.store.read(|s| s.registrations[0].clone());
    let write = |key: Secret| {
        let base = base.clone();
        async move { crate::relay::client::update_agent_status(&base, &key, "gone", "idle").await }
    };

    let (result, unreachable) = core
        .write_with_saved_key(&gone, &Secret::new(OLD), write)
        .await;
    assert!(result.is_ok(), "{result:?}");
    assert!(!unreachable);
    let patched: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, _)| method == "PATCH")
        .map(|(_, _, key)| key.clone())
        .collect();
    assert_eq!(patched, [OLD, CURRENT]);

    // A registration the current workspace does not hold: reported out of
    // reach, so its marker and presence are not retried every pass.
    let mut other = registration("elsewhere", "01a0c221-6806-7210-af25-97e104b15051", &base);
    other.agent_id = "agent-elsewhere".into();
    let (result, unreachable) = core
        .write_with_saved_key(&other, &Secret::new(OLD), write)
        .await;
    assert!(result.is_err());
    assert!(unreachable);
}

#[tokio::test]
async fn a_name_marker_on_a_rotated_key_is_published_with_the_current_one() {
    let (base, seen, _server) = relaycast(|method, path, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", CURRENT) if path == "/v1/agents/gone" => agent("agent-gone", "gone"),
        ("GET", CURRENT) => not_found(),
        _ => agent("agent-gone", "gone"),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    core.store
        .update(|s| s.pending_name_markers = Some(vec!["gone".into()]))
        .unwrap();

    core.retry_name_markers().await;

    let patched: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, _)| method == "PATCH")
        .map(|(_, _, key)| key.clone())
        .collect();
    assert_eq!(patched, [OLD, CURRENT]);
    // The saved key changed under the publish, so the marker is sent once
    // more as the registration now stands, with the current key, and done.
    core.retry_name_markers().await;
    let last = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!((last.0.as_str(), last.2.as_str()), ("PATCH", CURRENT));
    assert!(core.store.read(|s| s.pending_name_markers.is_none()));
}

#[tokio::test]
async fn a_name_marker_out_of_reach_is_not_retried_but_a_transient_failure_is() {
    let (base, _seen, _server) = relaycast(|method, _, key| match (method, key) {
        (_, OLD) => rejected(),
        _ => not_found(),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    core.store
        .update(|s| s.pending_name_markers = Some(vec!["gone".into()]))
        .unwrap();
    core.retry_name_markers().await;
    assert!(core.store.read(|s| s.pending_name_markers.is_none()));

    // With no other key to ask, nothing is proved: the marker waits.
    *core.workspace.lock().unwrap() = None;
    core.store
        .update(|s| s.pending_name_markers = Some(vec!["gone".into()]))
        .unwrap();
    core.retry_name_markers().await;
    assert_eq!(
        core.store.read(|s| s.pending_name_markers.clone()),
        Some(vec!["gone".to_string()])
    );
}

/// The warning activity lines published while `run` goes.
async fn warnings_during(core: &Core, run: impl std::future::Future<Output = ()>) -> Vec<String> {
    let mut events = core.hub.subscribe();
    run.await;
    let mut lines = Vec::new();
    while let Ok(event) = events.try_recv() {
        if event.data["level"] == "warning" {
            lines.push(
                event.data["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            );
        }
    }
    lines
}

#[tokio::test]
async fn an_agent_out_of_reach_leaves_revoking_its_webhook_by_id_and_naming_what_is_left() {
    // Nothing is removed by name with the current key (a channel named like
    // its webhook's there may be someone else's); the webhook is revoked by
    // its id, which only this agent's webhook carries.
    let (base, seen, _server) = relaycast(|method, _, key| match (method, key) {
        (_, OLD) => rejected(),
        ("DELETE", CURRENT) => (204, String::new()),
        _ => not_found(),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    core.store
        .update(|s| {
            let gone = &mut s.registrations[0];
            gone.webhook = serde_json::from_value(serde_json::json!({
                "id": "wh_1", "url": "https://hooks.example/wh_1", "token": "wh_live_secret",
                "channelName": "hook-gone", "channelID": "ch_1",
            }))
            .unwrap();
            gone.integration_channel_name = Some("int-gone".into());
            gone.integrations = serde_json::from_value(serde_json::json!([{
                "id": "int_1", "provider": "github", "resource": "repo",
                "workspaceID": "ws_old",
            }]))
            .unwrap();
        })
        .unwrap();

    let warnings = warnings_during(&core, async {
        core.unregister_archived("gone").await.unwrap();
    })
    .await;

    assert_eq!(names(&core), ["kept"]);
    let current: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, key)| method == "DELETE" && key == CURRENT)
        .map(|(_, path, _)| path.clone())
        .collect();
    assert_eq!(current.len(), 1, "{current:?}");
    assert!(current[0].contains("wh_1"), "{current:?}");
    let warning = warnings.join("\n");
    for named in ["wh_1", "hook-gone", "int-gone", "integration subscriptions"] {
        assert!(warning.contains(named), "{named} not named: {warning}");
    }
}

#[tokio::test]
async fn a_presence_change_out_of_reach_is_dropped_not_retried() {
    let (base, seen, _server) = relaycast(|method, _, key| match (method, key) {
        (_, OLD) => rejected(),
        _ => not_found(),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    core.presence_pending
        .lock()
        .unwrap()
        .insert("gone".into(), "idle");
    core.announce_pending_presence().await;
    assert!(core.presence_pending.lock().unwrap().is_empty());
    let before = seen.lock().unwrap().len();
    core.announce_pending_presence().await;
    assert_eq!(seen.lock().unwrap().len(), before, "nothing retried");
}

/// Agent Relay Cloud for these tests: hands out relayfile credentials for
/// the stand-in at `base`, which also answers relayfile's routes.
struct RelayfileCloud {
    base: String,
}

impl crate::relay::cloud_session::CloudAccess for RelayfileCloud {
    fn account(&self) -> Option<crate::relay::cloud_session::CloudAccount> {
        None
    }
    fn agent_owner(&self) -> Option<crate::relay::cloud_session::AgentOwner> {
        None
    }
    fn request(
        &self,
        _: &'static str,
        path: String,
        _: Option<serde_json::Value>,
    ) -> futures_util::future::BoxFuture<
        '_,
        Result<serde_json::Value, crate::relay::cloud_session::CloudError>,
    > {
        Box::pin(async move {
            assert!(path.ends_with("/relayfile/delegated-token"), "{path}");
            Ok(serde_json::json!({
                "relayfileToken": RELAYFILE, "relayfileUrl": self.base, "relayfileWorkspaceId": "ws1",
            }))
        })
    }
}

const RELAYFILE: &str = "rf_token";

fn core_with_relayfile(base: &str) -> (Arc<Core>, tempfile::TempDir) {
    let (plain, temp) = core(base);
    let config = plain.config.clone();
    drop(plain);
    let plugins = crate::relay::daemon::Plugins {
        cloud: Arc::new(RelayfileCloud { base: base.into() }),
        ..Default::default()
    };
    let (core, _signals) = Core::with_plugins(config, plugins);
    *core.workspace.lock().unwrap() = Some(crate::relay::workspace::Workspace {
        key: Secret::new(CURRENT),
        base_url: base.into(),
        workspace_id: None,
        source: crate::relay::workspace::WorkspaceSource::Cloud,
        control_url: None,
        gate_url: None,
    });
    (core, temp)
}

/// `gone` holds integrations for `resources`, with saved workspace key
/// `key` and agent token `at_gone`.
fn integrated(core: &Core, base: &str, key: &str, resources: &[&str]) {
    let integrations: Vec<serde_json::Value> = resources
        .iter()
        .enumerate()
        .map(|(i, resource)| {
            serde_json::json!({
                "id": format!("int_{i}"), "provider": "github", "resource": resource,
                "workspaceID": "ws1", "cloudSubscriptionID": format!("rf_sub_{i}"),
            })
        })
        .collect();
    core.store
        .update(|store| {
            let mut gone = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", base);
            gone.workspace_key = Some(Secret::new(key));
            gone.integration_channel_id = Some("ch_int".into());
            gone.integration_channel_name = Some("agent-events-gone".into());
            gone.integrations =
                serde_json::from_value(serde_json::Value::Array(integrations)).unwrap();
            store.registrations.push(gone);
            store.tokens.insert("gone".into(), Secret::new("at_gone"));
        })
        .unwrap();
}

fn empty_list() -> (u16, String) {
    (200, r#"{"ok":true,"data":[]}"#.into())
}

#[tokio::test]
async fn a_revoked_agent_token_does_not_keep_an_agent_whose_integrations_are_removed() {
    // The workspace key works; only the agent's own token is revoked. The
    // agent is deleted next, so its integration channel is not left with
    // that token, and removal finishes instead of repeating forever.
    let (base, seen, _server) = relaycast(|method, _, key| match (method, key) {
        (_, "at_gone") => rejected(),
        ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
        ("GET", CURRENT) => empty_list(),
        _ => (204, String::new()),
    });
    let (core, _temp) = core_with_relayfile(&base);
    integrated(&core, &base, CURRENT, &["acme/api#1"]);

    core.unregister_archived("gone").await.unwrap();

    assert!(names(&core).is_empty());
    let seen = seen.lock().unwrap();
    assert!(!seen.iter().any(|(_, _, key)| key == "at_gone"), "{seen:?}");
    assert!(seen
        .iter()
        .any(|(method, path, _)| method == "DELETE" && path.ends_with("/webhooks/rf_sub_0")));
}

#[tokio::test]
async fn a_workspace_proved_out_of_reach_lets_every_later_integration_go() {
    // The saved key is rejected and the current workspace holds another
    // agent of that name. The first integration proves the workspace out
    // of reach; the second must not keep the agent for the same rejection.
    let (base, _, _server) = relaycast(|method, path, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
        ("GET", CURRENT) if path.starts_with("/v1/agents/") => agent("someone-else", "gone"),
        _ => not_found(),
    });
    let (core, _temp) = core_with_relayfile(&base);
    integrated(&core, &base, OLD, &["acme/api#1", "acme/api#2"]);

    let warnings = warnings_during(&core, async {
        core.unregister_archived("gone").await.unwrap();
    })
    .await;

    assert!(names(&core).is_empty());
    let warning = warnings.join("\n");
    for resource in ["acme/api#1", "acme/api#2"] {
        assert!(
            warning.contains(resource),
            "{resource} not named: {warning}"
        );
    }
}

#[test]
fn a_kept_cleanup_error_keeps_its_kind_and_retry_after() {
    let mut limited = RpcError::new(ErrorKind::RateLimited, "relayfile returned HTTP 429.");
    limited.retry_after_secs = Some(30);
    let kept = super::super::removal::cleanup_kept(limited, "gone", "github");
    assert_eq!(kept.data.kind, ErrorKind::RateLimited);
    assert!(kept.data.retryable);
    assert_eq!(kept.retry_after_secs, Some(30));
    assert!(kept
        .message
        .starts_with("Could not remove @gone's github subscription: relayfile returned HTTP 429."));
}

#[tokio::test]
async fn cr19_post_remote_local_fence_surfaces_kept_identity_and_preserves_true_completion() {
    use crate::relay::protocol::Topic;
    for late in ["replacement", "revival", "already-absent", "unchanged"] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, _path, _key| {
            if method == "DELETE" {
                if let Some(effect) = effect.lock().unwrap().take() {
                    effect();
                }
                (204, String::new())
            } else {
                not_found()
            }
        });
        let (core, _home) = core(&base);
        core.store
            .update(|s| {
                let mut r = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                r.auto_activated = Some(true);
                s.registrations.push(r);
                s.tokens.insert("gone".into(), Secret::new("at_old"));
            })
            .unwrap();
        let original = core.store.read(|s| s.registrations[0].clone());
        let other = crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix);
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| match late {
                    "replacement" => {
                        let r = &mut s.registrations[0];
                        r.agent_id = "new-identity".into();
                        r.target.id = "new-target".into();
                        r.missing_since = None;
                    }
                    "revival" => s.registrations[0].missing_since = None,
                    "already-absent" => s.remove("gone"),
                    "unchanged" => {}
                    _ => unreachable!(),
                })
                .unwrap();
        }));
        // Real sync witness: final conflict handling must stop retaining an
        // unregistered stale push view; no fabricated remote-restoration flag.
        core.hub.update(|status| {
            status.push.insert(
                "stale-post-cleanup".into(),
                crate::relay::push::PushState::Live,
            );
        });
        let mut events = core.hub.subscribe();
        let outcome = core.unregister_archived("gone").await;
        let hook_hit = hook.lock().unwrap().is_none();
        let current = core
            .store
            .read(|s| s.registrations.iter().find(|r| r.name == "gone").cloned());
        let synced = !core.hub.snapshot().push.contains_key("stale-post-cleanup");
        let mut invalidated = false;
        let mut warning = false;
        while let Ok(event) = events.try_recv() {
            invalidated |= event.topic == Topic::Invalidated && event.data["what"] == "agents";
            warning |= event.topic == Topic::Activity
                && event.data["message"].as_str().is_some_and(|m| {
                    m.contains("reached its local commit") && m.contains("Verify or reconnect")
                });
        }
        // Retained live rows may start their ordinary push channel during
        // resync; stop/join those before any assertions or fixture deletion.
        core.stop().await;
        let calls = seen.lock().unwrap().clone();
        assert!(
            hook_hit,
            "actual DELETE, not an unhit current-state fixture"
        );
        assert_eq!(
            calls.iter().filter(|(m, _, _)| m == "DELETE").count(),
            1,
            "pre-effect decision cannot undo remote cleanup after an independent write"
        );
        assert!(
            !calls.iter().any(|(m, _, _)| m == "POST"),
            "no blind registration repair/new identity"
        );
        assert!(
            synced && invalidated,
            "actual retained/removed current roster is resynchronized"
        );
        if late == "replacement" || late == "revival" {
            let error = outcome.expect_err("post-effect kept state is not successful cleanup");
            assert_eq!(error.data.kind, crate::relay::protocol::ErrorKind::Busy);
            assert!(error.data.retryable);
            assert!(warning);
            assert!(error
                .message
                .contains("Remote resources may already be removed"));
            let kept = current.expect("kept current row");
            assert!(kept.missing_since.is_none());
            if late == "replacement" {
                assert_eq!(kept.agent_id, "new-identity");
                assert_eq!(kept.target.id, "new-target");
                assert!(error.message.contains("different identity or route"));
            } else {
                assert_eq!(kept.agent_id, original.agent_id);
                assert_eq!(kept.target, original.target);
                assert!(error.message.contains("same identity changed"));
            }
        } else {
            outcome.expect("unchanged or independently completed local removal remains successful");
            assert!(current.is_none());
            assert!(!warning);
        }
    }
}

// Uses its existing
// core(), registration(), relaycast(), names() helpers and DELETE capture.
#[tokio::test]
async fn cr19_roster_cleanup_rechecks_current_due_before_any_remote_delete() {
    for live_again in [true, false] {
        let (base, seen, _server) = relaycast(|method, _path, _key| {
            if method == "DELETE" {
                (204, String::new())
            } else {
                not_found()
            }
        });
        let (core, _home) = core(&base);
        core.store
            .update(|s| {
                let mut r = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                r.auto_activated = Some(true);
                s.registrations.push(r);
                s.tokens.insert("gone".into(), Secret::new("at_gone"));
            })
            .unwrap();
        // Old due name was sampled before this independent current write.
        let path = core
            .config
            .app_data_dir
            .join(crate::relay::app_store::STORE_FILE);
        let other = crate::relay::store::StoreHandle::open(path, &core.machine_prefix);
        if live_again {
            other
                .update_current(|s| s.registrations[0].missing_since = None)
                .unwrap();
        }
        core.unregister_archived("gone").await.unwrap();
        let deletes = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m == "DELETE")
            .count();
        if live_again {
            assert_eq!(
                deletes, 0,
                "fresh no-longer-due state must win before network"
            );
            assert_eq!(names(&core), ["gone"]);
            assert!(core
                .store
                .read(|s| s.registrations[0].missing_since.is_none()));
        } else {
            assert_eq!(
                deletes, 1,
                "an unchanged actually due automatic identity still leaves"
            );
            assert!(names(&core).is_empty());
        }
    }
}

#[tokio::test]
async fn cr19_current_due_removal_still_waits_for_actual_pending_refusal() {
    for pending in [true, false] {
        let (base, seen, _server) = relaycast(|method, _, _| {
            if method == "DELETE" {
                (204, String::new())
            } else {
                not_found()
            }
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let r = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                s.add(r, Secret::new("at_fixture"));
                if pending {
                    s.queue_refusal("refused-but-unsettled", "agent-gone");
                }
            })
            .unwrap();
        assert!(
            core.store.read(
                |s| crate::relay::agents::roster_publication::current_removal_due(
                    s,
                    &s.registrations[0],
                    &std::collections::HashSet::new(),
                    chrono::Utc::now()
                )
            ),
            "both branches genuinely satisfy current due criteria"
        );
        assert_eq!(
            core.store
                .read(|s| s.has_pending_refusal_for(&s.registrations[0])),
            pending
        );
        core.unregister_archived("gone").await.unwrap();
        let deletes = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m == "DELETE")
            .count();
        if pending {
            assert_eq!(deletes, 0, "due status must not bypass the refusal fence");
            assert_eq!(names(&core), ["gone"]);
            assert!(core.store.read(|s| s.has_pending_refusal("agent-gone")));
        } else {
            assert_eq!(
                deletes, 1,
                "matched due positive actually reaches remote cleanup"
            );
            assert!(names(&core).is_empty());
        }
        core.stop().await;
    }
}

// Reuses existing owned ephemeral loopback fake; no real provider/credential.
#[tokio::test]
async fn cr19_alias_cleanup_keeps_pre_effect_exact_and_final_local_pair_progress_safe() {
    use crate::relay::store::{AgentAlias, RetiredAlias, StoreHandle};
    type Hook = Box<dyn FnOnce() + Send>;
    fn alias(name: &str, id: &str) -> AgentAlias {
        AgentAlias {
            name: name.into(),
            agent_id: id.into(),
            token: Secret::new("at_public_test_alias"),
            registered_at: "2026-12-02T00:00:00Z".into(),
            gate: None,
        }
    }
    for phase in [
        "ordinary",
        "added",
        "remapped",
        "swapped-pairs",
        "active-to-retired",
        "retired-to-active",
        "replacement",
        "partial-failure",
    ] {
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, _key| {
            if method != "DELETE" {
                return not_found();
            }
            if path == "/v1/agents/alias-now" {
                if let Some(effect) = effect.lock().unwrap().take() {
                    effect();
                }
            }
            if phase == "partial-failure" && path == "/v1/agents/alias-old" {
                return (
                    503,
                    r#"{"ok":false,"error":{"code":"unavailable","message":"test"}}"#.into(),
                );
            }
            (204, String::new())
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let mut r = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                r.auto_activated = Some(true);
                r.alias = Some(alias("alias-now", "id-now"));
                r.retired_aliases = Some(vec![RetiredAlias {
                    alias: alias("alias-old", "id-old"),
                    retired_at: "2026-12-02T00:00:00Z".into(),
                }]);
                s.add(r, Secret::new("at_public_test_canonical"));
            })
            .unwrap();
        assert!(core.store.read(
            |s| crate::relay::agents::roster_publication::current_removal_due(
                s,
                &s.registrations[0],
                &std::collections::HashSet::new(),
                chrono::Utc::now()
            )
        ));
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if matches!(
            phase,
            "added"
                | "remapped"
                | "swapped-pairs"
                | "active-to-retired"
                | "retired-to-active"
                | "replacement"
        ) {
            *hook.lock().unwrap() = Some(Box::new(move || {
                other
                    .update_current(|s| {
                        let r = &mut s.registrations[0];
                        match phase {
                            "added" => r.retired_aliases.as_mut().unwrap().push(RetiredAlias {
                                alias: alias("alias-extra", "id-extra"),
                                retired_at: "2026-12-02T00:00:00Z".into(),
                            }),
                            "remapped" => {
                                r.alias.as_mut().unwrap().agent_id = "new-owner-id".into()
                            }
                            "active-to-retired" => {
                                let active = r.alias.take().unwrap();
                                r.retired_aliases
                                    .get_or_insert_with(Vec::new)
                                    .push(RetiredAlias {
                                        alias: active,
                                        retired_at: "2026-12-02T00:00:00Z".into(),
                                    });
                            }
                            "retired-to-active" => {
                                let promoted = r.retired_aliases.as_mut().unwrap().remove(0).alias;
                                r.alias = Some(promoted);
                            }
                            "replacement" => {
                                r.agent_id = "replacement-owner".into();
                                r.target.id = "replacement-target".into();
                            }
                            "swapped-pairs" => {
                                // Names and the SET of IDs remain the same. Only
                                // exact pairs expose this replacement.
                                r.alias.as_mut().unwrap().agent_id = "id-old".into();
                                r.retired_aliases.as_mut().unwrap()[0].alias.agent_id =
                                    "id-now".into();
                            }
                            _ => unreachable!(),
                        }
                    })
                    .unwrap();
            }));
        }
        let result = core.unregister_archived("gone").await;
        let deletes: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _, _)| method == "DELETE")
            .map(|(_, path, _)| path.clone())
            .collect();
        if phase == "partial-failure" {
            let error = result.expect_err("partial remote503 remains an upstream failure");
            assert_eq!(
                error.data.kind,
                crate::relay::protocol::ErrorKind::RelaycastUnreachable
            );
            assert!(error.data.retryable);
            assert_eq!(
                deletes.len(),
                2,
                "one failed DELETE only; a future pass must recheck identity before retry"
            );
            assert_eq!(
                deletes.first().map(String::as_str),
                Some("/v1/agents/alias-now")
            );
            assert_eq!(
                deletes
                    .iter()
                    .filter(|p| p.as_str() == "/v1/agents/alias-now")
                    .count(),
                1,
                "successful alias deletion is not repeated"
            );
            assert!(
                deletes.iter().skip(1).all(|p| p == "/v1/agents/alias-old"),
                "only the single failed alias attempt follows own successful cleanup"
            );
            core.store.read(|s| {
                let r = s.registration_named("gone").unwrap();
                assert!(
                    r.alias.is_none(),
                    "own successfully removed alias not resurrected"
                );
                assert_eq!(
                    r.retired_aliases.as_ref().unwrap()[0].alias.name,
                    "alias-old"
                );
                assert_eq!(
                    r.retired_aliases.as_ref().unwrap()[0].alias.agent_id,
                    "id-old"
                );
            });
        } else {
            if phase == "ordinary" {
                result.expect("own successful alias deletion remains healthy cleanup");
            } else {
                let error = result
                    .expect_err("post-effect added/remapped/replaced state is not healthy cleanup");
                assert_eq!(error.data.kind, crate::relay::protocol::ErrorKind::Busy);
                assert!(error.data.retryable);
                assert!(error
                    .message
                    .contains("Remote resources may already be removed"));
            }
            assert_eq!(
                deletes,
                if phase == "ordinary" {
                    vec![
                        "/v1/agents/alias-now",
                        "/v1/agents/alias-old",
                        "/v1/agents/gone",
                    ]
                } else {
                    vec!["/v1/agents/alias-now"]
                },
                "changed exact owner/role/pairs stop all later by-name DELETEs"
            );
            if phase == "ordinary" {
                assert!(
                    names(&core).is_empty(),
                    "own alias+retired cleanup must not strand canonical local registration"
                );
                assert!(core.store.read(|s| !s.tokens.contains_key("gone")));
            } else {
                assert!(
                    hook.lock().unwrap().is_none(),
                    "independent writer ran INSIDE first alias DELETE, before local forget"
                );
                assert_eq!(names(&core), ["gone"]);
                core.store.read(|s| {
                    let r = s.registration_named("gone").unwrap();
                    assert_eq!(
                        r.agent_id,
                        if phase == "replacement" {
                            "replacement-owner"
                        } else {
                            "agent-gone"
                        }
                    );
                    let active = r
                        .alias
                        .as_ref()
                        .map(|a| (a.name.as_str(), a.agent_id.as_str()));
                    let retired: Vec<_> = r
                        .retired()
                        .map(|a| (a.name.as_str(), a.agent_id.as_str()))
                        .collect();
                    let (expected_active, expected_retired) = match phase {
                        "added" => (
                            None,
                            vec![("alias-old", "id-old"), ("alias-extra", "id-extra")],
                        ),
                        "remapped" => (
                            Some(("alias-now", "new-owner-id")),
                            vec![("alias-old", "id-old")],
                        ),
                        "active-to-retired" => {
                            (None, vec![("alias-old", "id-old"), ("alias-now", "id-now")])
                        }
                        "retired-to-active" => (Some(("alias-old", "id-old")), vec![]),
                        "replacement" => {
                            (Some(("alias-now", "id-now")), vec![("alias-old", "id-old")])
                        }
                        "swapped-pairs" => {
                            (Some(("alias-now", "id-old")), vec![("alias-old", "id-now")])
                        }
                        _ => unreachable!(),
                    };
                    assert_eq!(active, expected_active);
                    assert_eq!(
                        retired, expected_retired,
                        "unattempted retired identities remain recorded"
                    );
                });
            }
        }
        core.stop().await;
    }
}

#[tokio::test]
async fn scoped_rotation_and_already_absent_launch_cleanup_keep_exact_current_authority() {
    use crate::relay::store::{AgentAlias, GateEnrolment, LaunchGate, StoreHandle};
    const CHILD: &str = "RELAY_D7_REMOVAL_SCOPE_CHILD";
    const WITNESS: &str = "RELAY_D7_REMOVAL_SCOPE_WITNESS";
    if std::env::var(CHILD).as_deref() != Ok("1") {
        let proof = tempfile::tempdir().unwrap();
        let witness = proof.path().join("completed-five-removal-cases");
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["relay::agents::roster_publication::rejected_keys::tests::scoped_rotation_and_already_absent_launch_cleanup_keep_exact_current_authority",
                "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1").env(WITNESS, &witness)
            .env_remove("SSL_CERT_FILE").env_remove("SSL_CERT_DIR")
            .kill_on_drop(true).spawn().unwrap();
        let status = match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
            Ok(status) => status.unwrap(),
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                panic!("exact removal child exceeded60s");
            }
        };
        assert!(status.success(), "isolated removal child failed");
        assert_eq!(std::fs::read(witness).unwrap(), b"completed:5");
        return;
    }
    assert!(std::env::var_os("SSL_CERT_FILE").is_none());
    assert!(std::env::var_os("SSL_CERT_DIR").is_none());
    type Hook = Box<dyn FnOnce() + Send>;
    // Control URL is credential scope copied by an actual same-agent key proof,
    // not permission to accept an arbitrary URL changed during a remote await.
    for phase in ["verified-rotation", "unverified-control-change"] {
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| match (method, key) {
            (_, OLD) => rejected(),
            ("GET", CURRENT) if path == "/v1/agents/gone" => agent("agent-gone", "gone"),
            ("DELETE", CURRENT) => {
                if path == "/v1/agents/alias-now" {
                    if let Some(effect) = effect.lock().unwrap().take() {
                        effect();
                    }
                }
                (204, String::new())
            }
            _ => not_found(),
        });
        let (core, _home) = core(&base);
        core.workspace.lock().unwrap().as_mut().unwrap().control_url =
            Some("https://proved-control.invalid".into());
        core.store
            .update_current(|s| {
                let mut r = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                r.control_url = Some("https://old-control.invalid".into());
                r.alias = Some(AgentAlias {
                    name: "alias-now".into(),
                    agent_id: "alias-id".into(),
                    token: Secret::new("at_public_alias"),
                    registered_at: "2026-12-03T00:00:00Z".into(),
                    gate: None,
                });
                s.add(r, Secret::new("at_gone"));
            })
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        *hook.lock().unwrap() = Some(Box::new(move || {
            if phase == "unverified-control-change" {
                other
                    .update_current(|s| {
                        s.registrations[0].control_url =
                            Some("https://unproved-control.invalid".into())
                    })
                    .unwrap();
            }
        }));
        let outcome = core.unregister_archived("gone").await;
        assert!(
            hook.lock().unwrap().is_none(),
            "{phase}: actual rotated alias DELETE hook must run"
        );
        core.stop().await;
        let calls = seen.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "GET" && p == "/v1/agents/gone" && k == CURRENT)
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "DELETE" && p == "/v1/agents/alias-now" && k == CURRENT)
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "DELETE" && p == "/v1/agents/gone" && k == CURRENT)
                .count(),
            usize::from(phase == "verified-rotation"),
            "{phase}: unverified route drift is fenced before canonical DELETE"
        );
        if phase == "verified-rotation" {
            outcome.unwrap();
            assert!(
                names(&core).is_empty(),
                "verified credential scope allows ordinary completed cleanup"
            );
        } else {
            let error = outcome.unwrap_err();
            assert_eq!(error.data.kind, ErrorKind::Busy);
            core.store.read(|s| {
                assert_eq!(
                    s.registrations[0].control_url.as_deref(),
                    Some("https://unproved-control.invalid")
                );
                assert_eq!(
                    s.registrations[0].alias.as_ref().unwrap().agent_id,
                    "alias-id"
                );
            });
        }
    }
    for phase in ["already-absent", "later-launch", "ordinary-present"] {
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            if method == "DELETE" && path.ends_with("/webhooks/rf_sub_0") {
                if let Some(effect) = effect.lock().unwrap().take() {
                    effect();
                }
                return (204, String::new());
            }
            match (method, key) {
                ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
                ("GET", _) => empty_list(),
                _ => (204, String::new()),
            }
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, CURRENT, &["acme/api#1"]);
        core.store.update_current(|s| {
            s.registrations[0].archived_at = Some("2026-12-02T00:00:00Z".into());
            s.registrations[0].spawn = Some(serde_json::from_value(serde_json::json!({
                "nodeID":"node", "nodeName":"desk", "invocationID":"old-invocation", "harness":"codex", "gateLaunch":true
            })).unwrap());
        }).unwrap();
        let held = LaunchGate {
            invocation_id: "old-invocation".into(),
            gate_url: base.clone(),
            agent_id: "old-held-actor".into(),
            token: Secret::new("rg_exact_old_launch"),
            gate: GateEnrolment {
                recovery: None,
                expires_at: "2099-01-01T00:00:00Z".into(),
                renew_at: "2098-01-01T00:00:00Z".into(),
            },
        };
        core.store.launch_gates(|g| {
            g.0.insert("gone".into(), held.clone());
        });
        let weak = Arc::downgrade(&core);
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        *hook.lock().unwrap() = Some(Box::new(move || {
            if phase != "ordinary-present" {
                other.update_current(|s| s.remove("gone")).unwrap();
            }
            if phase == "later-launch" {
                let mut later = held.clone();
                later.invocation_id = "later-invocation".into();
                later.agent_id = "later-actor".into();
                later.token = Secret::new("rg_later_launch");
                weak.upgrade().unwrap().store.launch_gates(|g| {
                    g.0.insert("gone".into(), later);
                });
            }
        }));
        let result = core.unregister_archived("gone").await;
        assert!(
            hook.lock().unwrap().is_none(),
            "{phase}: integration DELETE must interleave after preparation"
        );
        if phase == "later-launch" {
            assert_eq!(
                result.unwrap_err().data.kind,
                ErrorKind::Busy,
                "newer local launch is retained, not claimed as completed old teardown"
            );
        } else {
            result.unwrap();
        }
        core.stop().await;
        assert!(names(&core).is_empty(), "{phase}");
        let calls = seen.lock().unwrap();
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, _)| m == "DELETE" && p.ends_with("/webhooks/rf_sub_0"))
                .count(),
            1
        );
        let releases: Vec<_> = calls
            .iter()
            .filter(|(m, p, _)| m == "DELETE" && p == "/v1/agent")
            .collect();
        if phase == "later-launch" {
            assert!(releases.is_empty(), "never delete the newer invocation");
            core.store
                .read(|s| assert_eq!(s.launch_gates.0["gone"].invocation_id, "later-invocation"));
        } else {
            assert_eq!(
                releases.len(),
                1,
                "{phase}: exact old launch must be released"
            );
            assert_eq!(releases[0].2, "rg_exact_old_launch");
            assert!(core.store.read(|s| !s.launch_gates.0.contains_key("gone")));
        }
    }
    std::fs::write(std::env::var_os(WITNESS).unwrap(), b"completed:5").unwrap();
}

// Appended scoped child isolation; no process-wide trust mutation. The witness
// prevents an exact-selector typo/zero selected tests becoming a parent pass.
fn removal_scope_clean_roots(full_name: &str) -> bool {
    const CHILD: &str = "RELAY_REMOVAL_SCOPE_NEW_CHILD";
    const WITNESS: &str = "RELAY_REMOVAL_SCOPE_NEW_WITNESS";
    if std::env::var(CHILD).as_deref() == Ok("1") {
        return false;
    }
    let unsafe_roots = ["SSL_CERT_FILE", "SSL_CERT_DIR"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
    if !unsafe_roots {
        return false;
    }
    let home = tempfile::tempdir().unwrap();
    let witness = home.path().join("completed");
    let name = full_name.split_once("::").unwrap().1;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--test-threads=1"])
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR")
        .env(CHILD, "1")
        .env(WITNESS, &witness)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            let _ = child.wait();
            panic!("owned removal fixture child exceeded bound");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "isolated exact removal control failed");
    assert_eq!(std::fs::read(&witness).unwrap(), b"complete");
    true
}
fn removal_scope_child_complete() {
    if let Some(path) = std::env::var_os("RELAY_REMOVAL_SCOPE_NEW_WITNESS") {
        std::fs::write(path, b"complete").unwrap();
    }
}

#[tokio::test]
async fn archived_gate_cleanup_never_uses_a_replacement_token_and_keeps_same_owner_rotation() {
    use crate::relay::store::{GateEnrolment, StoreHandle};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "archived_gate_cleanup_never_uses_a_replacement_token_and_keeps_same_owner_rotation"
    )) {
        return;
    }
    for phase in ["before-first", "after401", "same-owner"] {
        let hook: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>> = Arc::default();
        let effect = hook.clone();
        let boundary: Arc<Mutex<Option<&'static str>>> = Arc::default();
        let observed_boundary = boundary.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            if method == "DELETE" && path == "/v1/agent" && key == "rg_original_fixture" {
                assert_ne!(
                    phase, "before-first",
                    "the pre-first replacement must fence this request entirely"
                );
                *observed_boundary.lock().unwrap() = Some("canonical401");
                if let Some(effect) = effect.lock().unwrap().take() {
                    effect();
                }
                return (
                    401,
                    r#"{"error":"relaygate_unauthenticated","message":"expired fixture"}"#.into(),
                );
            }
            match (method, key) {
                ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
                ("GET", _) => empty_list(),
                _ => (204, String::new()),
            }
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let mut row = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                row.archived_at = Some("2026-12-03T00:00:00Z".into());
                row.gate = Some(GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                });
                s.add(row, Secret::new("rg_original_fixture"));
            })
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    if phase != "same-owner" {
                        s.registrations[0].agent_id = "replacement-owner".into();
                    }
                    s.tokens.insert(
                        "gone".into(),
                        Secret::new(if phase == "same-owner" {
                            "rg_rotated_owned_fixture"
                        } else {
                            "rg_replacement_fixture"
                        }),
                    );
                })
                .unwrap();
        }));
        let result = if phase == "before-first" {
            // Gate registrations cannot use workspace-key integration cleanup:
            // key_for deliberately returns None. Instead hold the real renewal
            // lock, then poll the complete removal caller to its actual wait.
            // No other task or alias owns a lock in this fixture, and archive
            // preparation is synchronous before this renewal-lock boundary.
            let renewal = core.gate_locks.get("gone").lock_owned().await;
            let target = core.store.read(|s| s.registrations[0].target.key());
            let removal = core.unregister_archived("gone");
            tokio::pin!(removal);
            assert!(matches!(
                futures_util::poll!(&mut removal),
                std::task::Poll::Pending
            ));
            assert!(
                core.agent_locks.get("gone").try_lock_owned().is_err(),
                "actual removal owns its delivery guard"
            );
            assert!(
                core.target_locks.get(&target).try_lock_owned().is_err(),
                "actual removal owns its captured target guard"
            );
            assert!(
                seen.lock().unwrap().is_empty() && _server.accepted_count() == 0,
                "pre-first boundary precedes every HTTP request"
            );
            assert_eq!(
                core.store.read(|s| s.tokens["gone"].expose().to_string()),
                "rg_original_fixture"
            );
            *boundary.lock().unwrap() = Some("gate-renewal-lock");
            hook.lock()
                .unwrap()
                .take()
                .expect("one exact replacement at the witnessed pre-first boundary")();
            drop(renewal);
            removal.await
        } else {
            core.unregister_archived("gone").await
        };
        assert!(
            hook.lock().unwrap().is_none(),
            "{phase}: replacement/rotation action actually ran"
        );
        assert_eq!(
            *boundary.lock().unwrap(),
            Some(if phase == "before-first" {
                "gate-renewal-lock"
            } else {
                "canonical401"
            }),
            "{phase}: actual intended boundary, not a different hook"
        );
        let calls = seen.lock().unwrap().clone();
        let deletes: Vec<_> = calls
            .iter()
            .filter(|(m, p, _)| m == "DELETE" && p == "/v1/agent")
            .map(|(_, _, k)| k.as_str())
            .collect();
        if phase == "same-owner" {
            result.unwrap();
            assert_eq!(deletes, ["rg_original_fixture", "rg_rotated_owned_fixture"]);
            assert!(names(&core).is_empty());
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy);
            assert_eq!(
                deletes,
                if phase == "before-first" {
                    vec![]
                } else {
                    vec!["rg_original_fixture"]
                }
            );
            core.store.read(|s| {
                assert_eq!(s.registrations[0].agent_id, "replacement-owner");
                assert_eq!(s.tokens["gone"].expose(), "rg_replacement_fixture");
            });
        }
        assert!(
            calls
                .iter()
                .all(|(m, p, _)| !(m == "POST" && p == "/v1/register")),
            "a changed holder is not renewed; same-owner saved rotation needs no new registration"
        );
        assert!(deletes.iter().all(|key| *key != "rg_replacement_fixture"));
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[derive(Default)]
struct AbsentSpawnProbe(Mutex<Vec<crate::relay::store::Target>>);
impl crate::relay::spawn::launch::Spawner for AbsentSpawnProbe {
    fn available(&self) -> Vec<crate::relay::harness::HarnessId> {
        Vec::new()
    }
    fn launch(
        &self,
        _: &crate::relay::spawn::launch::Launch,
        _: crate::relay::spawn::launch::Started,
    ) -> Result<crate::relay::spawn::launch::Launched, crate::relay::spawn::launch::LaunchError>
    {
        Err(crate::relay::spawn::launch::LaunchError::Unavailable(
            "fixture never launches a process".into(),
        ))
    }
    fn alive(
        &self,
        _: &crate::relay::store::Target,
        _: Option<&crate::relay::spawn::launch::SpawnedProcess>,
    ) -> bool {
        true
    }
    fn stop(
        &self,
        target: &crate::relay::store::Target,
        _: Option<&crate::relay::spawn::launch::SpawnedProcess>,
    ) {
        self.0.lock().unwrap().push(target.clone());
    }
}

#[tokio::test]
async fn already_absent_gate_cleanup_finishes_sampled_aliases_and_only_old_spawn_teardown() {
    use crate::relay::store::{AgentAlias, GateEnrolment, LaunchGate, RetiredAlias, StoreHandle};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "already_absent_gate_cleanup_finishes_sampled_aliases_and_only_old_spawn_teardown"
    )) {
        return;
    }
    for phase in [
        "absent",
        "new-launch",
        "related-target",
        "related-agent",
        "unrelated",
        "before-absent",
        "before-related",
    ] {
        let before_gate = phase.starts_with("before-");
        let later = !matches!(phase, "absent" | "unrelated" | "before-absent");
        let hook: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, _| {
            if method == "DELETE" && path == "/v1/agent" {
                if let Some(effect) = effect.lock().unwrap().take() {
                    effect();
                }
            }
            (204, String::new())
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let stopped = Arc::new(AbsentSpawnProbe::default());
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                spawner: stopped.clone(),
                ..Default::default()
            },
        );
        let mut owner = registration("gone", "old-target", &base);
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.gate = Some(GateEnrolment {
            recovery: None,
            expires_at: "2099-01-01T00:00:00Z".into(),
            renew_at: "2098-01-01T00:00:00Z".into(),
        });
        owner.spawn = Some(serde_json::from_value(serde_json::json!({"nodeID":"node","nodeName":"desk","invocationID":"old-invocation","harness":"codex"})).unwrap());
        let alias = |name: &str, id: &str, token: &str| AgentAlias {
            name: name.into(),
            agent_id: id.into(),
            token: Secret::new(token),
            registered_at: "2026-12-03T00:00:00Z".into(),
            gate: None,
        };
        owner.alias = Some(alias("old-active", "active-id", "rg_active_fixture"));
        owner.retired_aliases = Some(vec![RetiredAlias {
            alias: alias("old-retired", "retired-id", "rg_retired_fixture"),
            retired_at: "2026-12-03T00:00:00Z".into(),
        }]);
        core.store
            .update_current(|s| {
                s.add(owner.clone(), Secret::new("rg_canonical_fixture"));
            })
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let weak = Arc::downgrade(&core);
        let captured_owner = owner.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    s.remove("gone");
                    if matches!(
                        phase,
                        "related-target" | "related-agent" | "unrelated" | "before-related"
                    ) {
                        let mut next = registration(
                            "new-related",
                            "different-target",
                            &captured_owner.base_url,
                        );
                        next.workspace_key = captured_owner.workspace_key.clone();
                        if matches!(phase, "related-target" | "before-related") {
                            next.target = captured_owner.target.clone();
                        }
                        if phase == "related-agent" {
                            next.agent_id = captured_owner.agent_id.clone();
                        }
                        s.add(next, Secret::new("at_new_related"));
                    }
                })
                .unwrap();
            if phase == "new-launch" {
                weak.upgrade().unwrap().store.launch_gates(|g| {
                    g.0.insert(
                        "gone".into(),
                        LaunchGate {
                            invocation_id: "newer-invocation".into(),
                            gate_url: "https://later.invalid".into(),
                            agent_id: "newer-actor".into(),
                            token: Secret::new("rg_newer_fixture"),
                            gate: GateEnrolment {
                                recovery: None,
                                expires_at: "2099-01-01T00:00:00Z".into(),
                                renew_at: "2098-01-01T00:00:00Z".into(),
                            },
                        },
                    );
                });
            }
        }));
        let result = if before_gate {
            let held = core.gate_locks.get("gone").lock_owned().await;
            let cleanup = core.unregister_archived("gone");
            tokio::pin!(cleanup);
            assert!(matches!(
                futures_util::poll!(&mut cleanup),
                std::task::Poll::Pending
            ));
            assert!(core.agent_locks.get("gone").try_lock_owned().is_err());
            assert!(core
                .target_locks
                .get(&owner.target.key())
                .try_lock_owned()
                .is_err());
            assert!(
                seen.lock().unwrap().is_empty() && _server.accepted_count() == 0,
                "actual Gate-lock wait precedes all HTTP"
            );
            hook.lock().unwrap().take().unwrap()();
            drop(held);
            cleanup.await
        } else {
            core.unregister_archived("gone").await
        };
        assert!(
            hook.lock().unwrap().is_none(),
            "actual selected Gate wait or canonical DELETE boundary removed the row on another handle"
        );
        if later {
            assert!(
                matches!(&result, Err(error) if error.data.kind == ErrorKind::Busy),
                "{phase}: a current related owner or launch must refuse cleanup: {result:?}"
            );
        } else {
            assert!(
                result.is_ok(),
                "{phase}: exact captured-owner cleanup should finish: {result:?}"
            );
        }
        let calls: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p, _)| m == "DELETE" && p == "/v1/agent")
            .map(|(_, _, k)| k.clone())
            .collect();
        assert_eq!(
            calls,
            if phase == "before-related" {
                vec![]
            } else if matches!(phase, "new-launch" | "related-target" | "related-agent") {
                // The canonical DELETE ran before the hook changed scope.
                // The fresh pre-alias guard must then refuse every next effect.
                vec!["rg_canonical_fixture"]
            } else if before_gate {
                vec!["rg_active_fixture", "rg_retired_fixture"]
            } else {
                vec![
                    "rg_canonical_fixture",
                    "rg_active_fixture",
                    "rg_retired_fixture",
                ]
            },
            "{phase}: exact alias effects must respect the fresh post-canonical owner/launch boundary"
        );
        assert_eq!(
            stopped.0.lock().unwrap().as_slice(),
            if later {
                &[][..]
            } else {
                std::slice::from_ref(&owner.target)
            },
            "{phase}: never stop by a reused name or forget newer invocation"
        );
        if phase == "new-launch" {
            core.store
                .read(|s| assert_eq!(s.launch_gates.0["gone"].invocation_id, "newer-invocation"));
        }
        if matches!(
            phase,
            "related-target" | "related-agent" | "unrelated" | "before-related"
        ) {
            let current = StoreHandle::open(core.store.path(), &core.machine_prefix);
            assert!(
                current.read(|s| s.registration_named("new-related").is_some()
                    && s.tokens.get("new-related") == Some(&Secret::new("at_new_related")))
            );
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn ordinary_removal_requires_explicit_unit_confirmation_and_keeps_status_controls() {
    use crate::relay::store::StoreHandle;
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "ordinary_removal_requires_explicit_unit_confirmation_and_keeps_status_controls"
    )) {
        return;
    }
    for (phase, status, body, confirmed) in [
        ("missing-data", 200, r#"{"ok":true}"#, false),
        (
            "object-data",
            200,
            r#"{"ok":true,"data":{"deleted":true}}"#,
            false,
        ),
        ("array-data", 200, r#"{"ok":true,"data":[]}"#, false),
        ("bool-data", 200, r#"{"ok":true,"data":true}"#, false),
        ("string-data", 200, r#"{"ok":true,"data":"deleted"}"#, false),
        ("number-data", 200, r#"{"ok":true,"data":1}"#, false),
        ("canonical-unit", 200, r#"{"ok":true,"data":null}"#, true),
        ("no-content", 204, "", true),
        (
            "already-absent",
            404,
            r#"{"ok":false,"error":{"code":"agent_not_found","message":"gone"}}"#,
            true,
        ),
    ] {
        let (base, seen, _server) = relaycast(move |method, path, key| {
            assert_eq!(
                (method, path, key),
                ("DELETE", "/v1/agents/gone", CURRENT),
                "{phase}: exact owned canonical request"
            );
            (status, body.into())
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let mut row = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                row.workspace_key = Some(Secret::new(CURRENT));
                s.add(row, Secret::new("at_delete_confirmation_fixture"));
            })
            .unwrap();
        // A saved row with no machinePrefix is normalized by the next fresh
        // Store read. Complete that ordinary migration BEFORE the baseline,
        // then require exact current AND reopened row/token preservation.
        core.store.update_current(|_| ()).unwrap();
        let baseline = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let original = baseline.read(|s| s.registrations[0].clone());
        let original_token = baseline.read(|s| s.tokens.get("gone").cloned().unwrap());
        assert_eq!(
            core.store.read(|s| s.registrations.clone()),
            vec![original.clone()]
        );
        let result = core.unregister_archived("gone").await;
        assert_eq!(
            result.is_ok(),
            confirmed,
            "{phase}: confirmation disposition"
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into())],
            "{phase}: exactly one real HTTP attempt, no retry/proof fallback"
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if confirmed {
            assert!(
                core.store.read(|s| s.registrations.is_empty()),
                "{phase}: completed local removal"
            );
            assert!(
                reopened.read(|s| s.registrations.is_empty()),
                "{phase}: durable completed local removal"
            );
        } else {
            assert_eq!(
                core.store.read(|s| s.registrations.clone()),
                vec![original.clone()],
                "{phase}: malformed positive cannot drop/change current registration"
            );
            assert_eq!(
                reopened.read(|s| s.registrations.clone()),
                vec![original],
                "{phase}: malformed positive retains durable registration"
            );
            assert!(
                reopened.read(|s| s
                    .tokens
                    .get("gone")
                    .is_some_and(|token| token == &original_token)),
                "{phase}: malformed positive retains exact owner credential"
            );
            assert_eq!(
                core.store.read(|s| s.tokens.get("gone").cloned()),
                Some(original_token),
                "{phase}: current owner credential is identical too"
            );
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn b66_integration_key_proof_carries_only_verified_credential_progress_to_removal() {
    use crate::relay::store::StoreHandle;
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "b66_integration_key_proof_carries_only_verified_credential_progress_to_removal"
    )) {
        return;
    }
    for phase in [
        "verified",
        "replacement-during-proof",
        "target-during-proof",
        "unproved-control-after-integration",
    ] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let boundary: Arc<Mutex<Option<&'static str>>> = Arc::default();
        let observed = boundary.clone();
        let subscriptions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let subscription_hits = subscriptions.clone();
        let at_proof = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        let proof_boundary = at_proof.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            if method == "DELETE" && path.ends_with("/webhooks/rf_sub_0") && key == RELAYFILE {
                subscription_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            if key == OLD {
                return rejected();
            }
            if method == "GET" && path == "/v1/agents/gone" && key == CURRENT {
                if matches!(phase, "replacement-during-proof" | "target-during-proof") {
                    // Capture actual completed/entered subscription attempts
                    // BEFORE the independently changed proof scope.
                    proof_boundary.store(
                        subscription_hits.load(std::sync::atomic::Ordering::SeqCst),
                        std::sync::atomic::Ordering::SeqCst,
                    );
                    *observed.lock().unwrap() = Some("current-key-proof-GET");
                    effect
                        .lock()
                        .unwrap()
                        .take()
                        .expect("exact one proof boundary")();
                }
                return agent("agent-gone", "gone");
            }
            if method == "DELETE"
                && path.ends_with("/webhooks/rf_sub_0")
                && key == RELAYFILE
                && phase == "unproved-control-after-integration"
            {
                *observed.lock().unwrap() = Some("relayfile-subscription-DELETE");
                effect
                    .lock()
                    .unwrap()
                    .take()
                    .expect("exact one subscription boundary")();
            }
            match (method, key) {
                ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
                ("GET", CURRENT) => empty_list(),
                _ => (204, String::new()),
            }
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, OLD, &["acme/api#1"]);
        core.workspace.lock().unwrap().as_mut().unwrap().control_url =
            Some("https://verified-control.invalid".into());
        core.store
            .update_current(|s| {
                s.registrations[0].control_url = Some("https://original-control.invalid".into())
            })
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let changed_state: Arc<Mutex<Option<(Registration, Option<Secret>)>>> = Arc::default();
        let mutation_snapshot = changed_state.clone();
        if phase != "verified" {
            *hook.lock().unwrap() = Some(Box::new(move || {
                other
                    .update_current(|s| match phase {
                        "replacement-during-proof" => {
                            s.registrations[0].agent_id = "replacement-agent".into()
                        }
                        "target-during-proof" => {
                            s.registrations[0].target.id =
                                "00000000-0000-4000-8000-000000000099".into()
                        }
                        "unproved-control-after-integration" => {
                            s.registrations[0].control_url =
                                Some("https://unproved-control.invalid".into())
                        }
                        _ => unreachable!(),
                    })
                    .unwrap();
                *mutation_snapshot.lock().unwrap() = Some(
                    other.read(|s| (s.registrations[0].clone(), s.tokens.get("gone").cloned())),
                );
            }));
        }
        let result = core.unregister_archived("gone").await;
        let calls = seen.lock().unwrap().clone();
        let canonical = calls
            .iter()
            .filter(|(m, p, k)| m == "DELETE" && p == "/v1/agents/gone" && k == CURRENT)
            .count();
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "GET" && p == "/v1/agents/gone" && k == CURRENT)
                .count(),
            1,
            "{phase}: actual immutable-agent key proof ran"
        );
        let subscription_total = calls
            .iter()
            .filter(|(m, p, k)| {
                m == "DELETE" && p.ends_with("/webhooks/rf_sub_0") && k == RELAYFILE
            })
            .count();
        assert_eq!(
            subscription_total,
            subscriptions.load(std::sync::atomic::Ordering::SeqCst),
            "raw completed-request log and actual responder agree"
        );
        if matches!(phase, "replacement-during-proof" | "target-during-proof") {
            let prior = at_proof.load(std::sync::atomic::Ordering::SeqCst);
            assert_ne!(prior, usize::MAX, "actual proof boundary must be observed");
            assert_eq!(subscription_total, prior,
                "{phase}: no integration DELETE may begin after the captured owner/target changed; pre-proof={prior}, total={subscription_total}");
        } else {
            assert_eq!(
                subscription_total, 1,
                "{phase}: actual positive integration progress"
            );
        }
        if phase == "verified" {
            result.unwrap();
            assert_eq!(canonical, 1);
            assert!(names(&core).is_empty());
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy);
            assert_eq!(canonical, 0, "{phase}: independent scope is never adopted");
            assert!(hook.lock().unwrap().is_none());
            assert_eq!(
                *boundary.lock().unwrap(),
                Some(if phase == "unproved-control-after-integration" {
                    "relayfile-subscription-DELETE"
                } else {
                    "current-key-proof-GET"
                })
            );
            let (expected_row, expected_token) = changed_state
                .lock()
                .unwrap()
                .clone()
                .expect("actual mutation captured its complete durable successor");
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            assert_eq!(
                reopened.read(|s| s.registration_named("gone").cloned()),
                Some(expected_row.clone()),
                "{phase}: complete current disk row is not overwritten by cached proof/cleanup"
            );
            assert_eq!(
                reopened.read(|s| s.tokens.get("gone").cloned()),
                expected_token,
                "{phase}: current disk credential is preserved"
            );
            let current = core.store.read(|s| s.registrations[0].clone());
            assert_eq!(
                current, expected_row,
                "{phase}: handle and reopened disk agree on exact changed subject"
            );
            match phase {
                "replacement-during-proof" => assert_eq!(current.agent_id, "replacement-agent"),
                "target-during-proof" => assert!(current.target.id.ends_with("99")),
                _ => assert_eq!(
                    current.control_url.as_deref(),
                    Some("https://unproved-control.invalid")
                ),
            };
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn b66_fresh_rotation_preserves_concurrent_metadata_and_accepts_prior_same_subject_proof() {
    use crate::relay::store::StoreHandle;
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "b66_fresh_rotation_preserves_concurrent_metadata_and_accepts_prior_same_subject_proof"
    )) {
        return;
    }
    for already_rotated in [false, true] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            assert_eq!((method, path, key), ("GET", "/v1/agents/gone", CURRENT));
            effect
                .lock()
                .unwrap()
                .take()
                .expect("actual proof GET hook")();
            agent("agent-gone", "gone")
        });
        let (core, _home) = core(&base);
        stranded(&core, &base);
        core.workspace.lock().unwrap().as_mut().unwrap().control_url =
            Some("https://verified-control.invalid".into());
        let captured = core
            .store
            .read(|s| s.registration_named("gone").unwrap().clone());
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let rotate_base = base.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    s.registrations
                        .iter_mut()
                        .find(|r| r.name == "gone")
                        .unwrap()
                        .title = "fresh concurrent title".into();
                    if already_rotated {
                        s.rotate_workspace_key(
                            &rotate_base,
                            &Secret::new(OLD),
                            &Secret::new(CURRENT),
                            Some("https://verified-control.invalid"),
                        );
                    }
                })
                .unwrap();
        }));
        assert_eq!(
            core.prove_rejected_saved_key(&captured, &Secret::new(OLD))
                .await,
            super::KeyProof::Current {
                key: Secret::new(CURRENT),
                control_url: Some("https://verified-control.invalid".into())
            }
        );
        assert!(hook.lock().unwrap().is_none());
        assert_eq!(seen.lock().unwrap().len(), 1);
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        reopened.read(|s| {
            let row = s.registration_named("gone").unwrap();
            assert_eq!(row.title, "fresh concurrent title");
            assert_eq!(row.agent_id, captured.agent_id);
            assert_eq!(row.target, captured.target);
            assert_eq!(row.workspace_key, Some(Secret::new(CURRENT)));
            assert_eq!(
                row.control_url.as_deref(),
                Some("https://verified-control.invalid")
            );
            assert_eq!(
                s.registration_named("kept").unwrap().workspace_key,
                Some(Secret::new(CURRENT)),
                "same-workspace saved copies still rotate"
            );
        });
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn b66_absent_integration_metadata_is_only_a_leaving_noop_and_related_target_stays_closed() {
    use crate::relay::store::{GateEnrolment, LaunchGate, StoreHandle};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "b66_absent_integration_metadata_is_only_a_leaving_noop_and_related_target_stays_closed"
    )) {
        return;
    }
    for related in [false, true] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            if method == "DELETE" && path.ends_with("/webhooks/rf_sub_0") && key == RELAYFILE {
                effect
                    .lock()
                    .unwrap()
                    .take()
                    .expect("actual subscription DELETE boundary")();
            }
            match (method, key) {
                ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
                ("GET", _) => empty_list(),
                _ => (204, String::new()),
            }
        });
        let (template, home) = core_with_relayfile(&base);
        let spawner = Arc::new(AbsentSpawnProbe::default());
        let (core, _) = Core::with_plugins(
            template.config.clone(),
            crate::relay::daemon::Plugins {
                cloud: Arc::new(RelayfileCloud { base: base.clone() }),
                spawner: spawner.clone(),
                ..Default::default()
            },
        );
        *core.workspace.lock().unwrap() = template.workspace();
        drop(template);
        integrated(&core, &base, CURRENT, &["acme/api#1"]);
        core.store.update_current(|s|{
            // Match the established archived-launch removal fixture. Missing
            // alone cannot remove a spawned session with no seen-ended proof.
            s.registrations[0].archived_at=Some("2026-12-02T00:00:00Z".into());
            s.registrations[0].spawn=Some(serde_json::from_value(serde_json::json!({"nodeID":"node","nodeName":"desk","invocationID":"old-absent","harness":"codex","gateLaunch":true})).unwrap());
            assert!(crate::relay::agents::roster_publication::current_removal_due(
                s, &s.registrations[0], &std::collections::HashSet::new(), chrono::Utc::now()
            ), "actual archived-removal eligibility is established before this journey");
            assert!(!s.has_pending_refusal_for(&s.registrations[0]));
        }).unwrap();
        core.store.launch_gates(|g| {
            g.0.insert(
                "gone".into(),
                LaunchGate {
                    invocation_id: "old-absent".into(),
                    gate_url: base.clone(),
                    agent_id: "old-launch-agent".into(),
                    token: Secret::new("rg_old_absent_fixture"),
                    gate: GateEnrolment {
                        recovery: None,
                        expires_at: "2099-01-01T00:00:00Z".into(),
                        renew_at: "2098-01-01T00:00:00Z".into(),
                    },
                },
            );
        });
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let changed: Arc<Mutex<Option<Registration>>> = Arc::default();
        let mutation = changed.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    let mut old = s.registration_named("gone").unwrap().clone();
                    s.remove("gone");
                    if related {
                        old.name = "new-related".into();
                        old.agent_id = "new-related-id".into();
                        old.spawn.as_mut().unwrap().invocation_id = "new-invocation".into();
                        s.add(old, Secret::new("at_new_related_fixture"));
                    }
                })
                .unwrap();
            *mutation.lock().unwrap() =
                other.read(|s| s.registration_named("new-related").cloned());
        }));
        let result = core.unregister_archived("gone").await;
        assert!(hook.lock().unwrap().is_none(),
            "related={related}: eligible cleanup must reach actual subscription DELETE; error_kind={:?}",
            result.as_ref().err().map(|error| &error.data.kind));
        let calls = seen.lock().unwrap().clone();
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "DELETE"
                    && p.ends_with("/webhooks/rf_sub_0")
                    && k == RELAYFILE)
                .count(),
            1
        );
        let released = calls
            .iter()
            .filter(|(m, p, k)| m == "DELETE" && p == "/v1/agent" && k == "rg_old_absent_fixture")
            .count();
        let stopped = spawner.0.lock().unwrap().len();
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if related {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy);
            assert_eq!(released, 0);
            assert_eq!(stopped, 0);
            assert_eq!(
                reopened.read(|s| s.registration_named("new-related").cloned()),
                *changed.lock().unwrap(),
                "related current row is not replaced or cleared"
            );
            assert!(
                core.store.launch_gates(|g| g.0.contains_key("gone")),
                "absence is not inferred over a related current target"
            );
        } else {
            result.unwrap();
            assert_eq!(released, 1);
            assert_eq!(stopped, 1, "ordinary exact old teardown remains reachable");
            assert!(reopened.read(|s| s.registrations.is_empty()));
            assert!(!core.store.launch_gates(|g| g.0.contains_key("gone")));
        }
        core.stop().await;
        drop(home);
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn unsubscribe_keeps_its_pre_effect_owner_across_actual_delete_and_same_handle_refresh() {
    use crate::relay::store::StoreHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "unsubscribe_keeps_its_pre_effect_owner_across_actual_delete_and_same_handle_refresh"
    )) {
        return;
    }
    for phase in [
        "current",
        "before-pending-title",
        "before-pending-replacement",
        "during-delete-title",
        "during-delete-replacement",
        "during-delete-entry",
        "during-delete-token",
        "absent-leaving",
    ] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let actual_hits = Arc::new(AtomicUsize::new(0));
        let effect = hook.clone();
        let hit = actual_hits.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            if method == "DELETE" && path.ends_with("/webhooks/rf_sub_0") && key == RELAYFILE {
                hit.fetch_add(1, Ordering::SeqCst);
                effect
                    .lock()
                    .unwrap()
                    .take()
                    .expect("actual captured subscription DELETE")();
            }
            match (method, key) {
                ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
                ("GET", _) => empty_list(),
                _ => (204, String::new()),
            }
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, CURRENT, &["acme/api#1"]);
        core.store.update_current(|_| ()).unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let changed: Arc<
            Mutex<
                Option<(
                    Vec<Registration>,
                    std::collections::BTreeMap<String, Secret>,
                )>,
            >,
        > = Arc::default();
        let preserved = changed.clone();
        let refreshed = core.clone();
        let mutate = move || {
            other
                .update_current(|s| {
                    if phase == "absent-leaving" {
                        s.remove("gone");
                    } else if phase != "current" {
                        let row = s
                            .registrations
                            .iter_mut()
                            .find(|r| r.name == "gone")
                            .unwrap();
                        if phase.ends_with("replacement") {
                            row.agent_id = "replacement-agent".into();
                            row.target.id = "00000000-0000-4000-8000-000000000099".into();
                            row.control_url = Some("https://replacement-control.invalid".into());
                        } else if phase.ends_with("entry") {
                            row.integrations.as_mut().unwrap()[0].resource = "fresh/owner#2".into();
                            row.integrations.as_mut().unwrap()[0].ready = Some(true);
                        } else if phase.ends_with("token") {
                            s.tokens
                                .insert("gone".into(), Secret::new("at_replacement_fixture"));
                        } else {
                            row.title = "concurrent current title".into();
                        }
                    }
                })
                .unwrap();
            // Model the reported boundary exactly: the SAME Core adopts a
            // concurrent handle's row during the remote await, before return.
            refreshed.store.update_current(|_| ()).unwrap();
            *preserved.lock().unwrap() = Some(
                refreshed
                    .store
                    .read(|s| (s.registrations.clone(), s.tokens.clone())),
            );
        };
        let before_pending = phase.starts_with("before-pending");
        if before_pending {
            // Leave this Core's cache stale: the fresh pending-entry decision
            // must detect another handle's changed row before remote work.
            other_before_pending_mutation(&core, phase);
            let fresh = StoreHandle::open(core.store.path(), &core.machine_prefix);
            *changed.lock().unwrap() =
                Some(fresh.read(|s| (s.registrations.clone(), s.tokens.clone())));
            // Drop the unused hook capture without invoking any remote effect.
            drop(mutate);
        } else {
            *hook.lock().unwrap() = Some(Box::new(mutate));
        }
        let result = core
            .unsubscribe_integration_held("gone", "github", "acme/api#1", phase == "absent-leaving")
            .await;
        let calls = seen.lock().unwrap().clone();
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if phase == "current" {
            assert!(
                result.is_ok(),
                "{phase}: {:?}",
                result.err().map(|e| e.data.kind)
            );
            assert_eq!(actual_hits.load(Ordering::SeqCst), 1);
            reopened.read(|s| {
                let owner = s.registration_named("gone").unwrap();
                assert!(!owner.has_integrations());
                assert_eq!(
                    owner.integration_channel_name.as_deref(),
                    Some("agent-events-gone")
                );
                assert_eq!(s.tokens.get("gone"), Some(&Secret::new("at_gone")));
            });
            assert!(
                calls.iter().any(|(m, _, k)| m != "GET" && k == "at_gone"),
                "unchanged owner really leaves with its captured agent token"
            );
        } else if phase == "absent-leaving" {
            assert!(
                result.is_ok(),
                "complete absence is a leaving metadata-only noop"
            );
            assert_eq!(actual_hits.load(Ordering::SeqCst), 1);
            assert!(reopened.read(|s| s.registrations.is_empty()));
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            assert_eq!(
                actual_hits.load(Ordering::SeqCst),
                if before_pending { 0 } else { 1 },
                "{phase}"
            );
            assert_eq!(
                reopened.read(|s| (s.registrations.clone(), s.tokens.clone())),
                changed.lock().unwrap().clone().unwrap(),
                "{phase}: full durable current owner retained"
            );
            assert!(
                !calls
                    .iter()
                    .any(|(_, _, k)| k == "at_replacement_fixture" || k == "at_gone"),
                "{phase}: no old or replacement agent token borrowed for channel leave"
            );
            if before_pending {
                assert!(
                    calls.is_empty() && _server.accepted_count() == 0,
                    "no remote work before a successful pending CAS"
                );
            }
        }
        assert!(
            hook.lock().unwrap().is_none(),
            "{phase}: no unhit remote boundary control"
        );
        core.stop().await;
    }
    removal_scope_child_complete();
}

// Explicitly modify disk without refreshing this Core: this is the separate
// pre-pending-save race, before any relayfile credential/list/delete await.
fn other_before_pending_mutation(core: &Core, phase: &str) {
    let other = crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix);
    other
        .update_current(|s| {
            let row = s
                .registrations
                .iter_mut()
                .find(|r| r.name == "gone")
                .unwrap();
            if phase.ends_with("replacement") {
                row.agent_id = "before-pending-replacement".into();
                row.target.id = "00000000-0000-4000-8000-000000000098".into();
            } else {
                row.title = "before-pending concurrent title".into();
            }
        })
        .unwrap();
}

// Independent expected lineage: capture the actual held generation before
// rollback, require its uncompleted state, and flip only that generation's
// receipt. Do not call the production rollback helper or erase this metadata.
fn rolled_back_removal_revision_for_test(
    held: &crate::relay::store::Integration,
) -> serde_json::Value {
    let revision = serde_json::to_value(
        held.removal_cleanup_revision
            .as_ref()
            .expect("actual removal hold minted a revision"),
    )
    .unwrap();
    let id = revision["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .expect("held generation has a nonempty identity");
    assert_eq!(revision, serde_json::json!({"id": id, "rolledBack": false}));
    serde_json::json!({"id": id, "rolledBack": true})
}

#[tokio::test]
async fn archived_integration_deletes_recheck_current_eligibility_after_discovery_and_each_effect()
{
    use crate::relay::store::StoreHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "archived_integration_deletes_recheck_current_eligibility_after_discovery_and_each_effect"
    )) {
        return;
    }
    for boundary in ["discovery", "after-cloud-delete"] {
        for phase in [
            "due",
            "revived",
            "pending-refusal",
            "replacement",
            "entry-edit",
            "channel-edit",
            "fallback-key",
        ] {
            type Hook = Box<dyn FnOnce() + Send>;
            let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
            let hits = Arc::new(AtomicUsize::new(0));
            let effect = hook.clone();
            let hit = hits.clone();
            let (base, seen, _server) = relaycast(move |method, path, key| {
                let selected = if boundary == "discovery" {
                    method == "GET" && key == CURRENT
                } else {
                    method == "DELETE" && key == RELAYFILE && path.ends_with("/webhooks/rf_sub_0")
                };
                if selected {
                    if let Some(change) = effect.lock().unwrap().take() {
                        hit.fetch_add(1, Ordering::SeqCst);
                        change();
                    }
                }
                match (method, key) {
                    ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
                    ("GET", _) => empty_list(),
                    _ => (204, String::new()),
                }
            });
            let (core, _home) = core_with_relayfile(&base);
            integrated(&core, &base, CURRENT, &["acme/api#1"]);
            core.store
                .update_current(|s| {
                    if phase == "fallback-key" {
                        s.registrations[0].workspace_key = None;
                    }
                    let entry = &mut s.registrations[0].integrations.as_mut().unwrap()[0];
                    entry.subscription_id = Some("outbound_0".into());
                    entry.webhook_id = Some("hook_0".into());
                    let owner = s.registration_named("gone").unwrap();
                    assert!(
                        crate::relay::agents::roster_publication::current_removal_due(
                            s,
                            owner,
                            &std::collections::HashSet::new(),
                            chrono::Utc::now()
                        )
                    );
                })
                .unwrap();
            let original_cleanup_bits = core.store.read(|s| {
                let entry = &s
                    .registration_named("gone")
                    .unwrap()
                    .integrations
                    .as_ref()
                    .unwrap()[0];
                (entry.ready, entry.removal_cleanup)
            });
            assert_eq!(
                original_cleanup_bits.1, None,
                "legacy cleanup provenance starts unknown"
            );
            let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
            let refreshed = core.clone();
            let changed: Arc<
                Mutex<
                    Option<(
                        Vec<Registration>,
                        std::collections::BTreeMap<String, Secret>,
                    )>,
                >,
            > = Arc::default();
            let exact = changed.clone();
            *hook.lock().unwrap() = Some(Box::new(move || {
                other
                    .update_current(|s| match phase {
                        "revived" => {
                            let row = s
                                .registrations
                                .iter_mut()
                                .find(|r| r.name == "gone")
                                .unwrap();
                            row.archived_at = None;
                            row.missing_since = None;
                        }
                        "pending-refusal" => s.queue_refusal("new-pending-refusal", "agent-gone"),
                        "entry-edit" => {
                            s.registrations
                                .iter_mut()
                                .find(|r| r.name == "gone")
                                .unwrap()
                                .integrations
                                .as_mut()
                                .unwrap()[0]
                                .subscription_id = Some("new-current-resource".into());
                        }
                        "channel-edit" => {
                            s.registrations
                                .iter_mut()
                                .find(|r| r.name == "gone")
                                .unwrap()
                                .integration_channel_id = Some("new-current-channel".into());
                        }
                        "replacement" => {
                            let row = s
                                .registrations
                                .iter_mut()
                                .find(|r| r.name == "gone")
                                .unwrap();
                            row.agent_id = "new-owner".into();
                            row.target.id = "00000000-0000-4000-8000-000000000099".into();
                        }
                        _ => {}
                    })
                    .unwrap();
                if phase == "fallback-key" {
                    refreshed.workspace.lock().unwrap().as_mut().unwrap().key =
                        Secret::new("rk_effective_rotated_fixture");
                }
                refreshed.store.update_current(|_| ()).unwrap();
                refreshed.store.read(|s| {
                    let row = s.registration_named("gone").unwrap();
                    if phase == "revived" {
                        assert!(
                            !crate::relay::agents::roster_publication::current_removal_due(
                                s,
                                row,
                                &std::collections::HashSet::new(),
                                chrono::Utc::now()
                            )
                        );
                    }
                    if phase == "pending-refusal" {
                        assert!(s.has_pending_refusal_for(row));
                    }
                    *exact.lock().unwrap() = Some((s.registrations.clone(), s.tokens.clone()));
                });
            }));
            let result = core.unregister_archived("gone").await;
            assert!(hook.lock().unwrap().is_none());
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "{boundary}/{phase}: actual await boundary hit"
            );
            let deletes: Vec<_> = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|(m, _, _)| m == "DELETE")
                .cloned()
                .collect();
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            if phase == "due" {
                assert!(
                    result.is_ok(),
                    "{boundary}/{phase}: own last-entry cleanup must pass the next exact resource fence: {result:?}"
                );
                assert!(reopened.read(|s| s.registration_named("gone").is_none()));
                let expected = [
                    ("/webhooks/rf_sub_0", RELAYFILE),
                    ("/subscriptions/outbound_0", CURRENT),
                    ("/webhooks/hook_0", CURRENT),
                    ("/channels/agent-events-gone", CURRENT),
                    ("/agents/gone", CURRENT),
                ];
                assert_eq!(
                    deletes.len(), expected.len(),
                    "{boundary}/{phase}: exactly the captured resources and canonical agent are removed"
                );
                for ((_, path, key), (suffix, expected_key)) in deletes.iter().zip(expected) {
                    assert!(
                        path.ends_with(suffix) && key == expected_key,
                        "{boundary}/{phase}: unchanged due cleanup reaches {suffix} with its captured credential"
                    );
                }
            } else {
                assert_eq!(
                    result.unwrap_err().data.kind,
                    ErrorKind::Busy,
                    "{boundary}/{phase}"
                );
                assert_eq!(
                    deletes.len(),
                    if boundary == "discovery" { 0 } else { 1 },
                    "{boundary}/{phase}: no further DELETE after eligibility changes"
                );
                if boundary == "after-cloud-delete" {
                    assert!(
                        deletes[0].1.ends_with("/webhooks/rf_sub_0") && deletes[0].2 == RELAYFILE
                    );
                }
                let mut expected = changed.lock().unwrap().clone().unwrap();
                if boundary == "discovery"
                    && matches!(phase, "revived" | "pending-refusal" | "fallback-key")
                {
                    // Exact zero destructive requests was asserted above.
                    // Project only THIS operation's verified entry rollback;
                    // preserve every changed owner/route/credential/other field.
                    let entry = &mut expected
                        .0
                        .iter_mut()
                        .find(|r| r.name == "gone")
                        .unwrap()
                        .integrations
                        .as_mut()
                        .unwrap()[0];
                    let rollback_revision = rolled_back_removal_revision_for_test(entry);
                    entry.ready = original_cleanup_bits.0;
                    entry.removal_cleanup = original_cleanup_bits.1;
                    entry.removal_cleanup_revision =
                        Some(serde_json::from_value(rollback_revision).unwrap());
                }
                assert_eq!(
                    reopened.read(|s| (s.registrations.clone(), s.tokens.clone())),
                    expected,
                    "full fresh owner/token retained with only proved zero-effect entry rollback"
                );
                if phase == "pending-refusal" {
                    assert!(reopened.read(|s| s.has_pending_refusal("agent-gone")));
                }
            }
            let effective_key = core.workspace().map(|workspace| workspace.key);
            core.stop().await;
            if phase == "fallback-key" {
                assert_eq!(
                    effective_key,
                    Some(Secret::new("rk_effective_rotated_fixture"))
                );
            }
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn successful_alias_progress_is_the_key_proof_scope_and_failed_save_is_not_busy() {
    use crate::relay::store::{AgentAlias, StoreHandle};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "successful_alias_progress_is_the_key_proof_scope_and_failed_save_is_not_busy"
    )) {
        return;
    }
    for phase in ["rotate", "alias-save-fails"] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| match (method, path, key) {
            ("DELETE", "/v1/agents/alias-now", OLD) => {
                effect
                    .lock()
                    .unwrap()
                    .take()
                    .expect("actual exact old alias DELETE")();
                (204, String::new())
            }
            ("DELETE", "/v1/agents/gone", OLD) => rejected(),
            ("GET", "/v1/agents/gone", CURRENT) => agent("agent-gone", "gone"),
            ("DELETE", "/v1/agents/gone", CURRENT) => (204, String::new()),
            _ => not_found(),
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                owner.alias = Some(AgentAlias {
                    name: "alias-now".into(),
                    agent_id: "alias-id".into(),
                    token: Secret::new("at_alias_fixture"),
                    registered_at: "2026-12-03T00:00:00Z".into(),
                    gate: None,
                });
                s.add(owner, Secret::new("at_gone"));
            })
            .unwrap();
        // Canonical persisted baseline includes normal decode migrations.
        core.store.update_current(|_| ()).unwrap();
        let original = core
            .store
            .read(|s| s.registration_named("gone").cloned())
            .unwrap();
        let toggled = core.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            if phase == "alias-save-fails" {
                toggled.store.fail_writes(true);
            }
        }));
        let result = core.unregister_archived("gone").await;
        core.store.fail_writes(false);
        assert!(
            hook.lock().unwrap().is_none(),
            "actual successful alias response must precede decision"
        );
        let calls = seen.lock().unwrap().clone();
        let aliases: Vec<_> = calls
            .iter()
            .filter(|(m, p, _)| m == "DELETE" && p == "/v1/agents/alias-now")
            .cloned()
            .collect();
        assert_eq!(
            aliases,
            vec![("DELETE".into(), "/v1/agents/alias-now".into(), OLD.into())]
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if phase == "alias-save-fails" {
            let error = result.unwrap_err();
            assert_eq!(error.data.kind, ErrorKind::StoreFailed);
            assert!(error.message.contains("Relaycast removed alias @alias-now"));
            assert!(error
                .message
                .contains("saving the local registration failed"));
            assert_eq!(
                calls.len(),
                1,
                "save failure stops before canonical DELETE/key proof"
            );
            assert_eq!(
                reopened.read(|s| s.registration_named("gone").cloned()),
                Some(original)
            );
        } else {
            result.unwrap();
            assert_eq!(calls, vec![
                ("DELETE".into(),"/v1/agents/alias-now".into(),OLD.into()),
                ("DELETE".into(),"/v1/agents/gone".into(),OLD.into()),
                ("GET".into(),"/v1/agents/gone".into(),CURRENT.into()),
                ("DELETE".into(),"/v1/agents/gone".into(),CURRENT.into()),
            ], "only canonical cleanup retries under actual same-agent proof; removed alias is not replayed");
            assert!(reopened.read(|s| s.registration_named("gone").is_none()));
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn archived_integration_delete_does_not_hide_a_retry_after_its_authority_changes() {
    use crate::relay::store::StoreHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "archived_integration_delete_does_not_hide_a_retry_after_its_authority_changes"
    )) {
        return;
    }
    for failed in [true, false] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let count = Arc::new(AtomicUsize::new(0));
        let target = count.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            if method == "DELETE" && path == "/v1/subscriptions/outbound_0" && key == CURRENT {
                target.fetch_add(1, Ordering::SeqCst);
                if let Some(change) = effect.lock().unwrap().take() {
                    change();
                }
                return if failed {
                    (503,r#"{"ok":false,"error":{"code":"unavailable","message":"injected first response"}}"#.into())
                } else {
                    (200, r#"{"ok":true,"data":null}"#.into())
                };
            }
            match (method, key) {
                ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
                ("GET", _) => empty_list(),
                _ => (204, String::new()),
            }
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, CURRENT, &["acme/api#1"]);
        core.store
            .update_current(|s| {
                s.registrations[0].integrations.as_mut().unwrap()[0].subscription_id =
                    Some("outbound_0".into());
            })
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let refreshed = core.clone();
        let changed: Arc<Mutex<Option<Registration>>> = Arc::default();
        let saved = changed.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            if failed {
                other
                    .update_current(|s| {
                        let r = s
                            .registrations
                            .iter_mut()
                            .find(|r| r.name == "gone")
                            .unwrap();
                        r.archived_at = None;
                        r.missing_since = None;
                    })
                    .unwrap();
                refreshed.store.update_current(|_| ()).unwrap();
                *saved.lock().unwrap() = refreshed
                    .store
                    .read(|s| s.registration_named("gone").cloned());
            }
        }));
        let result = core.unregister_archived("gone").await;
        assert!(
            hook.lock().unwrap().is_none(),
            "actual first DELETE response boundary reached"
        );
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "no opaque SDK503 retry behind an obsolete preflight"
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if failed {
            assert!(
                result.is_err(),
                "upstream failure must remain an error, never deletion confirmation"
            );
            assert_eq!(
                reopened.read(|s| s.registration_named("gone").cloned()),
                *changed.lock().unwrap()
            );
            assert!(!seen
                .lock()
                .unwrap()
                .iter()
                .any(|(m, p, _)| m == "DELETE" && p == "/v1/agents/gone"));
        } else {
            result.unwrap();
            assert!(
                reopened.read(|s| s.registration_named("gone").is_none()),
                "strict explicit null confirmation retains healthy cleanup"
            );
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn integration_lock_wait_cannot_adopt_a_replacement_or_unproved_metadata_as_removal_scope() {
    use crate::relay::store::StoreHandle;
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "integration_lock_wait_cannot_adopt_a_replacement_or_unproved_metadata_as_removal_scope"
    )) {
        return;
    }
    for phase in [
        "current",
        "replacement",
        "entry",
        "title",
        "pending-refusal",
        "rotated-legitimate",
    ] {
        let (base, seen, _server) = relaycast(move |method, path, key| match (method, key) {
            ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
            (_, OLD) => rejected(),
            ("GET", CURRENT) if path == "/v1/agents/gone" => agent("agent-gone", "gone"),
            ("GET", _) => empty_list(),
            _ => (204, String::new()),
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(
            &core,
            &base,
            if phase == "rotated-legitimate" {
                OLD
            } else {
                CURRENT
            },
            &["acme/api#1", "acme/api#2"],
        );
        core.store.update_current(|_| ()).unwrap();
        let held = core.integration_lock.lock().await;
        let (_probe, arrival) =
            crate::relay::agents::removal::integration_wait_probe::arm(&core.store.path());
        let running = core.clone();
        let mut cleanup = tokio::spawn(async move { running.unregister_archived("gone").await });
        let reached =
            crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), arrival).await;
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        other
            .update_current(|s| {
                let row = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.name == "gone")
                    .unwrap();
                match phase {
                    "replacement" => {
                        row.agent_id = "replacement-gone".into();
                        row.target.id = "00000000-0000-4000-8000-000000000099".into();
                    }
                    "entry" => {
                        row.integrations.as_mut().unwrap()[0].cloud_subscription_id =
                            Some("replacement_subscription".into());
                    }
                    "title" => row.title = "new current title".into(),
                    _ => {}
                }
                if phase == "pending-refusal" {
                    s.queue_refusal("refusal-after-lockwait", "agent-gone");
                }
            })
            .unwrap();
        // EXACT reported gap: this Core refreshes a due replacement while
        // original captured removal is suspended at the real integration lock.
        core.store.update_current(|_| ()).unwrap();
        let before = core
            .store
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        drop(held);
        let ended =
            crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(10), &mut cleanup)
                .await;
        if ended.is_err() {
            cleanup.abort();
            let _ = cleanup.await;
            core.request_shutdown();
        }
        assert!(
            matches!(reached, Ok(Ok(()))),
            "actual original removal reached held integration lock"
        );
        let result = ended
            .expect("owned cleanup finishes")
            .expect("cleanup task did not panic");
        let calls = seen.lock().unwrap().clone();
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if phase == "current" || phase == "rotated-legitimate" {
            result.unwrap();
            assert!(reopened.read(|s| s.registration_named("gone").is_none()));
            for resource in ["rf_sub_0", "rf_sub_1"] {
                assert!(
                    calls.iter().any(|(m, p, k)| m == "DELETE"
                        && p.ends_with(&format!("/webhooks/{resource}"))
                        && k == RELAYFILE),
                    "own metadata progress across multiple integrations remains valid"
                );
            }
            if phase == "rotated-legitimate" {
                assert!(
                    calls.iter().any(|(m, _, k)| m == "GET" && k == OLD),
                    "actual saved key refused after pending save"
                );
                assert!(
                    calls
                        .iter()
                        .any(|(m, p, k)| m == "GET" && p == "/v1/agents/gone" && k == CURRENT),
                    "actual same-agent proof"
                );
                assert!(
                    calls
                        .iter()
                        .any(|(m, p, k)| m == "DELETE" && p == "/v1/agents/gone" && k == CURRENT),
                    "only proved credential retries canonical cleanup"
                );
            }
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            assert!(
                calls.is_empty() && _server.accepted_count() == 0,
                "{phase}: no delegated lists/DELETE after replacement is sampled"
            );
            assert_eq!(
                reopened.read(|s| (s.registrations.clone(), s.tokens.clone())),
                before,
                "{phase}: even ready=false metadata cannot be written on an unowned current row"
            );
            if phase == "pending-refusal" {
                assert!(reopened.read(|s| s.has_pending_refusal("agent-gone")));
            }
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn integration_cleanup_accepts_only_the_known_missing_prefix_decode_projection() {
    use crate::relay::store::StoreHandle;
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "integration_cleanup_accepts_only_the_known_missing_prefix_decode_projection"
    )) {
        return;
    }
    for phase in [
        "archived-missing",
        "ordinary-missing",
        "archived-known",
        "archived-foreign-prefix",
    ] {
        let (base, seen, _server) = relaycast(|method, _, key| match (method, key) {
            ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
            ("GET", _) => empty_list(),
            _ => (204, String::new()),
        });
        let (core, _home) = core_with_relayfile(&base);
        // Deliberately use the established legacy/public Store.update setup,
        // not a preparatory update_current that hides the original regression.
        integrated(&core, &base, CURRENT, &["acme/api#1"]);
        if phase == "archived-known" {
            core.store
                .update(|s| s.registrations[0].machine_prefix = Some(core.machine_prefix.clone()))
                .unwrap();
        }
        let captured = core
            .store
            .read(|s| s.registration_named("gone").cloned())
            .unwrap();
        assert_eq!(
            captured.machine_prefix.as_deref(),
            if phase == "archived-known" {
                Some(core.machine_prefix.as_str())
            } else {
                None
            }
        );
        if phase == "ordinary-missing" {
            let change = core
                .unsubscribe_integration("gone", "github", "acme/api#1")
                .await
                .unwrap();
            assert!(!change.already_unsubscribed);
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            reopened.read(|s| {
                let current = s.registration_named("gone").unwrap();
                assert_eq!(
                    current.machine_prefix.as_deref(),
                    Some(core.machine_prefix.as_str())
                );
                assert!(!current.has_integrations());
            });
            assert!(seen.lock().unwrap().iter().any(|(m, p, k)| m == "DELETE"
                && p.ends_with("/webhooks/rf_sub_0")
                && k == RELAYFILE));
            assert!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .any(|(m, _, k)| m != "GET" && k == "at_gone"),
                "ordinary cleanup still leaves channel with its captured token"
            );
        } else {
            let held = core.integration_lock.lock().await;
            let (_probe, arrival) =
                crate::relay::agents::removal::integration_wait_probe::arm(&core.store.path());
            let running = core.clone();
            let mut cleanup =
                tokio::spawn(async move { running.unregister_archived("gone").await });
            let reached =
                crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), arrival)
                    .await;
            // Actual prepare_removal update_current completed before this
            // exact wait hook. Show the ONLY changed field, without printing
            // credentials/body or sampling a made-up normalization model.
            let normalized = core.store.read(|s| s.registration_named("gone").cloned());
            let normalized_prefix_is_local = normalized.as_ref().is_some_and(|row| {
                row.machine_prefix.as_deref() == Some(core.machine_prefix.as_str())
            });
            let only_known_projection = normalized
                .map(|mut row| {
                    row.machine_prefix = captured.machine_prefix.clone();
                    row == captured
                })
                .unwrap_or(false);
            let mut foreign = None;
            if phase == "archived-foreign-prefix" {
                let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
                other
                    .update_current(|s| {
                        s.registrations[0].machine_prefix = Some("independent-prefix".into())
                    })
                    .unwrap();
                core.store.update_current(|_| ()).unwrap();
                foreign = core.store.read(|s| s.registration_named("gone").cloned());
            }
            drop(held);
            let ended = crate::relay::daemon::lifecycle_probe::within(
                Duration::from_secs(10),
                &mut cleanup,
            )
            .await;
            if ended.is_err() {
                cleanup.abort();
                let _ = cleanup.await;
                core.request_shutdown();
            }
            assert!(
                matches!(reached, Ok(Ok(()))),
                "actual original capture→fresh prepare→integration lock boundary reached"
            );
            assert!(normalized_prefix_is_local && only_known_projection,
                "full captured row differs only by Store::decode's missing machine_prefix fill: prefix_local={normalized_prefix_is_local} only_prefix={only_known_projection}");
            let result = ended
                .expect("owned cleanup finishes")
                .expect("cleanup task healthy");
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            if phase == "archived-foreign-prefix" {
                assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy);
                assert!(
                    seen.lock().unwrap().is_empty() && _server.accepted_count() == 0,
                    "known foreign prefix is not a wildcard/captured owner permission"
                );
                assert_eq!(
                    reopened.read(|s| s.registration_named("gone").cloned()),
                    foreign,
                    "no pending metadata/HTTP mutates the fresh foreign-prefix row"
                );
            } else {
                result.unwrap();
                assert!(reopened.read(|s| s.registration_named("gone").is_none()));
                assert!(seen.lock().unwrap().iter().any(|(m, p, k)| m == "DELETE"
                    && p.ends_with("/webhooks/rf_sub_0")
                    && k == RELAYFILE));
                assert!(
                    !seen.lock().unwrap().iter().any(|(_, _, k)| k == "at_gone"),
                    "leaving agent skips its potentially revoked agent token"
                );
            }
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[test]
fn responder_panic_retains_the_complete_request_evidence_before_join() {
    let (base, seen, server) =
        relaycast(|_, _, _| panic!("fixed complete-request responder panic"));
    let address = base.strip_prefix("http://").unwrap().parse().unwrap();
    let mut stream =
        std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .write_all(
            b"GET /panic-evidence HTTP/1.1\r\nAuthorization: Bearer at_fixture_evidence\r\n\r\n",
        )
        .unwrap();
    let mut bytes = Vec::new();
    let _ = stream.read_to_end(&mut bytes);
    let joined = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(server)));
    let exact_panic = joined.as_ref().err().is_some_and(|payload| {
        payload
            .downcast_ref::<&str>()
            .is_some_and(|s| s.contains("fixed complete-request responder panic"))
            || payload
                .downcast_ref::<String>()
                .is_some_and(|s| s.contains("fixed complete-request responder panic"))
    });
    if let Err(payload) = joined {
        crate::relay::server::discard_panic_payload(payload);
    }
    assert!(
        exact_panic,
        "teardown must propagate the exact responder failure, not an unrelated panic"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            "GET".into(),
            "/panic-evidence".into(),
            "at_fixture_evidence".into()
        )]
    );
    assert!(std::net::TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err());
}

#[tokio::test]
async fn n6_cleanup_origin_blocks_background_after_revival_and_partial_effect_then_resumes_when_due(
) {
    if removal_scope_clean_roots(concat!(module_path!(),"::",
        "n6_cleanup_origin_blocks_background_after_revival_and_partial_effect_then_resumes_when_due")) {return;}
    use crate::relay::store::StoreHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (partial, legacy_unknown) in [(false, false), (true, false), (false, true)] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let hit = Arc::new(AtomicUsize::new(0));
        let hits = hit.clone();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            let selected = if partial {
                method == "DELETE" && key == RELAYFILE && path.ends_with("/webhooks/rf_sub_0")
            } else {
                method == "GET" && key == CURRENT
            };
            if selected {
                if let Some(f) = effect.lock().unwrap().take() {
                    hits.fetch_add(1, Ordering::SeqCst);
                    f();
                }
            }
            match (method, key) {
                ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
                ("GET", _) => empty_list(),
                _ => (204, String::new()),
            }
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, CURRENT, &["acme/api#1"]);
        let original = core
            .store
            .update_current(|s| {
                let row = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.name == "gone")
                    .unwrap();
                row.archived_at = Some("2026-12-03T00:00:00Z".into());
                let entry = &mut row.integrations.as_mut().unwrap()[0];
                entry.ready = Some(!legacy_unknown);
                entry.removal_cleanup = if legacy_unknown { None } else { Some(false) };
                entry.subscription_id = Some("outbound_0".into());
                entry.webhook_id = Some("hook_0".into());
                row.clone()
            })
            .unwrap();
        assert!(core.store.read(
            |s| crate::relay::agents::roster_publication::current_removal_due(
                s,
                s.registration_named("gone").unwrap(),
                &std::collections::HashSet::new(),
                chrono::Utc::now()
            )
        ));
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let refreshed = core.clone();
        let at_mutation: Arc<Mutex<Option<(Registration, Option<Secret>)>>> = Arc::default();
        let captured = at_mutation.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    let row = s
                        .registrations
                        .iter_mut()
                        .find(|r| r.name == "gone")
                        .unwrap();
                    row.archived_at = None;
                    row.missing_since = None;
                    row.title = "revived during real HTTP".into();
                })
                .unwrap();
            refreshed.store.update_current(|_| ()).unwrap();
            *captured.lock().unwrap() = Some(other.read(|s| {
                (
                    s.registration_named("gone").unwrap().clone(),
                    s.tokens.get("gone").cloned(),
                )
            }));
        }));
        let result = core.unregister_archived("gone").await;
        let calls = seen.lock().unwrap().clone();
        assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy);
        assert_eq!(
            hit.load(Ordering::SeqCst),
            1,
            "real discovery/effect boundary entered"
        );
        assert!(hook.lock().unwrap().is_none());
        let deletes: Vec<_> = calls
            .iter()
            .filter(|(m, _, _)| m == "DELETE")
            .cloned()
            .collect();
        if partial {
            assert_eq!(
                deletes,
                vec![(
                    "DELETE".into(),
                    "/v1/workspaces/ws1/webhooks/rf_sub_0".into(),
                    RELAYFILE.into()
                )]
            );
        } else {
            assert!(
                deletes.is_empty(),
                "discovery revival prevents even first attempted DELETE"
            );
        }
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let mut expected = at_mutation.lock().unwrap().clone().unwrap();
        if !partial {
            let entry = &mut expected.0.integrations.as_mut().unwrap()[0];
            let rollback_revision = rolled_back_removal_revision_for_test(entry);
            entry.ready = original.integrations.as_ref().unwrap()[0].ready;
            entry.removal_cleanup = original.integrations.as_ref().unwrap()[0].removal_cleanup;
            entry.removal_cleanup_revision =
                Some(serde_json::from_value(rollback_revision).unwrap());
        }
        assert_eq!(
            reopened.read(|s| (
                s.registration_named("gone").unwrap().clone(),
                s.tokens.get("gone").cloned()
            )),
            expected,
            "only exact unstarted entry rollback; lifecycle/title/current token retained"
        );
        if partial {
            let entry = &expected.0.integrations.as_ref().unwrap()[0];
            assert_eq!(entry.ready, Some(false));
            assert_eq!(entry.removal_cleanup, Some(true));
            assert_eq!(entry.cloud_subscription_id.as_deref(), Some("rf_sub_0"));
            assert_eq!(entry.subscription_id.as_deref(), Some("outbound_0"));
        }
        let before = seen.lock().unwrap().clone();
        core.retry_unfinished_integrations().await;
        assert_eq!(
            *seen.lock().unwrap(),
            before,
            "background performs NO lookup/DELETE/leave against revived cleanup"
        );
        assert_eq!(
            StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| (
                s.registration_named("gone").unwrap().clone(),
                s.tokens.get("gone").cloned()
            )),
            expected
        );
        // A new ordinary eligible removal decision may continue partial work;
        // no background replay, re-registration or fabricated provider rollback.
        core.store
            .update_current(|s| {
                s.registrations
                    .iter_mut()
                    .find(|r| r.name == "gone")
                    .unwrap()
                    .archived_at = Some("2026-12-03T00:00:00Z".into())
            })
            .unwrap();
        core.unregister_archived("gone").await.unwrap();
        let all = seen.lock().unwrap().clone();
        assert_eq!(
            all.iter()
                .filter(|(m, p, k)| m == "DELETE"
                    && p.ends_with("/webhooks/rf_sub_0")
                    && k == RELAYFILE)
                .count(),
            if partial { 2 } else { 1 }
        );
        for path in [
            "/v1/subscriptions/outbound_0",
            "/v1/webhooks/hook_0",
            "/v1/agents/gone",
        ] {
            assert_eq!(
                all.iter()
                    .filter(|(m, p, k)| m == "DELETE" && p == path && k == CURRENT)
                    .count(),
                1,
                "fresh eligible {path}"
            );
        }
        let final_store = StoreHandle::open(core.store.path(), &core.machine_prefix);
        assert!(final_store
            .read(|s| s.registration_named("gone").is_none() && !s.tokens.contains_key("gone")));
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n6_unknown_cleanup_defers_background_but_explicit_unsubscribe_and_known_retry_still_work()
{
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n6_unknown_cleanup_defers_background_but_explicit_unsubscribe_and_known_retry_still_work"
    )) {
        return;
    }
    use crate::relay::store::StoreHandle;
    for ordinary in [false, true] {
        let (base, seen, _server) = relaycast(|method, _, key| match (method, key) {
            ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
            ("GET", _) => empty_list(),
            _ => (204, String::new()),
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, CURRENT, &["acme/api#1"]);
        let expected_glob = crate::relay::delivery::policy::relayfile_glob("github", "acme/api#1")
            .expect("actual normalized subscription resource");
        let initial = core
            .store
            .update_current(|s| {
                let row = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.name == "gone")
                    .unwrap();
                row.archived_at = None;
                row.missing_since = None;
                let entry = &mut row.integrations.as_mut().unwrap()[0];
                entry.path_glob = Some(expected_glob.clone());
                entry.ready = Some(false);
                entry.terminal = None;
                entry.removal_cleanup = ordinary.then_some(false);
                row.clone()
            })
            .unwrap();
        assert_eq!(
            initial.integrations.as_ref().unwrap()[0]
                .path_glob
                .as_deref(),
            Some(expected_glob.as_str()),
            "pending entry matches the actual requested normalized resource"
        );
        let before_subscribe = seen.lock().unwrap().clone();
        assert!(
            before_subscribe.is_empty() && _server.accepted_count() == 0,
            "no setup traffic may hide a guidance lookup"
        );
        let guidance = core
            .subscribe_integration("gone", "github", "acme/api#1")
            .await
            .unwrap_err();
        assert_eq!(
            guidance.data.kind,
            ErrorKind::Refused,
            "{}",
            guidance.message
        );
        if ordinary {
            assert!(guidance.message.contains("Try again shortly"));
        } else {
            assert!(guidance.message.contains("Explicitly unsubscribe"));
        }
        assert_eq!(
            *seen.lock().unwrap(),
            before_subscribe,
            "pending subscription guidance occurs before any new provider work"
        );
        assert_eq!(
            _server.accepted_count(),
            0,
            "guidance makes no connection, even one without a complete request"
        );
        core.retry_unfinished_integrations().await;
        if !ordinary {
            assert!(
                seen.lock().unwrap().is_empty() && _server.accepted_count() == 0,
                "legacy unknown never reaches automatic transport"
            );
            assert_eq!(
                StoreHandle::open(core.store.path(), &core.machine_prefix)
                    .read(|s| s.registration_named("gone").cloned()),
                Some(initial)
            );
            core.unsubscribe_integration("gone", "github", "acme/api#1")
                .await
                .unwrap();
        }
        let calls = seen.lock().unwrap().clone();
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "DELETE"
                    && p.ends_with("/webhooks/rf_sub_0")
                    && k == RELAYFILE)
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "POST" && p.ends_with("/leave") && k == "at_gone")
                .count(),
            1,
            "actual authenticated channel leave"
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        assert!(reopened.read(|s| !s.registration_named("gone").unwrap().has_integrations()));
        assert!(
            reopened.read(|s| s.tokens.get("gone").is_some()),
            "ordinary unsubscribe does not unregister current owner"
        );
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n6_unreachable_proof_cannot_delete_fallback_webhook_after_local_scope_changes() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n6_unreachable_proof_cannot_delete_fallback_webhook_after_local_scope_changes"
    )) {
        return;
    }
    use crate::relay::store::StoreHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};
    for phase in ["due", "revived", "refusal", "replacement"] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let hits = Arc::new(AtomicUsize::new(0));
        let entered = hits.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            if method == "GET" && path == "/v1/agents/gone" && key == CURRENT {
                if let Some(change) = effect.lock().unwrap().take() {
                    entered.fetch_add(1, Ordering::SeqCst);
                    change();
                }
                return not_found(); // genuine remote missing, not a proved replacement identity
            }
            match (method, key) {
                (_, OLD) => rejected(),
                ("DELETE", CURRENT) => (204, String::new()),
                _ => not_found(),
            }
        });
        let (core, _home) = core(&base);
        stranded(&core, &base);
        core.store.update_current(|s|{
            let row=s.registrations.iter_mut().find(|r|r.name=="gone").unwrap();
            row.archived_at=Some("2026-12-03T00:00:00Z".into());
            row.webhook=serde_json::from_value(serde_json::json!({
                "id":"wh_fallback_1","url":"https://hooks.invalid/wh_fallback_1","token":"wh_fixture_only",
                "channelName":"hook-gone","channelID":"ch_1"})).unwrap();
        }).unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let refreshed = core.clone();
        let at_proof: Arc<
            Mutex<
                Option<(
                    Vec<Registration>,
                    std::collections::BTreeMap<String, Secret>,
                )>,
            >,
        > = Arc::default();
        let captured = at_proof.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| match phase {
                    "revived" => {
                        let row = s
                            .registrations
                            .iter_mut()
                            .find(|r| r.name == "gone")
                            .unwrap();
                        row.archived_at = None;
                        row.missing_since = None;
                    }
                    "refusal" => s.queue_refusal("n6-fallback-pending-refusal", "agent-gone"),
                    "replacement" => {
                        let row = s
                            .registrations
                            .iter_mut()
                            .find(|r| r.name == "gone")
                            .unwrap();
                        row.agent_id = "replacement-at-proof".into();
                        row.target.id = "00000000-0000-4000-8000-000000000099".into();
                    }
                    _ => {}
                })
                .unwrap();
            refreshed.store.update_current(|_| ()).unwrap();
            *captured.lock().unwrap() =
                Some(other.read(|s| (s.registrations.clone(), s.tokens.clone())));
        }));
        let result = core.unregister_archived("gone").await;
        let calls = seen.lock().unwrap().clone();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "{phase}: actual current-key remote proof boundary"
        );
        assert!(hook.lock().unwrap().is_none());
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "GET" && p == "/v1/agents/gone" && k == CURRENT)
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "DELETE" && p == "/v1/webhooks/wh_fallback_1" && k == OLD)
                .count(),
            1,
            "{phase}: saved-key immutable webhook deletion refused before by-name agent removal"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "DELETE" && p == "/v1/agents/gone" && k == OLD)
                .count(),
            0,
            "refused resource cleanup never reached saved-key by-name agent deletion"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "DELETE" && p == "/v1/agents/gone" && k == CURRENT)
                .count(),
            0,
            "unreachable proof never borrows current credential for by-name agent deletion"
        );
        let fallback: Vec<_> = calls
            .iter()
            .filter(|(m, _, k)| m == "DELETE" && k == CURRENT)
            .cloned()
            .collect();
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if phase == "due" {
            result.unwrap();
            assert_eq!(
                fallback,
                vec![(
                    "DELETE".into(),
                    "/v1/webhooks/wh_fallback_1".into(),
                    CURRENT.into()
                )],
                "exact immutable webhook ID only, one strict attempt"
            );
            assert_eq!(names(&core), ["kept"]);
            assert!(
                reopened
                    .read(|s| s.registration_named("gone").is_none()
                        && !s.tokens.contains_key("gone"))
            );
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            assert!(
                fallback.is_empty(),
                "{phase}: no fallback transport after current local scope changed"
            );
            assert_eq!(reopened.read(|s|(s.registrations.clone(),s.tokens.clone())),at_proof.lock().unwrap().clone().unwrap(),
                "{phase}: complete current owner/token snapshot retained, not reattributed to the proof");
            if phase == "refusal" {
                assert!(reopened.read(|s| s.has_pending_refusal("agent-gone")));
            }
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n10_zero_effect_rollback_carries_verified_current_metadata_to_the_next_integration() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n10_zero_effect_rollback_carries_verified_current_metadata_to_the_next_integration"
    )) {
        return;
    }
    use crate::relay::store::StoreHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};
    for phase in [
        "baseline",
        "title",
        "policy",
        "key",
        "control",
        "replacement",
        "invocation",
        "revived",
        "refusal",
    ] {
        type Hook = Box<dyn FnOnce() + Send>;
        let first_hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let second_hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let first = first_hook.clone();
        let second = second_hook.clone();
        let cloud_reads = Arc::new(AtomicUsize::new(0));
        let cloud_count = cloud_reads.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            if method == "GET" && key == RELAYFILE {
                let count = cloud_count.fetch_add(1, Ordering::SeqCst);
                if count == 0 {
                    first
                        .lock()
                        .unwrap()
                        .take()
                        .expect("actual first discovery hook")();
                    // A definite pre-effect refusal is intentionally allowed
                    // to leave this resource behind and try the next one.
                    return (403, r#"{"error":{"code":"fixture_refused"}}"#.into());
                }
                if count == 1 {
                    second
                        .lock()
                        .unwrap()
                        .take()
                        .expect("actual second discovery hook")();
                }
                return (200, r#"{"subscriptions":[]}"#.into());
            }
            match (method, key) {
                ("GET", _) => empty_list(),
                ("DELETE", _)
                    if path.ends_with("/webhooks/rf_sub_1") || path == "/v1/agents/gone" =>
                {
                    (204, String::new())
                }
                _ => (204, String::new()),
            }
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, CURRENT, &["acme/api#1", "acme/api#2"]);
        let original = core
            .store
            .update_current(|s| {
                let row = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.name == "gone")
                    .unwrap();
                row.archived_at = Some("2026-12-03T00:00:00Z".into());
                for entry in row.integrations.iter_mut().flatten() {
                    entry.ready = Some(true);
                    entry.removal_cleanup = Some(false);
                }
                row.clone()
            })
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let refreshed = core.clone();
        let changed: Arc<Mutex<Option<(Registration, Option<Secret>)>>> = Arc::default();
        let change_witness = changed.clone();
        *first_hook.lock().unwrap() = Some(Box::new(move || {
            other.update_current(|s| {
                let row=s.registrations.iter_mut().find(|r|r.name=="gone").unwrap();
                match phase {
                    "title"=>row.title="permitted title during first discovery".into(),
                    "policy"=>row.reply_with_final_answer=Some(false),
                    "key"=>row.workspace_key=Some(Secret::new("rk_unproved_replacement")),
                    "control"=>row.control_url=Some("https://unproved-control.invalid".into()),
                    "replacement"=>{row.agent_id="replacement-owner".into();row.target.id="00000000-0000-4000-8000-000000000099".into();},
                    "invocation"=>row.spawn=Some(serde_json::from_value(serde_json::json!({"nodeID":"n","nodeName":"fixture","invocationID":"replacement-invocation","harness":"codex"})).unwrap()),
                    "revived"=>{row.archived_at=None;row.missing_since=None;},
                    _=>{}
                }
                if phase=="refusal"{s.queue_refusal("n10-pending-refusal","agent-gone");}
            }).unwrap();
            refreshed.store.update_current(|_| ()).unwrap();
            *change_witness.lock().unwrap() = Some(other.read(|s| {
                (
                    s.registration_named("gone").unwrap().clone(),
                    s.tokens.get("gone").cloned(),
                )
            }));
        }));
        let second_observed = Arc::new(AtomicUsize::new(0));
        let second_hit = second_observed.clone();
        let path = core.store.path();
        let prefix = core.machine_prefix.clone();
        let observed = changed.clone();
        let initial = original.clone();
        *second_hook.lock().unwrap() = Some(Box::new(move || {
            let current = StoreHandle::open(path, &prefix);
            let mut expected = observed
                .lock()
                .unwrap()
                .clone()
                .expect("first real callback ran");
            let first_entry = &mut expected.0.integrations.as_mut().unwrap()[0];
            let rollback_revision = rolled_back_removal_revision_for_test(first_entry);
            let first_generation = rollback_revision["id"].as_str().unwrap().to_string();
            *first_entry = initial.integrations.as_ref().unwrap()[0].clone();
            first_entry.removal_cleanup_revision =
                Some(serde_json::from_value(rollback_revision).unwrap());
            let actual = current.read(|s| {
                (
                    s.registration_named("gone").unwrap().clone(),
                    s.tokens.get("gone").cloned(),
                )
            });
            // The second hold is minted only after the first real callback.
            // Bind its fresh identity here, while independently requiring a
            // distinct, still-uncompleted generation and every other field.
            let second_revision = serde_json::to_value(
                actual.0.integrations.as_ref().unwrap()[1]
                    .removal_cleanup_revision
                    .as_ref()
                    .expect("second actual discovery has its own held generation"),
            )
            .unwrap();
            let second_generation = second_revision["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .expect("second hold has a nonempty identity");
            assert_ne!(second_generation, first_generation.as_str());
            assert_eq!(
                second_revision,
                serde_json::json!({"id": second_generation, "rolledBack": false})
            );
            assert!(initial.integrations.as_ref().unwrap()[1]
                .removal_cleanup_revision
                .is_none());
            let second_entry = &mut expected.0.integrations.as_mut().unwrap()[1];
            second_entry.ready = Some(false);
            second_entry.removal_cleanup = Some(true);
            second_entry.removal_cleanup_revision =
                Some(serde_json::from_value(second_revision).unwrap());
            assert_eq!(actual,expected,
                "second actual discovery sees restored entry plus permitted fresh metadata, never an adopted credential/owner");
            second_hit.fetch_add(1, Ordering::SeqCst);
        }));
        let mut warnings = core.hub.subscribe();
        let result = crate::relay::daemon::lifecycle_probe::within(
            Duration::from_secs(15),
            core.unregister_archived("gone"),
        )
        .await;
        let calls = seen.lock().unwrap().clone();
        assert!(
            first_hook.lock().unwrap().is_none(),
            "{phase}: actual first discovery must mutate the held owner"
        );
        let deletes: Vec<_> = calls
            .iter()
            .filter(|(m, _, _)| m == "DELETE")
            .cloned()
            .collect();
        let eligible = matches!(phase, "baseline" | "title" | "policy");
        if eligible {
            result
                .expect("finite actual removal")
                .expect("permitted metadata must reach next integration");
            assert_eq!(
                cloud_reads.load(Ordering::SeqCst),
                2,
                "{phase}: second actual discovery, not only rollback unit success"
            );
            assert_eq!(second_observed.load(Ordering::SeqCst), 1);
            assert!(second_hook.lock().unwrap().is_none());
            assert_eq!(deletes,vec![
                ("DELETE".into(),"/v1/workspaces/ws1/webhooks/rf_sub_1".into(),RELAYFILE.into()),
                ("DELETE".into(),"/v1/channels/agent-events-gone".into(),CURRENT.into()),
                ("DELETE".into(),"/v1/agents/gone".into(),CURRENT.into())],
                "{phase}: first refused resource not deleted, second resource + established channel/agent cleanup exactly once");
            assert!(
                StoreHandle::open(core.store.path(), &core.machine_prefix)
                    .read(|s| s.registration_named("gone").is_none()
                        && !s.tokens.contains_key("gone"))
            );
        } else {
            assert_eq!(
                result
                    .expect("finite refused removal")
                    .unwrap_err()
                    .data
                    .kind,
                ErrorKind::Busy,
                "{phase}"
            );
            assert_eq!(
                cloud_reads.load(Ordering::SeqCst),
                1,
                "{phase}: no second discovery may adopt changed authority or invalid lifecycle"
            );
            assert_eq!(second_observed.load(Ordering::SeqCst), 0);
            assert!(second_hook.lock().unwrap().is_some());
            assert!(
                deletes.is_empty(),
                "{phase}: no remote DELETE, including fallback/canonical effects"
            );
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            let mut expected = changed.lock().unwrap().clone().unwrap();
            if matches!(phase, "revived" | "refusal") {
                // Same-owner zero-effect rollback succeeds, but its current
                // lifecycle still refuses removal at the next fresh preflight.
                let entry = &mut expected.0.integrations.as_mut().unwrap()[0];
                let rollback_revision = rolled_back_removal_revision_for_test(entry);
                *entry = original.integrations.as_ref().unwrap()[0].clone();
                entry.removal_cleanup_revision =
                    Some(serde_json::from_value(rollback_revision).unwrap());
            }
            assert_eq!(
                reopened.read(|s| (
                    s.registration_named("gone").unwrap().clone(),
                    s.tokens.get("gone").cloned()
                )),
                expected,
                "{phase}: current identity/credential/lifecycle is retained exactly"
            );
            if phase == "refusal" {
                assert!(reopened.read(|s| s.has_pending_refusal("agent-gone")));
            }
        }
        assert!(
            std::iter::from_fn(|| warnings.try_recv().ok()).any(|event| event.data["message"]
                .as_str()
                .is_some_and(|s| s.contains("acme/api#1") && s.contains("may still be live"))),
            "{phase}: actual refused-resource path, not a silently successful first cleanup"
        );
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n10_final_removal_keeps_new_resources_acquired_during_canonical_delete() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n10_final_removal_keeps_new_resources_acquired_during_canonical_delete"
    )) {
        return;
    }
    use crate::relay::store::{StoreHandle, Webhook};
    for phase in ["unchanged", "title", "webhook", "channel", "integration"] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |m, p, _| {
            if m == "DELETE" && p == "/v1/agents/gone" {
                if let Some(f) = effect.lock().unwrap().take() {
                    f();
                }
            }
            (204, String::new())
        });
        let (core, _home) = core(&base);
        let mut owner = registration("gone", "old-target", &base);
        owner.workspace_key = Some(Secret::new(CURRENT));
        core.store
            .update_current(|s| s.add(owner, Secret::new("at_gone")))
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let exact: Arc<Mutex<Option<Registration>>> = Arc::default();
        let captured = exact.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    let r = s
                        .registrations
                        .iter_mut()
                        .find(|r| r.name == "gone")
                        .unwrap();
                    match phase {
                        "title" => r.title = "benign title".into(),
                        "webhook" => {
                            r.webhook = Some(Webhook {
                                id: "new-hook".into(),
                                url: "https://fixture.invalid/hook".into(),
                                token: Secret::new("wh_fixture"),
                                channel_name: "new-hook-channel".into(),
                                channel_id: "new-channel".into(),
                            })
                        }
                        "channel" => {
                            r.integration_channel_id = Some("new-channel".into());
                            r.integration_channel_name = Some("new-channel-name".into());
                        }
                        "integration" => {
                            r.integrations = Some(vec![crate::relay::store::Integration::new(
                                "github",
                                "owner/repo",
                                "rw_new",
                            )])
                        }
                        _ => {}
                    }
                })
                .unwrap();
            *captured.lock().unwrap() = other.read(|s| s.registration_named("gone").cloned());
        }));
        let result = core.unregister_archived("gone").await;
        assert!(
            hook.lock().unwrap().is_none(),
            "actual canonical DELETE boundary hit"
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if matches!(phase, "unchanged" | "title") {
            result.unwrap();
            assert!(reopened.read(|s| s.registration_named("gone").is_none()));
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy);
            assert_eq!(
                reopened.read(|s| s.registration_named("gone").cloned()),
                *exact.lock().unwrap()
            );
        }
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|(m, _, _)| m == "DELETE")
                .cloned()
                .collect::<Vec<_>>(),
            vec![("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into())],
            "no newly acquired resource was deleted"
        );
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n10_removal_rereads_spawn_action_ownership_after_its_delivery_lock_wait() {
    use serde_json::json;
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n10_removal_rereads_spawn_action_ownership_after_its_delivery_lock_wait"
    )) {
        return;
    }
    use crate::relay::store::{GateEnrolment, StoreHandle};
    for phase in [
        "plain",
        "spawn-busy",
        "spawn-free",
        "target-changed",
        "actor-changed",
        "base-changed",
        "control-changed",
        "gate-changed",
        "spawn-replaced",
        "spawn-not-ended",
    ] {
        let (base, seen, _server) = relaycast(|_, _, _| (204, String::new()));
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let stopped = Arc::new(AbsentSpawnProbe::default());
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                spawner: stopped.clone(),
                ..Default::default()
            },
        );
        let mut owner = registration("gone", "old-target", &base);
        // A spawned automatic-removal positive needs actual archival or a
        // seen-ended witness. No process-end witness is manufactured here.
        if phase != "spawn-not-ended" {
            owner.archived_at = Some("2026-12-02T00:00:00Z".into());
        }
        owner.gate = Some(GateEnrolment {
            recovery: None,
            expires_at: "2099-01-01T00:00:00Z".into(),
            renew_at: "2098-01-01T00:00:00Z".into(),
        });
        if phase == "spawn-replaced" {
            owner.spawn = Some(serde_json::from_value(json!({"nodeID":"node","nodeName":"desk","invocationID":"original-invocation","harness":"codex"})).unwrap());
        }
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("rg_fixture")))
            .unwrap();
        let target_lock = core.target_locks.get(&owner.target.key());
        let held = core.agent_locks.get("gone").lock_owned().await;
        let cleanup = core.unregister_archived("gone");
        tokio::pin!(cleanup);
        assert!(
            matches!(futures_util::poll!(&mut cleanup), std::task::Poll::Pending),
            "actual removal captured original row then waited for delivery lock"
        );
        assert!(
            target_lock.try_lock().is_err(),
            "the removal already owns target before blocking on held delivery"
        );
        assert_eq!(
            _server.accepted_count(),
            0,
            "the witnessed delivery wait precedes even incomplete transport"
        );
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if phase != "plain" {
            other.update_current(|s| {
                let current = s.registrations.iter_mut().find(|r| r.name == "gone").unwrap();
                match phase {
                    "target-changed" => current.target.id = "replacement-target".into(),
                    "actor-changed" => current.agent_id = "replacement-actor".into(),
                    "base-changed" => current.base_url = format!("{base}/replacement"),
                    "control-changed" => current.control_url = Some("https://replacement-control.invalid".into()),
                    "gate-changed" => current.gate = None,
                    _ => current.spawn = Some(serde_json::from_value(json!({"nodeID":"node","nodeName":"desk","invocationID":"newly-restored","harness":"codex"})).unwrap()),
                }
            }).unwrap();
        }
        let expected_current = other.read(|s| s.registration_named("gone").cloned());
        // Do not refresh core.store here: this must observe a distinct
        // handle's actual persisted update after the held delivery lock.
        let action = if phase == "spawn-busy" {
            Some(core.try_lock_spawn_action("gone").unwrap())
        } else {
            None
        };
        drop(held);
        let result = tokio::time::timeout(Duration::from_secs(5), &mut cleanup)
            .await
            .expect("nonwaiting action guard decision");
        if phase == "spawn-not-ended" {
            result.unwrap();
            assert!(
                seen.lock().unwrap().is_empty() && _server.accepted_count() == 0,
                "unended spawn has no remote cleanup"
            );
            assert!(
                stopped.0.lock().unwrap().is_empty(),
                "unended spawn is not stopped"
            );
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            assert_eq!(
                reopened.read(|s| s.registration_named("gone").cloned()),
                expected_current,
                "unended spawn remains durable"
            );
        } else if phase != "plain" && phase != "spawn-free" {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            assert!(seen.lock().unwrap().is_empty() && _server.accepted_count() == 0);
            assert!(stopped.0.lock().unwrap().is_empty());
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            assert_eq!(
                reopened.read(|s| s.registration_named("gone").cloned()),
                expected_current,
                "{phase}: exact durable current row retained"
            );
        } else {
            result.unwrap();
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            assert!(
                reopened.read(|s| s.registration_named("gone").is_none()),
                "{phase}: ordinary cleanup converged"
            );
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|(m, _, _)| m == "DELETE")
                    .count(),
                1
            );
            assert_eq!(
                stopped.0.lock().unwrap().len(),
                usize::from(phase == "spawn-free")
            );
        }
        drop(action);
        drop(cleanup);
        core.stop().await;
    }
    removal_scope_child_complete();
}

struct N10RemovalDeviceCloud {
    effect: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    hits: std::sync::atomic::AtomicUsize,
}
impl crate::relay::cloud_session::CloudAccess for N10RemovalDeviceCloud {
    fn account(&self) -> Option<crate::relay::cloud_session::CloudAccount> {
        None
    }
    fn agent_owner(&self) -> Option<crate::relay::cloud_session::AgentOwner> {
        None
    }
    fn request(
        &self,
        _: &'static str,
        _: String,
        _: Option<serde_json::Value>,
    ) -> futures_util::future::BoxFuture<
        '_,
        Result<serde_json::Value, crate::relay::cloud_session::CloudError>,
    > {
        Box::pin(async { Err(crate::relay::cloud_session::CloudError::SignedOut) })
    }
    fn device_token(&self) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
        Box::pin(async move {
            let effect = self.effect.lock().unwrap().take();
            if let Some(effect) = effect {
                self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                effect();
            }
            // The tested mutation occurs inside a genuinely pending device
            // future, after the old removal preflight and before renewal POST.
            tokio::task::yield_now().await;
            Some(Secret::new("sh_at_removal_fixture"))
        })
    }
}

#[tokio::test]
async fn n10_gate_removal_rechecks_after_device_token_and_preserves_owned_rotation_without_post() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n10_gate_removal_rechecks_after_device_token_and_preserves_owned_rotation_without_post"
    )) {
        return;
    }
    use crate::relay::store::{GateEnrolment, StoreHandle};
    use std::sync::atomic::Ordering;
    for phase in [
        "due",
        "rotated",
        "revived",
        "pending-refusal",
        "replacement",
        "absent",
    ] {
        let (base, seen, _server) = relaycast(|method, path, key| {
            if method == "DELETE" && path == "/v1/agent" && key == "rg_original_fixture" {
                return (
                    401,
                    r#"{"error":"relaygate_unauthenticated","message":"expired fixture"}"#.into(),
                );
            }
            if method == "POST" && path == "/v1/register" {
                assert_eq!(key, "sh_at_removal_fixture");
                return (200,serde_json::json!({"ok":true,"data":{"agent_id":"agent-gone","gid":1,"user_id":"fixture-user","token":"rg_renewed_fixture","expires_at":"2099-01-01T00:00:00Z"}}).to_string());
            }
            (204, String::new())
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let cloud = Arc::new(N10RemovalDeviceCloud {
            effect: Mutex::new(None),
            hits: std::sync::atomic::AtomicUsize::new(0),
        });
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                cloud: cloud.clone(),
                ..Default::default()
            },
        );
        let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.gate = Some(GateEnrolment {
            recovery: Some(Secret::new("n10-valid-recovery-proof-fixture")),
            expires_at: "2099-01-01T00:00:00Z".into(),
            renew_at: "2098-01-01T00:00:00Z".into(),
        });
        core.store
            .update_current(|s| s.add(owner, Secret::new("rg_original_fixture")))
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let captured: Arc<
            Mutex<
                Option<(
                    Vec<Registration>,
                    std::collections::BTreeMap<String, Secret>,
                )>,
            >,
        > = Arc::default();
        let exact = captured.clone();
        *cloud.effect.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| match phase {
                    "revived" => {
                        let r = s
                            .registrations
                            .iter_mut()
                            .find(|r| r.name == "gone")
                            .unwrap();
                        r.archived_at = None;
                        r.missing_since = None;
                    }
                    "pending-refusal" => s.queue_refusal("n10-device-pending", "agent-gone"),
                    "replacement" => {
                        s.registrations[0].agent_id = "new-owner".into();
                        s.registrations[0].target.id = "new-session".into();
                    }
                    "rotated" => {
                        s.tokens
                            .insert("gone".into(), Secret::new("rg_rotated_owned_fixture"));
                    }
                    "absent" => s.remove("gone"),
                    _ => {}
                })
                .unwrap();
            *exact.lock().unwrap() =
                Some(other.read(|s| (s.registrations.clone(), s.tokens.clone())));
        }));
        let result = core.unregister_archived("gone").await;
        assert_eq!(
            cloud.hits.load(Ordering::SeqCst),
            1,
            "actual awaited device callback hit exactly once"
        );
        assert!(cloud.effect.lock().unwrap().is_none());
        let calls = seen.lock().unwrap().clone();
        let posts: Vec<_> = calls
            .iter()
            .filter(|(m, p, _)| m == "POST" && p == "/v1/register")
            .cloned()
            .collect();
        assert_eq!(
            posts.len(),
            usize::from(phase == "due"),
            "postdevice freshscope veto/ownedrotation must precede register"
        );
        let deletes: Vec<_> = calls
            .iter()
            .filter(|(m, p, _)| m == "DELETE" && p == "/v1/agent")
            .map(|(_, _, k)| k.clone())
            .collect();
        assert_eq!(
            deletes,
            if phase == "due" {
                vec!["rg_original_fixture", "rg_renewed_fixture"]
            } else if phase == "rotated" {
                vec!["rg_original_fixture", "rg_rotated_owned_fixture"]
            } else {
                vec!["rg_original_fixture"]
            }
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if matches!(phase, "due" | "rotated" | "absent") {
            result.unwrap();
            assert!(reopened.read(|s| s.registration_named("gone").is_none()));
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy);
            assert_eq!(
                reopened.read(|s| (s.registrations.clone(), s.tokens.clone())),
                captured.lock().unwrap().clone().unwrap()
            );
            if phase == "pending-refusal" {
                assert!(reopened.read(|s| s.has_pending_refusal("agent-gone")));
            }
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn subscription_guidance_checks_all_matching_pending_entries_before_any_remote_work() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "subscription_guidance_checks_all_matching_pending_entries_before_any_remote_work"
    )) {
        return;
    }
    use crate::relay::store::StoreHandle;
    for phase in [
        "known-known",
        "known-unknown",
        "unknown-known",
        "known-held",
        "held-known",
        "known-terminal",
        "other-glob",
        "other-provider",
    ] {
        let (base, seen, _server) =
            relaycast(|_, _, _| panic!("guidance must refuse before any transport"));
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, CURRENT, &["acme/api#1"]);
        let glob = crate::relay::delivery::policy::relayfile_glob("github", "acme/api#1").unwrap();
        let before = core
            .store
            .update_current(|s| {
                let row = &mut s.registrations[0];
                let first = &mut row.integrations.as_mut().unwrap()[0];
                first.path_glob = Some(glob.clone());
                first.ready = Some(false);
                first.removal_cleanup = Some(false);
                first.terminal = None;
                let mut second = first.clone();
                second.id = "second-pending".into();
                match phase {
                    "known-unknown" => second.removal_cleanup = None,
                    "unknown-known" => first.removal_cleanup = None,
                    "known-held" => second.removal_cleanup = Some(true),
                    "held-known" => first.removal_cleanup = Some(true),
                    "known-terminal" => {
                        second.removal_cleanup = None;
                        second.terminal = Some(true);
                    }
                    "other-glob" => {
                        second.path_glob = Some("/github/repos/other/project/**".into());
                        second.removal_cleanup = None;
                    }
                    "other-provider" => {
                        second.provider = "linear".into();
                        second.removal_cleanup = None;
                    }
                    _ => {}
                }
                row.integrations.as_mut().unwrap().push(second);
                row.clone()
            })
            .unwrap();
        assert!(seen.lock().unwrap().is_empty() && _server.accepted_count() == 0);
        let error = core
            .subscribe_integration("gone", "github", "acme/api#1")
            .await
            .unwrap_err();
        assert_eq!(
            error.data.kind,
            ErrorKind::Refused,
            "{phase}: {}",
            error.message
        );
        let deferred = matches!(
            phase,
            "known-unknown" | "unknown-known" | "known-held" | "held-known"
        );
        assert_eq!(
            error.message.contains("Explicitly unsubscribe"),
            deferred,
            "{phase}"
        );
        assert_eq!(
            error.message.contains("Try again shortly"),
            !deferred,
            "{phase}"
        );
        assert!(
            seen.lock().unwrap().is_empty() && _server.accepted_count() == 0,
            "{phase}: zero lookup/connect/create/delete before guidance"
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        assert_eq!(
            reopened.read(|s| s.registration_named("gone").cloned()),
            Some(before),
            "{phase}: guidance changes no metadata"
        );
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn gate_cleanup_distinguishes_missing_token_from_absence_and_fences_the_last_refused_bearer()
{
    use crate::relay::store::{GateEnrolment, StoreHandle};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "gate_cleanup_distinguishes_missing_token_from_absence_and_fences_the_last_refused_bearer"
    )) {
        return;
    }
    for phase in [
        "missing-before",
        "last-still-current",
        "last-rotated",
        "last-missing",
    ] {
        let write: Arc<Mutex<Option<StoreHandle>>> = Arc::default();
        let action = write.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            assert_eq!(
                (method, path),
                ("DELETE", "/v1/agent"),
                "only actual canonical Gate DELETE is permitted"
            );
            action
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .update_current(|s| match key {
                    "rg_original_fixture" => {
                        s.tokens
                            .insert("gone".into(), Secret::new("rg_second_fixture"));
                    }
                    "rg_second_fixture" if phase == "last-rotated" => {
                        s.tokens
                            .insert("gone".into(), Secret::new("rg_third_fixture"));
                    }
                    "rg_second_fixture" if phase == "last-missing" => {
                        s.tokens.remove("gone");
                    }
                    "rg_second_fixture" if phase == "last-still-current" => {}
                    _ => panic!("unexpected bearer/phase: {key}/{phase}"),
                })
                .unwrap();
            (
                401,
                r#"{"error":"relaygate_unauthenticated","message":"fixture bearer refused"}"#
                    .into(),
            )
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let mut row = registration("gone", "gate-last-refusal", &base);
                row.machine_prefix = Some(core.machine_prefix.clone());
                row.archived_at = Some("2026-12-03T00:00:00Z".into());
                row.gate = Some(GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                });
                s.add(row, Secret::new("rg_original_fixture"));
                if phase == "missing-before" {
                    s.tokens.remove("gone");
                }
            })
            .unwrap();
        *write.lock().unwrap() = Some(StoreHandle::open(core.store.path(), &core.machine_prefix));
        let before = core.store.read(|s| s.registrations[0].clone());
        let result = core.unregister_archived("gone").await;
        let calls = seen.lock().unwrap().clone();
        let expected = if phase == "missing-before" {
            vec![]
        } else {
            vec![
                (
                    "DELETE".into(),
                    "/v1/agent".into(),
                    "rg_original_fixture".into(),
                ),
                (
                    "DELETE".into(),
                    "/v1/agent".into(),
                    "rg_second_fixture".into(),
                ),
            ]
        };
        assert_eq!(
            calls, expected,
            "{phase}: exact one saved-rotation retry, no third bearer or registration POST"
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if phase == "last-still-current" {
            result.unwrap();
            reopened.read(|s| assert!(s.registration_named("gone").is_none()));
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            reopened.read(|s| {
                assert_eq!(
                    s.registration_named("gone"),
                    Some(&before),
                    "{phase}: full owner retained"
                );
                assert_eq!(
                    s.tokens.get("gone").map(|k| k.expose()),
                    if phase == "last-rotated" {
                        Some("rg_third_fixture")
                    } else {
                        None
                    }
                );
            });
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn removal_stops_before_later_deletes_when_resources_are_acquired_during_webhook_delete() {
    use crate::relay::store::{StoreHandle, Webhook};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "removal_stops_before_later_deletes_when_resources_are_acquired_during_webhook_delete"
    )) {
        return;
    }
    for phase in ["unchanged", "title", "webhook", "channel", "integration"] {
        type Change = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Change>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |m, p, key| {
            assert_eq!(key, CURRENT);
            if m == "DELETE" && p == "/v1/webhooks/original-hook" {
                effect
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one actual first DELETE boundary")();
            }
            (204, String::new())
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let mut owner = registration("gone", "resource-fence-target", &base);
                owner.workspace_key = Some(Secret::new(CURRENT));
                owner.webhook = Some(Webhook {
                    id: "original-hook".into(),
                    url: "https://fixture.invalid/original".into(),
                    token: Secret::new("wh_original_fixture"),
                    channel_name: "original-hook-channel".into(),
                    channel_id: "original-hook-channel-id".into(),
                });
                s.add(owner, Secret::new("at_resource_fixture"));
            })
            .unwrap();
        core.store.update_current(|_| ()).unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let changed: Arc<Mutex<Option<(Registration, Option<Secret>)>>> = Arc::default();
        let exact = changed.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    let r = s
                        .registrations
                        .iter_mut()
                        .find(|r| r.name == "gone")
                        .unwrap();
                    match phase {
                        "title" => r.title = "concurrent harmless title".into(),
                        "webhook" => r.webhook.as_mut().unwrap().id = "new-current-hook".into(),
                        "channel" => {
                            r.integration_channel_id = Some("new-channel-id".into());
                            r.integration_channel_name = Some("new-channel-name".into());
                        }
                        "integration" => {
                            r.integrations = Some(vec![crate::relay::store::Integration::new(
                                "github",
                                "acme/new#2",
                                "new-workspace",
                            )])
                        }
                        _ => {}
                    }
                    *exact.lock().unwrap() = Some((r.clone(), s.tokens.get("gone").cloned()));
                })
                .unwrap();
        }));
        let result = core.unregister_archived("gone").await;
        assert!(
            hook.lock().unwrap().is_none(),
            "{phase}: mutation occurred inside the real first HTTP DELETE"
        );
        let calls = seen.lock().unwrap().clone();
        let first = (
            "DELETE".into(),
            "/v1/webhooks/original-hook".into(),
            CURRENT.into(),
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if matches!(phase, "unchanged" | "title") {
            result.unwrap();
            assert_eq!(
                calls,
                vec![
                    first,
                    (
                        "DELETE".into(),
                        "/v1/channels/original-hook-channel".into(),
                        CURRENT.into()
                    ),
                    ("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into())
                ],
                "{phase}: legitimate remaining cleanup still finishes"
            );
            assert!(reopened.read(|s| s.registration_named("gone").is_none()));
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            assert_eq!(
                calls,
                vec![first],
                "{phase}: no channel, new resource, alias, or canonical DELETE after acquisition"
            );
            let expected = changed.lock().unwrap().clone().unwrap();
            assert_eq!(
                reopened.read(|s| (
                    s.registration_named("gone").unwrap().clone(),
                    s.tokens.get("gone").cloned()
                )),
                expected,
                "{phase}: exact fresh full owner and token retained"
            );
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn integration_401_proves_only_the_actual_failed_request_key_and_preserves_other_saved_credentials(
) {
    use crate::relay::store::StoreHandle;
    if removal_scope_clean_roots(concat!(module_path!(), "::", "integration_401_proves_only_the_actual_failed_request_key_and_preserves_other_saved_credentials")) { return; }
    for phase in ["other-saved-key", "owned-proof"] {
        type Change = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Change>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |m, p, key| {
            if m == "GET" && p == "/v1/webhooks" && key == OLD {
                effect
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one actual rejected-key request")();
                return rejected();
            }
            if m == "GET" && p == "/v1/agents/gone" && key == CURRENT {
                return agent("agent-gone", "gone");
            }
            match (m, key) {
                ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
                ("GET", CURRENT) => empty_list(),
                _ => (204, String::new()),
            }
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, OLD, &["acme/api#1"]);
        core.store.update_current(|_| ()).unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let changed: Arc<Mutex<Option<(Registration, Option<Secret>)>>> = Arc::default();
        let exact = changed.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    let row = s
                        .registrations
                        .iter_mut()
                        .find(|r| r.name == "gone")
                        .unwrap();
                    if phase == "other-saved-key" {
                        row.workspace_key = Some(Secret::new("rk_test_saved_b"));
                    }
                    *exact.lock().unwrap() = Some((row.clone(), s.tokens.get("gone").cloned()));
                })
                .unwrap();
        }));
        let result = core.unregister_archived("gone").await;
        assert!(
            hook.lock().unwrap().is_none(),
            "{phase}: actual OLD-key 401 was reached"
        );
        let calls = seen.lock().unwrap().clone();
        assert_eq!(
            calls
                .iter()
                .filter(|(m, p, k)| m == "GET" && p == "/v1/webhooks" && k == OLD)
                .count(),
            1
        );
        let proofs = calls
            .iter()
            .filter(|(m, p, k)| m == "GET" && p == "/v1/agents/gone" && k == CURRENT)
            .count();
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if phase == "other-saved-key" {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy);
            assert_eq!(
                proofs, 0,
                "an OLD request cannot justify proving/bulk-replacing independently saved B"
            );
            assert!(
                calls.iter().all(|(m, _, _)| m != "DELETE"),
                "no cleanup effect after the pre-effect credential replacement"
            );
            assert!(
                calls.iter().all(|(_, _, k)| k != "rk_test_saved_b"),
                "the replacement bearer is never adopted for network"
            );
            let expected = changed.lock().unwrap().clone().unwrap();
            assert_eq!(
                reopened.read(|s| (
                    s.registration_named("gone").unwrap().clone(),
                    s.tokens.get("gone").cloned()
                )),
                expected,
                "full independently saved owner/credential and pending evidence remain unchanged"
            );
        } else {
            result.unwrap();
            assert_eq!(
                proofs, 1,
                "captured OLD can legitimately prove current C once"
            );
            assert!(calls.iter().any(|(m, p, k)| m == "DELETE"
                && p.ends_with("/webhooks/rf_sub_0")
                && k == RELAYFILE));
            assert!(
                calls
                    .iter()
                    .any(|(m, p, k)| m == "DELETE" && p == "/v1/agents/gone" && k == CURRENT),
                "proved credential and own resource CAS progress reach canonical cleanup"
            );
            assert!(reopened.read(|s| s.registration_named("gone").is_none()));
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn captured_absent_teardown_rechecks_delivery_and_alias_waits_without_stopping_reattached_invocations(
) {
    use crate::relay::store::{AgentAlias, GateEnrolment, StoreHandle};
    if removal_scope_clean_roots(concat!(module_path!(), "::", "captured_absent_teardown_rechecks_delivery_and_alias_waits_without_stopping_reattached_invocations")) { return; }
    for phase in [
        "primary-absence",
        "primary-absence-nonspawn",
        "alias-absence",
        "same-handle-reattach",
        "other-handle-reattach",
        "replacement-invocation",
    ] {
        let (base, seen, _server) = relaycast(|m, p, k| {
            assert_eq!(
                (m, p, k),
                ("DELETE", "/v1/agent", "rg_captured_alias"),
                "absence permits only the sampled alias, never canonical DELETE"
            );
            (204, String::new())
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let stopped = Arc::new(AbsentSpawnProbe::default());
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                spawner: stopped.clone(),
                ..Default::default()
            },
        );
        let mut owner = registration("gone", "captured-absent-target", &base);
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.gate = Some(GateEnrolment {
            recovery: None,
            expires_at: "2099-01-01T00:00:00Z".into(),
            renew_at: "2098-01-01T00:00:00Z".into(),
        });
        owner.spawn = Some(serde_json::from_value(serde_json::json!({"nodeID":"node","nodeName":"desk","invocationID":"captured-old-invocation","harness":"codex"})).unwrap());
        if phase == "primary-absence-nonspawn" {
            owner.spawn = None;
        }
        owner.alias = Some(AgentAlias {
            name: "captured-alias".into(),
            agent_id: "captured-alias-id".into(),
            token: Secret::new("rg_captured_alias"),
            registered_at: "2026-12-03T00:00:00Z".into(),
            gate: None,
        });
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("rg_captured_canonical")))
            .unwrap();
        let mut primary = if phase != "alias-absence" {
            Some(core.agent_locks.get("gone").lock_owned().await)
        } else {
            None
        };
        let alias = core.agent_locks.get("captured-alias").lock_owned().await;
        let cleanup = core.unregister_archived("gone");
        tokio::pin!(cleanup);
        assert!(matches!(
            futures_util::poll!(&mut cleanup),
            std::task::Poll::Pending
        ));
        assert!(core
            .target_locks
            .get(&owner.target.key())
            .try_lock_owned()
            .is_err());
        if owner.spawn.is_some() {
            assert!(core.try_lock_spawn_action("gone").is_none());
        }
        assert!(seen.lock().unwrap().is_empty() && _server.accepted_count() == 0);
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        other.update_current(|s| s.remove("gone")).unwrap();
        if let Some(held) = primary.take() {
            drop(held);
            assert!(
                matches!(futures_util::poll!(&mut cleanup), std::task::Poll::Pending),
                "confirmed absence now waits at the actual alias delivery guard"
            );
            assert!(seen.lock().unwrap().is_empty() && _server.accepted_count() == 0);
        }
        let replaced = matches!(
            phase,
            "same-handle-reattach" | "other-handle-reattach" | "replacement-invocation"
        );
        let mut replacement = owner.clone();
        if phase == "replacement-invocation" {
            replacement.target.id = "replacement-target".into();
            replacement.spawn.as_mut().unwrap().invocation_id = "replacement-invocation".into();
        }
        if replaced {
            if phase == "same-handle-reattach" {
                core.store
                    .update_current(|s| s.add(replacement.clone(), Secret::new("rg_current_owner")))
                    .unwrap();
            } else {
                other
                    .update_current(|s| s.add(replacement.clone(), Secret::new("rg_current_owner")))
                    .unwrap();
            }
        }
        drop(alias);
        let result = cleanup.await;
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if replaced {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            assert!(
                seen.lock().unwrap().is_empty() && _server.accepted_count() == 0,
                "{phase}: no alias/canonical effect after reattachment"
            );
            assert!(
                stopped.0.lock().unwrap().is_empty(),
                "{phase}: neither old nor replacement target stopped"
            );
            assert_eq!(
                reopened.read(|s| s.registration_named("gone").unwrap().clone()),
                core.store
                    .read(|s| s.registration_named("gone").unwrap().clone())
            );
            assert_eq!(
                reopened.read(|s| s.tokens["gone"].clone()),
                Secret::new("rg_current_owner")
            );
            core.retry_absent_spawn_cleanups().await;
            assert!(
                stopped.0.lock().unwrap().is_empty(),
                "{phase}: retained memo is not stop permission"
            );
        } else {
            result.unwrap();
            assert_eq!(
                seen.lock().unwrap().as_slice(),
                &[(
                    "DELETE".into(),
                    "/v1/agent".into(),
                    "rg_captured_alias".into()
                )]
            );
            assert_eq!(
                stopped.0.lock().unwrap().as_slice(),
                if owner.spawn.is_some() {
                    std::slice::from_ref(&owner.target)
                } else {
                    &[][..]
                }
            );
            assert!(reopened.read(|s| s.registration_named("gone").is_none()));
            core.retry_absent_spawn_cleanups().await;
            assert_eq!(
                stopped.0.lock().unwrap().len(),
                usize::from(owner.spawn.is_some()),
                "successful exact cleanup retires the memo; nonspawn has no stop authority"
            );
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn absent_spawn_cleanup_retains_postcommit_read_errors_and_retries_only_the_exact_unheld_owner(
) {
    let mut maintenance_settled = true;
    use crate::relay::store::{GateEnrolment, StoreHandle};
    if removal_scope_clean_roots(concat!(module_path!(), "::", "absent_spawn_cleanup_retains_postcommit_read_errors_and_retries_only_the_exact_unheld_owner")) { return; }
    type RestoreStore = FaultStoreRestore;
    for phase in [
        "retry",
        "same-handle-reattach",
        "other-handle-reattach",
        "observed-replacement",
        "action-busy",
        "target-busy",
        "delivery-busy",
        "shutdown",
    ] {
        type Change = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Change>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |m, p, k| {
            assert_eq!((m, p, k), ("DELETE", "/v1/agent", "rg_absent_original"));
            effect
                .lock()
                .unwrap()
                .take()
                .expect("one canonical deletion boundary")();
            (204, String::new())
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let stopped = Arc::new(AbsentSpawnProbe::default());
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                spawner: stopped.clone(),
                ..Default::default()
            },
        );
        let mut owner = registration("gone", "postcommit-old-target", &base);
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.gate = Some(GateEnrolment {
            recovery: None,
            expires_at: "2099-01-01T00:00:00Z".into(),
            renew_at: "2098-01-01T00:00:00Z".into(),
        });
        owner.spawn = Some(serde_json::from_value(serde_json::json!({"nodeID":"node","nodeName":"desk","invocationID":"postcommit-old-invocation","harness":"codex"})).unwrap());
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("rg_absent_original")))
            .unwrap();
        let other = Arc::new(StoreHandle::open(core.store.path(), &core.machine_prefix));
        let eraser = other.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            eraser.update_current(|s| s.remove("gone")).unwrap();
        }));
        let path = core.store.path();
        let restore = RestoreStore {
            backup: path.with_extension("absent-fixture-backup"),
            path: path.clone(),
        };
        let bad_path = path.clone();
        let backup = restore.backup.clone();
        let failed_at_absence = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hit = failed_at_absence.clone();
        let _probe = crate::relay::spawn::absent_stop_probe::once(
            &path,
            "gone",
            Box::new(move || {
                let saved: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&bad_path).unwrap()).unwrap();
                assert!(
                    saved["registrations"].as_array().unwrap().is_empty(),
                    "the real local commit already saved absence before fault injection"
                );
                std::fs::rename(&bad_path, &backup).unwrap();
                std::fs::create_dir(&bad_path).unwrap(); // actual next fresh read is an I/O error
                hit.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        let error = core.unregister_archived("gone").await.unwrap_err();
        assert_eq!(error.data.kind, ErrorKind::StoreFailed, "{phase}");
        assert!(failed_at_absence.load(std::sync::atomic::Ordering::SeqCst));
        assert!(hook.lock().unwrap().is_none());
        assert!(stopped.0.lock().unwrap().is_empty());
        core.retry_absent_spawn_cleanups().await; // still unreadable: no stop or new HTTP
        assert!(stopped.0.lock().unwrap().is_empty());
        restore.restore().expect("normal fault fixture restoration");
        let mut replacement = owner.clone();
        replacement.archived_at = None;
        replacement.missing_since = None;
        if phase == "observed-replacement" {
            replacement.target.id = "observed-new-target".into();
            replacement.spawn.as_mut().unwrap().invocation_id = "observed-new-invocation".into();
        }
        let reattached = matches!(
            phase,
            "same-handle-reattach" | "other-handle-reattach" | "observed-replacement"
        );
        if reattached {
            if phase == "same-handle-reattach" {
                core.store
                    .update_current(|s| {
                        s.add(replacement.clone(), Secret::new("rg_reattached_current"))
                    })
                    .unwrap();
            } else {
                other
                    .update_current(|s| {
                        s.add(replacement.clone(), Secret::new("rg_reattached_current"))
                    })
                    .unwrap();
            }
        }
        let observed_work = if phase == "observed-replacement" {
            core.store.update_current(|_| ()).unwrap();
            core.observe_spawned().await;
            let work = core.spawned_work();
            assert!(
                work.contains_key("gone"),
                "actual observation creates the fully running replacement ledger entry"
            );
            other.update_current(|s| s.remove("gone")).unwrap();
            Some(work)
        } else {
            None
        };
        let action = if phase == "action-busy" {
            Some(core.try_lock_spawn_action("gone").unwrap())
        } else {
            None
        };
        let target = if phase == "target-busy" {
            Some(
                core.target_locks
                    .get(&owner.target.key())
                    .lock_owned()
                    .await,
            )
        } else {
            None
        };
        let delivery = if phase == "delivery-busy" {
            Some(core.agent_locks.get("gone").lock_owned().await)
        } else {
            None
        };
        if phase == "shutdown" {
            core.request_shutdown();
        }
        // The ordinary maintenance entry retries this even without Gate cleanup.
        maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
        let must_wait = reattached || phase.ends_with("-busy") || phase == "shutdown";
        assert_eq!(
            stopped.0.lock().unwrap().len(),
            usize::from(!must_wait),
            "{phase}: only an exact currently absent, unheld owner may stop"
        );
        if let Some(work) = observed_work {
            assert_eq!(
                core.spawned_work(),
                work,
                "the fully observed replacement record survives even after its row disappeared"
            );
        }
        if reattached && phase != "observed-replacement" {
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            assert_eq!(
                reopened.read(|s| s.registration_named("gone").unwrap().spawn.clone()),
                replacement.spawn
            );
            assert_eq!(
                reopened.read(|s| s.tokens["gone"].clone()),
                Secret::new("rg_reattached_current")
            );
        }
        drop(action);
        drop(target);
        drop(delivery);
        if phase.ends_with("-busy") {
            maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
            assert_eq!(
                stopped.0.lock().unwrap().as_slice(),
                std::slice::from_ref(&owner.target),
                "{phase}: releasing the real guard allows normal retry progress"
            );
        }
        maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
        assert_eq!(
            stopped.0.lock().unwrap().len(),
            usize::from(!reattached && phase != "shutdown"),
            "no duplicate stop after success or stop after a retained conflict"
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[(
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_absent_original".into()
            )],
            "retained local cleanup never repeats canonical/alias HTTP"
        );
        core.stop().await;
        assert!(maintenance_settled, "every scheduled cleanup pass must settle its actual owned work within the fixture budget");
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n30_gate_failed_renewal_preserves_a_changed_saved_bearer() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n30_gate_failed_renewal_preserves_a_changed_saved_bearer"
    )) {
        return;
    }
    use crate::relay::store::{GateEnrolment, StoreHandle};
    for phase in ["same", "rotated", "missing", "absent"] {
        let writer: Arc<Mutex<Option<StoreHandle>>> = Arc::default();
        let effect = writer.clone();
        let captured: Arc<
            Mutex<
                Option<(
                    Vec<Registration>,
                    std::collections::BTreeMap<String, Secret>,
                )>,
            >,
        > = Arc::default();
        let exact = captured.clone();
        let registers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let posts = registers.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            if method == "DELETE" && path == "/v1/agent" {
                if key == "rg_failed_recovered_fixture" {
                    return (204, String::new());
                }
                assert!(matches!(
                    key,
                    "rg_failed_original_fixture" | "rg_failed_replacement_fixture"
                ));
                return (401, r#"{"ok":false,"error":{"code":"relaygate_unauthenticated","message":"fixtureA refused"}}"#.into());
            }
            assert_eq!(
                (method, path, key),
                ("POST", "/v1/register", "sh_at_removal_fixture")
            );
            if posts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                assert_eq!(phase, "rotated", "only a fresh second removal renews B");
                return (200, serde_json::json!({"ok":true,"data":{"agent_id":"agent-gone","gid":1,"user_id":"fixture-user","token":"rg_failed_recovered_fixture","expires_at":"2099-01-01T00:00:00Z"}}).to_string());
            }
            let writer = effect.lock().unwrap();
            let other = writer.as_ref().unwrap();
            other
                .update_current(|s| match phase {
                    "rotated" => {
                        s.tokens
                            .insert("gone".into(), Secret::new("rg_failed_replacement_fixture"));
                    }
                    "missing" => {
                        s.tokens.remove("gone");
                    }
                    "absent" => s.remove("gone"),
                    _ => {}
                })
                .unwrap();
            *exact.lock().unwrap() =
                Some(other.read(|s| (s.registrations.clone(), s.tokens.clone())));
            (403, r#"{"ok":false,"error":{"code":"relaygate_denied","message":"fixture renewal refused"}}"#.into())
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let cloud = Arc::new(N10RemovalDeviceCloud {
            effect: Mutex::new(None),
            hits: std::sync::atomic::AtomicUsize::new(0),
        });
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                cloud,
                ..Default::default()
            },
        );
        core.store
            .update_current(|s| {
                let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                owner.machine_prefix = Some(core.machine_prefix.clone());
                owner.archived_at = Some("2026-12-03T00:00:00Z".into());
                owner.gate = Some(GateEnrolment {
                    recovery: Some(Secret::new("n30-recovery-proof-fixture")),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                });
                s.add(owner, Secret::new("rg_failed_original_fixture"));
            })
            .unwrap();
        *writer.lock().unwrap() = Some(StoreHandle::open(core.store.path(), &core.machine_prefix));
        let result = core.unregister_archived("gone").await;
        assert!(
            captured.lock().unwrap().is_some(),
            "{phase}: actual renewal POST callback ran"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (
                    "DELETE".into(),
                    "/v1/agent".into(),
                    "rg_failed_original_fixture".into()
                ),
                (
                    "POST".into(),
                    "/v1/register".into(),
                    "sh_at_removal_fixture".into()
                ),
            ],
            "{phase}: no B DELETE, second renewal, fallback or hidden retry"
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if matches!(phase, "rotated" | "missing") {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            assert_eq!(
                reopened.read(|s| (s.registrations.clone(), s.tokens.clone())),
                captured.lock().unwrap().clone().unwrap(),
                "{phase}: exact concurrent owner/token retained"
            );
        } else {
            result.unwrap();
            assert!(
                reopened.read(|s| s.registration_named("gone").is_none()),
                "{phase}: still-current definitive refusal or true absence completes"
            );
        }
        if phase == "rotated" {
            // A fresh removal captures B. Its own401 must cause a real
            // registration, not inherit A's stopped bit and silently drop B.
            core.unregister_archived("gone").await.unwrap();
            assert_eq!(registers.load(std::sync::atomic::Ordering::SeqCst), 2);
            assert_eq!(
                *seen.lock().unwrap(),
                vec![
                    (
                        "DELETE".into(),
                        "/v1/agent".into(),
                        "rg_failed_original_fixture".into()
                    ),
                    (
                        "POST".into(),
                        "/v1/register".into(),
                        "sh_at_removal_fixture".into()
                    ),
                    (
                        "DELETE".into(),
                        "/v1/agent".into(),
                        "rg_failed_replacement_fixture".into()
                    ),
                    (
                        "POST".into(),
                        "/v1/register".into(),
                        "sh_at_removal_fixture".into()
                    ),
                    (
                        "DELETE".into(),
                        "/v1/agent".into(),
                        "rg_failed_recovered_fixture".into()
                    ),
                ],
                "fresh B request renews once and deletes only the issued same-owner bearer"
            );
            assert!(StoreHandle::open(core.store.path(), &core.machine_prefix)
                .read(|s| s.registration_named("gone").is_none()));
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n30_gate_bearer_selection_rechecks_resources_after_its_lock_wait() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n30_gate_bearer_selection_rechecks_resources_after_its_lock_wait"
    )) {
        return;
    }
    use crate::relay::store::{GateEnrolment, StoreHandle, Webhook};
    for phase in [
        "same",
        "title",
        "token",
        "webhook",
        "channel",
        "integration",
        "workspace-key",
        "absent",
    ] {
        let (base, seen, _server) = relaycast(|m, p, _| {
            assert_eq!((m, p), ("DELETE", "/v1/agent"));
            (204, String::new())
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                owner.machine_prefix = Some(core.machine_prefix.clone());
                owner.archived_at = Some("2026-12-03T00:00:00Z".into());
                owner.gate = Some(GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                });
                s.add(owner, Secret::new("rg_resource_original_fixture"));
            })
            .unwrap();
        let owner = core
            .store
            .read(|s| s.registration_named("gone").unwrap().clone());
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let held = core.gate_locks.get("gone").lock_owned().await;
        let cleanup = core.unregister_archived("gone");
        tokio::pin!(cleanup);
        assert!(
            futures_util::poll!(cleanup.as_mut()).is_pending(),
            "{phase}: real removal waits"
        );
        assert!(
            core.agent_locks.get("gone").try_lock_owned().is_err(),
            "{phase}: actual delivery guard already held"
        );
        assert!(
            core.target_locks
                .get(&owner.target.key())
                .try_lock_owned()
                .is_err(),
            "{phase}: actual target guard already held"
        );
        assert!(
            seen.lock().unwrap().is_empty() && _server.accepted_count() == 0,
            "{phase}: zeroHTTP before Gate lock release"
        );
        other
            .update_current(|s| {
                if phase == "absent" {
                    s.remove("gone");
                    return;
                }
                let row = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.name == "gone")
                    .unwrap();
                match phase {
                    "title" => row.title = "unrelated concurrent title".into(),
                    "token" => {
                        s.tokens
                            .insert("gone".into(), Secret::new("rg_resource_rotated_fixture"));
                    }
                    "webhook" => {
                        row.webhook = Some(Webhook {
                            id: "new-hook".into(),
                            url: "https://fixture.invalid/hook".into(),
                            token: Secret::new("wh_fixture_resource"),
                            channel_id: "new-channel".into(),
                            channel_name: "new-channel".into(),
                        })
                    }
                    "channel" => {
                        row.integration_channel_id = Some("new-channel".into());
                        row.integration_channel_name = Some("new-channel".into());
                    }
                    "integration" => {
                        row.integrations = Some(vec![crate::relay::store::Integration::new(
                            "github",
                            "acme/new#2",
                            "new-workspace",
                        )])
                    }
                    "workspace-key" => {
                        row.workspace_key = Some(Secret::new("rk_test_new_workspace"))
                    }
                    _ => {}
                }
            })
            .unwrap();
        let saved = other.read(|s| (s.registrations.clone(), s.tokens.clone()));
        drop(held);
        let result = tokio::time::timeout(Duration::from_secs(5), cleanup.as_mut())
            .await
            .expect("fresh Gate scope decision bounded");
        let blocked = matches!(
            phase,
            "webhook" | "channel" | "integration" | "workspace-key"
        );
        let expected = if blocked || phase == "absent" {
            vec![]
        } else {
            vec![(
                "DELETE".into(),
                "/v1/agent".into(),
                if phase == "token" {
                    "rg_resource_rotated_fixture".into()
                } else {
                    "rg_resource_original_fixture".into()
                },
            )]
        };
        assert_eq!(
            *seen.lock().unwrap(),
            expected,
            "{phase}: exact fresh-bearer decision before anycanonicalDELETE"
        );
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if blocked {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            assert_eq!(
                reopened.read(|s| (s.registrations.clone(), s.tokens.clone())),
                saved,
                "{phase}: fullcurrentresources retained"
            );
        } else {
            result.unwrap();
            assert!(
                reopened.read(|s| s.registration_named("gone").is_none()),
                "{phase}: harmless change, bearer rotation ortrueabsence converges"
            );
        }
        drop(cleanup);
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n30_absent_gate_alias_read_errors_keep_progress_and_distinct_owner_scopes() {
    let mut maintenance_settled = true;
    use crate::relay::store::{AgentAlias, GateEnrolment, RetiredAlias, StoreHandle};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n30_absent_gate_alias_read_errors_keep_progress_and_distinct_owner_scopes"
    )) {
        return;
    }

    type RestoreStore = FaultStoreRestore;

    async fn captured_absence(
        core: &Arc<Core>,
        other: &StoreHandle,
        owner: &Registration,
    ) -> Result<(), RpcError> {
        let held = core.agent_locks.get(&owner.name).lock_owned().await;
        let removal = core.unregister_archived(&owner.name);
        tokio::pin!(removal);
        assert!(matches!(
            futures_util::poll!(&mut removal),
            std::task::Poll::Pending
        ));
        assert!(
            core.target_locks
                .get(&owner.target.key())
                .try_lock_owned()
                .is_err(),
            "actual removal owns the target while waiting for this delivery lock"
        );
        other.update_current(|s| s.remove(&owner.name)).unwrap();
        drop(held);
        removal.await
    }

    for spawned in [false, true] {
        for phase in [
            "resume",
            "replacement",
            "duplicate",
            "new-alias",
            "remapped-pair",
            "rotated-credential",
        ] {
            type Change = Box<dyn FnOnce() + Send>;
            let hook: Arc<Mutex<Option<Change>>> = Arc::default();
            let effect = hook.clone();
            let (base, seen, _server) = relaycast(move |m, p, k| {
                assert_eq!((m, p), ("DELETE", "/v1/agent"));
                if k == "rg_alias_a_active_fixture" || k == "rg_alias_b_active_fixture" {
                    if let Some(effect) = effect.lock().unwrap().take() {
                        effect();
                    }
                }
                if phase == "rotated-credential" && k == "rg_alias_a_retired_fixture" {
                    return (401, r#"{"ok":false,"error":{"code":"relaygate_unauthenticated","message":"old fixture credential refused"}}"#.into());
                }
                (204, String::new())
            });
            let (template, _home) = core(&base);
            let config = template.config.clone();
            drop(template);
            let stopped = Arc::new(AbsentSpawnProbe::default());
            let (core, _signals) = Core::with_plugins(
                config,
                crate::relay::daemon::Plugins {
                    spawner: stopped.clone(),
                    ..Default::default()
                },
            );
            let alias = |name: &str, token: &str| AgentAlias {
                name: name.into(),
                agent_id: format!("agent-{name}"),
                token: Secret::new(token),
                registered_at: "2026-12-03T00:00:00Z".into(),
                gate: None,
            };
            let mut owners = Vec::new();
            for (name, target, active, retired, active_token, retired_token) in [
                (
                    "gone-a",
                    "01a0c221-6806-7210-af25-97e104b15071",
                    "alias-a-active",
                    "alias-a-retired",
                    "rg_alias_a_active_fixture",
                    "rg_alias_a_retired_fixture",
                ),
                (
                    "gone-b",
                    "01a0c221-6806-7210-af25-97e104b15072",
                    "alias-b-active",
                    "alias-b-retired",
                    "rg_alias_b_active_fixture",
                    "rg_alias_b_retired_fixture",
                ),
            ] {
                let mut owner = registration(name, target, &base);
                owner.machine_prefix = Some(core.machine_prefix.clone());
                owner.gate = Some(GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                });
                owner.alias = Some(alias(active, active_token));
                owner.retired_aliases = Some(vec![RetiredAlias {
                    alias: alias(retired, retired_token),
                    retired_at: "2026-12-03T00:00:00Z".into(),
                }]);
                if spawned {
                    owner.spawn = Some(serde_json::from_value(serde_json::json!({"nodeID":"node","nodeName":"desk","invocationID":format!("invocation-{name}"),"harness":"codex"})).unwrap());
                }
                core.store
                    .update_current(|s| {
                        s.add(owner.clone(), Secret::new("rg_alias_canonical_fixture"))
                    })
                    .unwrap();
                owners.push(owner);
            }
            if spawned {
                core.observe_spawned().await;
                let work = core.spawned_work();
                assert!(
                    owners.iter().all(|owner| work.contains_key(&owner.name)),
                    "actual live observation supplies each distinct spawn's ledger record"
                );
            }
            core.store
                .update_current(|s| {
                    for owner in &owners {
                        s.registrations
                            .iter_mut()
                            .find(|r| r.name == owner.name)
                            .unwrap()
                            .archived_at = Some("2026-12-03T00:00:00Z".into());
                    }
                })
                .unwrap();
            owners = core.store.read(|s| {
                owners
                    .iter()
                    .map(|owner| s.registration_named(&owner.name).unwrap().clone())
                    .collect()
            });
            let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
            let path = core.store.path();
            let restore = RestoreStore {
                backup: path.with_extension("alias-progress-backup"),
                path: path.clone(),
            };
            for owner in &owners {
                let fault_path = path.clone();
                let backup = restore.backup.clone();
                let hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let fault_hit = hit.clone();
                *hook.lock().unwrap() = Some(Box::new(move || {
                    std::fs::rename(&fault_path, &backup).unwrap();
                    std::fs::create_dir(&fault_path).unwrap();
                    fault_hit.store(true, std::sync::atomic::Ordering::SeqCst);
                }));
                let before = seen.lock().unwrap().len();
                let error = captured_absence(&core, &other, owner).await.unwrap_err();
                assert_eq!(
                    error.data.kind,
                    ErrorKind::StoreFailed,
                    "{spawned}/{phase}: real read failure after first alias"
                );
                assert!(hit.load(std::sync::atomic::Ordering::SeqCst));
                assert!(hook.lock().unwrap().is_none());
                assert_eq!(seen.lock().unwrap().len(), before + 1);
                assert_eq!(
                    seen.lock().unwrap().last().unwrap().2,
                    owner.alias.as_ref().unwrap().token.expose()
                );
                let pending = core.pending_absent_gate_aliases(owner).unwrap();
                assert_eq!(
                    pending,
                    owner.retired().cloned().collect::<Vec<_>>(),
                    "only the exact unstarted alias survives the completed first DELETE"
                );
                maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
                assert_eq!(
                    seen.lock().unwrap().len(),
                    before + 1,
                    "unreadable Store must retain work without another DELETE"
                );
                assert!(
                    stopped.0.lock().unwrap().is_empty(),
                    "unfinished alias responsibility precedes any local stop"
                );
                restore.restore().expect("normal fault fixture restoration");
            }
            assert!(
                owners
                    .iter()
                    .all(|owner| core.has_absent_gate_alias_cleanup(owner)),
                "two absent native owners must not collapse through spawn=None equality"
            );
            let mut expected = vec!["rg_alias_a_active_fixture", "rg_alias_b_active_fixture"];
            if matches!(phase, "remapped-pair" | "rotated-credential") {
                // Each individual saved registration still has unique alias
                // names. The retained unfinished capture has old X/idA;
                // this actual later capture adds X/idB or a new bearer for
                // the SAME X/idA, without resetting completed A1. The old
                // bearer is refused in the latter cell; only the new one
                // can actually remove that remote alias.
                let mut recaptured = owners[0].clone();
                let remapped = &mut recaptured.retired_aliases.as_mut().unwrap()[0].alias;
                if phase == "remapped-pair" {
                    remapped.agent_id = "agent-alias-a-remapped".into();
                }
                remapped.token = Secret::new("rg_alias_a_remapped_fixture");
                core.store
                    .update_current(|s| {
                        s.add(
                            recaptured.clone(),
                            Secret::new("rg_alias_canonical_fixture"),
                        )
                    })
                    .unwrap();
                let held_alias = core.agent_locks.get("alias-a-retired").lock_owned().await;
                let primary = core.agent_locks.get(&recaptured.name).lock_owned().await;
                let removal = core.unregister_archived(&recaptured.name);
                tokio::pin!(removal);
                assert!(matches!(
                    futures_util::poll!(&mut removal),
                    std::task::Poll::Pending
                ));
                assert!(core
                    .target_locks
                    .get(&recaptured.target.key())
                    .try_lock_owned()
                    .is_err());
                other
                    .update_current(|s| s.remove(&recaptured.name))
                    .unwrap();
                drop(primary);
                assert!(matches!(
                    futures_util::poll!(&mut removal),
                    std::task::Poll::Pending
                ));
                let expected_pending = vec![
                    owners[0].retired().next().unwrap().clone(),
                    recaptured.retired().next().unwrap().clone(),
                ];
                assert_eq!(core.pending_absent_gate_aliases(&recaptured), Some(expected_pending.clone()),
                    "real confirmed-absence capture unions both exact credentials before the held alias wait");
                assert_eq!(
                    seen.lock().unwrap().len(),
                    2,
                    "no started pair was repeated during fresh capture"
                );
                std::fs::rename(&path, &restore.backup).unwrap();
                std::fs::create_dir(&path).unwrap();
                drop(held_alias);
                let error = removal.await.unwrap_err();
                assert_eq!(error.data.kind, ErrorKind::StoreFailed);
                assert_eq!(
                    core.pending_absent_gate_aliases(&recaptured),
                    Some(expected_pending),
                    "both exact credentials remain unstarted after actual read failure"
                );
                assert_eq!(seen.lock().unwrap().len(), 2);
                assert!(stopped.0.lock().unwrap().is_empty());
                restore.restore().expect("normal fault fixture restoration");
                maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
                expected.extend([
                    "rg_alias_a_retired_fixture",
                    "rg_alias_a_remapped_fixture",
                    "rg_alias_b_retired_fixture",
                ]);
                assert!(!core.has_absent_gate_alias_cleanup(&owners[0]));
                assert!(!core.has_absent_gate_alias_cleanup(&owners[1]));
            } else if matches!(phase, "duplicate" | "new-alias") {
                let mut recaptured = owners[0].clone();
                if phase == "new-alias" {
                    recaptured
                        .retired_aliases
                        .as_mut()
                        .unwrap()
                        .push(RetiredAlias {
                            alias: alias("alias-a-later", "rg_alias_a_later_fixture"),
                            retired_at: "2026-12-03T01:00:00Z".into(),
                        });
                }
                core.store
                    .update_current(|s| {
                        s.add(
                            recaptured.clone(),
                            Secret::new("rg_alias_canonical_fixture"),
                        )
                    })
                    .unwrap();
                captured_absence(&core, &other, &recaptured).await.unwrap();
                expected.push("rg_alias_a_retired_fixture");
                if phase == "new-alias" {
                    expected.push("rg_alias_a_later_fixture");
                }
                assert!(!core.has_absent_gate_alias_cleanup(&recaptured));
                assert_eq!(
                    stopped.0.lock().unwrap().as_slice(),
                    if spawned {
                        std::slice::from_ref(&owners[0].target)
                    } else {
                        &[][..]
                    }
                );
                maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
                expected.push("rg_alias_b_retired_fixture");
            } else {
                let held_alias = core.agent_locks.get("alias-a-retired").lock_owned().await;
                maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
                expected.push("rg_alias_b_retired_fixture");
                assert!(core.has_absent_gate_alias_cleanup(&owners[0]));
                assert!(!core.has_absent_gate_alias_cleanup(&owners[1]));
                assert_eq!(stopped.0.lock().unwrap().as_slice(), if spawned { std::slice::from_ref(&owners[1].target) } else { &[][..] },
                    "busy exact alias prevents only its own teardown; other captured owner progresses");
                drop(held_alias);
                if phase == "replacement" {
                    let mut replacement = owners[0].clone();
                    replacement.agent_id = "replacement-agent-a".into();
                    replacement.target.id = "01a0c221-6806-7210-af25-97e104b15073".into();
                    if let Some(spawn) = &mut replacement.spawn {
                        spawn.invocation_id = "replacement-invocation".into();
                    }
                    other
                        .update_current(|s| {
                            s.add(
                                replacement.clone(),
                                Secret::new("rg_alias_replacement_fixture"),
                            )
                        })
                        .unwrap();
                    let saved =
                        StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| {
                            (
                                s.registration_named(&replacement.name).unwrap().clone(),
                                s.tokens[&replacement.name].clone(),
                            )
                        });
                    maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
                    let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
                    assert_eq!(
                        reopened.read(|s| (
                            s.registration_named(&replacement.name).unwrap().clone(),
                            s.tokens[&replacement.name].clone()
                        )),
                        saved,
                        "replacement keeps its complete canonical row and saved bearer"
                    );
                    assert!(core.has_absent_gate_alias_cleanup(&owners[0]));
                } else {
                    maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
                    expected.push("rg_alias_a_retired_fixture");
                    assert!(!core.has_absent_gate_alias_cleanup(&owners[0]));
                }
            }
            let calls = seen.lock().unwrap().clone();
            assert!(calls
                .iter()
                .all(|(m, p, _)| m == "DELETE" && p == "/v1/agent"));
            assert_eq!(
                calls.iter().map(|(_, _, k)| k.as_str()).collect::<Vec<_>>(),
                expected,
                "{spawned}/{phase}: no canonical request, repeated started pair, or extra renewal"
            );
            let stop_before = stopped.0.lock().unwrap().clone();
            assert_eq!(
                stop_before.len(),
                if spawned {
                    if phase == "replacement" {
                        1
                    } else {
                        2
                    }
                } else {
                    0
                }
            );
            let mut exact_stops = stop_before.clone();
            exact_stops.sort();
            let mut wanted_stops = if !spawned {
                Vec::new()
            } else if phase == "replacement" {
                vec![owners[1].target.clone()]
            } else {
                owners
                    .iter()
                    .map(|owner| owner.target.clone())
                    .collect::<Vec<_>>()
            };
            wanted_stops.sort();
            assert_eq!(
                exact_stops, wanted_stops,
                "every actual local stop has the exact captured target, once"
            );
            maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
            assert_eq!(
                *seen.lock().unwrap(),
                calls,
                "settled pairs never repeat on the next maintenance pass"
            );
            assert_eq!(
                *stopped.0.lock().unwrap(),
                stop_before,
                "settled local teardown never repeats"
            );
            core.stop().await;
            assert!(maintenance_settled, "every scheduled cleanup pass must settle its actual owned work within the fixture budget");
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n30_alias_completion_survives_verified_node_carryover_during_its_actual_delete() {
    let mut maintenance_settled = true;
    use crate::relay::store::{AgentAlias, GateEnrolment, RetiredAlias, StoreHandle};
    use std::sync::atomic::{AtomicUsize, Ordering};
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n30_alias_completion_survives_verified_node_carryover_during_its_actual_delete"
    )) {
        return;
    }
    struct KeptHome(Option<tempfile::TempDir>);
    impl Drop for KeptHome {
        fn drop(&mut self) {
            if let Some(home) = self.0.take() {
                eprintln!(
                    "retained incomplete alias carryover fixture: {}",
                    home.keep().display()
                );
            }
        }
    }
    struct Release(Option<std::sync::mpsc::Sender<()>>);
    impl Release {
        fn release(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    impl Drop for Release {
        fn drop(&mut self) {
            self.release();
        }
    }
    struct Shutdown(Arc<Core>);
    impl Drop for Shutdown {
        fn drop(&mut self) {
            self.0.request_shutdown();
        }
    }
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, proceed) = std::sync::mpsc::channel();
    let pause = Arc::new(Mutex::new(Some((entered, proceed))));
    let held_response = pause.clone();
    let exited = Arc::new(AtomicUsize::new(0));
    let callback_exit = exited.clone();
    let (base, seen, _server) = relaycast(move |m, p, k| {
        assert_eq!((m, p), ("DELETE", "/v1/agent"));
        if k == "rg_carry_active_fixture" {
            if let Some((entered, release)) = held_response.lock().unwrap().take() {
                let _ = entered.send(());
                let released = release.recv_timeout(Duration::from_secs(10)).is_ok();
                callback_exit.store(if released { 1 } else { 2 }, Ordering::Release);
                assert!(
                    released,
                    "held alias response safety expiry is failure, not completion"
                );
            }
        }
        (204, String::new())
    });
    let mut release = Release(Some(release));
    let (template, home) = core(&base);
    let mut home = KeptHome(Some(home));
    let config = template.config.clone();
    let workspace = template.workspace().unwrap();
    drop(template);
    let stopped = Arc::new(AbsentSpawnProbe::default());
    let (core, _signals) = Core::with_plugins(
        config,
        crate::relay::daemon::Plugins {
            spawner: stopped.clone(),
            ..Default::default()
        },
    );
    let _shutdown = Shutdown(core.clone());
    *core.workspace.lock().unwrap() = Some(workspace);
    let mut owner = registration("carry-gone", "01a0c221-6806-7210-af25-97e104b15081", &base);
    owner.workspace_key = Some(Secret::new(CURRENT));
    owner.machine_prefix = Some(core.machine_prefix.clone());
    owner.gate = Some(GateEnrolment {
        recovery: None,
        expires_at: "2099-01-01T00:00:00Z".into(),
        renew_at: "2098-01-01T00:00:00Z".into(),
    });
    owner.spawn = Some(serde_json::from_value(serde_json::json!({"nodeID":"carry-old-node","nodeName":"old-desk","invocationID":"carry-same-invocation","harness":"codex"})).unwrap());
    let alias = |name: &str, token: &str| AgentAlias {
        name: name.into(),
        agent_id: format!("agent-{name}"),
        token: Secret::new(token),
        registered_at: "2026-12-03T00:00:00Z".into(),
        gate: None,
    };
    owner.alias = Some(alias("carry-active", "rg_carry_active_fixture"));
    owner.retired_aliases = Some(vec![RetiredAlias {
        alias: alias("carry-retired", "rg_carry_retired_fixture"),
        retired_at: "2026-12-03T00:00:00Z".into(),
    }]);
    core.store
        .update_current(|s| s.add(owner.clone(), Secret::new("rg_carry_canonical_fixture")))
        .unwrap();
    core.observe_spawned().await;
    assert!(
        core.spawned_work().contains_key(&owner.name),
        "real live observation precedes archive/capture"
    );
    core.store
        .update_current(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.name == owner.name)
                .unwrap()
                .archived_at = Some("2026-12-03T00:00:00Z".into())
        })
        .unwrap();
    owner = core
        .store
        .read(|s| s.registration_named(&owner.name).unwrap().clone());
    let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
    let primary = core.agent_locks.get(&owner.name).lock_owned().await;
    let work = core.clone();
    let mut removing = Box::pin(async move { work.unregister_archived("carry-gone").await });
    assert!(matches!(
        futures_util::poll!(&mut removing),
        std::task::Poll::Pending
    ));
    assert!(core
        .target_locks
        .get(&owner.target.key())
        .try_lock_owned()
        .is_err());
    assert!(seen.lock().unwrap().is_empty() && _server.accepted_count() == 0);
    other.update_current(|s| s.remove(&owner.name)).unwrap();
    let mut pending = tokio::spawn(removing);
    drop(primary);
    let entered = matches!(
        tokio::time::timeout(Duration::from_secs(3), waiting).await,
        Ok(Ok(()))
    );
    // The request is already admitted and response held. A separate saved
    // reattachment can legitimately be carried by the live registered hook.
    other
        .update_current(|s| s.add(owner.clone(), Secret::new("rg_carry_reattached_fixture")))
        .unwrap();
    core.store.update_current(|_| ()).unwrap();
    // First real save B is held before translating any evidence. A second
    // actual C carryover must reach a real WouldBlock on that same local guard.
    let (mut carryover, saved_b) = crate::relay::spawn::carryover_probe::arm(
        &core.store.path(),
        "carry-middle-node",
        "carry-new-node",
    );
    struct CarryDone(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for CarryDone {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let first_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let second_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let first_body = first_done.clone();
    let first_core = core.clone();
    let mut first = tokio::task::spawn_blocking(move || {
        let _actual_body_finished = CarryDone(first_body);
        first_core.carry_spawn_node_for_alias_test("carry-middle-node", "middle-desk");
    });
    let first_saved = matches!(
        crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(2), saved_b).await,
        Ok(Ok(()))
    );
    let second_core = core.clone();
    let second_body = second_done.clone();
    let mut second = if first_saved {
        Some(tokio::task::spawn_blocking(move || {
            let _actual_body_finished = CarryDone(second_body);
            second_core.carry_spawn_node_for_alias_test("carry-new-node", "new-desk");
        }))
    } else {
        None
    };
    let second_contended = if first_saved {
        crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(2), async {
            while !carryover.contended() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok()
    } else {
        false
    };
    let saved_b_row = StoreHandle::open(core.store.path(), &core.machine_prefix)
        .try_read_current(|s| s.registration_named(&owner.name).cloned())
        .ok()
        .flatten();
    carryover.release();
    let (first_on_time, mut first_result) =
        crate::relay::daemon::lifecycle_probe::joined_within(Duration::from_secs(5), &mut first)
            .await;
    // A timeout does not consume the JoinHandle or stop a blocking worker.
    // Retain the primary failure, and reawait only still-pending handles.
    if first_result.is_err() {
        release.release();
        first_result = crate::relay::daemon::lifecycle_probe::joined_within(
            Duration::from_secs(5),
            &mut first,
        )
        .await
        .1;
    }
    let (second_on_time, mut second_result) = if let Some(second) = second.as_mut() {
        let (on_time, result) =
            crate::relay::daemon::lifecycle_probe::joined_within(Duration::from_secs(5), second)
                .await;
        (on_time, Some(result))
    } else {
        (false, None)
    };
    if second_result.as_ref().is_some_and(|result| result.is_err()) {
        release.release();
        second_result = Some(
            crate::relay::daemon::lifecycle_probe::joined_within(
                Duration::from_secs(5),
                second.as_mut().unwrap(),
            )
            .await
            .1,
        );
    }
    let carryovers_drained = matches!(&first_result, Ok(Ok(())))
        && matches!(&second_result, Some(Ok(Ok(()))))
        && first_done.load(Ordering::Acquire)
        && second_done.load(Ordering::Acquire);
    let carryovers_settled = first_on_time && second_on_time && carryovers_drained;
    if !first_saved || !second_contended || !carryovers_settled {
        // Never proceed under an uncertain blocking owner. Explicitly release
        // the actual HTTP response; normal test failure remains inside the
        // owned child and KeptHome does not authorize fixture cleanup.
        release.release();
        core.request_shutdown();
        if carryovers_drained {
            core.stop().await;
        }
        drop(_server);
        assert!(first_saved && second_contended && carryovers_settled,
            "actual ordered carryover boundaries: first={first_result:?} second={second_result:?} bodies_finished={carryovers_drained}");
        return;
    }
    let carried = core
        .store
        .read(|s| s.registration_named(&owner.name).unwrap().clone());
    let carried_evidence = core.exact_observed_spawn_binding_for_test(&carried);
    let mut expected = owner.clone();
    expected.spawn.as_mut().unwrap().node_id = "carry-new-node".into();
    expected.spawn.as_mut().unwrap().node_name = "new-desk".into();
    let translated_before_response = core.pending_absent_gate_aliases(&carried);
    let no_stop_before_release = stopped.0.lock().unwrap().is_empty();
    release.release();
    let joined = tokio::time::timeout(Duration::from_secs(15), &mut pending).await;
    // A timeout is not settlement. Do not mutate the Store or begin another
    // maintenance phase while the original removal may still observe it.
    if joined.is_err() {
        pending.abort();
        let _ = pending.await;
        core.stop().await;
        drop(_server); // joins the released HTTP worker before failure
        assert!(
            joined.is_ok(),
            "original carried removal did not settle in time"
        );
        return; // KeptHome retains this failed fixture; no second phase
    }
    let after_response = core.pending_absent_gate_aliases(&carried);
    let retained_before = StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| {
        (
            s.registration_named(&owner.name).cloned(),
            s.tokens.get(&owner.name).cloned(),
        )
    });
    maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
    if !maintenance_settled {
        // This case is contained by the existing owned child. Stop producers,
        // join the released HTTP fixture, and retain KeptHome on failure;
        // never alter its Store or schedule a second phase under live work.
        core.request_shutdown();
        core.stop().await;
        drop(_server);
        panic!("owned alias maintenance did not settle; no later scenario phase was started");
    } // present current owner vetoes remaining alias/stop
    let current_veto_calls = seen.lock().unwrap().clone();
    let current_veto_stops = stopped.0.lock().unwrap().clone();
    let retained_after = StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| {
        (
            s.registration_named(&owner.name).cloned(),
            s.tokens.get(&owner.name).cloned(),
        )
    });
    other.update_current(|s| s.remove(&owner.name)).unwrap();
    maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
    if !maintenance_settled {
        // This case is contained by the existing owned child. Stop producers,
        // join the released HTTP fixture, and retain KeptHome on failure;
        // never alter its Store or schedule a second phase under live work.
        core.request_shutdown();
        core.stop().await;
        drop(_server);
        panic!("owned alias maintenance did not settle; no later scenario phase was started");
    }
    let calls = seen.lock().unwrap().clone();
    let stops = stopped.0.lock().unwrap().clone();
    let completed = !core.has_absent_gate_alias_cleanup(&carried);
    maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
    if !maintenance_settled {
        // This case is contained by the existing owned child. Stop producers,
        // join the released HTTP fixture, and retain KeptHome on failure;
        // never alter its Store or schedule a second phase under live work.
        core.request_shutdown();
        core.stop().await;
        drop(_server);
        panic!("owned alias maintenance did not settle; no later scenario phase was started");
    }
    let repeat_free = *seen.lock().unwrap() == calls && *stopped.0.lock().unwrap() == stops;
    core.stop().await;
    assert!(
        maintenance_settled,
        "every scheduled cleanup pass must settle its actual owned work within the fixture budget"
    );
    assert!(entered && no_stop_before_release);
    assert!(
        first_saved && second_contended && carryovers_settled && carried_evidence,
        "saved B and later saved C retain final exact observed work and memo scope"
    );
    assert_eq!(
        saved_b_row
            .as_ref()
            .and_then(|r| r.spawn.as_ref())
            .map(|s| (s.node_id.as_str(), s.node_name.as_str())),
        Some(("carry-middle-node", "middle-desk"))
    );
    assert_eq!(
        exited.load(Ordering::Acquire),
        1,
        "actual held response explicitly released"
    );
    assert_eq!(
        carried, expected,
        "real production carryover saved only the justified node labels"
    );
    assert_eq!(
        translated_before_response,
        Some(
            owner
                .alias
                .iter()
                .chain(owner.retired())
                .cloned()
                .collect::<Vec<_>>()
        ),
        "actual saved carryover translated the memo before HTTP completed"
    );
    assert!(
        matches!(joined,Ok(Ok(Err(ref e)))if e.data.kind==ErrorKind::Busy),
        "next effect is refused under the still-present carried owner: {joined:?}"
    );
    assert_eq!(
        after_response,
        Some(owner.retired().cloned().collect::<Vec<_>>()),
        "only the still-unstarted alias remains after completion under a relabeled memo"
    );
    assert_eq!(retained_after, retained_before);
    assert_eq!(retained_after.0, Some(carried.clone()));
    assert_eq!(
        retained_after.1,
        Some(Secret::new("rg_carry_reattached_fixture"))
    );
    assert_eq!(
        current_veto_calls,
        vec![(
            "DELETE".into(),
            "/v1/agent".into(),
            "rg_carry_active_fixture".into()
        )]
    );
    assert!(current_veto_stops.is_empty());
    assert_eq!(
        calls,
        vec![
            (
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_carry_active_fixture".into()
            ),
            (
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_carry_retired_fixture".into()
            )
        ]
    );
    assert_eq!(stops, vec![carried.target]);
    assert!(completed && repeat_free);
    drop(core);
    drop(home.0.take());
    removal_scope_child_complete();
}

#[tokio::test]
async fn n31_gate_terminal_stop_is_retained_for_the_same_failed_credential() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n31_gate_terminal_stop_is_retained_for_the_same_failed_credential"
    )) {
        return;
    }
    use crate::relay::store::GateEnrolment;
    let (base, seen, _server) = relaycast(|method, path, key| {
        assert_eq!(
            (method, path, key),
            ("POST", "/v1/register", "sh_at_removal_fixture")
        );
        (
            403,
            r#"{"ok":false,"error":{"code":"relaygate_denied","message":"same A refused"}}"#.into(),
        )
    });
    let (template, _home) = core(&base);
    let config = template.config.clone();
    drop(template);
    let (core, _signals) = Core::with_plugins(
        config,
        crate::relay::daemon::Plugins {
            cloud: Arc::new(N10RemovalDeviceCloud {
                effect: Mutex::new(None),
                hits: std::sync::atomic::AtomicUsize::new(0),
            }),
            ..Default::default()
        },
    );
    let token = Secret::new("rg_same_terminal_fixture");
    core.store
        .update_current(|s| {
            let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
            owner.machine_prefix = Some(core.machine_prefix.clone());
            owner.gate = Some(GateEnrolment {
                recovery: Some(Secret::new("n31-same-recovery-fixture")),
                expires_at: "2099-01-01T00:00:00Z".into(),
                renew_at: "2098-01-01T00:00:00Z".into(),
            });
            s.add(owner, token.clone());
        })
        .unwrap();
    let before = core
        .store
        .read(|s| (s.registrations.clone(), s.tokens.clone()));
    let first = core.renew_gate_registration("gone", Some(&token)).await;
    let second = core.renew_gate_registration("gone", Some(&token)).await;
    let after = core
        .store
        .read(|s| (s.registrations.clone(), s.tokens.clone()));
    let error = core.gate_error("gone");
    let calls = seen.lock().unwrap().clone();
    core.stop().await;
    assert_eq!(
        first,
        crate::relay::agents::gate_enrolment::Renewal::Stopped
    );
    assert_eq!(
        second,
        crate::relay::agents::gate_enrolment::Renewal::Stopped
    );
    assert_eq!(
        calls,
        vec![(
            "POST".into(),
            "/v1/register".into(),
            "sh_at_removal_fixture".into()
        )]
    );
    assert_eq!(
        after, before,
        "same failed owner and bearer remain unchanged"
    );
    assert!(error.is_some());
    removal_scope_child_complete();
}

#[tokio::test]
async fn n31_workspace_alias_absence_settles_only_captured_teardown_and_preserves_related_owners() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n31_workspace_alias_absence_settles_only_captured_teardown_and_preserves_related_owners"
    )) {
        return;
    }
    use crate::relay::store::{AgentAlias, RetiredAlias, StoreHandle};
    for phase in [
        "absent",
        "unrelated",
        "replacement",
        "related-target",
        "related-agent",
        "related-name",
        "absent-read-error",
    ] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            assert_eq!(
                (method, path, key),
                ("DELETE", "/v1/agents/first-alias", CURRENT),
                "confirmed absence or changed owner prohibits every later by-name DELETE"
            );
            effect
                .lock()
                .unwrap()
                .take()
                .expect("one actual first alias DELETE")();
            (204, String::new())
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        let workspace = template.workspace.lock().unwrap().clone();
        drop(template);
        let stopped = Arc::new(AbsentSpawnProbe::default());
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                spawner: stopped.clone(),
                ..Default::default()
            },
        );
        *core.workspace.lock().unwrap() = workspace;
        let mut owner = registration("gone", "old-workspace-target", &base);
        owner.machine_prefix = Some(core.machine_prefix.clone());
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.workspace_key = Some(Secret::new(CURRENT));
        owner.spawn = Some(serde_json::from_value(serde_json::json!({
            "nodeID":"node","nodeName":"desk","invocationID":"old-workspace-invocation","harness":"codex"
        })).unwrap());
        let alias = |name: &str, id: &str| AgentAlias {
            name: name.into(),
            agent_id: id.into(),
            token: Secret::new("at_scope_alias_fixture"),
            registered_at: "2026-12-03T00:00:00Z".into(),
            gate: None,
        };
        owner.alias = Some(alias("first-alias", "first-alias-id"));
        owner.retired_aliases = Some(vec![RetiredAlias {
            alias: alias("later-alias", "later-alias-id"),
            retired_at: "2026-12-03T00:00:00Z".into(),
        }]);
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("at_scope_owner_fixture")))
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let expected: Arc<
            Mutex<
                Option<(
                    Vec<Registration>,
                    std::collections::BTreeMap<String, Secret>,
                )>,
            >,
        > = Arc::default();
        let saved = expected.clone();
        let old = owner.clone();
        let prefix = core.machine_prefix.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    s.remove("gone");
                    if !matches!(phase, "absent" | "absent-read-error") {
                        let mut next = registration(
                            if phase == "replacement" {
                                "gone"
                            } else {
                                "kept"
                            },
                            "new-workspace-target",
                            &old.base_url,
                        );
                        next.agent_id = "new-workspace-actor".into();
                        next.machine_prefix = Some(prefix);
                        next.workspace_key = Some(Secret::new(CURRENT));
                        if phase == "related-target" {
                            next.target = old.target.clone();
                        }
                        if phase == "related-agent" {
                            next.agent_id = old.agent_id.clone();
                        }
                        if phase == "related-name" {
                            next.alias = Some(AgentAlias {
                                name: "gone".into(),
                                agent_id: "new-related-alias".into(),
                                token: Secret::new("at_new_related_alias_fixture"),
                                registered_at: "2026-12-03T00:00:00Z".into(),
                                gate: None,
                            });
                        }
                        s.add(next, Secret::new("at_new_workspace_fixture"));
                    }
                    *saved.lock().unwrap() = Some((s.registrations.clone(), s.tokens.clone()));
                })
                .unwrap();
        }));
        struct Restore {
            path: std::path::PathBuf,
            backup: std::path::PathBuf,
        }
        impl Restore {
            fn restore(&self) {
                if self.backup.exists() {
                    if self.path.is_dir() {
                        std::fs::remove_dir(&self.path).unwrap();
                    }
                    std::fs::rename(&self.backup, &self.path).unwrap();
                }
            }
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                self.restore();
            }
        }
        let restore = Restore {
            path: core.store.path(),
            backup: core
                .store
                .path()
                .with_extension("workspace-absence-fixture-backup"),
        };
        let fault_hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hit = fault_hit.clone();
        let bad_path = restore.path.clone();
        let backup = restore.backup.clone();
        let probe = if phase == "absent-read-error" {
            Some(crate::relay::spawn::absent_stop_probe::once(
                &core.store.path(),
                "gone",
                Box::new(move || {
                    let disk: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&bad_path).unwrap()).unwrap();
                    assert!(
                        disk["registrations"].as_array().unwrap().is_empty(),
                        "true absence was durably observed before teardown read fault"
                    );
                    std::fs::rename(&bad_path, &backup).unwrap();
                    std::fs::create_dir(&bad_path).unwrap();
                    hit.store(true, std::sync::atomic::Ordering::SeqCst);
                }),
            ))
        } else {
            None
        };
        let result = core.unregister_archived("gone").await;
        let initial_stops = stopped.0.lock().unwrap().clone();
        restore.restore();
        drop(probe);
        let calls_before_retry = seen.lock().unwrap().clone();
        core.retry_absent_spawn_cleanups().await;
        core.retry_absent_spawn_cleanups().await;
        let final_stops = stopped.0.lock().unwrap().clone();
        let calls_after_retry = seen.lock().unwrap().clone();
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let final_rows = reopened.read(|s| (s.registrations.clone(), s.tokens.clone()));
        let mutation_ran = hook.lock().unwrap().is_none() && expected.lock().unwrap().is_some();
        if !matches!(phase, "absent" | "unrelated" | "absent-read-error") {
            // Busy for a related/replacement owner must not quietly enqueue
            // old A's absent teardown. Remove only this private fixture's
            // current rows afterward and prove maintenance has no such work.
            let names: Vec<_> = final_rows.0.iter().map(|r| r.name.clone()).collect();
            StoreHandle::open(core.store.path(), &core.machine_prefix)
                .update_current(|s| {
                    for name in names {
                        s.remove(&name);
                    }
                })
                .unwrap();
            core.retry_absent_spawn_cleanups().await;
        }
        let late_stops = stopped.0.lock().unwrap().clone();
        let late_calls = seen.lock().unwrap().clone();
        core.stop().await;
        assert!(
            mutation_ran,
            "{phase}: independent Store mutation occurred inside actual alias DELETE"
        );
        assert_eq!(
            calls_before_retry,
            vec![(
                "DELETE".into(),
                "/v1/agents/first-alias".into(),
                CURRENT.into()
            )],
            "{phase}: no later alias/canonical DELETE or proof/fallback"
        );
        assert_eq!(
            calls_after_retry, calls_before_retry,
            "maintenance never repeats the completed remote step"
        );
        assert_eq!(
            late_calls, calls_before_retry,
            "no later fixture retirement creates new remote authority"
        );
        assert_eq!(
            final_rows,
            expected.lock().unwrap().clone().unwrap(),
            "{phase}: complete current owner/token state kept"
        );
        if matches!(phase, "absent" | "unrelated" | "absent-read-error") {
            if phase == "absent-read-error" {
                assert_eq!(result.unwrap_err().data.kind, ErrorKind::StoreFailed);
                assert!(fault_hit.load(std::sync::atomic::Ordering::SeqCst));
                assert!(
                    initial_stops.is_empty(),
                    "unreadable owner defers captured teardown"
                );
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.data.kind, ErrorKind::Busy);
                assert!(error
                    .message
                    .contains("retained unfinished Relaycast cleanup"));
                assert_eq!(initial_stops, vec![owner.target.clone()]);
            }
            assert_eq!(
                final_stops,
                vec![owner.target.clone()],
                "exact old scope settles once after any read recovery"
            );
        } else {
            assert_eq!(result.unwrap_err().data.kind, ErrorKind::Busy, "{phase}");
            assert!(initial_stops.is_empty() && final_stops.is_empty() && late_stops.is_empty(),
                "{phase}: related/current owner never creates old absent work, even after that unrelated row is later retired");
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n31_gate_alias_claim_covers_holder_save_and_failure_undo() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n31_gate_alias_claim_covers_holder_save_and_failure_undo"
    )) {
        return;
    }
    use crate::relay::store::{AgentAlias, GateEnrolment, StoreHandle};
    use std::sync::atomic::{AtomicBool, Ordering};
    for phase in ["saved", "save-failed", "enrol-failed"] {
        let undo_claim_released = Arc::new(AtomicBool::new(false));
        let undo_released = undo_claim_released.clone();
        let owner: Arc<Mutex<Option<std::sync::Weak<Core>>>> = Arc::default();
        let actual_core = owner.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| match (method, path) {
            ("POST", "/v1/register") => {
                assert_eq!(key, "sh_at_removal_fixture");
                if phase == "enrol-failed" {
                    (403, r#"{"ok":false,"error":{"code":"relaygate_denied","message":"fixture enrolment refused"}}"#.into())
                } else {
                    (200, serde_json::json!({"ok":true,"data":{"agent_id":"gate-alias-id","gid":1,"user_id":"fixture-user","token":"rg_new_alias_fixture","expires_at":"2099-01-01T00:00:00Z"}}).to_string())
                }
            }
            ("DELETE", "/v1/agent") => {
                assert_eq!(
                    phase, "save-failed",
                    "held name/saved holder forbid retained cleanup effects"
                );
                assert_eq!(
                    key, "rg_new_alias_fixture",
                    "undo only the issued known alias credential"
                );
                let core = actual_core
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .upgrade()
                    .unwrap();
                let released = core.claim_name("new-alias").is_ok();
                if released {
                    core.release_name("new-alias");
                }
                undo_released.store(released, Ordering::SeqCst);
                (204, String::new())
            }
            ("PATCH", "/v1/agent") => (200, r#"{"ok":true,"data":{}}"#.into()),
            _ => panic!("unexpected rename fixture request: {method} {path}"),
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                cloud: Arc::new(N10RemovalDeviceCloud {
                    effect: Mutex::new(None),
                    hits: std::sync::atomic::AtomicUsize::new(0),
                }),
                ..Default::default()
            },
        );
        *owner.lock().unwrap() = Some(Arc::downgrade(&core));
        core.store
            .update_current(|s| {
                let mut current =
                    registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                current.machine_prefix = Some(core.machine_prefix.clone());
                current.archived_at = None;
                current.missing_since = None;
                current.gate = Some(GateEnrolment {
                    recovery: Some(Secret::new("n31-owner-recovery-fixture")),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                });
                s.add(current, Secret::new("rg_owner_alias_fixture"));
            })
            .unwrap();
        let held = Arc::new(AtomicBool::new(false));
        let hook_ran = Arc::new(AtomicBool::new(false));
        let blocked = held.clone();
        let ran = hook_ran.clone();
        let acting = core.clone();
        let origin = base.clone();
        let probe = crate::relay::agents::aliases::rename_save_probe::arm(
            &core.store.path(),
            "new-alias",
            Box::new(move || {
                Box::pin(async move {
                    ran.store(true, Ordering::SeqCst);
                    let claimed = acting.claim_name("new-alias");
                    blocked.store(claimed.is_err(), Ordering::SeqCst);
                    if claimed.is_ok() {
                        acting.release_name("new-alias");
                    }
                    // Real retained-cleanup entry and memo, not a direct state insertion.
                    let old = AgentAlias {
                        name: "new-alias".into(),
                        agent_id: "gate-alias-id".into(),
                        token: Secret::new("rg_old_alias_fixture"),
                        registered_at: "2026-12-03T00:00:00Z".into(),
                        gate: None,
                    };
                    acting.delete_gate_alias(&origin, &old).await;
                    if phase == "save-failed" {
                        acting.store.fail_writes(true);
                    }
                })
            }),
        );
        let result = core.rename("gone", "new-alias").await;
        core.store.fail_writes(false);
        drop(probe);
        let alias = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| s.registration_named("gone").unwrap().alias.clone());
        let pending_before_retry = core.gate_cleanups.lock().unwrap().len();
        if phase == "saved" {
            core.retry_gate_alias_cleanup_for_test("new-alias").await;
        }
        let pending_after_retry = core.gate_cleanups.lock().unwrap().len();
        let released = core.claim_name("new-alias").is_ok();
        if released {
            core.release_name("new-alias");
        }
        let calls = seen.lock().unwrap().clone();
        core.stop().await;
        assert!(released, "{phase}: claim always settles after outcome");
        let deletes: Vec<_> = calls
            .iter()
            .filter(|(m, _, _)| m == "DELETE")
            .cloned()
            .collect();
        assert_eq!(calls.iter().filter(|(m, _, _)| m == "POST").count(), 1);
        if phase == "enrol-failed" {
            assert!(result.is_err() && !hook_ran.load(Ordering::SeqCst));
            assert!(alias.is_none() && deletes.is_empty());
            assert_eq!(pending_before_retry, 0);
        } else {
            assert!(hook_ran.load(Ordering::SeqCst) && held.load(Ordering::SeqCst));
            assert_eq!(
                pending_before_retry, 1,
                "real cleanup is queued while enrollment owns the name"
            );
            if phase == "saved" {
                result.unwrap();
                let alias = alias.unwrap();
                assert_eq!(alias.name, "new-alias");
                assert_eq!(alias.agent_id, "gate-alias-id");
                assert_eq!(alias.token.expose(), "rg_new_alias_fixture");
                assert_eq!(
                    pending_after_retry, 0,
                    "actual retry observes saved holder and retires old cleanup without transport"
                );
                assert!(deletes.is_empty());
            } else {
                assert_eq!(result.unwrap_err().data.kind, ErrorKind::StoreFailed);
                assert!(alias.is_none() && undo_claim_released.load(Ordering::SeqCst));
                assert_eq!(
                    deletes,
                    vec![(
                        "DELETE".into(),
                        "/v1/agent".into(),
                        "rg_new_alias_fixture".into()
                    )]
                );
            }
        }
    }
    removal_scope_child_complete();
}

#[test]
fn n31_accept_counter_witnesses_incomplete_transport_before_request_recording() {
    let (base, seen, server) =
        relaycast(|_, _, _| panic!("incomplete request cannot reach responder"));
    let address = base.strip_prefix("http://").unwrap().parse().unwrap();
    let stream = std::net::TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while server.accepted_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let observed_accepts = server.accepted_count();
    let parsed_before_close = seen.lock().unwrap().clone();
    let accepted = server.accepted.clone();
    let exchanges = server.exchanges.clone();
    let finished = server.finished.clone();
    let _ = stream.shutdown(std::net::Shutdown::Both);
    drop(stream);
    drop(server); // explicit stop + exact worker join; retains framing failures
    assert_eq!(
        observed_accepts, 1,
        "actual OS accept before any parsed request"
    );
    assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(parsed_before_close.is_empty() && seen.lock().unwrap().is_empty());
    assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
    let exchanges = exchanges.lock().unwrap();
    assert_eq!(exchanges.len(), 1);
    assert!(
        exchanges[0].is_err(),
        "incomplete transport remains inspectable framing error"
    );
}

#[tokio::test]
async fn n33_workspace_absence_retains_exact_remaining_resources_without_replacement_deletes() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n33_workspace_absence_retains_exact_remaining_resources_without_replacement_deletes"
    )) {
        return;
    }
    use crate::relay::agents::removal::WorkspaceRemovalResource as Resource;
    use crate::relay::store::{AgentAlias, StoreHandle, Webhook};
    for phase in [
        "webhook",
        "hook-channel",
        "integration-channel",
        "alias",
        "complete",
        "unrelated",
        "replacement",
        "related-target",
        "related-agent",
        "related-name",
        "read-error",
    ] {
        let stage = match phase {
            "hook-channel" => 1,
            "integration-channel" => 2,
            "alias" => 3,
            "complete" => 4,
            _ => 0,
        };
        let paths = [
            "/v1/webhooks/captured-hook",
            "/v1/channels/captured-hook-channel",
            "/v1/channels/captured-integration",
            "/v1/agents/captured-alias",
            "/v1/agents/gone",
        ];
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let trigger = paths[stage];
        let (base, seen, _server) = relaycast(move |method, path, key| {
            assert_eq!(
                method, "DELETE",
                "{phase}: no lookup/proof creates absent-owner authority"
            );
            assert_eq!(key, CURRENT);
            assert!(paths.contains(&path), "{phase}: no fresh target is adopted");
            if path == trigger {
                if let Some(effect) = effect.lock().unwrap().take() {
                    effect();
                }
            }
            (204, String::new())
        });
        let (core, _home) = core(&base);
        let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
        owner.machine_prefix = Some(core.machine_prefix.clone());
        owner.workspace_key = Some(Secret::new(CURRENT));
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.webhook = Some(Webhook {
            id: "captured-hook".into(),
            url: format!("{base}/hooks/captured-hook"),
            token: Secret::new("wh_fixture_captured"),
            channel_name: "captured-hook-channel".into(),
            channel_id: "captured-hook-channel-id".into(),
        });
        owner.integration_channel_name = Some("captured-integration".into());
        owner.integration_channel_id = Some("captured-integration-id".into());
        owner.alias = Some(AgentAlias {
            name: "captured-alias".into(),
            agent_id: "captured-alias-id".into(),
            token: Secret::new("at_captured_alias_fixture"),
            registered_at: "2026-12-03T00:00:00Z".into(),
            gate: None,
        });
        let owner_token = Secret::new("at_captured_owner_fixture");
        core.store
            .update_current(|s| s.add(owner.clone(), owner_token.clone()))
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let mutate = StoreHandle::open(core.store.path(), &core.machine_prefix);
        struct Restore {
            path: std::path::PathBuf,
            backup: std::path::PathBuf,
        }
        impl Restore {
            fn restore(&self) {
                if self.backup.exists() {
                    if self.path.is_dir() {
                        std::fs::remove_dir(&self.path).unwrap();
                    }
                    std::fs::rename(&self.backup, &self.path).unwrap();
                }
            }
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                self.restore();
            }
        }
        let restore = Restore {
            path: core.store.path(),
            backup: core.store.path().with_extension("workspace-memo-backup"),
        };
        let bad_path = restore.path.clone();
        let backup = restore.backup.clone();
        let captured = owner.clone();
        let expected_rows: Arc<
            Mutex<
                Option<(
                    Vec<Registration>,
                    std::collections::BTreeMap<String, Secret>,
                )>,
            >,
        > = Arc::default();
        let expected = expected_rows.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            mutate
                .update_current(|s| {
                    s.remove("gone");
                    if matches!(
                        phase,
                        "unrelated"
                            | "replacement"
                            | "related-target"
                            | "related-agent"
                            | "related-name"
                    ) {
                        let mut next = registration(
                            if phase == "replacement" {
                                "gone"
                            } else {
                                "kept"
                            },
                            "01a0c221-6806-7210-af25-97e104b15050",
                            &captured.base_url,
                        );
                        next.machine_prefix = captured.machine_prefix.clone();
                        next.agent_id = "replacement-agent".into();
                        next.workspace_key = Some(Secret::new(CURRENT));
                        if phase == "related-target" {
                            next.target = captured.target.clone();
                        }
                        if phase == "related-agent" {
                            next.agent_id = captured.agent_id.clone();
                        }
                        if phase == "related-name" {
                            next.alias = Some(AgentAlias {
                                name: "gone".into(),
                                agent_id: "replacement-alias".into(),
                                token: Secret::new("at_replacement_alias_fixture"),
                                registered_at: "2026-12-03T00:00:00Z".into(),
                                gate: None,
                            });
                        }
                        s.add(next, Secret::new("at_replacement_owner_fixture"));
                    }
                    *expected.lock().unwrap() = Some((s.registrations.clone(), s.tokens.clone()));
                })
                .unwrap();
            if phase == "read-error" {
                std::fs::rename(&bad_path, &backup).unwrap();
                std::fs::create_dir(&bad_path).unwrap();
            }
        }));
        let result = core.unregister_archived("gone").await;
        let read_fault_ran =
            phase != "read-error" || (restore.path.is_dir() && restore.backup.is_file());
        restore.restore();
        let first_calls = seen.lock().unwrap().clone();
        let memo = core.workspace_removal_progress_for_test();
        core.retry_gate_cleanups().await;
        core.retry_gate_cleanups().await;
        let maintenance_calls = seen.lock().unwrap().clone();
        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let rows = reopened.read(|s| (s.registrations.clone(), s.tokens.clone()));
        let mutation_ran =
            hook.lock().unwrap().is_none() && expected_rows.lock().unwrap().is_some();
        let replacements = matches!(
            phase,
            "replacement" | "related-target" | "related-agent" | "related-name"
        );
        let mut progressed = owner.clone();
        if stage >= 3 {
            progressed.alias = None;
        }
        let all_resources = vec![
            Resource::Webhook("captured-hook".into()),
            Resource::Channel {
                name: "captured-hook-channel".into(),
                id: "captured-hook-channel-id".into(),
            },
            Resource::Channel {
                name: "captured-integration".into(),
                id: "captured-integration-id".into(),
            },
            Resource::Agent {
                name: "captured-alias".into(),
                id: "captured-alias-id".into(),
            },
            Resource::Agent {
                name: "gone".into(),
                id: owner.agent_id.clone(),
            },
        ];
        let expected_pending = all_resources[stage + 1..].to_vec();
        let first_expected: Vec<Seen> = paths[..=stage]
            .iter()
            .map(|path| ("DELETE".into(), (*path).into(), CURRENT.into()))
            .collect();
        // Every absent retry is effect-free, including related/replacement
        // owners whose names could address a different remote agent/channel.
        assert!(
            mutation_ran,
            "{phase}: mutation happened inside the actual selected HTTP DELETE"
        );
        assert!(
            read_fault_ran,
            "real post-DELETE Store read was made unavailable"
        );
        assert_eq!(
            first_calls, first_expected,
            "{phase}: stop exactly at fresh absence/replacement"
        );
        assert_eq!(
            maintenance_calls, first_calls,
            "{phase}: memo never grants an absent-owner DELETE"
        );
        assert_eq!(
            rows,
            expected_rows.lock().unwrap().clone().unwrap(),
            "{phase}: full independent owner/token state preserved"
        );
        if phase == "complete" {
            result.unwrap();
            assert!(
                memo.is_empty(),
                "all remote steps really completed before local absence"
            );
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error.data.kind,
                if phase == "read-error" {
                    ErrorKind::StoreFailed
                } else {
                    ErrorKind::Busy
                },
                "{phase}"
            );
            if !replacements && phase != "read-error" {
                assert!(error
                    .message
                    .contains("retained unfinished Relaycast cleanup"));
                assert!(error.message.contains("No remaining by-name DELETE"));
            }
            assert_eq!(
                memo,
                vec![(progressed.clone(), expected_pending)],
                "{phase}: exact captured owner, credentials, IDs and confirmed progress retained"
            );
        }
        if !replacements && phase != "complete" {
            // Same immutable owner explicitly restored via an independent
            // handle; a normal fresh adoption precedes the new removal call.
            // This is not registration synthesis or a memo-authorized retry.
            other
                .update_current(|s| s.add(progressed.clone(), owner_token.clone()))
                .unwrap();
            core.store
                .update_current(|s| assert_eq!(s.registration_named("gone"), Some(&progressed)))
                .unwrap();
            let retry = core.unregister_archived("gone").await;
            let retry_calls = seen.lock().unwrap().clone();
            let remaining_memos = core.workspace_removal_progress_for_test();
            let final_rows = StoreHandle::open(core.store.path(), &core.machine_prefix)
                .read(|s| (s.registrations.clone(), s.tokens.clone()));
            retry.unwrap();
            assert_eq!(retry_calls, paths.iter().map(|path|
                ("DELETE".into(), (*path).into(), CURRENT.into())).collect::<Vec<Seen>>(),
                "{phase}: confirmed earlier steps never repeat; every unfinished step completes once");
            assert!(remaining_memos.is_empty());
            assert!(final_rows.0.iter().all(|row| row.name != "gone"));
            assert!(!final_rows.1.contains_key("gone"));
            if phase == "unrelated" {
                assert_eq!(
                    final_rows, rows,
                    "unrelated current identity remains byte-for-byte unchanged"
                );
            }
        } else {
            assert_eq!(
                core.workspace_removal_progress_for_test(),
                memo,
                "related/replacement ownership does not erase or adopt old responsibility"
            );
        }
        core.stop().await;
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n34_cancelled_gate_alias_cleanup_releases_only_its_claim_and_retains_exact_work() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n34_cancelled_gate_alias_cleanup_releases_only_its_claim_and_retains_exact_work"
    )) {
        return;
    }
    use crate::relay::store::AgentAlias;
    for phase in ["cancelled-lock-wait", "competing-claim"] {
        let (base, seen, server) = relaycast(|method, path, key| {
            assert_eq!(
                (method, path, key),
                ("DELETE", "/v1/agent", "rg_cleanup_cancel_fixture")
            );
            (204, String::new())
        });
        let (core, _home) = core(&base);
        let alias = AgentAlias {
            name: "cancelled-alias".into(),
            agent_id: "cancelled-alias-id".into(),
            token: Secret::new("rg_cleanup_cancel_fixture"),
            registered_at: "2026-12-03T00:00:00Z".into(),
            gate: None,
        };
        let gate = core.gate_locks.get(&alias.name).lock_owned().await;
        let (claimed_while_waiting, pending_while_waiting) = if phase == "cancelled-lock-wait" {
            // Leaving this block drops the actual future, not just a Pin<&mut>.
            let cleanup = core.delete_gate_alias(&base, &alias);
            tokio::pin!(cleanup);
            let pending = matches!(futures_util::poll!(&mut cleanup), std::task::Poll::Pending);
            let claimed = core.claiming.lock().unwrap().contains(&alias.name);
            (claimed, pending)
        } else {
            core.claim_name(&alias.name).unwrap();
            core.delete_gate_alias(&base, &alias).await;
            (core.claiming.lock().unwrap().contains(&alias.name), true)
        };
        let held_after_drop = core.claiming.lock().unwrap().contains(&alias.name);
        let queued = core.pending_gate_cleanup_for_test();
        // The foreground absent-alias memo can retry after cancellation.
        // Already queued responsibility must not restart/reset this resource.
        // This is the identical credential. A different captured token is
        // separate responsibility, covered by the n36 rotation control.
        core.delete_gate_alias(&base, &alias).await;
        let after_repeated = core.pending_gate_cleanup_for_test();
        let accepted_before_release = server.accepted_count();
        if phase == "competing-claim" {
            core.release_name(&alias.name);
        }
        let name_available = core.claim_name(&alias.name).is_ok();
        if name_available {
            core.release_name(&alias.name);
        }
        drop(gate);
        core.retry_gate_alias_cleanup_for_test(&alias.name).await;
        let final_queue = core.pending_gate_cleanup_for_test();
        let final_claim = core.claiming.lock().unwrap().contains(&alias.name);
        let requests = seen.lock().unwrap().clone();
        core.stop().await;
        assert!(
            claimed_while_waiting && pending_while_waiting,
            "{phase}: actual name claim and Gate-lock boundary"
        );
        assert_eq!(
            held_after_drop,
            phase == "competing-claim",
            "only the claim actually owned by the cancelled attempt is released"
        );
        assert_eq!(
            accepted_before_release, 0,
            "real held Gate mutex prevents transport"
        );
        assert_eq!(
            queued,
            vec![(
                base.clone(),
                alias.name.clone(),
                alias.agent_id.clone(),
                alias.token.clone(),
                false
            )],
            "{phase}: exact unstarted cleanup transferred once, with no fabricated token refusal"
        );
        assert_eq!(
            after_repeated, queued,
            "duplicate exact capture preserves queued credential/progress"
        );
        assert!(name_available && !final_claim);
        assert!(final_queue.is_empty());
        assert_eq!(
            requests,
            vec![(
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_cleanup_cancel_fixture".into()
            )],
            "{phase}: actual subsequent retry uses only the captured bearer"
        );
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n34_foreground_absence_guards_old_pending_aliases_before_cleanup_and_spawn_stop() {
    let mut maintenance_settled = true;
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n34_foreground_absence_guards_old_pending_aliases_before_cleanup_and_spawn_stop"
    )) {
        return;
    }
    use crate::relay::store::{AgentAlias, GateEnrolment, RetiredAlias, StoreHandle};
    struct Restore {
        path: std::path::PathBuf,
        backup: std::path::PathBuf,
    }
    impl Restore {
        fn restore(&self) {
            if self.backup.exists() {
                if self.path.is_dir() {
                    std::fs::remove_dir(&self.path).unwrap();
                }
                std::fs::rename(&self.backup, &self.path).unwrap();
            }
        }
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            self.restore();
        }
    }
    async fn captured(
        core: &Arc<Core>,
        other: &StoreHandle,
        owner: &Registration,
    ) -> Result<(), RpcError> {
        let primary = core.agent_locks.get(&owner.name).lock_owned().await;
        let removal = core.unregister_archived(&owner.name);
        tokio::pin!(removal);
        assert!(matches!(
            futures_util::poll!(&mut removal),
            std::task::Poll::Pending
        ));
        other.update_current(|s| s.remove(&owner.name)).unwrap();
        drop(primary);
        removal.await
    }
    for phase in ["new-alias-only", "no-current-alias"] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, path, key| {
            assert_eq!((method, path), ("DELETE", "/v1/agent"));
            if key == "rg_started_alias_fixture" {
                effect
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one initial alias effect")();
            }
            (204, String::new())
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let stopped = Arc::new(AbsentSpawnProbe::default());
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                spawner: stopped.clone(),
                ..Default::default()
            },
        );
        let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
        owner.machine_prefix = Some(core.machine_prefix.clone());
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.gate = Some(GateEnrolment {
            recovery: None,
            expires_at: "2099-01-01T00:00:00Z".into(),
            renew_at: "2098-01-01T00:00:00Z".into(),
        });
        owner.spawn = Some(serde_json::from_value(serde_json::json!({
            "nodeID":"node", "nodeName":"desk", "invocationID":"retained-alias-invocation", "harness":"codex"
        })).unwrap());
        let alias = |name: &str, token: &str| AgentAlias {
            name: name.into(),
            agent_id: format!("id-{name}"),
            token: Secret::new(token),
            registered_at: "2026-12-03T00:00:00Z".into(),
            gate: None,
        };
        owner.alias = Some(alias("started-alias", "rg_started_alias_fixture"));
        let old_pending = alias("old-pending-alias", "rg_old_pending_alias_fixture");
        owner.retired_aliases = Some(vec![RetiredAlias {
            alias: old_pending.clone(),
            retired_at: "2026-12-03T00:00:00Z".into(),
        }]);
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("rg_retained_owner_fixture")))
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let restore = Restore {
            path: core.store.path(),
            backup: core.store.path().with_extension("retained-delivery-backup"),
        };
        let path = restore.path.clone();
        let backup = restore.backup.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            std::fs::rename(&path, &backup).unwrap();
            std::fs::create_dir(&path).unwrap();
        }));
        let initial = captured(&core, &other, &owner).await;
        let fault_ran =
            restore.path.is_dir() && restore.backup.is_file() && hook.lock().unwrap().is_none();
        restore.restore();
        assert_eq!(initial.unwrap_err().data.kind, ErrorKind::StoreFailed);
        assert!(fault_ran);
        assert_eq!(
            core.pending_absent_gate_aliases(&owner),
            Some(vec![old_pending.clone()])
        );
        let mut recaptured = owner.clone();
        recaptured.retired_aliases = None;
        recaptured.alias = (phase == "new-alias-only")
            .then(|| alias("new-only-alias", "rg_new_only_alias_fixture"));
        core.store
            .update_current(|s| s.add(recaptured.clone(), Secret::new("rg_retained_owner_fixture")))
            .unwrap();
        let held_old = core.agent_locks.get(&old_pending.name).lock_owned().await;
        let result = captured(&core, &other, &recaptured).await;
        let calls_while_held = seen.lock().unwrap().clone();
        let stopped_while_held = stopped.0.lock().unwrap().clone();
        let pending_while_held = core.pending_absent_gate_aliases(&recaptured);
        drop(held_old);
        maintenance_settled &= retry_gate_cleanup_and_settle_owned_work(&core).await;
        let final_calls = seen.lock().unwrap().clone();
        let final_stops = stopped.0.lock().unwrap().clone();
        let final_pending = core.has_absent_gate_alias_cleanup(&recaptured);
        let final_rows = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        core.stop().await;
        assert!(maintenance_settled, "every scheduled cleanup pass must settle its actual owned work within the fixture budget");
        assert_eq!(
            result.unwrap_err().data.kind,
            ErrorKind::Busy,
            "{phase}: nonwaiting old-name guard refuses effects"
        );
        assert_eq!(
            calls_while_held,
            vec![(
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_started_alias_fixture".into()
            )]
        );
        assert!(
            stopped_while_held.is_empty(),
            "pending old alias prevents foreground local stop even with no latest aliases"
        );
        let mut expected = vec![old_pending];
        expected.extend(recaptured.alias.clone());
        assert_eq!(pending_while_held, Some(expected));
        let mut keys = vec!["rg_started_alias_fixture", "rg_old_pending_alias_fixture"];
        if phase == "new-alias-only" {
            keys.push("rg_new_only_alias_fixture");
        }
        assert_eq!(
            final_calls,
            keys.into_iter()
                .map(|key| ("DELETE".into(), "/v1/agent".into(), key.into()))
                .collect::<Vec<Seen>>()
        );
        assert_eq!(final_stops, vec![owner.target.clone()]);
        assert!(!final_pending && final_rows.0.is_empty() && final_rows.1.is_empty());
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n34_preparation_absence_retains_only_the_captured_owner_after_fresh_classification() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n34_preparation_absence_retains_only_the_captured_owner_after_fresh_classification"
    )) {
        return;
    }
    use crate::relay::store::{AgentAlias, GateEnrolment, StoreHandle};
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Restore {
        path: std::path::PathBuf,
        backup: std::path::PathBuf,
    }
    impl Restore {
        fn restore(&self) {
            if self.backup.exists() {
                if self.path.is_dir() {
                    std::fs::remove_dir(&self.path).unwrap();
                }
                std::fs::rename(&self.backup, &self.path).unwrap();
            }
        }
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            self.restore();
        }
    }
    for phase in [
        "gate-absent",
        "workspace-absent",
        "replacement",
        "related-target",
        "related-agent",
        "related-name",
        "revived",
        "read-failed",
    ] {
        let (base, seen, server) =
            relaycast(|_, _, _| panic!("preparation classification must precede transport"));
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let stopped = Arc::new(AbsentSpawnProbe::default());
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                spawner: stopped.clone(),
                ..Default::default()
            },
        );
        let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
        owner.machine_prefix = Some(core.machine_prefix.clone());
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.workspace_key = Some(Secret::new(CURRENT));
        if phase != "workspace-absent" {
            owner.gate = Some(GateEnrolment {
                recovery: None,
                expires_at: "2099-01-01T00:00:00Z".into(),
                renew_at: "2098-01-01T00:00:00Z".into(),
            });
        }
        owner.spawn = Some(serde_json::from_value(serde_json::json!({
            "nodeID":"node", "nodeName":"desk", "invocationID":"preparation-old-invocation", "harness":"codex"
        })).unwrap());
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("rg_prepare_owner_fixture")))
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let restore = Restore {
            path: core.store.path(),
            backup: core.store.path().with_extension("prepare-stage-backup"),
        };
        let bad_path = restore.path.clone();
        let backup = restore.backup.clone();
        let captured = owner.clone();
        let weak = Arc::downgrade(&core);
        let hit = Arc::new(AtomicBool::new(false));
        let observed = hit.clone();
        let expected: Arc<
            Mutex<
                Option<(
                    Vec<Registration>,
                    std::collections::BTreeMap<String, Secret>,
                )>,
            >,
        > = Arc::default();
        let expected_at_boundary = expected.clone();
        let probe = crate::relay::agents::removal::preparation_probe::arm(
            &core.store.path(),
            Box::new(move || {
                let current = weak.upgrade().unwrap();
                assert!(current
                    .target_locks
                    .get(&captured.target.key())
                    .try_lock_owned()
                    .is_err());
                assert!(current
                    .agent_locks
                    .get(&captured.name)
                    .try_lock_owned()
                    .is_err());
                other
                    .update_current(|s| {
                        if phase == "revived" {
                            let r = s
                                .registrations
                                .iter_mut()
                                .find(|r| r.name == "gone")
                                .unwrap();
                            r.archived_at = None;
                            r.missing_since = None;
                        } else if phase != "read-failed" {
                            s.remove("gone");
                            if !matches!(phase, "gate-absent" | "workspace-absent") {
                                let mut next = registration(
                                    if phase == "replacement" {
                                        "gone"
                                    } else {
                                        "kept"
                                    },
                                    "01a0c221-6806-7210-af25-97e104b15050",
                                    &captured.base_url,
                                );
                                next.machine_prefix = captured.machine_prefix.clone();
                                next.agent_id = "preparation-new-agent".into();
                                if phase == "related-target" {
                                    next.target = captured.target.clone();
                                }
                                if phase == "related-agent" {
                                    next.agent_id = captured.agent_id.clone();
                                }
                                if phase == "related-name" {
                                    next.alias = Some(AgentAlias {
                                        name: "gone".into(),
                                        agent_id: "preparation-related-alias".into(),
                                        token: Secret::new("rg_prepare_related_fixture"),
                                        registered_at: "2026-12-03T00:00:00Z".into(),
                                        gate: None,
                                    });
                                }
                                s.add(next, Secret::new("rg_prepare_new_fixture"));
                            }
                        }
                        *expected_at_boundary.lock().unwrap() =
                            Some((s.registrations.clone(), s.tokens.clone()));
                    })
                    .unwrap();
                if phase == "read-failed" {
                    std::fs::rename(&bad_path, &backup).unwrap();
                    std::fs::create_dir(&bad_path).unwrap();
                }
                observed.store(true, Ordering::SeqCst);
            }),
        );
        let result = core.unregister_archived("gone").await;
        let fault_ran =
            phase != "read-failed" || (restore.path.is_dir() && restore.backup.is_file());
        restore.restore();
        drop(probe);
        core.retry_gate_cleanups().await;
        let stop_targets = stopped.0.lock().unwrap().clone();
        let memo = core.workspace_removal_progress_for_test();
        let saved = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        let requests = seen.lock().unwrap().clone();
        let accepted = server.accepted_count();
        core.stop().await;
        assert!(
            hit.load(Ordering::SeqCst) && fault_ran,
            "{phase}: actual post-alias/preparation boundary"
        );
        assert!(
            requests.is_empty() && accepted == 0,
            "{phase}: no transport before/after fresh classification"
        );
        assert_eq!(
            saved,
            expected.lock().unwrap().clone().unwrap(),
            "{phase}: exact fresh full state/token remains"
        );
        if matches!(phase, "gate-absent" | "workspace-absent") {
            assert_eq!(
                stop_targets,
                vec![owner.target.clone()],
                "exact old teardown is retained and settles once"
            );
            if phase == "workspace-absent" {
                let error = result.unwrap_err();
                assert_eq!(error.data.kind, ErrorKind::Busy);
                assert!(error
                    .message
                    .contains("retained unfinished Relaycast cleanup"));
                assert_eq!(
                    memo,
                    vec![(
                        owner.clone(),
                        vec![
                            crate::relay::agents::removal::WorkspaceRemovalResource::Agent {
                                name: owner.name.clone(),
                                id: owner.agent_id.clone()
                            }
                        ]
                    )]
                );
            } else {
                result.unwrap();
                assert!(memo.is_empty());
            }
        } else {
            if phase == "read-failed" {
                assert_eq!(result.unwrap_err().data.kind, ErrorKind::StoreFailed);
            } else {
                result.unwrap();
            }
            assert!(
                stop_targets.is_empty() && memo.is_empty(),
                "unknown/related/replaced/revived owner grants no teardown authority"
            );
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n34_rotation_reports_current_only_for_the_actual_saved_key_and_control_pair() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n34_rotation_reports_current_only_for_the_actual_saved_key_and_control_pair"
    )) {
        return;
    }
    use crate::relay::store::StoreHandle;
    for phase in [
        "legacy-no-copy",
        "legacy-other-copy",
        "saved-key",
        "already-saved",
    ] {
        type Hook = Box<dyn FnOnce() + Send>;
        let switch: Arc<Mutex<Option<Hook>>> = Arc::default();
        let switch_at_request = switch.clone();
        let proof: Arc<Mutex<Option<Hook>>> = Arc::default();
        let proof_at_request = proof.clone();
        let retried: Arc<Mutex<Option<Hook>>> = Arc::default();
        let at_retry = retried.clone();
        let saved_before_retry: Arc<Mutex<Option<crate::relay::store::Store>>> = Arc::default();
        let (base, seen, _server) = relaycast(move |method, path, key| match (method, path, key) {
            ("DELETE", "/v1/agents/gone", OLD) => {
                switch_at_request
                    .lock()
                    .unwrap()
                    .take()
                    .expect("actual rejected fallback write")();
                rejected()
            }
            ("GET", "/v1/agents/gone", CURRENT) => {
                proof_at_request
                    .lock()
                    .unwrap()
                    .take()
                    .expect("actual immutable-actor proof GET")();
                agent("agent-gone", "gone")
            }
            ("DELETE", "/v1/agents/gone", CURRENT) => {
                at_retry
                    .lock()
                    .unwrap()
                    .take()
                    .expect("exact proved-key retry")();
                (204, String::new())
            }
            _ => panic!("unexpected rotation traffic"),
        });
        let (core, _home) = core(&base);
        core.workspace.lock().unwrap().as_mut().unwrap().key = Secret::new(OLD);
        let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
        owner.machine_prefix = Some(core.machine_prefix.clone());
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        if phase.starts_with("legacy") {
            owner.workspace_key = None;
        }
        let token = Secret::new("at_rotation_owner_fixture");
        core.store
            .update_current(|s| {
                s.add(owner.clone(), token.clone());
                if phase == "legacy-other-copy" {
                    let mut kept =
                        registration("kept", "01a0c221-6806-7210-af25-97e104b15050", &base);
                    kept.machine_prefix = Some(core.machine_prefix.clone());
                    s.add(kept, Secret::new("at_rotation_kept_fixture"));
                    s.pending_cleanups = Some(vec![PendingCleanup {
                        name: "foreign-pending".into(),
                        base_url: base.clone(),
                        workspace_key: Secret::new(OLD),
                        kind: CleanupKind::Agent,
                    }]);
                }
            })
            .unwrap();
        let weak = Arc::downgrade(&core);
        *switch.lock().unwrap() = Some(Box::new(move || {
            let core = weak.upgrade().unwrap();
            let mut workspace = core.workspace.lock().unwrap();
            let current = workspace.as_mut().unwrap();
            current.key = Secret::new(CURRENT);
            current.control_url = Some("https://proved-control.invalid".into());
        }));
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        *proof.lock().unwrap() = Some(Box::new(move || {
            if phase == "already-saved" {
                other
                    .update_current(|s| {
                        let current = s
                            .registrations
                            .iter_mut()
                            .find(|r| r.name == "gone")
                            .unwrap();
                        current.workspace_key = Some(Secret::new(CURRENT));
                        current.control_url = Some("https://proved-control.invalid".into());
                    })
                    .unwrap();
            }
        }));
        let retry_path = core.store.path();
        let retry_prefix = core.machine_prefix.clone();
        let retry_snapshot = saved_before_retry.clone();
        *retried.lock().unwrap() = Some(Box::new(move || {
            // Open only after the current-key DELETE actually arrives: a
            // handle captured before proof would read its stale cached row.
            let fresh = StoreHandle::open(retry_path, &retry_prefix);
            *retry_snapshot.lock().unwrap() = Some(fresh.read(Clone::clone));
        }));
        let outcome = core.unregister_archived("gone").await;
        let saved = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        let calls = seen.lock().unwrap().clone();
        let both_callbacks = switch.lock().unwrap().is_none() && proof.lock().unwrap().is_none();
        core.stop().await;
        assert!(
            both_callbacks,
            "{phase}: actual rejected write then current-key HTTP proof"
        );
        let mut expected = vec![
            ("DELETE".into(), "/v1/agents/gone".into(), OLD.into()),
            ("GET".into(), "/v1/agents/gone".into(), CURRENT.into()),
        ];
        outcome.unwrap();
        expected.push(("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into()));
        let before_retry = saved_before_retry
            .lock()
            .unwrap()
            .clone()
            .expect("fresh disk at actual retry");
        let proved = before_retry.registration_named("gone").unwrap();
        assert_eq!(
            proved.workspace_key,
            Some(Secret::new(CURRENT)),
            "{phase}: exact subject was saved before retry HTTP"
        );
        assert_eq!(
            proved.control_url.as_deref(),
            Some("https://proved-control.invalid")
        );
        assert!(saved.0.iter().all(|r| r.name != "gone") && !saved.1.contains_key("gone"));
        if phase == "legacy-other-copy" {
            let kept = saved.0.iter().find(|r| r.name == "kept").unwrap();
            assert_eq!(
                kept.workspace_key,
                Some(Secret::new(OLD)),
                "unbound fallback workspace is not rotated"
            );
            assert_eq!(kept.control_url, None);
            assert_eq!(before_retry.registration_named("kept"), Some(kept));
            let cleanup = before_retry.pending_cleanups.as_ref().unwrap();
            assert_eq!(cleanup.len(), 1);
            assert_eq!(
                cleanup[0].workspace_key,
                Secret::new(OLD),
                "unbound pending cleanup keeps its workspace"
            );
            assert_eq!(
                saved.1.get("kept"),
                Some(&Secret::new("at_rotation_kept_fixture"))
            );
        } else {
            assert!(saved.0.is_empty() && saved.1.is_empty());
        }
        assert_eq!(
            calls, expected,
            "{phase}: only exact persisted subject permits the one current-key retry"
        );
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n35_gate_cleanup_coalesces_exact_inflight_and_queued_work_without_merging_other_identities(
) {
    if removal_scope_clean_roots(concat!(module_path!(), "::",
        "n35_gate_cleanup_coalesces_exact_inflight_and_queued_work_without_merging_other_identities")) { return; }
    use crate::relay::store::AgentAlias;
    for phase in [
        "same-credential",
        "new-credential",
        "different-id",
        "different-origin",
    ] {
        let (base, seen, server) = relaycast(|method, path, _| {
            assert_eq!((method, path), ("DELETE", "/v1/agent"));
            (204, String::new())
        });
        let (other_base, other_seen, other_server) = relaycast(|method, path, _| {
            assert_eq!((method, path), ("DELETE", "/v1/agent"));
            (204, String::new())
        });
        let (core, _home) = core(&base);
        let first = AgentAlias {
            name: "coalesced-alias".into(),
            agent_id: "captured-first".into(),
            token: Secret::new("rg_coalesced_first"),
            registered_at: "2026-12-04T00:00:00Z".into(),
            gate: None,
        };
        let mut repeated = first.clone();
        if phase != "same-credential" {
            repeated.token = Secret::new("rg_coalesced_unproved_second");
        }
        if phase == "different-id" {
            repeated.agent_id = "captured-second".into();
        }
        let repeated_base = if phase == "different-origin" {
            &other_base
        } else {
            &base
        };
        let gate = core.gate_locks.get(&first.name).lock_owned().await;
        let joint_ownership = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drop_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let checked = core.clone();
        let jointly_held = joint_ownership.clone();
        let hits = drop_hits.clone();
        let checked_name = first.name.clone();
        let drop_probe = crate::relay::agents::gate_enrolment::gate_cleanup_drop_probe::arm(
            &core.store.path(),
            (base.clone(), first.name.clone(), first.agent_id.clone()),
            Box::new(move || {
                // Observe the ACTUAL mutexes at the release boundary. If the
                // cleanup lock/identity is released first, this becomes false.
                let cleanup_held = matches!(
                    checked.gate_cleanups.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                );
                let name_released = match checked.claiming.try_lock() {
                    Ok(claiming) => !claiming.contains(&checked_name),
                    Err(_) => false,
                };
                jointly_held.store(
                    cleanup_held && name_released,
                    std::sync::atomic::Ordering::Release,
                );
                hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        let (pending, claimed, before_cancel) = {
            let attempt = core.delete_gate_alias(&base, &first);
            tokio::pin!(attempt);
            let pending = matches!(futures_util::poll!(&mut attempt), std::task::Poll::Pending);
            core.delete_gate_alias(repeated_base, &repeated).await;
            let claimed = core.claiming.lock().unwrap().contains(&first.name);
            let queued = core.pending_gate_cleanup_for_test();
            (pending, claimed, queued)
        }; // actual pending future dropped; no claiming guard spans its Drop.
        drop(drop_probe);
        let after_cancel = core.pending_gate_cleanup_for_test();
        core.delete_gate_alias(&base, &first).await;
        let after_repeat = core.pending_gate_cleanup_for_test();
        let accepted_while_held = server.accepted_count() + other_server.accepted_count();
        drop(gate);
        core.retry_gate_alias_cleanup_for_test(&first.name).await;
        let final_queue = core.pending_gate_cleanup_for_test();
        let final_claim = core.claiming.lock().unwrap().contains(&first.name);
        let calls = seen.lock().unwrap().clone();
        let other_calls = other_seen.lock().unwrap().clone();
        core.stop().await;
        assert!(
            pending && claimed,
            "{phase}: exact attempt really awaits held Gate lock"
        );
        assert_eq!(
            drop_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{phase}: actual owned name-release checkpoint hit once"
        );
        assert!(
            joint_ownership.load(std::sync::atomic::Ordering::Acquire),
            "{phase}: cleanup admission mutex held until actual claiming entry is released"
        );
        assert_eq!(
            accepted_while_held, 0,
            "{phase}: held local gate prevents all transport"
        );
        let tuple = |url: &str, alias: &AgentAlias| {
            (
                url.to_string(),
                alias.name.clone(),
                alias.agent_id.clone(),
                alias.token.clone(),
                false,
            )
        };
        let expected = if phase == "same-credential" {
            vec![tuple(&base, &first)]
        } else {
            vec![tuple(repeated_base, &repeated), tuple(&base, &first)]
        };
        assert_eq!(
            before_cancel,
            if phase == "same-credential" {
                vec![]
            } else {
                vec![tuple(repeated_base, &repeated)]
            }
        );
        assert_eq!(
            after_cancel, expected,
            "{phase}: one responsibility per resource and credential"
        );
        assert_eq!(
            after_repeat, expected,
            "{phase}: queued credentials/progress not reset"
        );
        assert!(final_queue.is_empty() && !final_claim);
        let original = (
            "DELETE".into(),
            "/v1/agent".into(),
            "rg_coalesced_first".into(),
        );
        let second = (
            "DELETE".into(),
            "/v1/agent".into(),
            "rg_coalesced_unproved_second".into(),
        );
        if phase == "same-credential" {
            assert_eq!(calls, vec![original]);
            assert!(other_calls.is_empty());
        } else if matches!(phase, "new-credential" | "different-id") {
            assert_eq!(calls, vec![second, original]);
            assert!(other_calls.is_empty());
        } else {
            assert_eq!(calls, vec![original]);
            assert_eq!(other_calls, vec![second]);
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n35_failed_rollback_store_transaction_stops_teardown_but_compare_miss_keeps_fresh_scope() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n35_failed_rollback_store_transaction_stops_teardown_but_compare_miss_keeps_fresh_scope"
    )) {
        return;
    }
    use crate::relay::store::{Store, StoreHandle};
    struct RestoreFile {
        path: std::path::PathBuf,
        bytes: Arc<Mutex<Option<Vec<u8>>>>,
    }
    impl RestoreFile {
        fn restore(&mut self) -> std::io::Result<()> {
            let mut bytes = self.bytes.lock().unwrap();
            if let Some(saved) = bytes.as_ref() {
                std::fs::write(&self.path, saved)?;
                bytes.take();
            }
            Ok(())
        }
    }
    impl Drop for RestoreFile {
        fn drop(&mut self) {
            let _ = self.restore();
        }
    }
    for phase in ["rollback-store-error", "compare-miss", "unchanged-refusal"] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, _server) = relaycast(move |method, _, key| {
            if method == "GET" && key == RELAYFILE {
                effect
                    .lock()
                    .unwrap()
                    .take()
                    .expect("actual first discovery")();
                return (403, r#"{"error":{"code":"fixture_refused"}}"#.into());
            }
            if method == "GET" {
                empty_list()
            } else {
                (204, String::new())
            }
        });
        let (core, _home) = core_with_relayfile(&base);
        integrated(&core, &base, CURRENT, &["acme/api#1"]);
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let captured: Arc<Mutex<Option<Store>>> = Arc::default();
        let witness = captured.clone();
        let bytes = Arc::new(Mutex::new(None));
        let backup = bytes.clone();
        let path = core.store.path();
        let prefix = core.machine_prefix.clone();
        let mut restore = RestoreFile {
            path: path.clone(),
            bytes,
        };
        *hook.lock().unwrap() = Some(Box::new(move || {
            if phase == "compare-miss" {
                other
                    .update_current(|s| {
                        s.registrations
                            .iter_mut()
                            .find(|r| r.name == "gone")
                            .unwrap()
                            .workspace_key = Some(Secret::new("rk_unproved_rollback_fixture"));
                    })
                    .unwrap();
            }
            // `other` was opened before the pending hold. Read the actual
            // durable owner at this HTTP boundary, before corrupting its file;
            // a stale independent-handle cache is not a pending-hold witness.
            *witness.lock().unwrap() =
                Some(StoreHandle::open(path.clone(), &prefix).read(Clone::clone));
            if phase == "rollback-store-error" {
                *backup.lock().unwrap() = Some(std::fs::read(&path).unwrap());
                std::fs::write(&path, b"not valid Store JSON at the rollback boundary").unwrap();
            }
        }));
        let mut warnings = core.hub.subscribe();
        let result = core.unregister_archived("gone").await;
        let restored = restore.restore();
        let fresh = restored
            .as_ref()
            .ok()
            .map(|_| StoreHandle::open(core.store.path(), &core.machine_prefix).read(Clone::clone));
        let calls = seen.lock().unwrap().clone();
        let callback_hit = hook.lock().unwrap().is_none();
        let expected = captured.lock().unwrap().clone();
        let notices: Vec<_> = std::iter::from_fn(|| warnings.try_recv().ok()).collect();
        core.stop().await;
        restored.expect("actual malformed-file fixture restored before cleanup/assertions");
        assert!(
            callback_hit,
            "{phase}: actual provider discovery boundary ran"
        );
        let expected = expected.expect("actual pending hold was captured before refusal");
        let pending = &expected
            .registration_named("gone")
            .unwrap()
            .integrations
            .as_ref()
            .unwrap()[0];
        assert_eq!(
            (pending.ready, pending.removal_cleanup),
            (Some(false), Some(true))
        );
        let revision = serde_json::to_value(
            pending
                .removal_cleanup_revision
                .as_ref()
                .expect("actual pending hold has generation"),
        )
        .unwrap();
        assert!(revision["id"].as_str().is_some_and(|id| !id.is_empty()));
        assert_eq!(revision["rolledBack"], false);
        let fresh = fresh.unwrap();
        let deletes: Vec<_> = calls.iter().filter(|r| r.0 == "DELETE").cloned().collect();
        if phase == "unchanged-refusal" {
            result.expect("known pre-effect refusal retains the existing explicit removal policy");
            assert!(
                fresh.registration_named("gone").is_none() && !fresh.tokens.contains_key("gone")
            );
            assert_eq!(
                deletes,
                vec![
                    (
                        "DELETE".into(),
                        "/v1/channels/agent-events-gone".into(),
                        CURRENT.into()
                    ),
                    ("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into()),
                ]
            );
            assert!(notices.iter().any(|event| event.data["message"]
                .as_str()
                .is_some_and(|message| message.contains("acme/api#1")
                    && message.contains("may still be live"))));
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error.data.kind,
                if phase == "rollback-store-error" {
                    ErrorKind::StoreFailed
                } else {
                    ErrorKind::Busy
                },
                "{phase}: real Store failure differs from compare miss"
            );
            assert!(
                deletes.is_empty(),
                "{phase}: rollback failure cannot become skipped refusal teardown"
            );
            assert_eq!(
                fresh.registrations, expected.registrations,
                "{phase}: exact pending owner/resources/generation retained"
            );
            assert_eq!(
                fresh.tokens, expected.tokens,
                "{phase}: exact token map retained"
            );
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n35_alias_save_checks_the_fresh_captured_owner_before_skipping_exact_gate_undo() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n35_alias_save_checks_the_fresh_captured_owner_before_skipping_exact_gate_undo"
    )) {
        return;
    }
    use crate::relay::store::{GateEnrolment, StoreHandle};
    use std::sync::atomic::{AtomicBool, Ordering};
    for phase in [
        "absent",
        "replacement",
        "same-agent-target",
        "same-agent-origin",
        "alias-role",
        "name-holder",
        "active-alias-holder",
        "retired-alias-holder",
        "archived",
        "title",
        "missing-since",
        "unchanged",
    ] {
        let successful = matches!(phase, "unchanged" | "title" | "missing-since");
        let (base, seen, _server) =
            relaycast(move |method, path, key| match (method, path) {
                ("POST", "/v1/register") => {
                    assert_eq!(key, "sh_at_removal_fixture");
                    (200, serde_json::json!({"ok":true,"data":{
                        "agent_id":"gate-new-alias-id","gid":1,"user_id":"fixture-user",
                        "token":"rg_fresh_alias_owner_fixture","expires_at":"2099-01-01T00:00:00Z"
                    }}).to_string())
                }
                ("DELETE", "/v1/agent") => {
                    assert!(!successful);
                    assert_eq!(
                        key, "rg_fresh_alias_owner_fixture",
                        "undo only actual issued alias token"
                    );
                    (204, String::new())
                }
                ("PATCH", "/v1/agent") => {
                    assert!(successful);
                    (200, r#"{"ok":true,"data":{}}"#.into())
                }
                _ => panic!("unexpected fresh alias fixture method/route"),
            });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                cloud: Arc::new(N10RemovalDeviceCloud {
                    effect: Mutex::new(None),
                    hits: std::sync::atomic::AtomicUsize::new(0),
                }),
                ..Default::default()
            },
        );
        core.store
            .update_current(|s| {
                let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                owner.machine_prefix = Some(core.machine_prefix.clone());
                owner.archived_at = None;
                owner.missing_since = None;
                owner.gate = Some(GateEnrolment {
                    recovery: Some(Secret::new("n35-alias-owner-recovery-fixture")),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                });
                s.add(owner, Secret::new("rg_fresh_alias_original_owner"));
            })
            .unwrap();
        let original = core
            .store
            .read(|s| s.registration_named("gone").unwrap().clone());
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let before_save: Arc<
            Mutex<
                Option<(
                    Vec<Registration>,
                    std::collections::BTreeMap<String, Secret>,
                )>,
            >,
        > = Arc::default();
        let expected = before_save.clone();
        let stale_cache = Arc::new(AtomicBool::new(false));
        let stale = stale_cache.clone();
        let claimed = Arc::new(AtomicBool::new(false));
        let claim_witness = claimed.clone();
        let acting = core.clone();
        let captured = original.clone();
        let probe = crate::relay::agents::aliases::rename_save_probe::arm(
            &core.store.path(),
            "fresh-alias",
            Box::new(move || {
                Box::pin(async move {
                    let rejected = acting.claim_name("fresh-alias").is_err();
                    claim_witness.store(rejected, Ordering::SeqCst);
                    if !rejected {
                        acting.release_name("fresh-alias");
                    }
                    other
                        .update_current(|s| {
                            if phase == "absent" {
                                s.remove("gone");
                            } else if matches!(
                                phase,
                                "name-holder" | "active-alias-holder" | "retired-alias-holder"
                            ) {
                                let mut holder = registration(
                                    if phase == "name-holder" {
                                        "fresh-alias"
                                    } else {
                                        "foreign-holder"
                                    },
                                    "01a0c221-6806-7210-af25-97e104b15050",
                                    &captured.base_url,
                                );
                                holder.agent_id = "foreign-name-holder-id".into();
                                holder.machine_prefix = captured.machine_prefix.clone();
                                if phase != "name-holder" {
                                    let alias = crate::relay::store::AgentAlias {
                                        name: "fresh-alias".into(),
                                        agent_id: "foreign-alias-holder-id".into(),
                                        token: Secret::new("rg_foreign_alias_holder_fixture"),
                                        registered_at: "2026-12-04T00:00:00Z".into(),
                                        gate: None,
                                    };
                                    if phase == "active-alias-holder" {
                                        holder.alias = Some(alias);
                                    } else {
                                        holder.retired_aliases =
                                            Some(vec![crate::relay::store::RetiredAlias {
                                                alias,
                                                retired_at: "2026-12-04T00:00:00Z".into(),
                                            }]);
                                    }
                                }
                                s.add(holder, Secret::new("rg_foreign_name_holder_fixture"));
                            } else {
                                let current = s
                                    .registrations
                                    .iter_mut()
                                    .find(|r| r.name == "gone")
                                    .unwrap();
                                match phase {
                                    "replacement" => {
                                        current.agent_id = "replacement-owner".into();
                                        current.target.id = "new-session".into();
                                    }
                                    "same-agent-target" => current.target.id = "new-session".into(),
                                    "same-agent-origin" => {
                                        current.base_url =
                                            "https://replacement-origin.invalid".into()
                                    }
                                    "alias-role" => {
                                        current.alias = Some(crate::relay::store::AgentAlias {
                                            name: "other-current-alias".into(),
                                            agent_id: "other-current-alias-id".into(),
                                            token: Secret::new("rg_other_alias_owner"),
                                            registered_at: "2026-12-04T00:00:00Z".into(),
                                            gate: None,
                                        })
                                    }
                                    "archived" => {
                                        current.archived_at = Some("2026-12-04T00:00:00Z".into())
                                    }
                                    "title" => {
                                        current.title = "fresh title during enrollment".into()
                                    }
                                    "missing-since" => {
                                        current.missing_since = Some("2026-12-04T00:00:00Z".into())
                                    }
                                    _ => {}
                                }
                            }
                        })
                        .unwrap();
                    stale.store(
                        acting
                            .store
                            .read(|s| s.registration_named("gone") == Some(&captured)),
                        Ordering::SeqCst,
                    );
                    *expected.lock().unwrap() =
                        Some(other.read(|s| (s.registrations.clone(), s.tokens.clone())));
                })
            }),
        );
        let result = core.rename("gone", "fresh-alias").await;
        drop(probe);
        let fresh = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        let expected = before_save.lock().unwrap().clone();
        let claim_released = core.claim_name("fresh-alias").is_ok();
        if claim_released {
            core.release_name("fresh-alias");
        }
        let calls = seen.lock().unwrap().clone();
        core.stop().await;
        assert!(
            claimed.load(Ordering::SeqCst) && stale_cache.load(Ordering::SeqCst),
            "{phase}: actual enrollment finished under held name and original cached owner"
        );
        assert!(
            claim_released,
            "{phase}: local name claim settles after save/undo"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|r| r.0 == "POST" && r.1 == "/v1/register")
                .count(),
            1
        );
        let deletes: Vec<_> = calls.iter().filter(|r| r.0 == "DELETE").cloned().collect();
        let expected = expected.expect("actual post-enrollment save probe ran");
        if successful {
            result.expect("unchanged owner/route/alias role accepts fresh metadata");
            assert!(deletes.is_empty());
            let mut expected_owner = expected
                .0
                .iter()
                .find(|r| r.name == "gone")
                .unwrap()
                .clone();
            let actual_alias = fresh
                .0
                .iter()
                .find(|r| r.name == "gone")
                .unwrap()
                .alias
                .clone()
                .unwrap();
            assert_eq!(
                (
                    actual_alias.name.as_str(),
                    actual_alias.agent_id.as_str(),
                    actual_alias.token.expose()
                ),
                (
                    "fresh-alias",
                    "gate-new-alias-id",
                    "rg_fresh_alias_owner_fixture"
                )
            );
            expected_owner.alias = Some(actual_alias);
            assert_eq!(fresh.0, vec![expected_owner]);
            assert_eq!(fresh.1, expected.1);
        } else {
            assert_eq!(
                result.unwrap_err().data.kind,
                if phase == "absent" {
                    ErrorKind::NotFound
                } else if matches!(
                    phase,
                    "name-holder" | "active-alias-holder" | "retired-alias-holder"
                ) {
                    ErrorKind::Conflict
                } else {
                    ErrorKind::Busy
                },
                "{phase}: absence, current name collision and captured-scope changes stay distinct"
            );
            assert_eq!(
                fresh, expected,
                "{phase}: fresh foreign/absent owner and complete token map untouched"
            );
            assert_eq!(
                deletes,
                vec![(
                    "DELETE".into(),
                    "/v1/agent".into(),
                    "rg_fresh_alias_owner_fixture".into()
                )],
                "{phase}: fresh alias undone exactly once with issued own credential"
            );
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n36_gate_cleanup_keeps_a_new_token_behind_a_refused_queued_credential() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n36_gate_cleanup_keeps_a_new_token_behind_a_refused_queued_credential"
    )) {
        return;
    }
    use crate::relay::store::AgentAlias;
    let (base, seen, server) = relaycast(|method, path, token| {
        assert_eq!((method, path), ("DELETE", "/v1/agent"));
        match token {
            "rg_cleanup_revoked_fixture" => (
                401,
                r#"{"ok":false,"error":{"code":"relaygate_unauthenticated","message":"expired"}}"#
                    .into(),
            ),
            "rg_cleanup_current_fixture" => (204, String::new()),
            _ => panic!("unexpected cleanup credential"),
        }
    });
    let (core, _home) = core(&base);
    let old = AgentAlias {
        name: "rotated-cleanup".into(),
        agent_id: "same-captured-agent".into(),
        token: Secret::new("rg_cleanup_revoked_fixture"),
        registered_at: "2026-12-04T00:00:00Z".into(),
        gate: None,
    };
    let mut new = old.clone();
    new.token = Secret::new("rg_cleanup_current_fixture");
    let gate = core.gate_locks.get(&old.name).lock_owned().await;
    let pending = {
        let attempt = core.delete_gate_alias(&base, &old);
        tokio::pin!(attempt);
        matches!(futures_util::poll!(&mut attempt), std::task::Poll::Pending)
    }; // cancellation transfers the old exact credential, and releases its claim
    core.delete_gate_alias(&base, &new).await;
    core.delete_gate_alias(&base, &new).await; // identical new capture coalesces
    let queued = core.pending_gate_cleanup_for_test();
    let no_transport = server.accepted_count() == 0;
    drop(gate);
    core.retry_gate_alias_cleanup_for_test(&old.name).await;
    core.retry_gate_alias_cleanup_for_test(&old.name).await;
    let calls = seen.lock().unwrap().clone();
    let finished = core.pending_gate_cleanup_for_test().is_empty();
    let released = !core.claiming.lock().unwrap().contains(&old.name);
    core.stop().await;
    assert!(pending && no_transport);
    assert_eq!(
        queued,
        vec![
            (
                base.clone(),
                old.name.clone(),
                old.agent_id.clone(),
                old.token.clone(),
                false
            ),
            (
                base.clone(),
                new.name.clone(),
                new.agent_id.clone(),
                new.token.clone(),
                false
            ),
        ]
    );
    assert_eq!(
        calls,
        vec![
            (
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_cleanup_revoked_fixture".into()
            ),
            (
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_cleanup_current_fixture".into()
            ),
        ],
        "refusing the old credential cannot settle the different authenticated one"
    );
    assert!(finished && released);
    removal_scope_child_complete();
}

#[tokio::test]
async fn n36_final_explicit_and_archived_commits_preserve_replacement_and_takeover() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n36_final_explicit_and_archived_commits_preserve_replacement_and_takeover"
    )) {
        return;
    }
    use crate::relay::store::StoreHandle;
    for archived in [false, true] {
        for phase in ["unchanged", "title", "replacement", "takeover"] {
            type Hook = Box<dyn FnOnce() + Send>;
            let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
            let effect = hook.clone();
            let (base, seen, server) = relaycast(move |method, path, key| {
                assert_eq!((method, path, key), ("DELETE", "/v1/agents/gone", CURRENT));
                effect
                    .lock()
                    .unwrap()
                    .take()
                    .expect("actual canonical DELETE")();
                (204, String::new())
            });
            let (template, _home) = core(&base);
            let config = template.config.clone();
            let workspace = template.workspace.lock().unwrap().clone();
            drop(template);
            let stopped = Arc::new(AbsentSpawnProbe::default());
            let (core, _) = Core::with_plugins(
                config,
                crate::relay::daemon::Plugins {
                    spawner: stopped.clone(),
                    ..Default::default()
                },
            );
            *core.workspace.lock().unwrap() = workspace;
            let mut owner = registration("gone", "old-final-commit-target", &base);
            owner.machine_prefix = Some(core.machine_prefix.clone());
            owner.workspace_key = Some(Secret::new(CURRENT));
            owner.archived_at = archived.then(|| "2026-12-03T00:00:00Z".into());
            owner.spawn = Some(serde_json::from_value(serde_json::json!({
                "nodeID":"node", "nodeName":"desk", "invocationID":"final-commit-invocation", "harness":"codex"
            })).unwrap());
            core.store
                .update_current(|s| s.add(owner.clone(), Secret::new("at_final_commit_fixture")))
                .unwrap();
            let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
            let changed = Arc::new(Mutex::new(None));
            let capture = changed.clone();
            *hook.lock().unwrap() = Some(Box::new(move || {
                other
                    .update_current(|s| {
                        let current = s
                            .registrations
                            .iter_mut()
                            .find(|r| r.name == "gone")
                            .unwrap();
                        match phase {
                            "title" => current.title = "benign title during DELETE".into(),
                            "replacement" => {
                                current.agent_id = "replacement-agent".into();
                                current.target.id = "replacement-target".into();
                                current.spawn.as_mut().unwrap().invocation_id =
                                    "replacement-invocation".into();
                                s.tokens.insert(
                                    "gone".into(),
                                    Secret::new("at_replacement_final_fixture"),
                                );
                            }
                            "takeover" => {
                                current.spawn.as_mut().unwrap().taken_over_at =
                                    Some("2026-12-04T00:00:00Z".into())
                            }
                            _ => {}
                        }
                    })
                    .unwrap();
                *capture.lock().unwrap() =
                    Some(other.read(|s| (s.registrations.clone(), s.tokens.clone())));
            }));
            let result = if archived {
                core.unregister_archived("gone").await
            } else {
                core.unregister("gone").await
            };
            let saved = StoreHandle::open(core.store.path(), &core.machine_prefix)
                .read(|s| (s.registrations.clone(), s.tokens.clone()));
            let calls = seen.lock().unwrap().clone();
            let stops = stopped.0.lock().unwrap().clone();
            let changed = changed.lock().unwrap().clone();
            let effect_ran = hook.lock().unwrap().is_none();
            core.stop().await;
            drop(server);
            assert!(
                effect_ran,
                "{archived}/{phase}: actual remote boundary reached"
            );
            assert_eq!(
                calls,
                vec![("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into())]
            );
            if matches!(phase, "unchanged" | "title") {
                result.unwrap();
                assert!(saved.0.is_empty() && saved.1.is_empty());
                assert_eq!(stops, vec![owner.target.clone()]);
            } else {
                assert_eq!(
                    result.unwrap_err().data.kind,
                    ErrorKind::Busy,
                    "{archived}/{phase}"
                );
                assert_eq!(
                    Some(saved),
                    changed,
                    "entire fresh replacement/takeover and token retained"
                );
                assert!(stops.is_empty(), "no stale stop after final CAS rejection");
            }
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n36_absent_alias_rechecks_after_gate_wait_and_keeps_refused_work() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n36_absent_alias_rechecks_after_gate_wait_and_keeps_refused_work"
    )) {
        return;
    }
    use crate::relay::store::{AgentAlias, GateEnrolment, StoreHandle};
    type Restore = FaultStoreRestore;
    for phase in ["absent", "reattached", "store-unknown"] {
        let (base, seen, server) = relaycast(|m, p, k| {
            assert_eq!((m, p, k), ("DELETE", "/v1/agent", "rg_absent_guard_alias"));
            (204, String::new())
        });
        let (core, _home) = core(&base);
        let mut owner = registration("gone", "absent-guard-target", &base);
        owner.machine_prefix = Some(core.machine_prefix.clone());
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.workspace_key = None;
        owner.gate = Some(GateEnrolment {
            recovery: None,
            expires_at: "2099-01-01T00:00:00Z".into(),
            renew_at: "2098-01-01T00:00:00Z".into(),
        });
        let alias = AgentAlias {
            name: "guarded-alias".into(),
            agent_id: "guarded-alias-id".into(),
            token: Secret::new("rg_absent_guard_alias"),
            registered_at: "2026-12-04T00:00:00Z".into(),
            gate: None,
        };
        owner.alias = Some(alias.clone());
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("rg_absent_guard_owner")))
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let canonical = core.agent_locks.get("gone").lock_owned().await;
        let gate = core.gate_locks.get(&alias.name).lock_owned().await;
        let restore = Restore {
            path: core.store.path(),
            backup: core.store.path().with_extension("absent-gate-before"),
        };
        let result;
        let capture_waited;
        let gate_waited;
        {
            let removing = core.unregister_archived("gone");
            tokio::pin!(removing);
            capture_waited = matches!(futures_util::poll!(&mut removing), std::task::Poll::Pending);
            other.update_current(|s| s.remove("gone")).unwrap();
            drop(canonical);
            let pending = matches!(futures_util::poll!(&mut removing), std::task::Poll::Pending);
            let claimed = core.claiming.lock().unwrap().contains(&alias.name);
            gate_waited = pending && claimed;
            if phase == "reattached" {
                let mut reattached = owner.clone();
                reattached.alias = None;
                other
                    .update_current(|s| s.add(reattached, Secret::new("rg_absent_guard_owner")))
                    .unwrap();
            } else if phase == "store-unknown" {
                std::fs::rename(&restore.path, &restore.backup).unwrap();
                std::fs::create_dir(&restore.path).unwrap();
            }
            drop(gate);
            result = removing.await;
        }
        restore.restore().expect("normal fault fixture restoration");
        let first_calls = seen.lock().unwrap().clone();
        let pending_pair = core.pending_absent_gate_aliases(&owner);
        let queued = core.pending_gate_cleanup_for_test();
        let full_before_retry = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        if phase == "reattached" {
            core.retry_gate_alias_cleanup_for_test(&alias.name).await;
        }
        let refused_calls = seen.lock().unwrap().clone();
        let still_pending = core.pending_absent_gate_aliases(&owner);
        let full_after_retry = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        if phase == "reattached" {
            other.update_current(|s| s.remove("gone")).unwrap();
        }
        core.retry_gate_alias_cleanup_for_test(&alias.name).await;
        core.retry_gate_alias_cleanup_for_test(&alias.name).await;
        let final_calls = seen.lock().unwrap().clone();
        let done = core.pending_gate_cleanup_for_test().is_empty()
            && !core.has_absent_gate_alias_cleanup(&owner);
        core.stop().await;
        drop(server);
        assert!(
            capture_waited && gate_waited,
            "{phase}: actual captured owner and owned Gate wait"
        );
        if phase == "absent" {
            result.unwrap();
            assert_eq!(first_calls.len(), 1);
        } else {
            assert_eq!(
                result.unwrap_err().data.kind,
                if phase == "reattached" {
                    ErrorKind::Busy
                } else {
                    ErrorKind::StoreFailed
                }
            );
            assert!(
                first_calls.is_empty(),
                "{phase}: no transport after refused fresh condition"
            );
            assert_eq!(
                pending_pair,
                Some(vec![alias.clone()]),
                "guard refusal never marks the pair started"
            );
            assert_eq!(queued.len(), 1, "exact conditional retry still owned");
        }
        if phase == "reattached" {
            assert!(refused_calls.is_empty());
            assert_eq!(still_pending, Some(vec![alias]));
            assert_eq!(
                full_before_retry, full_after_retry,
                "canonical owner without alias is kept byte-for-field"
            );
        }
        assert_eq!(
            final_calls,
            vec![(
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_absent_guard_alias".into()
            )]
        );
        assert!(
            done,
            "fresh actual absence later resumes the one exact credential"
        );
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n36_queued_absent_alias_rechecks_canonical_owner_before_each_retry() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n36_queued_absent_alias_rechecks_canonical_owner_before_each_retry"
    )) {
        return;
    }
    use crate::relay::store::{AgentAlias, GateEnrolment, StoreHandle};
    type Hook = Box<dyn FnOnce() + Send>;
    let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
    let effect = hook.clone();
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counts = attempts.clone();
    let (base, seen, server) = relaycast(move |m, p, k| {
        assert_eq!((m, p, k), ("DELETE", "/v1/agent", "rg_queued_absent_alias"));
        if counts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            effect.lock().unwrap().take().unwrap()();
            (
                503,
                r#"{"ok":false,"error":{"code":"unavailable","message":"try later"}}"#.into(),
            )
        } else {
            (204, String::new())
        }
    });
    let (core, _home) = core(&base);
    let mut owner = registration("gone", "queued-absence-target", &base);
    owner.machine_prefix = Some(core.machine_prefix.clone());
    owner.workspace_key = None;
    owner.gate = Some(GateEnrolment {
        recovery: None,
        expires_at: "2099-01-01T00:00:00Z".into(),
        renew_at: "2098-01-01T00:00:00Z".into(),
    });
    let alias = AgentAlias {
        name: "queued-absence-alias".into(),
        agent_id: "queued-alias-id".into(),
        token: Secret::new("rg_queued_absent_alias"),
        registered_at: "2026-12-04T00:00:00Z".into(),
        gate: None,
    };
    let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
    let reattached = owner.clone();
    *hook.lock().unwrap() = Some(Box::new(move || {
        other
            .update_current(|s| s.add(reattached, Secret::new("rg_queued_absent_owner")))
            .unwrap();
    }));
    let first = core
        .delete_gate_alias_for_absent_owner(&owner, &alias)
        .await;
    let before = StoreHandle::open(core.store.path(), &core.machine_prefix)
        .read(|s| (s.registrations.clone(), s.tokens.clone()));
    core.retry_gate_alias_cleanup_for_test(&alias.name).await;
    let retained = core.pending_gate_cleanup_for_test();
    let calls_while_present = seen.lock().unwrap().clone();
    let after = StoreHandle::open(core.store.path(), &core.machine_prefix)
        .read(|s| (s.registrations.clone(), s.tokens.clone()));
    core.store.update_current(|s| s.remove("gone")).unwrap();
    core.retry_gate_alias_cleanup_for_test(&alias.name).await;
    core.retry_gate_alias_cleanup_for_test(&alias.name).await;
    let calls = seen.lock().unwrap().clone();
    let done = core.pending_gate_cleanup_for_test().is_empty();
    core.stop().await;
    drop(server);
    first.unwrap();
    assert_eq!(
        calls_while_present.len(),
        1,
        "first503 only; no queued DELETE after canonical reattachment without alias"
    );
    assert_eq!(before, after);
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].3, alias.token);
    assert_eq!(
        calls.len(),
        2,
        "fresh absence permits one later exact retry, no repeated settled work"
    );
    assert!(done);
    removal_scope_child_complete();
}

#[tokio::test]
async fn n39_gate_alias_cleanup_checks_fresh_holders_after_lock_and_renewal() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n39_gate_alias_cleanup_checks_fresh_holders_after_lock_and_renewal"
    )) {
        return;
    }
    use crate::relay::store::{AgentAlias, GateEnrolment, StoreHandle};
    type Change = Box<dyn FnOnce() + Send>;
    for phase in [
        "same-agent",
        "same-name",
        "unrelated",
        "absent",
        "unreadable",
        "after-renewal",
    ] {
        let action: Arc<Mutex<Option<Change>>> = Arc::default();
        let effect = action.clone();
        let renewing = phase == "after-renewal";
        let (base, seen, server) = relaycast(move |method, path, token| {
            match (method, path, token) {
                ("DELETE", "/v1/agent", "rg_old_holder_fixture") if renewing => (
                    401, r#"{"ok":false,"error":{"code":"relaygate_unauthenticated","message":"expired"}}"#.into()
                ),
                ("POST", "/v1/register", "sh_at_removal_fixture") if renewing => {
                    effect.lock().unwrap().take().expect("actual renewal response boundary")();
                    (200, serde_json::json!({"token":"rg_recovered_holder_fixture", "agent_id":"alias-holder-id", "gid":4201,
                        "user_id":"user_fixture", "expires_at":"2099-01-01T00:00:00Z"}).to_string())
                }
                ("DELETE", "/v1/agent", "rg_old_holder_fixture") => (204, String::new()),
                _ => panic!("unexpected Gate holder fixture request"),
            }
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                cloud: Arc::new(N10RemovalDeviceCloud {
                    effect: Mutex::new(None),
                    hits: std::sync::atomic::AtomicUsize::new(0),
                }),
                ..Default::default()
            },
        );
        let alias = AgentAlias {
            name: "fresh-held-alias".into(),
            agent_id: "alias-holder-id".into(),
            token: Secret::new("rg_old_holder_fixture"),
            registered_at: "2026-12-04T00:00:00Z".into(),
            gate: renewing.then(|| GateEnrolment {
                recovery: Some(Secret::new("holder-recovery-fixture")),
                expires_at: "2099-01-01T00:00:00Z".into(),
                renew_at: "2098-01-01T00:00:00Z".into(),
            }),
        };
        let other = Arc::new(StoreHandle::open(core.store.path(), &core.machine_prefix));
        let mut holder = registration("new-holder", "different-held-target", &base);
        if matches!(phase, "same-agent" | "after-renewal") {
            holder.agent_id = alias.agent_id.clone();
        }
        if phase == "same-name" {
            holder.name = alias.name.clone();
        }
        if phase == "unrelated" {
            holder.base_url = "http://elsewhere.example.test".into();
        }
        let holder_token = Secret::new("rg_current_holder_fixture");
        let expected_rows = Arc::new(Mutex::new(None));
        let gate = core.gate_locks.get(&alias.name).lock_owned().await;
        let cleanup = core.delete_gate_alias(&base, &alias);
        tokio::pin!(cleanup);
        let waiting = matches!(futures_util::poll!(&mut cleanup), std::task::Poll::Pending);
        let before_release = server.accepted_count();
        if matches!(phase, "same-agent" | "same-name" | "unrelated") {
            other
                .update_current(|s| s.add(holder.clone(), holder_token.clone()))
                .unwrap();
            *expected_rows.lock().unwrap() = Some(
                StoreHandle::open(core.store.path(), &core.machine_prefix)
                    .read(|s| (s.registrations.clone(), s.tokens.clone())),
            );
        }
        if renewing {
            let handle = other.clone();
            let saved = holder.clone();
            let token = holder_token.clone();
            let baseline = expected_rows.clone();
            let machine = core.machine_prefix.clone();
            *action.lock().unwrap() = Some(Box::new(move || {
                handle.update_current(|s| s.add(saved, token)).unwrap();
                *baseline.lock().unwrap() = Some(
                    StoreHandle::open(handle.path(), &machine)
                        .read(|s| (s.registrations.clone(), s.tokens.clone())),
                );
            }));
        }
        let path = core.store.path();
        let backup = path.with_extension("gate-holder-fixture-backup");
        let moved = phase == "unreadable" && std::fs::rename(&path, &backup).is_ok();
        let made_dir = moved && std::fs::create_dir(&path).is_ok();
        drop(gate);
        cleanup.await;
        let retained_unknown = core.pending_gate_cleanup_for_test();
        // Restore only our actual directory; no unwrap/unwind between move
        // and restore. A failed directory creation restores the backup directly.
        let removed = !made_dir || std::fs::remove_dir(&path).is_ok();
        let restored = !moved || (removed && std::fs::rename(&backup, &path).is_ok());
        let stale_cache = core.store.read(|s| s.registrations.is_empty());
        if phase == "unreadable" && restored {
            core.retry_gate_alias_cleanup_for_test(&alias.name).await;
        }
        let queue = core.pending_gate_cleanup_for_test();
        let fresh = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| (s.registrations.clone(), s.tokens.clone()));
        let calls = seen.lock().unwrap().clone();
        let claimed = core.claiming.lock().unwrap().contains(&alias.name);
        let renewal_boundary = action.lock().unwrap().is_none();
        let saved_expected = expected_rows.lock().unwrap().clone();
        core.stop().await;
        drop(server);
        assert!(
            waiting && before_release == 0 && restored,
            "{phase}: actual Gate wait and restored fixture"
        );
        assert!(
            !claimed && queue.is_empty(),
            "{phase}: exact responsibility settled and name released"
        );
        if matches!(
            phase,
            "same-agent" | "same-name" | "after-renewal" | "unrelated"
        ) {
            assert_eq!(
                Some(fresh.clone()),
                saved_expected,
                "{phase}: full current owner/token state matches actual pre-effect setup baseline"
            );
            assert_eq!(fresh.0.len(), 1);
            assert_eq!(fresh.0[0].agent_id, holder.agent_id);
            assert_eq!(fresh.0[0].name, holder.name);
            assert_eq!(fresh.1.get(&holder.name), Some(&holder_token));
            assert!(
                stale_cache,
                "{phase}: the actual Core cache never adopted the other handle's holder"
            );
        } else {
            assert!(fresh.0.is_empty() && fresh.1.is_empty());
        }
        let expected = if renewing {
            assert!(renewal_boundary);
            vec![
                (
                    "DELETE".into(),
                    "/v1/agent".into(),
                    "rg_old_holder_fixture".into(),
                ),
                (
                    "POST".into(),
                    "/v1/register".into(),
                    "sh_at_removal_fixture".into(),
                ),
            ]
        } else if matches!(phase, "absent" | "unrelated" | "unreadable") {
            vec![(
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_old_holder_fixture".into(),
            )]
        } else {
            Vec::new()
        };
        assert_eq!(
            calls, expected,
            "{phase}: no DELETE of any fresh holder, including after renewal"
        );
        if phase == "unreadable" {
            assert!(moved && made_dir);
            assert_eq!(
                retained_unknown,
                vec![(
                    base.clone(),
                    alias.name.clone(),
                    alias.agent_id.clone(),
                    alias.token.clone(),
                    false
                )],
                "unknown current file retains unstarted exact credential, never sends it"
            );
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n39_workspace_absence_reports_the_exact_completed_fallback_attempt() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n39_workspace_absence_reports_the_exact_completed_fallback_attempt"
    )) {
        return;
    }
    use crate::relay::agents::removal::WorkspaceRemovalResource as Resource;
    use crate::relay::store::StoreHandle;
    for phase in ["before-attempt", "after-delete"] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen, server) = relaycast(move |method, path, key| {
            assert_eq!((method, path), ("DELETE", "/v1/agents/gone"));
            match key {
                "rk_fallback_a_fixture" => (503, r#"{"ok":false,"error":{"code":"unavailable","message":"fixture A unavailable"}}"#.into()),
                "rk_fallback_b_fixture" => {
                    effect.lock().unwrap().take().expect("one actual B deletion")();
                    (204, String::new())
                }
                _ => panic!("unexpected fixture credential"),
            }
        });
        let (core, _home) = core(&base);
        core.workspace.lock().unwrap().as_mut().unwrap().key = Secret::new("rk_fallback_a_fixture");
        let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
        owner.machine_prefix = Some(core.machine_prefix.clone());
        owner.workspace_key = None;
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("at_fallback_owner_fixture")))
            .unwrap();
        let first = core.unregister_archived("gone").await;
        let held_a = core.workspace_removal_progress_for_test();
        let first_calls = seen.lock().unwrap().clone();
        core.workspace.lock().unwrap().as_mut().unwrap().key = Secret::new("rk_fallback_b_fixture");
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let second = if phase == "before-attempt" {
            let delivery = core.agent_locks.get("gone").lock_owned().await;
            let removing = core.unregister_archived("gone");
            tokio::pin!(removing);
            let pending = matches!(futures_util::poll!(&mut removing), std::task::Poll::Pending);
            other.update_current(|s| s.remove("gone")).unwrap();
            drop(delivery);
            let result = removing.await;
            (pending, result)
        } else {
            *hook.lock().unwrap() = Some(Box::new(move || {
                other.update_current(|s| s.remove("gone")).unwrap();
            }));
            (true, core.unregister_archived("gone").await)
        };
        let held_after = core.workspace_removal_progress_for_test();
        let absent = StoreHandle::open(core.store.path(), &core.machine_prefix)
            .read(|s| s.registrations.is_empty() && s.tokens.is_empty());
        let calls = seen.lock().unwrap().clone();
        core.stop().await;
        drop(server);
        assert!(
            first.is_err(),
            "the real failed A attempt remains unfinished"
        );
        assert_eq!(
            first_calls,
            vec![(
                "DELETE".into(),
                "/v1/agents/gone".into(),
                "rk_fallback_a_fixture".into()
            )]
        );
        assert_eq!(
            held_a,
            vec![(
                owner.clone(),
                vec![Resource::Agent {
                    name: "gone".into(),
                    id: owner.agent_id.clone()
                }]
            )]
        );
        assert!(second.0 && absent);
        assert_eq!(
            held_after, held_a,
            "B completion never erases unfinished A responsibility"
        );
        if phase == "after-delete" {
            assert!(
                second.1.is_ok(),
                "exact B attempt completed before genuine absence"
            );
            assert_eq!(
                calls,
                vec![
                    (
                        "DELETE".into(),
                        "/v1/agents/gone".into(),
                        "rk_fallback_a_fixture".into()
                    ),
                    (
                        "DELETE".into(),
                        "/v1/agents/gone".into(),
                        "rk_fallback_b_fixture".into()
                    ),
                ]
            );
        } else {
            assert!(matches!(second.1, Err(ref error) if error.data.kind == ErrorKind::Busy));
            assert_eq!(
                calls, first_calls,
                "absence before any B attempt never authorizes a DELETE"
            );
        }
    }
    removal_scope_child_complete();
}

#[tokio::test]
async fn n41_alias_recovery_rechecks_holders_after_the_actual_device_token_wait() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n41_alias_recovery_rechecks_holders_after_the_actual_device_token_wait"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    use crate::relay::store::{AgentAlias, GateEnrolment, StoreHandle};
    use std::sync::atomic::{AtomicUsize, Ordering};
    for phase in [
        "same-id",
        "same-name",
        "alias-name",
        "unrelated",
        "absent",
        "unreadable",
    ] {
        let registrations = Arc::new(AtomicUsize::new(0));
        let posts = registrations.clone();
        let (base, seen, server) = relaycast(move |m, p, k| match (m, p, k) {
            ("DELETE", "/v1/agent", "rg_expired_alias_fixture") => {
                (401, r#"{"error":"relaygate_unauthenticated"}"#.into())
            }
            ("POST", "/v1/register", "sh_at_removal_fixture") => {
                posts.fetch_add(1, Ordering::SeqCst);
                (
                    200,
                    serde_json::json!({"ok":true,"data":{
                        "agent_id":"agent-old-alias","gid":1,"user_id":"fixture-user",
                        "token":"rg_recovered_alias_fixture","expires_at":"2099-01-01T00:00:00Z"
                    }})
                    .to_string(),
                )
            }
            ("DELETE", "/v1/agent", "rg_recovered_alias_fixture") => (204, String::new()),
            _ => panic!("unexpected alias recovery fixture operation"),
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let cloud = Arc::new(N10RemovalDeviceCloud {
            effect: Mutex::new(None),
            hits: AtomicUsize::new(0),
        });
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                cloud: cloud.clone(),
                ..Default::default()
            },
        );
        let alias = AgentAlias {
            name: "old-alias".into(),
            agent_id: "agent-old-alias".into(),
            token: Secret::new("rg_expired_alias_fixture"),
            registered_at: "2026-12-04T00:00:00Z".into(),
            gate: Some(GateEnrolment {
                recovery: Some(Secret::new("n41-alias-recovery-proof-fixture")),
                expires_at: "2099-01-01T00:00:00Z".into(),
                renew_at: "2098-01-01T00:00:00Z".into(),
            }),
        };
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let path = core.store.path();
        let saved_bytes = std::fs::read(&path).unwrap();
        let expected: Arc<Mutex<Option<crate::relay::store::Store>>> = Arc::default();
        let captured = expected.clone();
        let origin = base.clone();
        let prefix = core.machine_prefix.clone();
        *cloud.effect.lock().unwrap() = Some(Box::new(move || {
            if phase == "unreadable" {
                std::fs::write(&path, b"{not-a-readable-store").unwrap();
            } else {
                other
                    .update_current(|s| {
                        if phase != "absent" {
                            let mut holder = registration(
                                if phase == "same-name" {
                                    "old-alias"
                                } else {
                                    "held"
                                },
                                "01a0c221-6806-7210-af25-97e104b15049",
                                &origin,
                            );
                            holder.machine_prefix = Some(prefix.clone());
                            holder.agent_id = if phase == "same-id" {
                                "agent-old-alias"
                            } else {
                                "agent-held"
                            }
                            .into();
                            if phase == "alias-name" {
                                holder.alias = Some(AgentAlias {
                                    name: "old-alias".into(),
                                    agent_id: "different-alias-id".into(),
                                    token: Secret::new("rg_holder_alias_fixture"),
                                    registered_at: "2026-12-04T00:00:00Z".into(),
                                    gate: None,
                                });
                            }
                            s.add(holder, Secret::new("rg_holder_fixture"));
                        }
                    })
                    .unwrap();
                *captured.lock().unwrap() = Some(other.read(Clone::clone));
            }
        }));
        // The expired DELETE actually reaches HTTP before the device future
        // mutates another Store handle and yields pending before recovery.
        let result = core.delete_gate_alias_result_for_test(&base, &alias).await;
        let pending = core.pending_gate_cleanup_for_test();
        let calls = seen.lock().unwrap().clone();
        if phase == "unreadable" {
            std::fs::write(core.store.path(), &saved_bytes).unwrap();
        }
        let final_store =
            StoreHandle::open(core.store.path(), &core.machine_prefix).read(Clone::clone);
        core.stop().await;
        drop(server);
        assert_eq!(
            cloud.hits.load(Ordering::SeqCst),
            1,
            "{phase}: real awaited device boundary"
        );
        assert!(cloud.effect.lock().unwrap().is_none());
        let recover = matches!(phase, "unrelated" | "absent");
        assert_eq!(
            registrations.load(Ordering::SeqCst),
            usize::from(recover),
            "{phase}: recovery POST veto"
        );
        let mut expected_calls = vec![(
            "DELETE".into(),
            "/v1/agent".into(),
            "rg_expired_alias_fixture".into(),
        )];
        if recover {
            expected_calls.extend([
                (
                    "POST".into(),
                    "/v1/register".into(),
                    "sh_at_removal_fixture".into(),
                ),
                (
                    "DELETE".into(),
                    "/v1/agent".into(),
                    "rg_recovered_alias_fixture".into(),
                ),
            ]);
        }
        assert_eq!(
            calls, expected_calls,
            "{phase}: exact credential/ordered transport"
        );
        if phase == "unreadable" {
            assert!(matches!(result,Err(ref e) if e.data.kind==ErrorKind::StoreFailed));
            assert_eq!(pending.len(), 1, "unknown Store retains exact cleanup");
            assert_eq!(pending[0].3, alias.token);
            assert!(pending[0].4, "refused progress retained");
        } else {
            result.unwrap();
            assert!(pending.is_empty());
            assert_eq!(
                final_store,
                expected.lock().unwrap().clone().unwrap(),
                "{phase}: full saved holder/token state retained"
            );
        }
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n41_unreachable_key_proof_transfers_complete_absence_to_captured_teardown() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n41_unreachable_key_proof_transfers_complete_absence_to_captured_teardown"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    use crate::relay::agents::removal::WorkspaceRemovalResource;
    use crate::relay::store::{StoreHandle, Webhook};
    for phase in [
        "absent",
        "replacement",
        "related-target",
        "related-agent",
        "current",
        "fallback-absent",
        "fallback-failed-absent",
        "fallback-replacement",
    ] {
        type Hook = Box<dyn FnOnce() + Send>;
        let change: Arc<Mutex<Option<Hook>>> = Arc::default();
        let at_proof = change.clone();
        let (base, seen, server) = relaycast(move |m, p, k| {
            if m == "GET" && p == "/v1/agents/gone" && k == CURRENT {
                if !phase.starts_with("fallback-") {
                    if let Some(f) = at_proof.lock().unwrap().take() {
                        f();
                    }
                }
                return not_found();
            }
            if k == OLD {
                return rejected();
            }
            if m == "DELETE" && p == "/v1/webhooks/wh_proof_fixture" && k == CURRENT {
                if phase.starts_with("fallback-") {
                    at_proof
                        .lock()
                        .unwrap()
                        .take()
                        .expect("actual fallback DELETE boundary")();
                }
                return if phase == "fallback-failed-absent" {
                    (503, r#"{"ok":false,"error":{"code":"unavailable","message":"fallback unavailable"}}"#.into())
                } else {
                    (204, String::new())
                };
            }
            panic!("unexpected key-proof removal operation");
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let stopped = Arc::new(AbsentSpawnProbe::default());
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                spawner: stopped.clone(),
                ..Default::default()
            },
        );
        *core.workspace.lock().unwrap() = Some(crate::relay::workspace::Workspace {
            key: Secret::new(CURRENT),
            base_url: base.clone(),
            workspace_id: None,
            source: crate::relay::workspace::WorkspaceSource::Cloud,
            control_url: None,
            gate_url: None,
        });
        let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
        owner.machine_prefix = Some(core.machine_prefix.clone());
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.spawn=Some(serde_json::from_value(serde_json::json!({
            "nodeID":"node","nodeName":"desk","invocationID":"n41-proof-old-invocation","harness":"codex"
        })).unwrap());
        owner.webhook = Some(Webhook {
            id: "wh_proof_fixture".into(),
            url: "https://fixture.invalid/hook".into(),
            token: Secret::new("wh_proof_token"),
            channel_name: "proof-channel".into(),
            channel_id: "proof-channel-id".into(),
        });
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("at_proof_owner")))
            .unwrap();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let expected: Arc<Mutex<Option<crate::relay::store::Store>>> = Arc::default();
        let captured = expected.clone();
        let old = owner.clone();
        *change.lock().unwrap() = Some(Box::new(move || {
            other
                .update_current(|s| {
                    if phase != "current" {
                        s.remove(&old.name);
                        if !matches!(
                            phase,
                            "absent" | "fallback-absent" | "fallback-failed-absent"
                        ) {
                            let mut next = old.clone();
                            next.agent_id = "new-proof-agent".into();
                            next.target.id = "new-proof-target".into();
                            next.spawn = None;
                            next.webhook = None;
                            next.workspace_key = Some(Secret::new(CURRENT));
                            if !matches!(phase, "replacement" | "fallback-replacement") {
                                next.name = "kept".into();
                            }
                            if phase == "related-target" {
                                next.target = old.target.clone();
                            }
                            if phase == "related-agent" {
                                next.agent_id = old.agent_id.clone();
                            }
                            s.add(next, Secret::new("at_proof_new_owner"));
                        }
                    }
                })
                .unwrap();
            *captured.lock().unwrap() = Some(other.read(Clone::clone));
        }));
        let result = core.unregister_archived("gone").await;
        let calls = seen.lock().unwrap().clone();
        let progress = core.workspace_removal_progress_for_test();
        let final_store =
            StoreHandle::open(core.store.path(), &core.machine_prefix).read(Clone::clone);
        let stops = stopped.0.lock().unwrap().clone();
        let hook_consumed = change.lock().unwrap().is_none();
        core.stop().await;
        drop(server);
        assert!(
            hook_consumed,
            "{phase}: actual proof GET consumed independent Store change"
        );
        let mut expected_calls = vec![
            (
                "DELETE".into(),
                "/v1/webhooks/wh_proof_fixture".into(),
                OLD.into(),
            ),
            ("GET".into(), "/v1/agents/gone".into(), CURRENT.into()),
        ];
        if phase == "current" || phase.starts_with("fallback-") {
            expected_calls.push((
                "DELETE".into(),
                "/v1/webhooks/wh_proof_fixture".into(),
                CURRENT.into(),
            ));
        }
        assert_eq!(
            calls, expected_calls,
            "{phase}: no subsequent by-name agent/channel DELETE"
        );
        if matches!(
            phase,
            "absent" | "fallback-absent" | "fallback-failed-absent"
        ) {
            assert!(
                matches!(result,Err(ref e) if e.data.kind==ErrorKind::Busy && e.message.contains("retained unfinished"))
            );
            assert_eq!(
                stops,
                vec![owner.target.clone()],
                "exact captured spawn release reached"
            );
            let mut pending = vec![
                WorkspaceRemovalResource::Channel {
                    name: "proof-channel".into(),
                    id: "proof-channel-id".into(),
                },
                WorkspaceRemovalResource::Agent {
                    name: "gone".into(),
                    id: owner.agent_id.clone(),
                },
            ];
            if phase != "fallback-absent" {
                pending.insert(
                    0,
                    WorkspaceRemovalResource::Webhook("wh_proof_fixture".into()),
                );
            }
            assert_eq!(progress, vec![(owner.clone(), pending)],
                "{phase}: only confirmed fallback webhook progress retires; complete unattempted suffix stays retained");
            assert_eq!(final_store, expected.lock().unwrap().clone().unwrap());
        } else if phase == "current" {
            result.unwrap();
            assert!(final_store.registration_named("gone").is_none());
        } else {
            assert!(matches!(result,Err(ref e) if e.data.kind==ErrorKind::Busy));
            assert!(
                stops.is_empty(),
                "related/current replacement never stopped"
            );
            assert_eq!(
                final_store,
                expected.lock().unwrap().clone().unwrap(),
                "full independent owner/token preserved"
            );
        }
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n45_takeover_after_first_alias_delete_fences_every_later_effect() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n45_takeover_after_first_alias_delete_fences_every_later_effect"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    use crate::relay::store::{AgentAlias, StoreHandle};
    for archived in [false, true] {
        for phase in ["unchanged", "title", "replacement", "takeover"] {
            type Hook = Box<dyn FnOnce() + Send>;
            let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
            let effect = hook.clone();
            let (base, seen, server) = relaycast(move |method, path, key| {
                assert_eq!((method, key), ("DELETE", CURRENT));
                match path {
                    "/v1/agents/first-alias" => effect
                        .lock()
                        .unwrap()
                        .take()
                        .expect("actual first alias DELETE")(
                    ),
                    "/v1/agents/gone" => assert!(
                        matches!(phase, "unchanged" | "title"),
                        "changed owner must not reach canonical DELETE"
                    ),
                    _ => panic!("unexpected takeover fixture path"),
                }
                (204, String::new())
            });
            let (template, _home) = core(&base);
            let config = template.config.clone();
            let workspace = template.workspace.lock().unwrap().clone();
            drop(template);
            let stopped = Arc::new(AbsentSpawnProbe::default());
            let (core, _) = Core::with_plugins(
                config,
                crate::relay::daemon::Plugins {
                    spawner: stopped.clone(),
                    ..Default::default()
                },
            );
            *core.workspace.lock().unwrap() = workspace;
            let mut owner = registration("gone", "old-final-commit-target", &base);
            owner.machine_prefix = Some(core.machine_prefix.clone());
            owner.workspace_key = Some(Secret::new(CURRENT));
            owner.archived_at = archived.then(|| "2026-12-03T00:00:00Z".into());
            owner.spawn = Some(serde_json::from_value(serde_json::json!({
                "nodeID":"node", "nodeName":"desk", "invocationID":"final-commit-invocation", "harness":"codex"
            })).unwrap());
            owner.alias = Some(AgentAlias {
                name: "first-alias".into(),
                agent_id: "first-alias-id".into(),
                token: Secret::new("at_first_alias_takeover_fixture"),
                registered_at: "2026-12-04T00:00:00Z".into(),
                gate: None,
            });
            core.store
                .update_current(|s| s.add(owner.clone(), Secret::new("at_final_commit_fixture")))
                .unwrap();
            let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
            let changed = Arc::new(Mutex::new(None));
            let capture = changed.clone();
            *hook.lock().unwrap() = Some(Box::new(move || {
                other
                    .update_current(|s| {
                        let current = s
                            .registrations
                            .iter_mut()
                            .find(|r| r.name == "gone")
                            .unwrap();
                        match phase {
                            "title" => current.title = "benign title during DELETE".into(),
                            "replacement" => {
                                current.agent_id = "replacement-agent".into();
                                current.target.id = "replacement-target".into();
                                current.spawn.as_mut().unwrap().invocation_id =
                                    "replacement-invocation".into();
                                s.tokens.insert(
                                    "gone".into(),
                                    Secret::new("at_replacement_final_fixture"),
                                );
                            }
                            "takeover" => {
                                current.spawn.as_mut().unwrap().taken_over_at =
                                    Some("2026-12-04T00:00:00Z".into())
                            }
                            _ => {}
                        }
                    })
                    .unwrap();
                *capture.lock().unwrap() =
                    Some(other.read(|s| (s.registrations.clone(), s.tokens.clone())));
            }));
            let result = if archived {
                core.unregister_archived("gone").await
            } else {
                core.unregister("gone").await
            };
            let saved = StoreHandle::open(core.store.path(), &core.machine_prefix)
                .read(|s| (s.registrations.clone(), s.tokens.clone()));
            let calls = seen.lock().unwrap().clone();
            let stops = stopped.0.lock().unwrap().clone();
            let changed = changed.lock().unwrap().clone();
            let effect_ran = hook.lock().unwrap().is_none();
            core.stop().await;
            drop(server);
            assert!(
                effect_ran,
                "{archived}/{phase}: actual remote boundary reached"
            );
            let mut expected_calls = vec![(
                "DELETE".into(),
                "/v1/agents/first-alias".into(),
                CURRENT.into(),
            )];
            if matches!(phase, "unchanged" | "title") {
                expected_calls.push(("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into()));
            }
            assert_eq!(calls, expected_calls, "{archived}/{phase}: actual first effect never grants later stale cleanup authority");
            if matches!(phase, "unchanged" | "title") {
                result.unwrap();
                assert!(saved.0.is_empty() && saved.1.is_empty());
                assert_eq!(stops, vec![owner.target.clone()]);
            } else {
                assert_eq!(
                    result.unwrap_err().data.kind,
                    ErrorKind::Busy,
                    "{archived}/{phase}"
                );
                assert_eq!(
                    Some(saved),
                    changed,
                    "entire fresh replacement/takeover and token retained"
                );
                assert!(
                    stops.is_empty(),
                    "no stale stop after the first effect changes captured ownership"
                );
            }
        }
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

struct N47ConditionalCleanupCloud {
    signed_in: Arc<std::sync::atomic::AtomicBool>,
}
impl crate::relay::cloud_session::CloudAccess for N47ConditionalCleanupCloud {
    fn account(&self) -> Option<crate::relay::cloud_session::CloudAccount> {
        None
    }
    fn agent_owner(&self) -> Option<crate::relay::cloud_session::AgentOwner> {
        None
    }
    fn request(
        &self,
        _: &'static str,
        _: String,
        _: Option<serde_json::Value>,
    ) -> futures_util::future::BoxFuture<
        '_,
        Result<serde_json::Value, crate::relay::cloud_session::CloudError>,
    > {
        Box::pin(async { Err(crate::relay::cloud_session::CloudError::SignedOut) })
    }
    fn device_token(&self) -> futures_util::future::BoxFuture<'_, Option<Secret>> {
        Box::pin(async move {
            self.signed_in
                .load(std::sync::atomic::Ordering::SeqCst)
                .then(|| Secret::new("sh_at_conditional_cleanup_fixture"))
        })
    }
}

#[tokio::test]
async fn n47_conditional_alias_cleanup_retains_missing_local_device_and_rechecks_on_retry() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n47_conditional_alias_cleanup_retains_missing_local_device_and_rechecks_on_retry"
    )) {
        return;
    }
    use crate::relay::store::{AgentAlias, GateEnrolment, StoreHandle};
    use std::sync::atomic::{AtomicBool, Ordering};
    for phase in ["signed-in-later", "fresh-holder", "gate-refusal"] {
        let refused = phase == "gate-refusal";
        let (base, seen, server) = relaycast(move |method, path, bearer| {
            match (method, path, bearer) {
                ("DELETE", "/v1/agent", "rg_conditional_old_fixture") =>
                    (401, r#"{"ok":false,"error":{"code":"relaygate_unauthenticated","message":"expired"}}"#.into()),
                ("POST", "/v1/register", "sh_at_conditional_cleanup_fixture") if refused =>
                    (403, r#"{"ok":false,"error":{"code":"relaygate_denied","message":"not permitted"}}"#.into()),
                ("POST", "/v1/register", "sh_at_conditional_cleanup_fixture") =>
                    (200, serde_json::json!({"token":"rg_conditional_new_fixture", "agent_id":"conditional-alias-id", "gid":4201,
                        "user_id":"user_fixture", "expires_at":"2099-01-01T00:00:00Z"}).to_string()),
                ("DELETE", "/v1/agent", "rg_conditional_new_fixture") => (204, String::new()),
                _ => panic!("unexpected conditional cleanup request"),
            }
        });
        let (template, _home) = core(&base);
        let config = template.config.clone();
        drop(template);
        let signed_in = Arc::new(AtomicBool::new(false));
        let (core, _signals) = Core::with_plugins(
            config,
            crate::relay::daemon::Plugins {
                cloud: Arc::new(N47ConditionalCleanupCloud {
                    signed_in: signed_in.clone(),
                }),
                ..Default::default()
            },
        );
        let owner = registration(
            "absent-conditional-owner",
            "conditional-owner-target",
            &base,
        );
        let alias = AgentAlias {
            name: "conditional-alias".into(),
            agent_id: "conditional-alias-id".into(),
            token: Secret::new("rg_conditional_old_fixture"),
            registered_at: owner.registered_at.clone(),
            gate: Some(GateEnrolment {
                recovery: Some(Secret::new("conditional-recovery-fixture")),
                expires_at: "2099-01-01T00:00:00Z".into(),
                renew_at: "2098-01-01T00:00:00Z".into(),
            }),
        };
        let first = core
            .delete_gate_alias_for_absent_owner(&owner, &alias)
            .await;
        let retained = core.pending_gate_cleanup_for_test();
        let first_calls = seen.lock().unwrap().clone();
        signed_in.store(true, Ordering::SeqCst);
        if phase == "fresh-holder" {
            let mut holder = registration(&alias.name, "different-current-target", &base);
            holder.agent_id = "different-current-agent".into();
            StoreHandle::open(core.store.path(), &core.machine_prefix)
                .update_current(|s| s.add(holder, Secret::new("rg_current_holder_fixture")))
                .unwrap();
        }
        let before_retry =
            StoreHandle::open(core.store.path(), &core.machine_prefix).read(Clone::clone);
        core.retry_gate_alias_cleanup_for_test(&alias.name).await;
        core.retry_gate_alias_cleanup_for_test(&alias.name).await;
        let final_queue = core.pending_gate_cleanup_for_test();
        let calls = seen.lock().unwrap().clone();
        let after_retry =
            StoreHandle::open(core.store.path(), &core.machine_prefix).read(Clone::clone);
        let claimed = core.claiming.lock().unwrap().contains(&alias.name);
        core.stop().await;
        drop(server);
        assert_eq!(
            first.unwrap_err().data.kind,
            ErrorKind::NotSignedIn,
            "{phase}: local absence is not Gate refusal"
        );
        assert_eq!(
            first_calls,
            vec![(
                "DELETE".into(),
                "/v1/agent".into(),
                "rg_conditional_old_fixture".into()
            )]
        );
        assert_eq!(retained.len(), 1);
        assert_eq!(
            (
                &retained[0].0,
                &retained[0].1,
                &retained[0].2,
                &retained[0].3,
                retained[0].4
            ),
            (&base, &alias.name, &alias.agent_id, &alias.token, true)
        );
        assert!(
            final_queue.is_empty() && !claimed,
            "{phase}: exact responsibility settles after actual retry or fresh holder veto"
        );
        assert_eq!(
            after_retry, before_retry,
            "{phase}: cleanup does not mutate current registrations/tokens"
        );
        assert_eq!(after_retry.launch_gates.0, before_retry.launch_gates.0);
        assert_eq!(
            calls.len(),
            match phase {
                "fresh-holder" => 1,
                "gate-refusal" => 2,
                _ => 3,
            }
        );
        if phase == "signed-in-later" {
            assert_eq!(
                calls[2],
                (
                    "DELETE".into(),
                    "/v1/agent".into(),
                    "rg_conditional_new_fixture".into()
                )
            );
        }
    }
    removal_scope_child_complete();
}

#[test]
fn n47_store_fault_restore_handles_partial_setup_and_preserves_unexpected_files() {
    let home = tempfile::tempdir().unwrap();
    for partial in [false, true] {
        let path = home.path().join(if partial {
            "partial-store"
        } else {
            "directory-store"
        });
        let backup = path.with_extension("backup");
        std::fs::write(&path, b"original fixture bytes").unwrap();
        let restore = FaultStoreRestore {
            path: path.clone(),
            backup: backup.clone(),
        };
        std::fs::rename(&path, &backup).unwrap();
        if !partial {
            std::fs::create_dir(&path).unwrap();
        }
        let unwound = std::panic::catch_unwind(move || {
            let _restore = restore;
            panic!("controlled fixture setup failure");
        });
        assert!(unwound.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"original fixture bytes");
        assert!(!backup.exists());
    }
    let path = home.path().join("unexpected-current-file");
    let backup = path.with_extension("backup");
    std::fs::write(&backup, b"captured backup").unwrap();
    std::fs::write(&path, b"unexpected current bytes").unwrap();
    let restore = FaultStoreRestore {
        path: path.clone(),
        backup: backup.clone(),
    };
    assert_eq!(
        restore.restore().unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    drop(restore); // best-effort failure must not panic or remove this file
    assert_eq!(std::fs::read(path).unwrap(), b"unexpected current bytes");
    assert_eq!(std::fs::read(backup).unwrap(), b"captured backup");
}

#[tokio::test]
async fn n47_each_workspace_delete_rechecks_effective_legacy_key_without_rebinding_saved_keys() {
    if removal_scope_clean_roots(concat!(
        module_path!(),
        "::",
        "n47_each_workspace_delete_rechecks_effective_legacy_key_without_rebinding_saved_keys"
    )) {
        return;
    }
    use crate::relay::agents::removal::WorkspaceRemovalResource as Resource;
    use crate::relay::store::{StoreHandle, Webhook};
    for phase in [
        "legacy-key",
        "legacy-origin",
        "saved-key",
        "saved-origin",
        "unchanged",
    ] {
        type Hook = Box<dyn FnOnce() + Send>;
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let change = hook.clone();
        let (base, seen, server) = relaycast(move |method, path, key| {
            assert_eq!((method, key), ("DELETE", CURRENT));
            if path == "/v1/webhooks/wh_effective_fixture" {
                change
                    .lock()
                    .unwrap()
                    .take()
                    .expect("actual first webhook DELETE")();
            } else {
                assert!(matches!(
                    path,
                    "/v1/channels/effective-channel" | "/v1/agents/gone"
                ));
            }
            (204, String::new())
        });
        let (core, _home) = core(&base);
        core.workspace.lock().unwrap().as_mut().unwrap().key = Secret::new(CURRENT);
        let mut owner = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
        owner.workspace_key = phase.starts_with("saved-").then(|| Secret::new(CURRENT));
        owner.machine_prefix = Some(core.machine_prefix.clone());
        owner.archived_at = Some("2026-12-03T00:00:00Z".into());
        owner.webhook = Some(Webhook {
            id: "wh_effective_fixture".into(),
            url: "https://fixture.invalid/hook".into(),
            token: Secret::new("wh_effective_token"),
            channel_name: "effective-channel".into(),
            channel_id: "effective-channel-id".into(),
        });
        core.store
            .update_current(|s| s.add(owner.clone(), Secret::new("at_effective_owner")))
            .unwrap();
        let captured = core.clone();
        *hook.lock().unwrap() = Some(Box::new(move || {
            let mut current = captured.workspace.lock().unwrap();
            let current = current.as_mut().unwrap();
            match phase {
                "legacy-key" | "saved-key" => current.key = Secret::new("rk_other_current_fixture"),
                "legacy-origin" | "saved-origin" => {
                    current.base_url = "http://different.example.test".into()
                }
                _ => {}
            }
        }));
        let result = core.unregister_archived("gone").await;
        let progress = core.workspace_removal_progress_for_test();
        let final_store =
            StoreHandle::open(core.store.path(), &core.machine_prefix).read(Clone::clone);
        let calls = seen.lock().unwrap().clone();
        let consumed = hook.lock().unwrap().is_none();
        core.stop().await;
        drop(server);
        assert!(
            consumed,
            "{phase}: actual webhook callback changed fallback scope"
        );
        let first = (
            "DELETE".into(),
            "/v1/webhooks/wh_effective_fixture".into(),
            CURRENT.into(),
        );
        if phase.starts_with("legacy-") {
            assert!(
                matches!(result, Err(ref error) if error.data.kind == ErrorKind::Busy),
                "{phase}"
            );
            assert_eq!(
                calls,
                vec![first],
                "{phase}: no next channel/agent DELETE with stale fallback"
            );
            assert_eq!(final_store.registration_named("gone"), Some(&owner));
            assert_eq!(
                final_store.tokens.get("gone"),
                Some(&Secret::new("at_effective_owner"))
            );
            assert_eq!(
                progress,
                vec![(
                    owner.clone(),
                    vec![
                        Resource::Channel {
                            name: "effective-channel".into(),
                            id: "effective-channel-id".into()
                        },
                        Resource::Agent {
                            name: "gone".into(),
                            id: owner.agent_id.clone()
                        },
                    ]
                )]
            );
        } else {
            result.unwrap();
            assert_eq!(
                calls,
                vec![
                    first,
                    (
                        "DELETE".into(),
                        "/v1/channels/effective-channel".into(),
                        CURRENT.into()
                    ),
                    ("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into())
                ]
            );
            assert!(final_store.registration_named("gone").is_none());
            assert!(progress.is_empty());
        }
    }
    removal_scope_child_complete();
}
