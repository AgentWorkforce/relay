//! A spawned agent is credited to the person its node is claimed for
//! (`spawn::credit`): its Relaycast record gains the owner metadata a
//! session registration carries, so the roster reports it as theirs.

use super::*;
use crate::relay::cloud_session::{AgentOwner, CloudAccess, CloudAccount, CloudError};
use crate::relay::spawn::credit::Credit;
use futures_util::future::BoxFuture;

const USER: &str = "user_khaliq";
const WORKSPACE: &str = "ws_1";

/// Signed in as `USER` in `WORKSPACE`, the install attached for them.
struct SignedIn;

impl CloudAccess for SignedIn {
    fn account(&self) -> Option<CloudAccount> {
        Some(CloudAccount {
            site_url: "https://agentrelay.example".into(),
            workspace_id: WORKSPACE.into(),
            user_id: Some(USER.into()),
        })
    }

    fn agent_owner(&self) -> Option<AgentOwner> {
        Some(AgentOwner {
            user_id: USER.into(),
            workspace_id: Some(WORKSPACE.into()),
        })
    }

    fn request(
        &self,
        _: &'static str,
        _: String,
        _: Option<Value>,
    ) -> BoxFuture<'_, Result<Value, CloudError>> {
        Box::pin(async { Err(CloudError::Unreachable) })
    }
}

/// Relaycast's REST API holding agent records by name: `GET
/// /v1/agents/{name}` answers the record, `PATCH /v1/agents/{name}` merges
/// its metadata (and status) into it, as Relaycast does. Every PATCH body
/// is kept in `patches`.
struct Rest {
    base_url: String,
    records: Arc<Mutex<HashMap<String, Value>>>,
    patches: Arc<Mutex<Vec<Value>>>,
}

fn rest() -> Rest {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let records: Arc<Mutex<HashMap<String, Value>>> = Arc::default();
    let patches: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (held, patched) = (records.clone(), patches.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            let header_end = loop {
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(end + 4);
                }
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break None,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let head = String::from_utf8_lossy(&request[..header_end]).to_string();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while request.len() < header_end + length {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            let line = head.lines().next().unwrap_or_default().to_string();
            let mut parts = line.split_whitespace();
            let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let name = path
                .strip_prefix("/v1/agents/")
                .filter(|name| !name.contains('/') && !name.contains('?'))
                .map(str::to_string);
            let mut records = held.lock().unwrap();
            let found = match (method, name) {
                ("GET", Some(name)) => records.get(&name).cloned(),
                ("PATCH", Some(name)) => {
                    let body: Value =
                        serde_json::from_slice(&request[header_end..]).unwrap_or(Value::Null);
                    patched.lock().unwrap().push(body.clone());
                    records.get_mut(&name).map(|record| {
                        if let Some(metadata) = body["metadata"].as_object() {
                            for (key, value) in metadata {
                                record["metadata"][key] = value.clone();
                            }
                        }
                        if let Some(status) = body["status"].as_str() {
                            record["status"] = json!(status);
                        }
                        record.clone()
                    })
                }
                _ => None,
            };
            drop(records);
            let (status, body) = match found {
                Some(record) => ("200 OK", json!({"ok": true, "data": record})),
                None => (
                    "404 Not Found",
                    json!({"ok": false, "error": {"code": "not_found", "message": "not here"}}),
                ),
            };
            let body = body.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    Rest {
        base_url,
        records,
        patches,
    }
}

impl Rest {
    /// Holds Relaycast's record of `name` as the node's `agent.register`
    /// leaves it: `metadata.fleet` only, unless `metadata` says more.
    fn hold(&self, name: &str, metadata: Value) {
        let mut record = json!({"id": format!("agent_{name}"), "name": name, "type": "agent",
            "status": "active", "persona": null, "address": format!("{name}@test-desk-desktop"),
            "last_seen": chrono::Utc::now().to_rfc3339(),
            "metadata": {"fleet": {"node_id": "node_desktop_1", "invocation_id": format!("inv_{name}")}}});
        if let Some(extra) = metadata.as_object() {
            for (key, value) in extra {
                record["metadata"][key] = value.clone();
            }
        }
        self.records.lock().unwrap().insert(name.into(), record);
    }

    fn record(&self, name: &str) -> Value {
        self.records.lock().unwrap()[name].clone()
    }
}

/// Cloud's last answer to the claim recorded the node as `owner`'s.
fn claimed(core: &Core, user: &str, owner: &str) {
    std::fs::create_dir_all(&core.config.app_data_dir).unwrap();
    std::fs::write(
        core.config
            .app_data_dir
            .join(super::super::claim::CLAIM_FILE),
        json!({"nodeID": "node_desktop_1", "token": "00", "siteURL": "https://agentrelay.example",
            "workspaceID": WORKSPACE, "userID": user, "owner": owner, "atMs": 0})
        .to_string(),
    )
    .unwrap();
}

/// The roster's view of `record`, as `roster.list` decodes it for `core`.
fn roster_row(core: &Core, record: &Value) -> crate::relay::people::RosterAgent {
    let rows = crate::relay::people::decode_roster(
        std::slice::from_ref(record),
        &HashMap::new(),
        core.owner_hash().as_deref(),
        chrono::Utc::now().timestamp_millis(),
    );
    rows.into_iter().next().expect("the roster lists it")
}

async fn eventually(mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "never happened");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_spawned_agent_is_credited_to_the_node_owner_and_listed_as_theirs() {
    let home = tempfile::tempdir().unwrap();
    let rest = rest();
    rest.hold("w1", json!({}));
    let core = core_signed_in(
        home.path(),
        Arc::new(FakeSpawner::default()),
        Arc::new(SignedIn),
        &rest.base_url,
    );
    claimed(&core, USER, "me");
    // Before: Relaycast's record names nobody, so the roster says not yours.
    let before = roster_row(&core, &rest.record("w1"));
    assert!(!before.is_self);
    assert_eq!(before.owner_hash, None);

    let result = spawn(&core, "w1").await;
    assert!(result.get("error").is_none(), "{result}");
    eventually(|| core.store.read(|s| s.agent_owners.contains_key("agent_w1"))).await;

    let record = rest.record("w1");
    let hash = crate::relay::people::identity_hash(USER);
    assert_eq!(record["metadata"]["owner_hash"], json!(hash));
    assert_eq!(record["metadata"]["cloud_user_id"], USER);
    assert_eq!(record["metadata"]["cloud_workspace_id"], WORKSPACE);
    // Merged: Relaycast's own stamp stays.
    assert_eq!(record["metadata"]["fleet"]["invocation_id"], "inv_w1");
    let patches = rest.patches.lock().unwrap().clone();
    assert_eq!(patches.len(), 1, "{patches:?}");
    assert!(patches[0]["status"].is_string(), "a PATCH keeps the status");

    let row = roster_row(&core, &record);
    assert!(row.is_self);
    assert_eq!(row.owner_hash.as_deref(), Some(hash.as_str()));
    assert_eq!(
        core.store.read(|s| s.agent_owners.get("agent_w1").cloned()),
        Some(AgentOwner {
            user_id: USER.into(),
            workspace_id: Some(WORKSPACE.into()),
        })
    );

    // Credited once: later passes ask nothing.
    assert_eq!(
        core.credit_spawned("w1", "agent_w1").await,
        Credit::Credited
    );
    assert_eq!(rest.patches.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_agent_another_person_owns_is_never_transferred() {
    let home = tempfile::tempdir().unwrap();
    let rest = rest();
    let theirs = crate::relay::people::identity_hash("user_grace");
    rest.hold(
        "w1",
        json!({"owner_hash": theirs, "cloud_user_id": "user_grace"}),
    );
    let core = core_signed_in(
        home.path(),
        Arc::new(FakeSpawner::default()),
        Arc::new(SignedIn),
        &rest.base_url,
    );
    claimed(&core, USER, "me");
    let result = spawn(&core, "w1").await;
    assert!(result.get("error").is_none(), "{result}");
    eventually(|| {
        let ledger = core.ledger();
        let state = ledger.lock();
        state.uncredited.contains("agent_w1")
    })
    .await;
    assert!(rest.patches.lock().unwrap().is_empty());
    let record = rest.record("w1");
    assert_eq!(record["metadata"]["owner_hash"], json!(theirs));
    assert!(!roster_row(&core, &record).is_self);
    assert!(core.store.read(|s| s.agent_owners.is_empty()));
}

#[tokio::test]
async fn nothing_is_credited_until_the_node_is_claimed_for_the_person_signed_in() {
    let home = tempfile::tempdir().unwrap();
    let rest = rest();
    rest.hold("w1", json!({}));
    let core = core_signed_in(
        home.path(),
        Arc::new(FakeSpawner::default()),
        Arc::new(SignedIn),
        &rest.base_url,
    );
    observed(&core);
    // Not claimed yet: an agent spawned now is left for later.
    let result = spawn(&core, "w1").await;
    assert!(result.get("error").is_none(), "{result}");
    assert_eq!(core.credit_spawned("w1", "agent_w1").await, Credit::Later);
    // Claimed for another account, or for someone other than who is
    // signed in now: still nothing.
    claimed(&core, USER, "other");
    assert_eq!(core.credit_spawned("w1", "agent_w1").await, Credit::Later);
    claimed(&core, "user_someone_else", "me");
    assert_eq!(core.credit_spawned("w1", "agent_w1").await, Credit::Later);
    assert!(rest.patches.lock().unwrap().is_empty());
    assert!(rest.record("w1")["metadata"]["owner_hash"].is_null());

    // Once the claim is the signed-in person's, the next lifecycle pass
    // credits the agent spawned before it.
    claimed(&core, USER, "me");
    core.observe_spawned().await;
    eventually(|| core.store.read(|s| s.agent_owners.contains_key("agent_w1"))).await;
    assert!(roster_row(&core, &rest.record("w1")).is_self);
}

// A separate owned loopback broker; never changes the existing Rest fixture.
struct CreditBroker {
    url: String,
    seen: Arc<Mutex<Vec<(String, String, String)>>>,
    bodies: Arc<Mutex<Vec<(String, String, Value)>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Drop for CreditBroker {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let result = worker.join();
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }
}
fn credit_broker(
    answer: impl Fn(&str, &str, &str) -> (u16, Value) + Send + 'static,
) -> CreditBroker {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopping = stop.clone();
    let seen: Arc<Mutex<Vec<(String, String, String)>>> = Arc::default();
    let log = seen.clone();
    let bodies: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::default();
    let body_log = bodies.clone();
    let worker = std::thread::spawn(move || {
        while !stopping.load(std::sync::atomic::Ordering::SeqCst) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::park_timeout(Duration::from_millis(5));
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => panic!("owned broker accept: {error}"),
            };
            // macOS accepts inherit the listener's nonblocking flag. A timed
            // blocking read must wait for headers rather than discard WouldBlock.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            let mut bytes = Vec::new();
            let mut buffer = [0; 1024];
            while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                if bytes.len() >= 16 * 1024
                    || std::time::Instant::now() >= deadline
                    || stopping.load(std::sync::atomic::Ordering::SeqCst)
                {
                    break;
                }
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => bytes.extend_from_slice(&buffer[..n]),
                }
            }
            let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            // The header bound ends at its terminator. A coalesced body
            // belongs to the separate framing/length checks below.
            if end + 4 > 16 * 1024 || std::time::Instant::now() >= deadline {
                continue;
            }
            let Ok(head) = std::str::from_utf8(&bytes[..end]) else {
                continue;
            };
            let mut words = head.lines().next().unwrap_or_default().split_whitespace();
            let method = words.next().unwrap_or_default();
            let path = words.next().unwrap_or_default();
            let bearer = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("authorization")
                        .then(|| value.trim().to_string())
                })
                .unwrap_or_default();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            assert!(length <= 64 * 1024, "owned credit request body bound");
            let mut request_body = bytes[end + 4..].to_vec();
            assert!(
                request_body.len() <= length,
                "owned fixture accepts one framed request"
            );
            while request_body.len() < length
                && std::time::Instant::now() < deadline
                && !stopping.load(std::sync::atomic::Ordering::SeqCst)
            {
                let remaining = (length - request_body.len()).min(buffer.len());
                match stream.read(&mut buffer[..remaining]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request_body.extend_from_slice(&buffer[..n]),
                }
            }
            if request_body.len() != length {
                continue;
            }
            let parsed = if length == 0 {
                Value::Null
            } else {
                serde_json::from_slice(&request_body).expect("actual credit PATCH is JSON")
            };
            body_log
                .lock()
                .unwrap()
                .push((method.into(), bearer.clone(), parsed));
            log.lock()
                .unwrap()
                .push((method.into(), path.into(), bearer.clone()));
            let (status, body) = answer(method, path, &bearer);
            let body = body.to_string();
            let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    CreditBroker {
        url,
        seen,
        bodies,
        stop,
        worker: Some(worker),
    }
}

#[tokio::test]
async fn credit_rereads_only_the_control_origin_returned_by_the_same_agent_key_proof() {
    if credit_clean_roots(concat!(
        module_path!(),
        "::",
        "credit_rereads_only_the_control_origin_returned_by_the_same_agent_key_proof"
    )) {
        return;
    }
    for phase in ["owned", "foreign", "unowned"] {
        let foreign = phase == "foreign";
        let already_owned = phase != "unowned";
        let old = credit_broker(|_, _, _| {
            (
                401,
                json!({"ok":false,"error":{"code":"token_invalid","message":"expired fixture"}}),
            )
        });
        let owner_hash = crate::relay::people::identity_hash(USER);
        let current = credit_broker(move |method, path, bearer| {
            assert_eq!(method, "GET");
            assert_eq!(path, "/relay-node/v1/agents/w1");
            assert_eq!(bearer, "Bearer sh_wk_current_fixture");
            (
                200,
                json!({"ok":true,"data":{"id":if foreign {"foreign-agent"} else {"agent_w1"},"name":"w1","type":"agent","status":"offline",
                "metadata":if already_owned {json!({"owner_hash":owner_hash})} else {json!({})}}}),
            )
        });
        let home = tempfile::tempdir().unwrap();
        let cast_server = credit_broker(|_, _, _| {
            (
                500,
                json!({"ok":false,"error":{"code":"unexpected_direct_route","message":"node credential must not arrive here"}}),
            )
        });
        let cast = cast_server.url.as_str();
        let core = core_signed_in(
            home.path(),
            Arc::new(FakeSpawner::default()),
            Arc::new(SignedIn),
            cast,
        );
        claimed(&core, USER, "me");
        core.store.update_current(|s| {
            // This tests credit for an already saved spawn, not node enrollment.
            // Stop the helper's queued node reconciliation before its first await.
            s.accept_spawns = Some(false);
            let registration = serde_json::from_value(json!({
                "name":"w1","agentID":"agent_w1","baseURL":cast,"controlURL":old.url,
                "workspaceKey":"sh_wk_old_fixture","target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
                "registeredAt":"2026-12-03T00:00:00Z","spawn":{"nodeID":"node_desktop_1","nodeName":"desk","invocationID":"inv_w1","harness":"codex"}
            })).unwrap();
            s.add(registration, crate::relay::workspace::Secret::new("at_fixture"));
        }).unwrap();
        *core.workspace.lock().unwrap() = Some(crate::relay::workspace::Workspace {
            key: crate::relay::workspace::Secret::new("sh_wk_current_fixture"),
            base_url: cast.into(),
            workspace_id: Some(WORKSPACE.into()),
            source: crate::relay::workspace::WorkspaceSource::Cloud,
            control_url: Some(current.url.clone()),
            gate_url: None,
        });
        assert!(
            core.wanted_spawn_node().is_err(),
            "credit-only fixture must not start a node enrollment producer"
        );
        assert!(
            core.node_owner("node_desktop_1").is_some(),
            "credit fixture: exact node claim is available before lookup"
        );
        let workspace = core
            .workspace()
            .expect("credit fixture: current workspace is present");
        assert!(
            workspace.base_url == cast
                && workspace.key.expose() == "sh_wk_current_fixture"
                && workspace.control_url.as_deref() == Some(current.url.as_str()),
            "credit fixture: exact current origin/key/broker scope is installed"
        );
        assert!(crate::relay::sdk_gaps::workspace_http(&workspace).is_ok(),
            "credit fixture: current broker transport can be constructed under existing trust fences");
        let saved = core
            .store
            .read(|s| s.registration_named("w1").cloned())
            .unwrap();
        assert!(
            saved.base_url == cast
                && saved.control_url.as_deref() == Some(old.url.as_str())
                && saved
                    .workspace_key
                    .as_ref()
                    .is_some_and(|key| key.expose() == "sh_wk_old_fixture"),
            "credit fixture: exact saved origin/key/broker scope is installed"
        );
        let log_before: std::collections::HashSet<_> = crate::relay::request_log::snapshot()
            .entries
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            core.credit_spawned("w1", "agent_w1"),
        )
        .await
        .unwrap();
        let old_calls = old.seen.lock().unwrap().clone();
        let new_calls = current.seen.lock().unwrap().clone();
        assert_eq!(result, if foreign {Credit::Left} else if already_owned {Credit::Credited} else {Credit::Later},
            "credit fixture phase: foreign={foreign}, old_requests={}, current_requests={}, node_owner_available={}, current_scope_unchanged={}",
            old_calls.len(), new_calls.len(), core.node_owner("node_desktop_1").is_some(),
            core.workspace().is_some_and(|w| w.base_url == workspace.base_url && w.key == workspace.key && w.control_url == workspace.control_url));
        assert!(
            core.workspace()
                .is_some_and(|current| current.base_url == workspace.base_url
                    && current.key == workspace.key
                    && current.control_url == workspace.control_url),
            "{phase}: credit does not select another workspace"
        );
        assert_eq!(
            core.store.read(|s| s.agent_owners.contains_key("agent_w1")),
            !foreign && already_owned
        );
        assert!(!old_calls.is_empty(), "actual saved broker was refused");
        assert!(
            old_calls
                .iter()
                .all(|(method, path, bearer)| method == "GET"
                    && path == "/relay-node/v1/agents/w1"
                    && bearer == "Bearer sh_wk_old_fixture"),
            "never leak the proved replacement bearer to the stale Control route"
        );
        assert_eq!(
            new_calls.len(),
            if foreign { 1 } else { 2 },
            "proof plus fresh credit reread only after exact same-agent proof"
        );
        assert!(
            new_calls.iter().all(|(method, _, _)| method == "GET"),
            "node read reconciliation or unavailable metadata write sends no PATCH"
        );
        assert!(
            cast_server.seen.lock().unwrap().is_empty(),
            "no node bearer reaches Relaycast directly"
        );
        assert!(crate::relay::request_log::snapshot().entries.into_iter().all(|entry| {
            let origin = url::Url::parse(&entry.endpoint).ok().map(|url| url.origin().ascii_serialization());
            log_before.contains(&entry.id) || entry.method != "SDK: update_agent_metadata"
                || origin.as_deref().is_none_or(|origin|
                    ![cast, old.url.as_str(), current.url.as_str()].contains(&origin))
        }), "this fixture's unsupported node write is refused before metadata publication; unrelated test origins do not count");
        crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| {
            let kept = s.registration_named("w1").unwrap();
            assert_eq!(
                kept.workspace_key.as_ref().unwrap().expose(),
                if foreign {
                    "sh_wk_old_fixture"
                } else {
                    "sh_wk_current_fixture"
                }
            );
            assert_eq!(
                kept.control_url.as_deref(),
                Some(if foreign {
                    old.url.as_str()
                } else {
                    current.url.as_str()
                })
            );
        });
        core.stop().await;
        drop(core);
        drop(current);
        drop(old);
    }
}

// This unit fixture uses the SDK's real trust guard. Only the exact child has
// inherited file-selected roots removed; the parent and production stay intact.
fn credit_clean_roots(full_name: &str) -> bool {
    if !["SSL_CERT_FILE", "SSL_CERT_DIR"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|v| !v.is_empty()))
    {
        return false;
    }
    let selector = full_name
        .strip_prefix("agent_relay_node::")
        .expect("unit module includes the crate prefix");
    let output = tempfile::tempfile().unwrap();
    struct Owned(std::process::Child);
    impl Drop for Owned {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }
    let mut child = Owned(
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", selector, "--nocapture", "--test-threads=1"])
            .env_remove("SSL_CERT_FILE")
            .env_remove("SSL_CERT_DIR")
            .stdout(std::process::Stdio::from(output.try_clone().unwrap()))
            .stderr(std::process::Stdio::from(output.try_clone().unwrap()))
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        let observed = child.0.try_wait().unwrap();
        // Check a fresh clock after the OS poll, before accepting an exit:
        // parent descheduling must not qualify a late-completed child.
        assert!(
            std::time::Instant::now() < deadline,
            "credit child exceeded bound"
        );
        if let Some(status) = observed {
            break status;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    use std::io::{Read as _, Seek as _};
    let mut output = output;
    output.rewind().unwrap();
    let mut text = String::new();
    output.read_to_string(&mut text).unwrap();
    assert!(
        status.success(),
        "exact credit fixture child failed: status={status}; output={text}"
    );
    assert!(
        text.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
        "exact credit child must really execute: output={text}"
    );
    true
}

#[tokio::test]
async fn first_time_credit_never_promotes_a_retry_node_credential_to_patch_authority() {
    if credit_clean_roots(concat!(
        module_path!(),
        "::",
        "first_time_credit_never_promotes_a_retry_node_credential_to_patch_authority"
    )) {
        return;
    }
    for node_retry in [true, false] {
        let new_key = if node_retry {
            "sh_wk_retry_fixture"
        } else {
            "rk_live_retry_fixture"
        };
        let broker = credit_broker(move |method, path, bearer| {
            assert_eq!(
                (method, path, bearer),
                (
                    "GET",
                    "/relay-node/v1/agents/w1",
                    "Bearer sh_wk_retry_fixture"
                )
            );
            (
                200,
                json!({"ok":true,"data":{"id":"agent_w1","name":"w1","type":"agent","status":"offline","metadata":{}}}),
            )
        });
        let cast = credit_broker(move |method, path, bearer| {
            assert_eq!(path, "/v1/agents/w1");
            assert!(
                bearer == "Bearer rk_live_initial_fixture"
                    || (!node_retry && bearer == "Bearer rk_live_retry_fixture"),
                "no retry node credential reaches Relaycast"
            );
            if method == "PATCH" && bearer == "Bearer rk_live_initial_fixture" {
                (
                    401,
                    json!({"ok":false,"error":{"code":"unauthorized","message":"expired initial fixture"}}),
                )
            } else {
                assert!(method == "GET" || (!node_retry && method == "PATCH"));
                (
                    200,
                    json!({"ok":true,"data":{"id":"agent_w1","name":"w1","type":"agent","status":"offline","metadata":{}}}),
                )
            }
        });
        let home = tempfile::tempdir().unwrap();
        let core = core_signed_in(
            home.path(),
            Arc::new(FakeSpawner::default()),
            Arc::new(SignedIn),
            &cast.url,
        );
        claimed(&core, USER, "me");
        core.store.update_current(|s| {
            s.accept_spawns=Some(false);
            let owner=serde_json::from_value(json!({"name":"w1","agentID":"agent_w1","baseURL":cast.url,
                "workspaceKey":"rk_live_initial_fixture","target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
                "registeredAt":"2026-12-03T00:00:00Z","spawn":{"nodeID":"node_desktop_1","nodeName":"desk","invocationID":"inv_w1","harness":"codex"}})).unwrap();
            s.add(owner,crate::relay::workspace::Secret::new("at_fixture"));
        }).unwrap();
        *core.workspace.lock().unwrap() = Some(crate::relay::workspace::Workspace {
            key: crate::relay::workspace::Secret::new(new_key),
            base_url: cast.url.clone(),
            workspace_id: Some(WORKSPACE.into()),
            source: crate::relay::workspace::WorkspaceSource::Cloud,
            control_url: node_retry.then(|| broker.url.clone()),
            gate_url: None,
        });
        assert!(core.wanted_spawn_node().is_err());
        assert!(core.node_owner("node_desktop_1").is_some());
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            core.credit_spawned("w1", "agent_w1"),
        )
        .await
        .unwrap();
        assert_eq!(
            result,
            if node_retry {
                Credit::Later
            } else {
                Credit::Credited
            }
        );
        let calls = cast.seen.lock().unwrap().clone();
        let expected_metadata =
            Value::Object(core.node_owner("node_desktop_1").unwrap().metadata());
        let patches: Vec<_> = cast
            .bodies
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m == "PATCH")
            .cloned()
            .collect();
        assert_eq!(patches.len(), if node_retry { 1 } else { 2 });
        for (_, _, body) in &patches {
            assert_eq!(
                body["metadata"], expected_metadata,
                "real PATCH publishes owner metadata"
            );
        }
        if !node_retry {
            assert_eq!(patches[1].1, "Bearer rk_live_retry_fixture");
        }
        assert_eq!(
            calls.iter().filter(|(m, _, _)| m == "PATCH").count(),
            if node_retry { 1 } else { 2 },
            "first refused PATCH is real; only ordinary workspace credential may retry"
        );
        assert_eq!(
            calls.first().unwrap(),
            &(
                "GET".into(),
                "/v1/agents/w1".into(),
                "Bearer rk_live_initial_fixture".into()
            )
        );
        assert_eq!(
            calls[1],
            (
                "PATCH".into(),
                "/v1/agents/w1".into(),
                "Bearer rk_live_initial_fixture".into()
            )
        );
        if node_retry {
            assert_eq!(
                calls.len(),
                2,
                "node-scoped proof cannot add a direct GET or PATCH"
            );
        } else {
            assert_eq!(
                calls,
                vec![
                    (
                        "GET".into(),
                        "/v1/agents/w1".into(),
                        "Bearer rk_live_initial_fixture".into()
                    ),
                    (
                        "PATCH".into(),
                        "/v1/agents/w1".into(),
                        "Bearer rk_live_initial_fixture".into()
                    ),
                    (
                        "GET".into(),
                        "/v1/agents/w1".into(),
                        "Bearer rk_live_retry_fixture".into()
                    ),
                    (
                        "PATCH".into(),
                        "/v1/agents/w1".into(),
                        "Bearer rk_live_retry_fixture".into()
                    ),
                ],
                "the replacement-key same-agent proof precedes the only metadata retry"
            );
        }
        assert_eq!(
            broker.seen.lock().unwrap().len(),
            if node_retry { 1 } else { 0 },
            "same-agent proof actually reaches the selected route"
        );
        assert!(
            broker
                .seen
                .lock()
                .unwrap()
                .iter()
                .all(|(m, _, _)| m == "GET"),
            "no invented broker PATCH"
        );
        assert_eq!(
            core.store.read(|s| s.agent_owners.contains_key("agent_w1")),
            !node_retry,
            "unsupported retry stays Later with no owner bind"
        );
        crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix).read(|s| {
            let row = s.registration_named("w1").unwrap();
            assert_eq!(
                row.workspace_key.as_ref().unwrap().expose(),
                new_key,
                "actual same-agent proof may retain typed credential progress"
            );
            assert_eq!(
                row.control_url.as_deref(),
                node_retry.then_some(broker.url.as_str())
            );
        });
        core.stop().await;
    }
}

#[tokio::test]
async fn credit_tracks_proved_key_progress_across_lookup_then_patch_rotations() {
    if credit_clean_roots(concat!(
        module_path!(),
        "::",
        "credit_tracks_proved_key_progress_across_lookup_then_patch_rotations"
    )) {
        return;
    }
    type Effect = Box<dyn FnOnce() + Send>;
    let hook: Arc<Mutex<Option<Effect>>> = Arc::default();
    let effect = hook.clone();
    let cast = credit_broker(move |method, path, bearer| {
        assert_eq!(path, "/v1/agents/w1");
        if (method, bearer) == ("GET", "Bearer rk_live_k0_fixture") {
            return (
                401,
                json!({"ok":false,"error":{"code":"unauthorized","message":"old lookup key"}}),
            );
        }
        if (method, bearer) == ("PATCH", "Bearer rk_live_k1_fixture") {
            effect
                .lock()
                .unwrap()
                .take()
                .expect("actual K1 PATCH must advance available workspace key")();
            return (
                401,
                json!({"ok":false,"error":{"code":"unauthorized","message":"old patch key"}}),
            );
        }
        assert!(matches!(
            (method, bearer),
            ("GET", "Bearer rk_live_k1_fixture")
                | ("GET", "Bearer rk_live_k2_fixture")
                | ("PATCH", "Bearer rk_live_k2_fixture")
        ));
        (
            200,
            json!({"ok":true,"data":{"id":"agent_w1","name":"w1","type":"agent","status":"offline","metadata":{}}}),
        )
    });
    let home = tempfile::tempdir().unwrap();
    let core = core_signed_in(
        home.path(),
        Arc::new(FakeSpawner::default()),
        Arc::new(SignedIn),
        &cast.url,
    );
    claimed(&core, USER, "me");
    core.store.update_current(|s| {
        s.accept_spawns=Some(false);
        let owner=serde_json::from_value(json!({"name":"w1","agentID":"agent_w1","baseURL":cast.url,
            "workspaceKey":"rk_live_k0_fixture","target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
            "registeredAt":"2026-12-03T00:00:00Z","spawn":{"nodeID":"node_desktop_1","nodeName":"desk","invocationID":"inv_w1","harness":"codex"}})).unwrap();
        s.add(owner,crate::relay::workspace::Secret::new("at_fixture"));
    }).unwrap();
    let workspace = crate::relay::workspace::Workspace {
        key: crate::relay::workspace::Secret::new("rk_live_k1_fixture"),
        base_url: cast.url.clone(),
        workspace_id: Some(WORKSPACE.into()),
        source: crate::relay::workspace::WorkspaceSource::Cloud,
        control_url: None,
        gate_url: None,
    };
    *core.workspace.lock().unwrap() = Some(workspace.clone());
    let changing = core.clone();
    let mut next = workspace;
    next.key = crate::relay::workspace::Secret::new("rk_live_k2_fixture");
    *hook.lock().unwrap() = Some(Box::new(move || {
        *changing.workspace.lock().unwrap() = Some(next)
    }));
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        core.credit_spawned("w1", "agent_w1"),
    )
    .await
    .unwrap();
    let calls = cast.seen.lock().unwrap().clone();
    let bodies = cast.bodies.lock().unwrap().clone();
    let expected = Value::Object(core.node_owner("node_desktop_1").unwrap().metadata());
    let local = crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix)
        .read(|s| {
            (
                s.registration_named("w1").unwrap().clone(),
                s.agent_owners.contains_key("agent_w1"),
            )
        });
    core.stop().await;
    assert_eq!(result, Credit::Credited);
    assert!(
        hook.lock().unwrap().is_none(),
        "second rotation occurs only at real K1 PATCH"
    );
    let expected_calls = [
        ("GET", "rk_live_k0_fixture"),
        ("GET", "rk_live_k1_fixture"),
        ("GET", "rk_live_k1_fixture"),
        ("PATCH", "rk_live_k1_fixture"),
        ("GET", "rk_live_k2_fixture"),
        ("PATCH", "rk_live_k2_fixture"),
    ];
    assert_eq!(calls.len(), expected_calls.len());
    for ((method, path, bearer), (m, k)) in calls.iter().zip(expected_calls) {
        assert_eq!(method, m);
        assert_eq!(path, "/v1/agents/w1");
        assert_eq!(bearer, &format!("Bearer {k}"));
    }
    let patches: Vec<_> = bodies.iter().filter(|(m, _, _)| m == "PATCH").collect();
    assert_eq!(patches.len(), 2);
    for (_, _, body) in patches {
        assert_eq!(body["metadata"], expected);
    }
    assert!(local.1);
    assert_eq!(
        local.0.workspace_key.as_ref().unwrap().expose(),
        "rk_live_k2_fixture"
    );
    assert!(local.0.control_url.is_none());
}
