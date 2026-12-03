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

/// One request as Relaycast saw it: method, path, and the bearer key.
type Seen = (String, String, String);

/// Owns this case's worker/listener; intentionally not Clone.
struct OwnedServerGuard {
    stop: Arc<std::sync::atomic::AtomicBool>,
    received: Arc<std::sync::atomic::AtomicUsize>,
    finished: Arc<std::sync::atomic::AtomicBool>,
    exchanges: Arc<Mutex<Vec<Result<(), std::io::ErrorKind>>>>,
    worker: Option<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl Drop for OwnedServerGuard {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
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
    deadline: std::time::Instant,
}
impl FixtureStream {
    fn check(&self) -> std::io::Result<()> {
        if self.stop.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        if std::time::Instant::now() >= self.deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }
    fn pause(&self) {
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
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => self.pause(),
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
    log: &Mutex<Vec<Seen>>,
    answer: &impl Fn(&str, &str, &str) -> (u16, String),
) -> std::io::Result<()> {
    stream.set_nonblocking(true)?;
    let mut reader = BufReader::new(FixtureStream {
        stream,
        stop,
        received,
        deadline: std::time::Instant::now() + Duration::from_secs(2),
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
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or_else(invalid)?.to_string();
    let path = parts.next().ok_or_else(invalid)?.to_string();
    let (mut key, mut length) = (String::new(), None);
    loop {
        read_header(&mut reader, &mut line)?;
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        let (field, _) = header.split_once(':').ok_or_else(invalid)?;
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
                let n = value
                    .trim_matches([' ', '\t'])
                    .parse::<usize>()
                    .map_err(|_| invalid())?;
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
    let (status, body) = answer(&method, &path, &key);
    log.lock().unwrap().push((method, path, key));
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
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_stop = stop.clone();
    let worker_received = received.clone();
    let worker_finished = finished.clone();
    let exchanges = Arc::new(Mutex::new(Vec::new()));
    let worker_exchanges = exchanges.clone();
    let worker = std::thread::spawn(move || {
        let result = (|| -> std::io::Result<()> {
            while !worker_stop.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // Malformed, unfinished and closed requests are local
                        // failures; their socket is always dropped on return.
                        let exchange = fixture_exchange(
                            stream,
                            worker_stop.clone(),
                            worker_received.clone(),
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
            stop,
            received,
            finished,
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
        "duplicate-tight-length",
        "whitespace-before-colon",
        "deadline-expired",
    ] {
        let (base, seen, server) = relaycast(|method, path, key| {
            assert_eq!(key, "MiXeD_fixture");
            assert!(matches!(
                (method, path),
                ("GET", "/guard-positive") | ("POST", "/guard-body")
            ));
            (200, r#"{"ok":true,"data":[]}"#.into())
        });
        let address = base.strip_prefix("http://").unwrap().parse().unwrap();
        // Same server first proves actual response framing and request capture.
        positive(address, POSITIVE);
        positive(address, b"POST /guard-body HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer MiXeD_fixture\r\nContent-Length:9\r\n\r\n123456789");
        positive(address, b"POST /guard-body HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer MiXeD_fixture\r\ncOnTeNt-LeNgTh:\t9 \t\r\n\r\n123456789");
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
                "partial-body-tight" => b"POST /partial HTTP/1.1\r\nContent-Length:9\r\n\r\nx",
                "invalid-length" => b"POST /partial HTTP/1.1\r\nContent-Length: 65537\r\n\r\n",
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
            while server.received.load(Ordering::SeqCst) < before + bytes.len() {
                assert!(
                    Instant::now() < deadline,
                    "phase={phase}: worker never read partial request"
                );
                std::thread::park_timeout(Duration::from_millis(1));
            }
            // A real byte-read witness, not merely a connected client, proves
            // the worker reached the unfinished exchange before guard drop.
            assert!(!finished.load(Ordering::SeqCst), "phase={phase}");
            if matches!(
                phase,
                "invalid-length" | "duplicate-tight-length" | "whitespace-before-colon"
            ) {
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
                positive(address, POSITIVE); // one bad connection must not kill the server
            }
            if phase == "deadline-expired" {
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
            if matches!(
                phase,
                "invalid-length" | "duplicate-tight-length" | "whitespace-before-colon"
            ) {
                4
            } else {
                3
            },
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
    assert!(seen.lock().unwrap().iter().all(|(_, _, key)| key == OLD));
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
            assert!(deletes.len() >= 2);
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
            assert!(deletes.iter().skip(1).all(|p| p == "/v1/agents/alias-old"),
                "SDK retries may repeat only the unavailable alias, never canonical or other cleanup");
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
                [
                    "/v1/agents/alias-now",
                    "/v1/agents/alias-old",
                    "/v1/agents/gone"
                ]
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
                    match phase {
                        "added" => {
                            assert!(r.alias.is_none());
                            let aliases = r.retired_aliases.as_ref().unwrap();
                            assert_eq!(aliases.len(), 1);
                            assert_eq!(
                                (&*aliases[0].alias.name, &*aliases[0].alias.agent_id),
                                ("alias-extra", "id-extra")
                            );
                        }
                        "remapped" => {
                            let current = r.alias.as_ref().expect("new same-name ID preserved");
                            assert_eq!(
                                (&*current.name, &*current.agent_id),
                                ("alias-now", "new-owner-id")
                            );
                            assert!(
                                r.retired_aliases.is_none(),
                                "only own old retired pair forgotten"
                            );
                        }
                        "active-to-retired" => {
                            assert!(r.alias.is_none());
                            let surviving = r.retired_aliases.as_ref().unwrap();
                            assert_eq!(surviving.len(), 1);
                            assert_eq!(
                                (&*surviving[0].alias.name, &*surviving[0].alias.agent_id),
                                ("alias-now", "id-now"),
                                "moved role must survive own pair forgetting"
                            );
                        }
                        "retired-to-active" => {
                            let active = r.alias.as_ref().unwrap();
                            assert_eq!((&*active.name, &*active.agent_id), ("alias-old", "id-old"));
                            assert!(r.retired_aliases.as_deref().unwrap_or_default().is_empty());
                        }
                        "replacement" => {
                            assert_eq!(r.target.id, "replacement-target");
                            assert_eq!(r.alias.as_ref().unwrap().agent_id, "id-now");
                            assert_eq!(
                                r.retired_aliases.as_ref().unwrap()[0].alias.agent_id,
                                "id-old"
                            );
                        }
                        "swapped-pairs" => {
                            let current = r.alias.as_ref().unwrap();
                            let retired = &r.retired_aliases.as_ref().unwrap()[0].alias;
                            assert_eq!(
                                (&*current.name, &*current.agent_id),
                                ("alias-now", "id-old")
                            );
                            assert_eq!(
                                (&*retired.name, &*retired.agent_id),
                                ("alias-old", "id-now")
                            );
                        }
                        _ => unreachable!(),
                    }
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
            1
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
        result.unwrap();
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
