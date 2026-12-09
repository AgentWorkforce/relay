use super::*;
use crate::relay::{
    daemon::{Config, Core, Plugins},
    delivery::DeliveryTiming,
    paths::CorePaths,
    peer::{current_uid, peer_credentials},
    process::{FakeProcess, FakeProcesses, SystemProcesses},
    push::PushTiming,
    sessions::{CallerMiss, DiscoveredSession, SessionDirectory},
    setup::DirectDelivery,
    store::{GateEnrolment, LaunchGate, SessionKind, Target},
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::{
    io::Read,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpSocket, UnixListener},
    process::{Child, Command},
    task::JoinHandle,
    time::timeout,
};

const PID: i32 = 81;
const SPAWN_PID: i32 = 80;
const WORKER_ID: &str = "agent_fixture";
const GATE_TOKEN: &str = "rg_fixture";
const GRANT: &str = "/relay-node/v1/workloads/grant";
const TOKEN: &str = "/oauth/workload/token";
const PEER_FIXTURE: &str = "relay::outbound::workload::outbound_tests::workload_peer_child";
const PEER_SOCKET: &str = "RELAY_WAG_TEST_SOCKET";
const PEER_DEPTH: &str = "RELAY_WAG_TEST_DEPTH";
const PEER_TIMEOUT: Duration = Duration::from_secs(5);

#[test]
#[ignore = "started as a subprocess by the kernel peer test"]
fn workload_peer_child() {
    let Some(socket) = std::env::var_os(PEER_SOCKET) else {
        return;
    };
    let depth: u8 = std::env::var(PEER_DEPTH).unwrap().parse().unwrap();
    if depth == 0 {
        let mut peer = std::os::unix::net::UnixStream::connect(socket).unwrap();
        peer.set_read_timeout(Some(PEER_TIMEOUT * 2)).unwrap();
        peer.read_exact(&mut [0]).unwrap();
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", PEER_FIXTURE, "--ignored"])
        .env(PEER_DEPTH, (depth - 1).to_string())
        .status()
        .unwrap();
    assert!(status.success());
}

fn start_peer(socket: &Path, depth: u8) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", PEER_FIXTURE, "--ignored"])
        .env(PEER_SOCKET, socket)
        .env(PEER_DEPTH, depth.to_string())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test]
async fn kernel_socket_peer_must_descend_from_the_recorded_spawn() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("peer.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let processes = SystemProcesses::default();
    let mut anchor = start_peer(&socket, 2);
    let anchor_pid = i32::try_from(anchor.id().unwrap()).unwrap();
    let (mut descendant, _) = timeout(PEER_TIMEOUT, listener.accept())
        .await
        .unwrap()
        .unwrap();
    let descendant_peer = peer_credentials(&descendant).unwrap();
    let descendant_pid = descendant_peer.pid.unwrap();
    let original = SpawnedProcess::of(processes.process(anchor_pid).unwrap());
    let intermediate = processes.process(descendant_pid).unwrap().parent;
    assert_ne!(intermediate, anchor_pid);
    assert_eq!(processes.process(intermediate).unwrap().parent, anchor_pid);
    assert_eq!(descendant_peer.uid, current_uid());
    assert!(process_owns_spawn(
        &processes,
        &original,
        descendant_pid,
        descendant_peer.uid
    ));

    let stale = SpawnedProcess {
        start: original.start.wrapping_add(1),
        ..original
    };
    assert!(!process_owns_spawn(
        &processes,
        &stale,
        descendant_pid,
        descendant_peer.uid
    ));

    drop(listener);
    std::fs::remove_file(&socket).unwrap();
    let replacement = UnixListener::bind(&socket).unwrap();
    let mut outside = start_peer(&socket, 0);
    let (mut sibling, _) = timeout(PEER_TIMEOUT, replacement.accept())
        .await
        .unwrap()
        .unwrap();
    let sibling_peer = peer_credentials(&sibling).unwrap();
    let sibling_pid = sibling_peer.pid.unwrap();
    assert_eq!(u32::try_from(sibling_pid).unwrap(), outside.id().unwrap());
    assert_eq!(sibling_peer.uid, descendant_peer.uid);
    assert!(!process_owns_spawn(
        &processes,
        &original,
        sibling_pid,
        sibling_peer.uid
    ));

    descendant.write_all(&[1]).await.unwrap();
    sibling.write_all(&[1]).await.unwrap();
    assert!(timeout(PEER_TIMEOUT, anchor.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert!(timeout(PEER_TIMEOUT, outside.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
    assert!(!process_owns_spawn(
        &processes,
        &original,
        descendant_pid,
        descendant_peer.uid
    ));
}

struct Sessions(Target);

impl SessionDirectory for Sessions {
    fn sessions(&self) -> Vec<DiscoveredSession> {
        Vec::new()
    }

    fn caller(&self, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
        if pid != PID {
            return Err(CallerMiss::NotASession);
        }
        Ok(DiscoveredSession {
            target: self.0.clone(),
            title: "Managed Claude".into(),
            directory: None,
            updated_at_ms: None,
            host: None,
            live: true,
            holder: None,
        })
    }
}

struct Direct;

impl DirectDelivery for Direct {
    fn delivers_directly(&self) -> bool {
        false
    }

    fn managed_value(&self) -> Option<String> {
        None
    }

    fn user_choice(&self) -> Option<String> {
        None
    }

    fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Call {
    path: String,
    authorization: Option<String>,
}

struct HttpStub {
    origin: Url,
    calls: Arc<Mutex<Vec<Call>>>,
    connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl HttpStub {
    async fn start(reply: impl Fn(&str) -> (u16, Value) + Send + 'static) -> HttpStub {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted = connections.clone();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                accepted.fetch_add(1, Ordering::Relaxed);
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                if socket.read_line(&mut line).await.unwrap() == 0 {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                let mut authorization = None;
                let mut length = 0;
                loop {
                    line.clear();
                    if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    if name.eq_ignore_ascii_case("authorization") {
                        authorization = Some(value.trim().to_owned());
                    }
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
                socket.read_exact(&mut vec![0u8; length]).await.unwrap();
                let (status, body) = reply(&path);
                recorded.lock().unwrap().push(Call {
                    path,
                    authorization,
                });
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });
        HttpStub {
            origin,
            calls,
            connections,
            task,
        }
    }
}

impl Drop for HttpStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn fixture(relaycast: &HttpStub, control: Url, wag: bool) -> (tempfile::TempDir, Outbound) {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().to_path_buf();
    let config = Config {
        paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
        home: home.clone(),
        app_data_dir: home.join("data"),
        env: Default::default(),
        version: "test".into(),
        host_name: "Test Desk".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: PushTiming::default(),
        delivery_timing: DeliveryTiming::default(),
    };
    let target = Target::new(
        SessionKind::ClaudeTerminal,
        "6f1c2a7e-1111-4222-8333-944455556666",
    );
    let processes = Arc::new(FakeProcesses::default());
    for (pid, parent, start) in [(SPAWN_PID, 1, 10), (PID, SPAWN_PID, 11)] {
        processes.insert(
            pid,
            FakeProcess {
                parent,
                start,
                uid: current_uid(),
                ..Default::default()
            },
        );
    }
    let plugins = Plugins {
        processes,
        sessions: Arc::new(Sessions(target.clone())),
        ..Plugins::default()
    };
    let (core, _) = Core::with_plugins(config, plugins);
    let mut outbound = Outbound::new(core, Arc::new(Direct));
    let mut resource = relaycast.origin.join("/v1").unwrap();
    resource.set_scheme("https").unwrap();
    outbound.test_workload_authority = Some(TestAuthority {
        resource: wag.then(|| resource.to_string().into()),
        control,
        client: Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap(),
    });
    let gate_url = if wag {
        resource.origin().ascii_serialization()
    } else {
        relaycast.origin.origin().ascii_serialization()
    };
    let registration: Registration = serde_json::from_value(json!({
        "name": "managed", "agentID": WORKER_ID, "target": target, "baseURL": gate_url,
        "registeredAt": "2026-11-23T00:00:00Z", "workspaceKey": "sh_wk_fixture",
        "controlURL": "https://control.example.test",
        "spawn": {
            "nodeID": "node-fixture", "nodeName": "test-node", "invocationID": "spawn-fixture",
            "harness": crate::relay::harness::claude::ID.name(), "gateLaunch": true,
            "process": {"pid": SPAWN_PID, "start": 10},
        },
    }))
    .unwrap();
    outbound
        .core
        .store
        .update(|store| {
            assert!(store.add(registration, Secret::new("at_disk_fixture")));
            store.record_reply_route(WORKER_ID, "parent-fixture");
        })
        .unwrap();
    outbound.core.store.launch_gates(|gates| {
        gates.0.insert(
            "managed".into(),
            LaunchGate {
                invocation_id: "spawn-fixture".into(),
                gate_url,
                agent_id: WORKER_ID.into(),
                token: Secret::new(GATE_TOKEN),
                gate: GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                },
            },
        );
    });
    (temp, outbound)
}

async fn send(outbound: &Outbound, request: Value) -> Result<Value, OutboundError> {
    outbound
        .send(PID, current_uid(), request.as_object().unwrap(), None)
        .await
}

async fn relaycast_stub() -> HttpStub {
    HttpStub::start(|_| (200, json!({"ok": true, "data": {"id": "message-fixture"}}))).await
}

#[tokio::test]
async fn control_rejection_and_outage_do_not_fall_back_to_relaygate() {
    let relaycast = relaycast_stub().await;
    let request = json!({"to": "receiver", "text": "fixture"});
    for denied_endpoint in [GRANT, TOKEN] {
        for (upstream_status, status, code) in [
            (403, 403, "workload_grant_refused"),
            (429, 503, "workload_authority_unavailable"),
            (503, 503, "workload_authority_unavailable"),
        ] {
            let control = HttpStub::start(move |path| {
                if path == denied_endpoint {
                    (upstream_status, json!({}))
                } else {
                    (200, json!({"assertion": "signed-fixture"}))
                }
            })
            .await;
            let (_temp, outbound) = fixture(&relaycast, control.origin.clone(), true);
            let error = send(&outbound, request.clone()).await.unwrap_err();
            assert_eq!((error.status, error.code.as_str()), (status, code));
            let mut expected = vec![Call {
                path: GRANT.into(),
                authorization: Some("Bearer sh_wk_fixture".into()),
            }];
            if denied_endpoint == TOKEN {
                expected.push(Call {
                    path: TOKEN.into(),
                    authorization: None,
                });
            }
            assert_eq!(*control.calls.lock().unwrap(), expected);
            assert_eq!(relaycast.connections.load(Ordering::Relaxed), 0);
        }
    }

    let unlistened = TcpSocket::new_v4().unwrap();
    unlistened.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let unreachable = Url::parse(&format!("http://{}", unlistened.local_addr().unwrap())).unwrap();
    let (_temp, outbound) = fixture(&relaycast, unreachable.clone(), true);
    let error = send(&outbound, request.clone()).await.unwrap_err();
    assert_eq!(
        (error.status, error.code.as_str()),
        (503, "workload_authority_unavailable")
    );
    assert_eq!(relaycast.connections.load(Ordering::Relaxed), 0);

    // Use HTTP to prove the fixture records a legacy gate send. The WAG cases
    // count TCP accepts at the HTTPS origin, including an attempted TLS fallback.
    let (_legacy_temp, legacy) = fixture(&relaycast, unreachable, false);
    let sent = send(&legacy, request).await.unwrap();
    assert_eq!(sent["message_id"], "message-fixture");
    assert_eq!(
        *relaycast.calls.lock().unwrap(),
        vec![Call {
            path: "/v1/dm".into(),
            authorization: Some(format!("Bearer {GATE_TOKEN}")),
        }]
    );
}

#[tokio::test]
async fn token_scope_and_shape_fail_closed() {
    let relaycast = relaycast_stub().await;
    for (field, value, status, code) in [
        (
            "scope",
            json!("relay:message:read"),
            403,
            "workload_grant_refused",
        ),
        (
            "access_token",
            json!("invalid"),
            503,
            "workload_authority_unavailable",
        ),
        (
            "access_token",
            json!("relay_wat_short"),
            503,
            "workload_authority_unavailable",
        ),
        (
            "token_type",
            json!("DPoP"),
            503,
            "workload_authority_unavailable",
        ),
        (
            "expires_in",
            json!(0),
            503,
            "workload_authority_unavailable",
        ),
        (
            "expires_in",
            json!(121),
            503,
            "workload_authority_unavailable",
        ),
        (
            "padding",
            json!("x".repeat(MAX_AUTHORITY_RESPONSE)),
            503,
            "workload_authority_unavailable",
        ),
    ] {
        let control = HttpStub::start(move |path| {
            if path == GRANT {
                return (200, json!({"assertion": "signed-fixture"}));
            }
            let mut token = json!({ "scope": SEND_SCOPE, "token_type": "Bearer", "expires_in": 30,
                "access_token": format!("relay_wat_{}", "X".repeat(43)) });
            token[field] = value.clone();
            (200, token)
        })
        .await;
        let (_temp, outbound) = fixture(&relaycast, control.origin.clone(), true);
        let error = send(&outbound, json!({"to": "receiver", "text": "fixture"}))
            .await
            .unwrap_err();
        assert_eq!((error.status, error.code.as_str()), (status, code));
        assert_eq!(
            *control.calls.lock().unwrap(),
            vec![
                Call {
                    path: GRANT.into(),
                    authorization: Some("Bearer sh_wk_fixture".into())
                },
                Call {
                    path: TOKEN.into(),
                    authorization: None
                },
            ]
        );
        assert_eq!(relaycast.connections.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn mismatched_resource_origin_is_refused_before_contacting_control() {
    let relaycast = relaycast_stub().await;
    let control = HttpStub::start(|_| (500, json!({}))).await;
    let (_temp, mut outbound) = fixture(&relaycast, control.origin.clone(), true);
    outbound.test_workload_authority.as_mut().unwrap().resource =
        Some("https://different-relaycast.example.test/v1".into());
    let error = send(&outbound, json!({"to": "receiver", "text": "fixture"}))
        .await
        .unwrap_err();
    assert_eq!(
        (error.status, error.code.as_str()),
        (503, "workload_misconfigured")
    );
    assert_eq!(control.connections.load(Ordering::Relaxed), 0);
    assert_eq!(relaycast.connections.load(Ordering::Relaxed), 0);
}
#[tokio::test]
async fn workload_scope_rejects_unsupported_requests_before_any_network_call() {
    let relaycast = relaycast_stub().await;
    let control = HttpStub::start(|_| (500, json!({}))).await;
    let (_temp, outbound) = fixture(&relaycast, control.origin.clone(), true);
    for request in [
        json!({"to": "receiver", "text": "reply", "reply_to": "parent-fixture"}),
        json!({"channel": "general", "text": "reply", "thread_id": "thread-fixture"}),
        json!({"to": "receiver", "text": "file", "files": ["/tmp/report.txt"]}),
        json!({"to": "receiver", "text": "approval", "owner_approval": {}}),
    ] {
        let error = send(&outbound, request.clone()).await.unwrap_err();
        assert_eq!(
            (error.status, error.code.as_str()),
            (403, "workload_send_scope"),
            "{request}"
        );
    }
    assert!(control.calls.lock().unwrap().is_empty());
    assert!(relaycast.calls.lock().unwrap().is_empty());
}
