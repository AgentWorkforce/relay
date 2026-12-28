//! The T3 Code adapter against a fake `/mcp` server on loopback: a real
//! HTTP listener answering MCP the way T3 Code's server does (shapes from
//! pingdotgg/t3code 79af041), with scripted lost and late answers. No T3
//! Code runs.

use super::*;
use crate::relay::spawn::launch::Launch;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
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
    providers: Value,
    thread_status: String,
    ui_threads: Vec<Value>,
    queued_messages: BTreeSet<(String, String)>,
    archived: bool,
    /// Every request is answered with this status, as a refused sign-in.
    status: Option<u16>,
    sse: bool,
    queued: HashMap<String, VecDeque<Behavior>>,
    launched: u64,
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

fn claude_provider() -> Value {
    json!({
        "providerInstanceId": "claude-main",
        "driverKind": "claudeAgent",
        "displayName": "Claude",
        "models": [{"id": "claude-opus"}, {"id": "claude-sonnet", "favorite": true}],
        "canRunChildTask": true,
        "canRunCrossProviderChildTask": true,
        "constraints": [],
    })
}

fn codex_provider() -> Value {
    json!({
        "providerInstanceId": "codex-main",
        "driverKind": "codex",
        "displayName": "Codex",
        "models": [{"id": "gpt-5.5"}],
        "canRunChildTask": true,
        "canRunCrossProviderChildTask": true,
        "constraints": [],
    })
}

impl Fake {
    fn start(project_root: &Path) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(Script {
            version: "0.1.14".into(),
            tools: REQUIRED_TOOLS
                .iter()
                .copied()
                .chain(["t3_thread_list"])
                .map(str::to_string)
                .collect(),
            environment: "env-1".into(),
            projects: vec![json!({
                "id": "project-1",
                "title": "Project",
                "workspaceRoot": project_root.to_string_lossy(),
                "defaultModelSelection": null,
            })],
            providers: json!([codex_provider(), claude_provider()]),
            thread_status: "running".into(),
            ui_threads: Vec::new(),
            queued_messages: BTreeSet::new(),
            archived: false,
            status: None,
            sse: false,
            queued: HashMap::new(),
            launched: 0,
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
        "orchestrator_capabilities" => json!({
            "parentThreadId": null,
            "inheritedProviderInstanceId": null,
            "inheritedModel": null,
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "providers": script.providers,
        }),
        "t3_thread_launch" => {
            // The same clientRequestId is the same thread, as within one
            // T3 Code sign-in.
            let key = arguments["clientRequestId"]
                .as_str()
                .unwrap_or("")
                .to_string();
            script.launched += 1;
            json!({
                "threadId": format!("thread-{key}"),
                "link": format!("https://app.t3.codes/t/{key}"),
                "projectId": arguments["projectId"],
                "modelSelection": arguments["modelSelection"],
                "runId": "run-1",
                "status": "starting",
            })
        }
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
        "t3_thread_interrupt" => json!({
            "threadId": arguments["threadId"],
            "runId": null,
            "status": "interrupt_requested",
        }),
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
    let app_data = root.path().join("app-data");
    let fake = Fake::start(&project);
    let access = Arc::new(Access::new(Some(T3Credential {
        mcp_url: fake.url.clone(),
        token: Secret::new("t3-token"),
        sign_in: "sign-in-1".into(),
        full_access: true,
    })));
    let mut adapter = T3Adapter::with(
        Some(access.clone() as Arc<dyn T3CodeAccess>),
        Arc::new(SystemMcpHttp),
        &app_data,
    );
    adapter.timeout = Duration::from_millis(400);
    World {
        _root: root,
        project,
        app_data,
        fake,
        access,
        adapter,
    }
}

/// A launch with an id no other test uses: owned threads are process-wide.
fn launch_in(directory: &Path) -> Launch {
    Launch {
        harness: ID,
        name: "reviewer".into(),
        text: "Review the diff".into(),
        directory: directory.to_path_buf(),
        full_access: false,
        message_id: crate::relay::store::random_uuid(),
        session_id: crate::relay::store::random_uuid(),
        fork: None,
        account: None,
        model_options: Default::default(),
    }
}

fn launch(world: &World) -> Result<(Launch, Launched, Vec<Target>), LaunchError> {
    let request = launch_in(&world.project);
    let started = Mutex::new(Vec::new());
    let record = |target: &Target, process: Option<SpawnedProcess>| {
        assert!(process.is_none());
        started.lock().unwrap().push(target.clone());
    };
    let launched = world.adapter.launch(&request, &record)?;
    Ok((request, launched, started.into_inner().unwrap()))
}

fn message<'a>(delivery_id: &'a str) -> Message<'a> {
    Message {
        delivery_id,
        message_id: "msg-1",
        text: "hello from relay",
        native: false,
        codex_full_access_cwd: None,
    }
}

fn thread_of(target: &Target) -> String {
    split_target(&target.id).unwrap().1.to_string()
}

#[test]
fn a_launch_starts_a_claude_thread_in_full_access_and_owns_it() {
    let world = world();
    let (request, launched, started) = launch(&world).unwrap();
    let calls = world.fake.tool_calls("t3_thread_launch");
    assert_eq!(calls.len(), 1);
    let arguments = &calls[0].arguments;
    assert_eq!(arguments["runtimeMode"], "full-access");
    assert_eq!(arguments["projectId"], "project-1");
    assert_eq!(arguments["title"], "@reviewer");
    assert_eq!(arguments["message"], "Review the diff");
    assert_eq!(arguments["clientRequestId"], request.message_id.as_str());
    // The favorite model of the Claude provider, never the Codex one listed first.
    assert_eq!(
        arguments["modelSelection"],
        json!({"instanceId": "claude-main", "model": "claude-sonnet"})
    );
    assert!(arguments.get("environmentId").is_none());
    assert_eq!(calls[0].authorization, "Bearer t3-token");
    let methods = world.fake.methods();
    assert_eq!(
        &methods[..3],
        ["initialize", "notifications/initialized", "tools/list"]
    );

    let thread = format!("thread-{}", request.message_id);
    assert_eq!(
        launched.target,
        Target::new(SessionKind::T3, format!("env-1/{thread}"))
    );
    assert!(launched.target.is_valid());
    assert_eq!(launched.process, None);
    assert_eq!(launched.task, TaskHandoff::Confirmed);
    assert_eq!(started, vec![launched.target.clone()]);
    assert!(owns_thread(&thread));
    assert!(world.adapter.alive(&launched.target, None));

    let path = owned_path(&world.app_data);
    let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(file["threads"][0]["thread_id"], thread.as_str());
    assert_eq!(file["threads"][0]["environment_id"], "env-1");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("t3-token"),
        "the credential is never written"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Another adapter on the same app data finds it again.
    let again = T3Adapter::with(None, Arc::new(SystemMcpHttp), &world.app_data);
    assert!(again.alive(&launched.target, None));
}

#[test]
fn a_lost_launch_answer_is_asked_once_more_with_the_same_client_request_id() {
    let world = world();
    world.fake.queue("t3_thread_launch", &[Behavior::Drop]);
    let (request, launched, _) = launch(&world).unwrap();
    let calls = world.fake.tool_calls("t3_thread_launch");
    assert_eq!(calls.len(), 2, "one retry");
    for call in &calls {
        assert_eq!(
            call.arguments["clientRequestId"],
            request.message_id.as_str()
        );
    }
    assert_eq!(calls[0].arguments, calls[1].arguments);
    assert!(owns_thread(&thread_of(&launched.target)));
}

#[test]
fn a_launch_lost_twice_is_in_doubt_and_never_tried_a_third_time() {
    let world = world();
    world.fake.queue(
        "t3_thread_launch",
        &[Behavior::Drop, Behavior::Hang(Duration::from_secs(2))],
    );
    let error = launch(&world).unwrap_err();
    assert!(
        matches!(&error, LaunchError::Failed(reason) if reason.contains("in doubt")),
        "{error:?}"
    );
    assert_eq!(world.fake.tool_calls("t3_thread_launch").len(), 2);
}

#[test]
fn a_lost_launch_answer_is_not_asked_again_under_a_new_sign_in() {
    let world = world();
    world.fake.queue("t3_thread_launch", &[Behavior::Drop]);
    // The person signs in again while the first answer is lost (the launch
    // reads the credential once to start): T3 Code would not know the
    // clientRequestId under the new sign-in.
    *world.access.1.lock().unwrap() = Some((1, "sign-in-2".into()));
    let error = launch(&world).unwrap_err();
    assert!(
        matches!(&error, LaunchError::Failed(reason) if reason.contains("in doubt")),
        "{error:?}"
    );
    assert_eq!(world.fake.tool_calls("t3_thread_launch").len(), 1);
}

#[test]
fn a_t3_code_with_only_codex_is_refused() {
    let world = world();
    world.fake.script().providers = json!([codex_provider()]);
    let error = launch(&world).unwrap_err();
    assert_eq!(error, LaunchError::Unavailable(CLAUDE_ONLY.into()));
    assert!(error.code().contains("double delivery"));
    assert!(world.fake.tool_calls("t3_thread_launch").is_empty());
}

#[test]
fn a_projects_claude_default_is_kept_and_a_codex_default_is_not() {
    let world = world();
    world.fake.script().projects[0]["defaultModelSelection"] =
        json!({"instanceId": "claude-main", "model": "claude-opus"});
    launch(&world).unwrap();
    world.fake.script().projects[0]["defaultModelSelection"] =
        json!({"instanceId": "codex-main", "model": "gpt-5.5"});
    launch(&world).unwrap();
    let models: Vec<Value> = world
        .fake
        .tool_calls("t3_thread_launch")
        .into_iter()
        .map(|call| call.arguments["modelSelection"].clone())
        .collect();
    assert_eq!(
        models,
        vec![
            json!({"instanceId": "claude-main", "model": "claude-opus"}),
            json!({"instanceId": "claude-main", "model": "claude-sonnet"}),
        ]
    );
}

#[test]
fn without_full_access_agreed_or_a_project_nothing_is_launched() {
    let world = world();
    world
        .access
        .set(|credential| credential.full_access = false);
    assert!(
        matches!(launch(&world), Err(LaunchError::Unavailable(reason)) if reason.contains("Full access"))
    );
    world.access.set(|credential| credential.full_access = true);

    let elsewhere = tempfile::tempdir().unwrap();
    let error = world
        .adapter
        .launch(&launch_in(elsewhere.path()), &|_, _| panic!("not started"))
        .unwrap_err();
    assert!(
        matches!(&error, LaunchError::Unavailable(reason) if reason.contains("not a project")),
        "{error:?}"
    );

    let mut fork = launch_in(&world.project);
    fork.fork = Some("other".into());
    assert!(matches!(
        world.adapter.launch(&fork, &|_, _| panic!("not started")),
        Err(LaunchError::Unavailable(_))
    ));
    assert!(world.fake.tool_calls("t3_thread_launch").is_empty());
}

#[test]
fn an_old_server_or_one_missing_a_tool_is_unusable() {
    let world = world();
    assert_eq!(world.adapter.detect(), Installed::Yes);
    world.fake.script().version = "0.1.13".into();
    assert!(
        matches!(launch(&world), Err(LaunchError::Unavailable(reason)) if reason.contains("older than 0.1.14"))
    );
    assert!(
        matches!(world.adapter.detect(), Installed::Unusable(reason) if reason.contains("older"))
    );

    world.fake.script().version = "0.2.0-nightly.3".into();
    world
        .fake
        .script()
        .tools
        .retain(|tool| tool != "t3_thread_interrupt");
    assert!(
        matches!(launch(&world), Err(LaunchError::Unavailable(reason)) if reason.contains("t3_thread_interrupt"))
    );
    assert!(
        matches!(world.adapter.detect(), Installed::Unusable(reason) if reason.contains("t3_thread_interrupt"))
    );
    assert!(world.fake.tool_calls("t3_thread_launch").is_empty());
}

#[test]
fn a_message_is_queued_with_the_delivery_id_as_client_request_id() {
    let world = world();
    let (_, launched, _) = launch(&world).unwrap();
    let outcome = world
        .adapter
        .deliver(&launched.target, &message("delivery-7"));
    assert_eq!(outcome, Some(InjectOutcome::Delivered));
    let sends = world.fake.tool_calls("t3_thread_send");
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].arguments["mode"], "queue");
    assert_eq!(sends[0].arguments["clientRequestId"], "delivery-7");
    assert_eq!(sends[0].arguments["message"], "hello from relay");
    assert_eq!(
        sends[0].arguments["threadId"],
        thread_of(&launched.target).as_str()
    );
    assert!(world.adapter.native_input(&launched.target));
    // Another harness's target is not this facet's to deliver.
    assert_eq!(
        world
            .adapter
            .deliver(&Target::new(SessionKind::Codex, "x"), &message("d")),
        None
    );
}

#[test]
fn a_send_whose_answer_times_out_is_in_doubt_and_never_sent_again() {
    let world = world();
    let (_, launched, _) = launch(&world).unwrap();
    world
        .fake
        .queue("t3_thread_send", &[Behavior::Hang(Duration::from_secs(2))]);
    let outcome = world
        .adapter
        .deliver(&launched.target, &message("delivery-8"));
    assert!(
        matches!(outcome, Some(InjectOutcome::InDoubt(_))),
        "{outcome:?}"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(world.fake.tool_calls("t3_thread_send").len(), 1);

    world.fake.queue("t3_thread_send", &[Behavior::Drop]);
    let outcome = world
        .adapter
        .deliver(&launched.target, &message("delivery-9"));
    assert!(
        matches!(outcome, Some(InjectOutcome::InDoubt(_))),
        "{outcome:?}"
    );
    assert_eq!(world.fake.tool_calls("t3_thread_send").len(), 2);
}

#[test]
fn another_environment_at_the_address_is_refused_and_sent_nothing() {
    let world = world();
    let (_, launched, _) = launch(&world).unwrap();
    world.fake.script().environment = "env-2".into();
    let outcome = world
        .adapter
        .deliver(&launched.target, &message("delivery-10"));
    assert!(
        matches!(&outcome, Some(InjectOutcome::Refused(reason)) if reason.contains("env-2") && reason.contains("env-1")),
        "{outcome:?}"
    );
    assert!(world.fake.tool_calls("t3_thread_send").is_empty());
    // Nor is it watched or stopped there.
    let observed = world.adapter.observe(&[Watched {
        name: "reviewer".into(),
        target: launched.target.clone(),
        process: None,
        alive: true,
    }]);
    assert_eq!(observed[0].process, ProcessLiveness::Unknown);
    assert!(world.adapter.release(&launched.target, None).is_err());
    assert!(world.fake.tool_calls("t3_thread_interrupt").is_empty());
    assert!(world.adapter.alive(&launched.target, None));
}

#[test]
fn a_refused_sign_in_holds_messages_back_without_asking_again() {
    let world = world();
    let (_, launched, _) = launch(&world).unwrap();
    world.fake.script().status = Some(401);
    let outcome = world
        .adapter
        .deliver(&launched.target, &message("delivery-11"));
    assert_eq!(outcome, Some(InjectOutcome::Waiting(SIGN_IN_NEEDED.into())));
    let asked = world.fake.calls().len();
    let outcome = world
        .adapter
        .deliver(&launched.target, &message("delivery-11"));
    assert_eq!(outcome, Some(InjectOutcome::Waiting(SIGN_IN_NEEDED.into())));
    assert_eq!(
        world.fake.calls().len(),
        asked,
        "backing off: nothing asked"
    );

    // Signing in again is a new sign-in, tried at once.
    world.fake.script().status = None;
    world
        .access
        .set(|credential| credential.sign_in = "sign-in-2".into());
    let outcome = world
        .adapter
        .deliver(&launched.target, &message("delivery-11"));
    assert_eq!(outcome, Some(InjectOutcome::Delivered));
    assert_eq!(world.fake.tool_calls("t3_thread_send").len(), 1);
    assert!(SIGN_IN_NEEDED.contains("in doubt stays in doubt"));
}

#[test]
fn a_tool_failure_refuses_the_message_and_a_server_that_is_gone_waits() {
    let world = world();
    let (_, launched, _) = launch(&world).unwrap();
    world.fake.queue(
        "t3_thread_send",
        &[Behavior::Fail("thread_archived", "The thread is archived.")],
    );
    let outcome = world
        .adapter
        .deliver(&launched.target, &message("delivery-12"));
    assert!(
        matches!(&outcome, Some(InjectOutcome::Refused(reason)) if reason.contains("archived")),
        "{outcome:?}"
    );

    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    world
        .access
        .set(|credential| credential.mcp_url = format!("http://127.0.0.1:{port}/mcp"));
    let outcome = world
        .adapter
        .deliver(&launched.target, &message("delivery-13"));
    assert!(
        matches!(outcome, Some(InjectOutcome::Waiting(_))),
        "{outcome:?}"
    );
}

#[test]
fn event_stream_replies_are_read_like_json_ones() {
    let world = world();
    world.fake.script().sse = true;
    let (_, launched, _) = launch(&world).unwrap();
    assert_eq!(
        world
            .adapter
            .deliver(&launched.target, &message("delivery-14")),
        Some(InjectOutcome::Delivered)
    );
}

#[test]
fn observing_reads_the_threads_status() {
    let world = world();
    let (_, launched, _) = launch(&world).unwrap();
    let watched = Watched {
        name: "reviewer".into(),
        target: launched.target.clone(),
        process: None,
        alive: true,
    };
    let observe = |status: &str| {
        world.fake.script().thread_status = status.into();
        world.adapter.observe(std::slice::from_ref(&watched))[0]
    };
    let running = observe("running");
    assert_eq!(running.process, ProcessLiveness::Running);
    assert_eq!(running.work, WorkState::Working);
    assert!(running.turn_in_progress);
    assert_eq!(observe("idle").work, WorkState::Idle);
    assert_eq!(observe("completed").work, WorkState::Idle);
    world.fake.script().archived = true;
    assert_eq!(observe("idle").process, ProcessLiveness::Exited);
    world.fake.script().archived = false;
    world.fake.queue(
        "t3_thread_read",
        &[Behavior::Fail("thread_not_found", "No such thread.")],
    );
    assert_eq!(
        world.adapter.observe(std::slice::from_ref(&watched))[0].process,
        ProcessLiveness::Exited
    );

    assert_eq!(thread_work("waiting", 1), WorkState::Waiting);
    assert_eq!(thread_work("waiting", 0), WorkState::Working);
    assert_eq!(thread_work("preparing", 0), WorkState::Working);
    assert_eq!(thread_work("rolled_back", 0), WorkState::Idle);
    assert_eq!(thread_work("something-new", 0), WorkState::Unknown);
}

#[test]
fn releasing_stops_the_thread_and_hands_it_back() {
    let world = world();
    let (_, launched, _) = launch(&world).unwrap();
    let thread = thread_of(&launched.target);

    world.fake.queue(
        "t3_thread_interrupt",
        &[Behavior::Fail("internal", "Try again.")],
    );
    assert!(world.adapter.release(&launched.target, None).is_err());
    assert!(owns_thread(&thread), "kept until T3 Code confirms");

    world.adapter.release(&launched.target, None).unwrap();
    let interrupts = world.fake.tool_calls("t3_thread_interrupt");
    assert_eq!(interrupts.last().unwrap().arguments["stop"], true);
    assert_eq!(
        interrupts.last().unwrap().arguments["threadId"],
        thread.as_str()
    );
    assert!(!owns_thread(&thread));
    assert!(!world.adapter.alive(&launched.target, None));
    assert!(matches!(
        world
            .adapter
            .deliver(&launched.target, &message("delivery-15")),
        Some(InjectOutcome::Refused(_))
    ));
    let file = std::fs::read_to_string(owned_path(&world.app_data)).unwrap();
    assert!(!file.contains(&thread));
}

#[test]
fn a_restart_finds_only_threads_it_recorded() {
    let world = world();
    let (request, launched, _) = launch(&world).unwrap();
    let intent = |target: Option<Target>| Intent {
        orchestrator: None,
        task_id: None,
        account: None,
        invocation_id: "inv_t1".into(),
        gate_launch: false,
        name: "reviewer".into(),
        harness: ID,
        approval_profile: None,
        approval_profile_defaulted: false,
        codex_full_access: false,
        node_id: "node_desktop_1".into(),
        node_name: "desktop".into(),
        title: "Review".into(),
        base_url: "https://cast.example".into(),
        workspace_key: Secret::new("rk_live_test0000".to_string()),
        workspace_id: None,
        machine_prefix: "desk".into(),
        message_id: request.message_id.clone(),
        session_id: request.session_id.clone(),
        created_ms: 0,
        worker_cwd: None,
        ended: false,
        launch_failed: false,
        register_sent: false,
        agent_id: None,
        token: None,
        requester: None,
        launcher: None,
        target,
        process: None,
        control_url: None,
    };
    assert_eq!(
        world.adapter.find(&intent(Some(launched.target.clone()))),
        Some((launched.target.clone(), None))
    );
    assert_eq!(world.adapter.find(&intent(None)), None);
    let stranger = Target::new(SessionKind::T3, "env-1/thread-unknown");
    assert_eq!(world.adapter.find(&intent(Some(stranger))), None);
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
    assert!(
        matches!(world.adapter.detect(), Installed::Unusable(reason) if reason.contains("loopback"))
    );
    assert!(matches!(launch(&world), Err(LaunchError::Unavailable(_))));
    assert!(world.fake.calls().is_empty());
}

#[test]
fn without_access_t3_code_is_not_offered() {
    let root = tempfile::tempdir().unwrap();
    let adapter = T3Adapter::with(None, Arc::new(SystemMcpHttp), root.path());
    assert_eq!(adapter.detect(), Installed::No);
    let access = Arc::new(Access::new(None));
    let adapter = T3Adapter::with(Some(access), Arc::new(SystemMcpHttp), root.path());
    assert_eq!(adapter.detect(), Installed::No);
    assert!(matches!(
        adapter.launch(&launch_in(root.path()), &|_, _| panic!("not started")),
        Err(LaunchError::Unavailable(_))
    ));
}

#[test]
fn t3_code_is_known_by_id_but_only_registered_where_a_build_opts_in() {
    use crate::relay::harness::{ids, published, HarnessContext, Registry};
    assert_eq!(HarnessId::from_name("t3"), Some(ID));
    assert_eq!(ID.label(), "T3 Code");
    assert_eq!(ID.capability(), "spawn:t3");
    assert!(!ids().contains(&ID));
    assert!(published().iter().all(|descriptor| descriptor.id != "t3"));

    let root = tempfile::tempdir().unwrap();
    let mut cx = HarnessContext::system(
        &BTreeMap::new(),
        root.path(),
        root.path(),
        Arc::new(crate::relay::process::FakeProcesses::default()),
    );
    cx.t3_code = None;
    let registry = Registry::builtin(&cx);
    assert!(registry.get(ID).is_none());
    assert!(registry
        .spawner_of(&Target::new(SessionKind::T3, "env/thread"))
        .is_none());

    cx.t3_code = Some(Arc::new(Access::new(None)));
    let registry = Registry::builtin(&cx);
    assert!(registry.get(ID).is_some());
    assert!(registry
        .spawner_of(&Target::new(SessionKind::T3, "env/thread"))
        .is_some());
}

#[test]
fn ids_versions_and_links() {
    assert!(is_target_id("env-1/thread_2.x:y"));
    for bad in [
        "",
        "env",
        "/thread",
        "env/",
        "env/a/b",
        "env/thread id",
        &format!("env/{}", "x".repeat(129)),
    ] {
        assert!(!is_target_id(bad), "{bad}");
    }
    assert_eq!(parse_version("0.1.14"), Some((0, 1, 14)));
    assert_eq!(parse_version("v0.2.3-nightly.4"), Some((0, 2, 3)));
    assert_eq!(parse_version("1.2"), None);
    assert!(parse_version("0.1.13").unwrap() < VERSION_FLOOR);

    let mut world = world();
    let (_, launched, _) = launch(&world).unwrap();
    world.adapter.windows = false;
    assert!(world
        .adapter
        .open_link(&launched.target)
        .unwrap()
        .starts_with("https://app.t3.codes/"));
    world.adapter.windows = true;
    assert_eq!(
        world.adapter.open_link(&launched.target),
        Err(NO_WINDOWS_LINKS.into())
    );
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
fn discovers_paginated_ui_threads_without_adopting_automation_or_owned_threads() {
    let world = world();
    let (_, spawned, _) = launch(&world).unwrap();
    let mut child = ui_thread("child", "user", "web");
    child["relationshipToParent"] = json!("subagent");
    world.fake.queue("t3_thread_list", &[
        Behavior::Answer(json!({
            "threads": [ui_thread("ui-web", "user", "web"), ui_thread("automation", "agent", "mcp"), child],
            "nextCursor": 100,
        })),
        Behavior::Answer(json!({
            "threads": [ui_thread("ui-mobile", "user", "mobile"), ui_thread(&thread_of(&spawned.target), "user", "web")],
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
    world
        .access
        .set(|credential| credential.full_access = false);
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

#[test]
fn registries_and_the_session_directory_share_spawn_claims() {
    let world = world();
    let mut context = HarnessContext::system(
        &BTreeMap::new(),
        world._root.path(),
        &world.app_data,
        Arc::new(crate::relay::process::FakeProcesses::default()),
    );
    context.t3_code = Some(world.access.clone());
    let directory = T3Adapter::for_context(&context).unwrap();
    let registry = super::super::Registry::builtin(&context);
    let spawn = registry.get(ID).unwrap().spawn().unwrap();
    let launched = spawn
        .launch(&launch_in(&world.project), &|_, _| {})
        .unwrap();
    world.fake.script().ui_threads = vec![ui_thread(&thread_of(&launched.target), "user", "web")];
    assert!(directory.ui_sessions().unwrap().is_empty());
    assert!(directory.alive(&launched.target, None));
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
    assert!(core.activate_new_sessions().await.is_empty());
    assert!(relay.calls("POST", "/v1/agents").is_empty());
    core.store
        .update(|store| store.auto_activate = Some(true))
        .unwrap();
    assert!(core.activate_new_sessions().await.is_empty());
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
    assert!(body.contains(r#""senderThreadId":"ui-remote""#), "{body}");
    assert!(
        body.contains(r#""senderEnvironmentId":"env-remote""#),
        "{body}"
    );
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
    assert!(core.activate_new_sessions().await.is_empty());
    assert!(core
        .store
        .read(|store| store.registration_for(&manual_target).is_some()));
    world.fake.script().status = None;
    world.fake.script().archived = true;
    assert!(core.activate_new_sessions().await.is_empty());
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
