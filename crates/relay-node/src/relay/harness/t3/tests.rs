//! The T3 Code adapter against a fake `/mcp` server on loopback: a real
//! HTTP listener answering MCP the way T3 Code's server does (shapes from
//! pingdotgg/t3code 79af041), with scripted lost and late answers. No T3
//! Code runs.

mod edge_cases;
mod state;

use super::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

#[path = "../../../../tests/support/fake_relaycast.rs"]
mod fake_relaycast;

/// What the fake does with one tool call.
#[derive(Clone, Debug)]
enum Behavior {
    /// Answers with this structured result.
    Answer(Value),
    /// Answers with a tool failure.
    Fail(&'static str, &'static str),
    /// Reads the request, then closes the connection unanswered.
    Drop,
    Status(u16),
    /// Reads the request, then answers nothing for this long.
    Hang(Duration),
}

#[derive(Clone, Debug)]
struct Call {
    method: String,
    tool: Option<String>,
    arguments: Value,
    authorization: String,
}

struct Script {
    version: String,
    tools: Vec<String>,
    environment: String,
    projects: Vec<Value>,
    thread_status: String,
    ui_threads: Vec<Value>,
    queued_messages: BTreeSet<(String, String)>,
    archived: bool,
    /// Every request is answered with this status, as a refused sign-in.
    status: Option<u16>,
    sse: bool,
    queued: HashMap<String, VecDeque<Behavior>>,
}

struct Fake {
    url: String,
    calls: Arc<Mutex<Vec<Call>>>,
    script: Arc<Mutex<Script>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Fake {
    fn start(project_root: &Path) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(Script {
            version: "0.1.14".into(),
            tools: REQUIRED_TOOLS.iter().copied().map(str::to_string).collect(),
            environment: "env-1".into(),
            projects: vec![json!({
                "id": "project-1",
                "title": "Project",
                "workspaceRoot": project_root.to_string_lossy(),
                "defaultModelSelection": null,
            })],
            thread_status: "running".into(),
            ui_threads: Vec::new(),
            queued_messages: BTreeSet::new(),
            archived: false,
            status: None,
            sse: false,
            queued: HashMap::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (calls, script, stop) = (calls.clone(), script.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let (calls, script) = (calls.clone(), script.clone());
                            std::thread::spawn(move || serve(stream, &calls, &script));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
        }
        Fake {
            url: format!("http://127.0.0.1:{port}/mcp"),
            calls,
            script,
            stop,
        }
    }

    fn script(&self) -> std::sync::MutexGuard<'_, Script> {
        self.script.lock().unwrap()
    }

    fn queue(&self, tool: &str, behaviors: &[Behavior]) {
        self.script()
            .queued
            .entry(tool.to_string())
            .or_default()
            .extend(behaviors.iter().cloned());
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn methods(&self) -> Vec<String> {
        self.calls().into_iter().map(|call| call.method).collect()
    }

    fn tool_calls(&self, tool: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.tool.as_deref() == Some(tool))
            .collect()
    }
}

fn serve(stream: TcpStream, calls: &Mutex<Vec<Call>>, script: &Mutex<Script>) {
    stream.set_nonblocking(false).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0usize;
    let mut authorization = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse().unwrap_or(0),
                "authorization" => authorization = value.trim().to_string(),
                _ => {}
            }
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let method = request["method"].as_str().unwrap_or("").to_string();
    let tool = (method == "tools/call")
        .then(|| request["params"]["name"].as_str().unwrap_or("").to_string());
    let arguments = request["params"]["arguments"].clone();
    calls.lock().unwrap().push(Call {
        method: method.clone(),
        tool: tool.clone(),
        arguments: arguments.clone(),
        authorization,
    });
    let mut stream = stream;
    let respond = |stream: &mut TcpStream, status: u16, content_type: &str, body: &str| {
        let _ = write!(
            stream,
            "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\nmcp-session-id: fake-session\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.flush();
    };
    let mut script = script.lock().unwrap();
    if let Some(status) = script.status {
        drop(script);
        return respond(
            &mut stream,
            status,
            "application/json",
            "{\"error\":\"invalid_token\"}",
        );
    }
    if method.starts_with("notifications/") {
        drop(script);
        return respond(&mut stream, 202, "application/json", "");
    }
    let id = request["id"].clone();
    let result = match method.as_str() {
        "initialize" => json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "T3 Code", "version": script.version},
        }),
        "tools/list" => json!({
            "tools": script.tools.iter().map(|name| json!({"name": name, "inputSchema": {"type": "object"}})).collect::<Vec<_>>(),
        }),
        "tools/call" => {
            let tool = tool.clone().unwrap_or_default();
            let behavior = script
                .queued
                .get_mut(&tool)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| {
                    Behavior::Answer(default_answer(&mut script, &tool, &arguments))
                });
            match behavior {
                Behavior::Answer(value) => json!({
                    "content": [{"type": "text", "text": value.to_string()}],
                    "structuredContent": value,
                    "isError": false,
                }),
                Behavior::Fail(code, message) => json!({
                    "content": [{"type": "text", "text": message}],
                    "structuredContent": {"code": code, "message": message},
                    "isError": true,
                }),
                Behavior::Drop => return,
                Behavior::Status(status) => {
                    drop(script);
                    return respond(&mut stream, status, "application/json", "{}");
                }
                Behavior::Hang(time) => {
                    drop(script);
                    std::thread::sleep(time);
                    return;
                }
            }
        }
        _ => json!({}),
    };
    let message = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
    let sse = script.sse;
    drop(script);
    if sse {
        let body = format!("event: message\ndata: {message}\n\n");
        respond(&mut stream, 200, "text/event-stream", &body);
    } else {
        respond(&mut stream, 200, "application/json", &message);
    }
}

fn default_answer(script: &mut Script, tool: &str, arguments: &Value) -> Value {
    match tool {
        "t3_environment_read" => json!({"environmentId": script.environment, "label": "Fake"}),
        "t3_project_list" => json!({"projects": script.projects, "nextCursor": null}),
        "t3_thread_list" if script.archived => json!({"threads": [], "nextCursor": null}),
        "t3_thread_list" => json!({"threads": script.ui_threads, "nextCursor": null}),
        "t3_thread_send" => {
            script.queued_messages.insert((
                arguments["threadId"].as_str().unwrap().into(),
                arguments["clientRequestId"].as_str().unwrap().into(),
            ));
            json!({
                "threadId": arguments["threadId"],
                "messageId": "message-1",
                "runId": "run-2",
                "status": "queued",
                "delivery": "queued",
            })
        }
        "t3_thread_read" => {
            let mut thread = script
                .ui_threads
                .iter()
                .find(|row| row["threadId"] == arguments["threadId"])
                .cloned()
                .unwrap_or_else(|| json!({"threadId": arguments["threadId"]}));
            thread["status"] = json!(script.thread_status);
            thread["archived"] = json!(script.archived);
            thread["pendingRequestCount"] = json!(0);
            json!({
                "thread": thread,
                "recentRuns": [],
                "items": [],
                "nextPosition": null,
                "hasMore": false,
            })
        }
        _ => json!({}),
    }
}

struct Access(Mutex<Option<T3Credential>>, Mutex<Option<(usize, String)>>);

impl T3CodeAccess for Access {
    fn credential(&self) -> Option<T3Credential> {
        let mut credential = self.0.lock().unwrap().clone();
        // After `n` more reads, the person has signed in again.
        let mut rotate = self.1.lock().unwrap();
        if let Some((left, sign_in)) = rotate.as_mut() {
            if *left == 0 {
                if let Some(credential) = credential.as_mut() {
                    credential.sign_in = sign_in.clone();
                }
            } else {
                *left -= 1;
            }
        }
        credential
    }
}

impl Access {
    fn new(credential: Option<T3Credential>) -> Access {
        Access(Mutex::new(credential), Mutex::new(None))
    }

    fn set(&self, update: impl FnOnce(&mut T3Credential)) {
        update(self.0.lock().unwrap().as_mut().unwrap());
    }
}

struct World {
    _root: tempfile::TempDir,
    project: PathBuf,
    app_data: PathBuf,
    fake: Fake,
    access: Arc<Access>,
    adapter: T3Adapter,
}

fn world() -> World {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    let fake = Fake::start(&project);
    let access = Arc::new(Access::new(Some(T3Credential {
        mcp_url: fake.url.clone(),
        token: Secret::new("t3-token"),
        sign_in: "sign-in-1".into(),
    })));
    let mut adapter = T3Adapter::with(
        Some(access.clone() as Arc<dyn T3CodeAccess>),
        Arc::new(SystemMcpHttp),
    );
    adapter.timeout = Duration::from_millis(400);
    World {
        app_data: root.path().join("app-data"),
        _root: root,
        project,
        fake,
        access,
        adapter,
    }
}

#[test]
fn only_loopback_plain_http_is_used() {
    let resolve = |answers: Vec<SocketAddr>| move |_: &str, _: u16| answers.clone();
    let v4 = "127.0.0.1:1".parse::<SocketAddr>().unwrap();
    let v6 = "[::1]:1".parse::<SocketAddr>().unwrap();
    let lan = "192.168.1.5:1".parse::<SocketAddr>().unwrap();
    let ok = |url: &str, answers: Vec<SocketAddr>| loopback_url_with(url, &resolve(answers));
    assert_eq!(
        ok("http://127.0.0.1:3773/mcp", vec![]).unwrap(),
        "http://127.0.0.1:3773/mcp"
    );
    assert_eq!(
        ok("http://[::1]:3773/mcp", vec![]).unwrap(),
        "http://[::1]:3773/mcp"
    );
    assert_eq!(
        ok("http://localhost:3773/mcp", vec![v6, v4]).unwrap(),
        "http://127.0.0.1:3773/mcp"
    );
    assert_eq!(
        ok("http://LOCALHOST:3773/mcp", vec![v6]).unwrap(),
        "http://[::1]:3773/mcp"
    );
    for refused in [
        ("https://127.0.0.1:3773/mcp", vec![]),
        ("http://10.0.0.4:3773/mcp", vec![]),
        ("http://127.0.0.2:3773/mcp", vec![]),
        ("http://t3.example.com/mcp", vec![]),
        ("http://user@127.0.0.1:3773/mcp", vec![]),
        ("http://localhost:3773/mcp", vec![v4, lan]),
        ("http://localhost:3773/mcp", vec![]),
        ("http://127.0.0.1:port/mcp", vec![]),
        ("http://[::1/mcp", vec![]),
    ] {
        assert!(ok(refused.0, refused.1.clone()).is_err(), "{refused:?}");
    }

    let world = world();
    world
        .access
        .set(|credential| credential.mcp_url = "http://192.168.1.5:3773/mcp".into());
    assert!(world.adapter.ui_sessions().is_none());
    assert!(world.fake.calls().is_empty());
}

fn ui_thread(id: &str, actor: &str, source: &str) -> Value {
    json!({
        "threadId": id,
        "projectId": "project-1",
        "title": "Pair on the diff",
        "createdBy": actor,
        "creationSource": source,
        "relationshipToParent": null,
        "updatedAt": "2026-12-28T06:00:00Z",
        "status": "idle",
    })
}

#[test]
fn discovers_paginated_ui_threads_without_adopting_automation() {
    let world = world();
    let mut child = ui_thread("child", "user", "web");
    child["relationshipToParent"] = json!("subagent");
    world.fake.queue("t3_thread_list", &[
        Behavior::Answer(json!({
            "threads": [ui_thread("ui-web", "user", "web"), ui_thread("automation", "agent", "mcp"), child],
            "nextCursor": 100,
        })),
        Behavior::Answer(json!({
            "threads": [ui_thread("ui-mobile", "user", "mobile")],
            "nextCursor": null,
        })),
    ]);
    let sessions = world.adapter.ui_sessions().unwrap();
    assert_eq!(
        sessions
            .iter()
            .map(|row| row.target.id.as_str())
            .collect::<Vec<_>>(),
        ["env-1/ui-web", "env-1/ui-mobile"],
    );
    assert!(sessions.iter().all(|row| row.live
        && row.directory.as_deref() == world.project.to_str()
        && row.updated_at_ms.is_some()));
    let requests = world.fake.tool_calls("t3_thread_list");
    assert_eq!(requests[0].arguments["allProjects"], true);
    assert_eq!(requests[0].arguments["includeSubagents"], false);
    assert_eq!(requests[1].arguments["cursor"], 100);

    *world.access.0.lock().unwrap() = None;
    let calls = world.fake.calls().len();
    assert!(world.adapter.ui_sessions().unwrap().is_empty());
    assert_eq!(world.fake.calls().len(), calls);
}

#[test]
fn ui_delivery_reads_the_exact_thread_and_reuses_the_relay_delivery_id() {
    use crate::relay::harness::messaging::{FramingPolicy, MessagePayload, MessagingHarness};

    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("ui-web", "user", "web")];
    let route = ui::UiMessaging(Arc::new(world.adapter));
    let target = Target::new(SessionKind::T3, "env-1/ui-web");
    let payload = MessagePayload::new("delivery-23", "Hello from Relay");
    for _ in 0..2 {
        assert_eq!(
            route.wake(&target, &payload, FramingPolicy::Any),
            InjectOutcome::Delivered
        );
    }
    let calls = world.fake.tool_calls("t3_thread_send");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].arguments, calls[1].arguments);
    assert_eq!(
        calls[0].arguments,
        json!({
            "threadId": "ui-web", "mode": "queue", "message": "Hello from Relay",
            "clientRequestId": "delivery-23",
        })
    );
    assert_eq!(world.fake.script().queued_messages.len(), 1);

    world.fake.script().archived = true;
    assert!(matches!(
        route.wake(&target, &payload, FramingPolicy::Any),
        InjectOutcome::Refused(_)
    ));
    world.fake.script().archived = false;
    world.fake.script().ui_threads = vec![ui_thread("ui-web", "agent", "mcp")];
    assert!(matches!(
        route.wake(&target, &payload, FramingPolicy::Any),
        InjectOutcome::Refused(_)
    ));
    world.fake.script().environment = "replacement".into();
    assert!(matches!(
        route.wake(&target, &payload, FramingPolicy::Any),
        InjectOutcome::Refused(_)
    ));
    assert_eq!(world.fake.tool_calls("t3_thread_send").len(), 2);
}

#[tokio::test]
async fn relay_registers_a_paired_ui_thread_and_delivers_a_cross_environment_dm_once() {
    use crate::relay::codex::{CodexRouter, SystemCodexRoutes};
    use crate::relay::daemon::{Config, Core, Plugins};
    use crate::relay::delivery::{policy::Delivery, DeliveryTiming};
    use crate::relay::local::{LocalConfig, LocalInjector, LocalSessions};
    use crate::relay::paths::CorePaths;
    use crate::relay::push::PushTiming;

    let world = world();
    let home = world._root.path();
    let mut local = ui_thread("ui-local", "user", "web");
    local["worktreePath"] = json!(home.join("feature"));
    world.fake.script().ui_threads = vec![local];
    let mut config = LocalConfig::from_env(&|_| None, home);
    config.auto_activate_excluded_dirs = vec![world.project.clone()];
    let (table, claude_target) = t3_claude_process(&config, "ui-local", &world.project);
    let adapter = Arc::new(world.adapter);
    let sessions = LocalSessions::new(config.clone(), table.clone()).with_t3(Some(adapter.clone()));
    let router = CodexRouter::new(Arc::new(SystemCodexRoutes::new(
        config.codex.clone(),
        table.clone(),
        config.uid,
    )));
    let injector = LocalInjector::new(config, table, router, Default::default())
        .with_t3(Some(adapter.clone()));
    let relay = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    fake_relaycast::sign_in_store(
        &world.app_data,
        fake_relaycast::WORKSPACE_KEY,
        &relay.base_url,
    );
    let (core, _signals) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.to_path_buf(),
            app_data_dir: world.app_data,
            env: Default::default(),
            version: "test".into(),
            host_name: "Test Desk".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        },
        Plugins {
            sessions: Arc::new(sessions),
            injector: Arc::new(injector),
            ..Default::default()
        },
    );

    core.rediscover_workspace();
    let failures = core.activate_new_sessions().await;
    assert!(failures.is_empty(), "{failures:?}");
    assert!(relay.calls("POST", "/v1/agents").is_empty());
    core.store
        .update(|store| store.auto_activate = Some(true))
        .unwrap();
    let failures = core.activate_new_sessions().await;
    assert!(failures.is_empty(), "{failures:?}");
    let target = Target::new(SessionKind::T3, "env-1/ui-local");
    let registration = core
        .store
        .read(|store| store.registration_for(&target).cloned())
        .unwrap();
    assert!(registration.spawn.is_none());

    // The store retains the T3 registration across a core restart even
    // though the adapter has to fetch its catalog again.
    *adapter.ui_threads.lock().unwrap() = ui::UiThreads::default();
    world.fake.script().status = Some(503);
    let result = core.register_target(&claude_target, None, None).await;
    assert_eq!(
        result
            .err()
            .expect("an unchecked Claude address must not register")
            .data
            .kind,
        crate::relay::protocol::ErrorKind::Busy,
    );
    assert!(core.store.read(|store| {
        store.registration_for(&target).is_some()
            && store.registration_for(&claude_target).is_none()
    }));
    assert_eq!(relay.calls("POST", "/v1/agents").len(), 1);
    world.fake.script().status = None;

    // A manually added T3 address remains saved if the app loses its
    // credential. The optional Claude route must not register alongside it.
    core.store
        .update(|store| {
            store
                .registrations
                .iter_mut()
                .find(|row| row.target == target)
                .unwrap()
                .auto_activated = None;
        })
        .unwrap();
    let credential = world.access.0.lock().unwrap().take();
    let reads = world.fake.calls().len();
    let result = core.register_target(&claude_target, None, None).await;
    assert_eq!(
        result
            .err()
            .expect("a saved T3 address must block the duplicate")
            .data
            .kind,
        crate::relay::protocol::ErrorKind::Busy,
    );
    assert_eq!(world.fake.calls().len(), reads);
    assert!(core.store.read(|store| {
        store.registration_for(&target).is_some()
            && store.registration_for(&claude_target).is_none()
    }));
    assert_eq!(relay.calls("POST", "/v1/agents").len(), 1);
    *world.access.0.lock().unwrap() = credential;

    // Pair B while the Claude process from A is still running. Neither a
    // catalog miss nor a colliding thread tag can create a second address.
    for threads in [Vec::new(), vec![ui_thread("ui-local", "user", "web")]] {
        world.fake.script().environment = "env-2".into();
        world.fake.script().ui_threads = threads;
        world
            .access
            .set(|credential| credential.sign_in = "pairing-b".into());
        *adapter.ui_threads.lock().unwrap() = ui::UiThreads::default();
        assert!(core
            .register_target(&claude_target, None, None)
            .await
            .is_err());
        assert!(core
            .store
            .read(|store| store.registration_for(&claude_target).is_none()));
        assert_eq!(relay.calls("POST", "/v1/agents").len(), 1);
    }
    world.fake.script().environment = "env-1".into();
    world.fake.script().ui_threads = vec![ui_thread("ui-local", "user", "web")];
    world
        .access
        .set(|credential| credential.sign_in = "pairing-a-again".into());

    let same = core
        .register_target(&claude_target, None, None)
        .await
        .unwrap();
    assert!(same.already_registered);
    assert_eq!(same.name, registration.name);

    assert_eq!(relay.calls("POST", "/v1/agents").len(), 1);

    relay.seed_agent(
        "t3-peer",
        "agent",
        json!({
            "source": "relay-desktop",
            "session_kind": "t3",
            "session_id": "env-remote/ui-remote",
        }),
    );
    let (id, _) = relay.send_dm("t3-peer", &registration.name, "Can you review this?");
    let queued = relay.delivery_state(&id).unwrap();
    let delivery = Delivery::from_queue_item(&queued.item).unwrap();
    core.handle_native_fixture(&delivery, &registration).await;
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(relay.delivery_state(&id).unwrap().state, "acked");
    let sends = world.fake.tool_calls("t3_thread_send");
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].arguments["clientRequestId"], id);
    let body = sends[0].arguments["message"].as_str().unwrap();
    assert!(body.contains(r#""threadId":"ui-remote""#), "{body}");
    assert!(body.contains(r#""environmentId":"env-remote""#), "{body}");
    assert!(body.contains("Can you review this?"), "{body}");

    let (echo, _) = relay.send_dm(&registration.name, &registration.name, "An echo");
    let queued = relay.delivery_state(&echo).unwrap();
    let delivery = Delivery::from_queue_item(&queued.item).unwrap();
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(world.fake.tool_calls("t3_thread_send").len(), 1);

    for _ in 1..20 {
        let (id, _) = relay.send_dm("t3-peer", &registration.name, "A peer turn");
        let delivery = Delivery::from_queue_item(&relay.delivery_state(&id).unwrap().item).unwrap();
        core.handle_native_fixture(&delivery, &registration).await;
        assert_eq!(relay.delivery_state(&id).unwrap().state, "acked");
    }
    let (id, _) = relay.send_dm("t3-peer", &registration.name, "One turn too many");
    let delivery = Delivery::from_queue_item(&relay.delivery_state(&id).unwrap().item).unwrap();
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(world.fake.tool_calls("t3_thread_send").len(), 20);
    assert_eq!(relay.delivery_state(&id).unwrap().state, "failed");

    let renamed = core
        .register_target(&claude_target, Some("renamed-t3"), None)
        .await
        .unwrap();
    assert!(renamed.already_registered);
    assert_eq!(renamed.name, "renamed-t3");
    assert!(core
        .store
        .read(|store| store.registration_for(&claude_target).is_none()));

    let manual_target = Target::new(SessionKind::T3, "env-1/manual");
    world
        .fake
        .script()
        .ui_threads
        .push(ui_thread("manual", "user", "web"));
    let manual = core
        .register_target(&manual_target, Some("manual-t3"), None)
        .await
        .unwrap();
    assert!(core
        .store
        .read(|store| store.registration_for(&manual_target).is_some()));

    world.fake.script().status = Some(503);
    let failures = core.activate_new_sessions().await;
    assert!(failures.is_empty(), "{failures:?}");
    assert!(core
        .store
        .read(|store| store.registration_for(&manual_target).is_some()));
    world.fake.script().status = None;
    world.fake.script().archived = true;
    let failures = core.activate_new_sessions().await;
    assert!(failures.is_empty(), "{failures:?}");
    assert!(core
        .store
        .read(|store| store.registration_for(&manual_target).is_none()));
    assert!(relay.agent(&manual.name).is_none());
}

fn t3_claude_process(
    config: &crate::relay::local::LocalConfig,
    thread: &str,
    project: &Path,
) -> (Arc<crate::relay::process::FakeProcesses>, Target) {
    use crate::relay::process::{FakeProcess, FakeProcesses, StartClock};
    let table = Arc::new(FakeProcesses {
        clock: Some(StartClock::Ticks),
        ..Default::default()
    });
    table.insert(
        12,
        FakeProcess {
            uid: config.uid,
            parent: 1,
            executable: Some("/opt/T3 Code (Beta)/t3code".into()),
            ..Default::default()
        },
    );
    table.insert(
        21,
        FakeProcess {
            uid: config.uid,
            parent: 12,
            start: 100,
            executable: Some("/opt/bin/claude".into()),
            arguments: vec![
                "claude".into(),
                "--input-format=stream-json".into(),
                "--output-format=stream-json".into(),
            ],
            environment: [(THREAD_ENV.into(), thread.into())].into(),
            ..Default::default()
        },
    );
    let claude = Target::new(
        SessionKind::ClaudeTerminal,
        "11111111-2222-3333-4444-555555555555",
    );
    let home = &config.claude.home;
    let registry = home.join("sessions");
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::write(
        registry.join("21.json"),
        json!({
            "sessionId": claude.id,
            "pid": 21,
            "procStart": "100",
            "kind": "interactive",
            "cwd": project,
            "peerProtocol": 1,
            "messagingSocketPath": home.join("peer.sock"),
        })
        .to_string(),
    )
    .unwrap();
    (table, claude)
}

#[test]
fn pairing_prefers_an_already_registered_claude_route_for_the_same_t3_chat() {
    use crate::relay::local::{LocalConfig, LocalSessions};
    use crate::relay::sessions::{SessionDirectory, SessionPartition};

    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("ui-claude", "user", "web")];
    let home = world._root.path();
    let config = LocalConfig::from_env(&|_| None, home);
    let (table, claude) = t3_claude_process(&config, "ui-claude", &world.project);
    let directory = LocalSessions::new(config, table).with_t3(Some(Arc::new(world.adapter)));
    let registered = claude.clone();
    directory.registered_targets_from(Arc::new(move || HashSet::from([registered.clone()])));

    let t3 = Target::new(SessionKind::T3, "env-1/ui-claude");
    let rows = directory.sessions();
    assert!(rows.iter().any(|row| row.live && row.target == claude));
    assert!(!rows.iter().any(|row| row.target == t3));
    assert!(directory.find_session(&t3).is_none());

    directory.registered_targets_from(Arc::new(HashSet::new));
    let mut rows = directory
        .discover_partition(SessionPartition::Claude)
        .unwrap();
    rows.extend(directory.discover_partition(SessionPartition::T3).unwrap());
    let rows = directory.filter_presentation(rows);
    assert!(rows.iter().any(|row| row.live && row.target == t3));
    assert!(!rows.iter().any(|row| row.target == claude));
}

#[test]
fn unpaired_t3_defers_only_claude_admission_with_a_matching_saved_thread() {
    use crate::relay::local::{LocalConfig, LocalSessions};
    use crate::relay::sessions::SessionDirectory;

    let world = world();
    *world.access.0.lock().unwrap() = None;
    let config = LocalConfig::from_env(&|_| None, world._root.path());
    let (table, claude) = t3_claude_process(&config, "ui-claude", &world.project);
    let directory = LocalSessions::new(config, table).with_t3(Some(Arc::new(world.adapter)));

    directory.registered_targets_from(Arc::new(|| {
        HashSet::from([Target::new(SessionKind::T3, "env-1/a-different-thread")])
    }));
    assert_eq!(directory.registration_alias(&claude).unwrap(), None);

    directory.registered_targets_from(Arc::new(|| {
        HashSet::from([Target::new(SessionKind::T3, "env-1/ui-claude")])
    }));
    assert!(directory.registration_alias(&claude).is_err());
    assert!(world.fake.calls().is_empty());
}

#[test]
fn a_timed_out_directory_read_does_not_starve_later_ui_threads() {
    let world = world();
    world.fake.script().ui_threads = vec![
        ui_thread("slow", "user", "web"),
        ui_thread("z-next", "user", "web"),
    ];
    world
        .fake
        .queue("t3_thread_read", &[Behavior::Hang(Duration::from_secs(2))]);
    let mut rows = world.adapter.ui_sessions().unwrap();
    world.adapter.resolve_ui_directories(&mut rows);
    assert!(!rows[0].live);
    assert!(!rows[1].live);

    let mut rows = world.adapter.ui_sessions().unwrap();
    world.adapter.resolve_ui_directories(&mut rows);
    assert!(rows[1].live);
    let reads = world.fake.tool_calls("t3_thread_read");
    assert_eq!(reads[0].arguments["threadId"], "slow");
    assert_eq!(reads[1].arguments["threadId"], "z-next");

    let mut rows = world.adapter.ui_sessions().unwrap();
    world.adapter.resolve_ui_directories(&mut rows);
    assert!(rows.iter().all(|row| row.live));
    assert_eq!(world.fake.tool_calls("t3_thread_read").len(), 3);
}

#[test]
fn archive_scans_resume_after_a_thread_read_times_out() {
    let world = world();
    let slow = Target::new(SessionKind::T3, "env-1/slow");
    let next = Target::new(SessionKind::T3, "env-1/z-next");
    let targets = [slow, next.clone()];
    let mut archived_thread = ui_thread("z-next", "user", "web");
    archived_thread["archived"] = json!(true);
    world.fake.queue(
        "t3_thread_read",
        &[
            Behavior::Hang(Duration::from_secs(2)),
            Behavior::Answer(json!({"thread": archived_thread})),
            Behavior::Hang(Duration::from_secs(2)),
        ],
    );
    assert!(world.adapter.archived_ui_targets(&targets).is_empty());
    assert_eq!(
        world.adapter.archived_ui_targets(&targets),
        HashSet::from([next])
    );

    let reads = world.fake.tool_calls("t3_thread_read");
    let order: Vec<_> = reads
        .iter()
        .map(|call| call.arguments["threadId"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["slow", "z-next", "slow"]);
}

#[test]
fn ui_requires_read_list_and_send_but_no_spawn_tools() {
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    assert_eq!(world.adapter.ui_sessions().unwrap().len(), 1);
    assert!(!REQUIRED_TOOLS.contains(&"t3_thread_launch"));
    world
        .fake
        .script()
        .tools
        .retain(|tool| tool != "t3_thread_list");
    assert!(world.adapter.ui_sessions().is_none());
    assert!(world.fake.tool_calls("t3_thread_send").is_empty());
    world.fake.script().tools = REQUIRED_TOOLS.iter().map(|s| s.to_string()).collect();
    world.fake.script().version = "0.1.13".into();
    assert!(world.adapter.ui_sessions().is_none());
}

#[test]
fn ui_sign_in_backoff_resets_only_when_pairing_changes() {
    use crate::relay::harness::messaging::{FramingPolicy, MessagePayload, MessagingHarness};
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    world.fake.script().status = Some(401);
    let route = ui::UiMessaging(Arc::new(world.adapter));
    let target = Target::new(SessionKind::T3, "env-1/chat");
    let message = MessagePayload::new("auth-test", "Hello");
    assert!(matches!(
        route.wake(&target, &message, FramingPolicy::Any),
        InjectOutcome::Waiting(_)
    ));
    let calls = world.fake.calls().len();
    world.fake.script().status = None;
    assert!(matches!(
        route.wake(&target, &message, FramingPolicy::Any),
        InjectOutcome::Waiting(_)
    ));
    assert_eq!(world.fake.calls().len(), calls);
    world
        .access
        .set(|credential| credential.sign_in = "new-sign-in".into());
    assert_eq!(
        route.wake(&target, &message, FramingPolicy::Any),
        InjectOutcome::Delivered
    );
}

#[test]
fn ui_sse_handshake_and_lost_receipts_preserve_delivery_outcomes() {
    use crate::relay::harness::messaging::{FramingPolicy, MessagePayload, MessagingHarness};
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    world.fake.script().sse = true;
    assert_eq!(world.adapter.ui_sessions().unwrap().len(), 1);
    let route = ui::UiMessaging(Arc::new(world.adapter));
    let target = Target::new(SessionKind::T3, "env-1/chat");
    world.fake.queue("t3_thread_send", &[Behavior::Drop]);
    let message = MessagePayload::new("lost-receipt", "Hello");
    assert!(matches!(
        route.wake(&target, &message, FramingPolicy::Any),
        InjectOutcome::InDoubt(_)
    ));
    assert_eq!(world.fake.tool_calls("t3_thread_send").len(), 1);
    assert!(world
        .fake
        .methods()
        .contains(&"notifications/initialized".to_owned()));
    assert!(world
        .fake
        .calls()
        .iter()
        .all(|call| call.authorization == "Bearer t3-token"));
    world.fake.queue(
        "t3_thread_send",
        &[Behavior::Fail("refused", "not allowed")],
    );
    assert!(matches!(
        route.wake(
            &target,
            &MessagePayload::new("refused", "Hello"),
            FramingPolicy::Any
        ),
        InjectOutcome::Refused(_)
    ));
}

/// Opt-in live acceptance against a disposable, already-authorized T3 server.
/// The private JSON file contains mcp_url, token, sign_in and target. The test
/// uses a local Relaycast fixture but the real Relay core and T3 MCP transport.
#[tokio::test]
#[ignore = "requires RELAY_T3_LIVE_CREDENTIAL_FILE and an existing UI test thread"]
async fn live_t3_ui_inbound_delivery() {
    use crate::relay::codex::{CodexRouter, SystemCodexRoutes};
    use crate::relay::daemon::{Config, Core, Plugins};
    use crate::relay::delivery::{policy::Delivery, DeliveryTiming};
    use crate::relay::local::{LocalConfig, LocalInjector, LocalSessions};
    use crate::relay::paths::CorePaths;
    use crate::relay::push::PushTiming;
    use crate::relay::sessions::SessionDirectory;

    let path = std::env::var_os("RELAY_T3_LIVE_CREDENTIAL_FILE")
        .expect("set the path to the private test credential file");
    let bytes = std::fs::read(path).expect("read the private test credential file");
    let input: Value = serde_json::from_slice(&bytes).expect("decode test configuration");
    let field = |key: &str| {
        input[key]
            .as_str()
            .expect("missing test configuration field")
            .to_owned()
    };
    let target = Target::new(SessionKind::T3, field("target"));
    let credential = T3Credential {
        mcp_url: field("mcp_url"),
        token: Secret::new(field("token")),
        sign_in: field("sign_in"),
    };
    let adapter = Arc::new(T3Adapter::with(
        Some(Arc::new(Access::new(Some(credential.clone())))),
        Arc::new(SystemMcpHttp),
    ));
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let config = LocalConfig::from_env(&|_| None, home);
    let table = Arc::new(crate::relay::process::FakeProcesses::default());
    let sessions =
        Arc::new(LocalSessions::new(config.clone(), table.clone()).with_t3(Some(adapter.clone())));
    let row = sessions
        .sessions()
        .into_iter()
        .find(|row| row.target == target)
        .expect("real T3 UI thread must be discovered");
    assert!(row.live);
    println!("LIVE discovered title={:?} target={}", row.title, target.id);
    let router = CodexRouter::new(Arc::new(SystemCodexRoutes::new(
        config.codex.clone(),
        table.clone(),
        config.uid,
    )));
    let injector = LocalInjector::new(config, table, router, Default::default())
        .with_t3(Some(adapter.clone()));
    let relay = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let app_data = home.join("app-data");
    fake_relaycast::sign_in_store(&app_data, fake_relaycast::WORKSPACE_KEY, &relay.base_url);
    let (core, _signals) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: app_data,
            env: Default::default(),
            version: "t3-live-proof".into(),
            host_name: "T3 Proof".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        },
        Plugins {
            sessions,
            injector: Arc::new(injector),
            ..Default::default()
        },
    );
    core.rediscover_workspace();
    core.register_target(&target, Some("t3-live-recipient"), None)
        .await
        .unwrap();
    let registration = core
        .store
        .read(|store| store.registration_for(&target).cloned())
        .unwrap();
    println!(
        "LIVE registered @{} (local Relaycast fixture)",
        registration.name
    );
    relay.seed_agent("t3-live-sender", "agent", json!({}));
    let marker = format!("T3_RELAY_LIVE_{}", crate::relay::store::random_uuid());
    let text = format!("{marker}: This is an inbound delivery acceptance test. Reply T3_RELAY_ACK only. Do not use tools or change any files.");
    let (id, _) = relay.send_dm("t3-live-sender", &registration.name, &text);
    let delivery = Delivery::from_queue_item(&relay.delivery_state(&id).unwrap().item).unwrap();
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(relay.delivery_state(&id).unwrap().state, "acked");
    core.handle_native_fixture(&delivery, &registration).await;
    println!("LIVE delivery {id} acked; repeated Relay delivery settled without resend");
    let (mut connection, thread) = adapter
        .connect_to(&credential, &target)
        .unwrap_or_else(|e| panic!("{e}"));
    let read = connection
        .call(
            "t3_thread_read",
            json!({"threadId":thread,"limit":100,"runLimit":1,"maxCharsPerItem":20000}),
        )
        .unwrap();
    let received = read["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item.to_string().contains(&marker))
        .count();
    assert_eq!(
        received, 1,
        "one message must be present in the real T3 transcript"
    );
    assert_eq!(read["thread"]["createdBy"], "user");
    assert_eq!(read["thread"]["creationSource"], "web");
    assert_eq!(read["thread"]["runtimeMode"], "approval-required");
    println!("LIVE T3 transcript contains exactly one {marker}; user/web origin and approval-required mode preserved");
}
