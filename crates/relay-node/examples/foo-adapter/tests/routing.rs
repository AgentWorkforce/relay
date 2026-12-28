//! Consumer-only proof. Run a real Relay core with a temporary socket and an
//! empty process table. No installed harness, network account, or app needed.
use agent_relay_node::relay::{
    codex::{CodexConfig, CodexRouter, SystemCodexRoutes},
    daemon::{self, BoundSocket, Config, Core, Plugins},
    delivery::DeliveryTiming,
    harness::{self, extension, HarnessContext, HarnessId, Registry},
    inject::{InjectOutcome, Injector},
    local::{LocalConfig, LocalInjector, LocalSessions},
    outbound::ServingPath,
    paths::{self, CorePaths},
    process::{CommandLine, ProcessInfo, ProcessTable, StartClock},
    protocol::BRIDGE_VERSION,
    push::PushTiming,
    session_status::Requests,
    sessions::SessionDirectory,
    spawn::{
        launch::{Launch, RegistrySpawner, Spawner},
        observe::{Observe, RegistryObserver, Watched},
        wire::{self, Invoke},
    },
    state::ProcessLiveness,
    store::{SessionKind, Target},
    transport::CoreStream,
};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Empty;
impl ProcessTable for Empty {
    fn process(&self, _: i32) -> Option<ProcessInfo> {
        None
    }
    fn all_pids(&self) -> Vec<i32> {
        vec![]
    }
    fn executable(&self, _: i32) -> Option<PathBuf> {
        None
    }
    fn is_trusted_codex(&self, _: &Path) -> bool {
        false
    }
    fn command_line(&self, _: i32) -> CommandLine {
        CommandLine::default()
    }
    fn open_files(&self, _: i32) -> Vec<PathBuf> {
        vec![]
    }
    fn cwd(&self, _: i32) -> Option<PathBuf> {
        None
    }
    fn start_clock(&self) -> StartClock {
        StartClock::Ticks
    }
}

async fn list(socket: &Path) -> Value {
    let (read, mut write) = CoreStream::connect(socket).await.unwrap().into_split();
    let mut lines = BufReader::new(read).lines();
    for (id, method, params) in [
        (1, "hello", json!({"bridge_version":BRIDGE_VERSION})),
        (2, "sessions.list", json!({})),
    ] {
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let response: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            if response["id"] == id {
                assert!(response.get("error").is_none(), "{response}");
                if id == 2 {
                    return response["result"]["sessions"].clone();
                }
                break;
            }
        }
    }
    unreachable!()
}

#[tokio::test]
async fn linked_foo_routes_through_ordinary_relay_registries_and_rpc() {
    tokio::time::timeout(Duration::from_secs(35), exercise())
        .await
        .expect("daemon response");
}

async fn exercise() {
    assert!(HarnessId::from_name("foo").is_none());
    assert!(extension::install(&[foo_adapter::FOO, foo_adapter::FOO]).is_err());
    extension::install(&[foo_adapter::FOO]).unwrap();
    assert!(extension::install(&[foo_adapter::FOO]).is_err());
    let foo = HarnessId::from_name("foo").unwrap();
    assert!(foo.target("other:1").is_none());
    assert!(harness::published().iter().any(|h| h.id == "foo"));
    let frame = json!({"type":"action.invoke","action":"spawn:foo","invocation_id":"i","input":{"name":"worker","task":"first"}});
    assert!(matches!(wire::invoke(&frame).unwrap().unwrap(),Invoke::Spawn(s) if s.harness==foo));
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let socket = home.join("run/core.sock");
    let data = home.join("app-data");
    let config = Config {
        paths: CorePaths::for_socket(socket.clone()).unwrap(),
        home: home.into(),
        app_data_dir: data.clone(),
        env: [
            ("RELAYCAST_URL".into(), "http://127.0.0.1:9".into()),
            ("AGENT_RELAY_STATUS_REPORTS".into(), "foo,bar".into()),
        ]
        .into(),
        version: "0.0.0-test".into(),
        host_name: "test".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: PushTiming::default(),
        delivery_timing: DeliveryTiming::default(),
    };
    let table = Arc::new(Empty);
    let registry = Registry::builtin(&HarnessContext::system(
        &config.env,
        home,
        &data,
        table.clone(),
    ));
    let observer = RegistryObserver(registry.clone());
    let spawn = Arc::new(RegistrySpawner(registry));
    assert!(spawn.available().contains(&foo));
    let local = LocalConfig::from_env(&|_| None, home);
    let sessions = Arc::new(LocalSessions::new(local.clone(), table.clone()));
    let routes = Arc::new(SystemCodexRoutes::new(
        CodexConfig::from_env(&|_| None, home),
        table.clone(),
        local.uid,
    ));
    let injector = Arc::new(LocalInjector::new(
        local,
        table,
        CodexRouter::new(routes),
        ServingPath::default(),
    ));
    let target = foo.target("same").unwrap();
    assert!(target.is_valid());
    let launched = spawn
        .launch(
            &Launch {
                harness: foo,
                model_options: Default::default(),
                name: "worker".into(),
                text: "first".into(),
                directory: home.into(),
                full_access: false,
                message_id: "m".into(),
                session_id: "same".into(),
                fork: None,
                account: None,
            },
            &|t, _| assert_eq!(t, &target),
        )
        .unwrap();
    assert_eq!(launched.target, target);
    assert_eq!(
        observer.observe(&[Watched {
            name: "worker".into(),
            target: target.clone(),
            process: None,
            alive: true
        }])[0]
            .process,
        ProcessLiveness::Running
    );
    assert_eq!(sessions.find_session(&target).unwrap().target, target);
    assert_eq!(
        injector
            .messaging()
            .harness_for(&target)
            .unwrap()
            .runtime_id(),
        "foo"
    );
    assert!(matches!(
        injector.inject(&target, "m2", "second"),
        InjectOutcome::Delivered
    ));
    for id in ["other:same", "report:foo:same", "foo:bad:extra"] {
        let alien = Target::new(SessionKind::External, id);
        assert!(!alien.is_valid());
        assert!(sessions.find_session(&alien).is_none());
        assert!(matches!(
            injector.inject(&alien, "m3", "never"),
            InjectOutcome::Refused(_)
        ));
    }
    assert_eq!(foo_adapter::messages(&target), ["first", "second"]);
    assert_eq!(
        injector
            .messaging()
            .harness_for(&Target::new(SessionKind::Codex, "same"))
            .unwrap()
            .runtime_id(),
        "codex"
    );
    let reports = data.join("status-reports");
    std::fs::create_dir_all(&reports).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    for name in ["foo", "bar"] {
        std::fs::write(
            reports.join(format!("{name}.json")),
            json!({"version":1,"observed_at_ms":now,
            "sessions":[{"id":"same","title":"Reported","state":"in_progress"}]})
            .to_string(),
        )
        .unwrap();
    }
    paths::socket_directory(config.paths.directory()).unwrap();
    let bound = BoundSocket::bind(&config.paths).unwrap();
    let stock = data.join("injectable-agents.json");
    std::fs::write(&stock, b"{}").unwrap();
    let (core, signals) = Core::with_plugins(
        config,
        Plugins {
            sessions,
            injector,
            spawner: spawn.clone(),
            ..Plugins::default()
        },
    );
    assert!(data.join("injectable-agents.linked.json").is_file());
    assert_eq!(std::fs::read(&stock).unwrap(), b"{}");
    let task = tokio::spawn(daemon::run(core.clone(), bound, signals));
    let state = |rows: &Value, id: &str| {
        rows.as_array()
            .unwrap()
            .iter()
            .find(|r| r["target"]["id"] == id)
            .map(|r| r["work_status"]["state"].clone())
            .unwrap_or_default()
    };
    loop {
        let rows = list(&socket).await;
        if state(&rows, "foo:same") == "idle"
            && state(&rows, "report:foo:same") == "in_progress"
            && state(&rows, "report:bar:same") == "in_progress"
        {
            for row in rows
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["target"]["id"].as_str().unwrap().starts_with("report:"))
            {
                assert_eq!(row["live"], false);
                assert!(row["registration"].is_null());
                assert_eq!(row["work_status"]["observed_at_ms"], now);
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    foo_adapter::update_pending(
        &target,
        Requests {
            approval: true,
            input: true,
        },
    );
    let rows = list(&socket).await;
    assert_eq!(state(&rows, "foo:same"), "waiting_for_approval");
    assert_eq!(state(&rows, "report:foo:same"), "in_progress");
    foo_adapter::update_pending(
        &target,
        Requests {
            approval: false,
            input: true,
        },
    );
    assert_eq!(state(&list(&socket).await, "foo:same"), "needs_input");
    spawn.release(&target, None).unwrap();
    assert!(!spawn.alive(&target, None));
    assert!(core.plugins.sessions.find_session(&target).is_none());
    while !state(&list(&socket).await, "foo:same").is_null() {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    core.request_shutdown();
    task.await.unwrap().unwrap();
}
