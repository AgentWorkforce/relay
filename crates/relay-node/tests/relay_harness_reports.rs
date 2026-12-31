//! A stock core with two ordinary local rows and an opt-in external report.
//! No actual session, native plugin, or workspace account is needed.
use agent_relay_node::relay::{
    daemon::{self, BoundSocket, Config, Core, Plugins},
    delivery::DeliveryTiming,
    local_methods,
    paths::{self, CorePaths},
    push::PushTiming,
    sessions::{DiscoveredSession, SessionDirectory},
    store::{SessionKind, Target},
};
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

struct Native;
impl SessionDirectory for Native {
    fn sessions(&self) -> Vec<DiscoveredSession> {
        [
            (SessionKind::ClaudeTerminal, "Claude test"),
            (SessionKind::Codex, "Codex test"),
        ]
        .into_iter()
        .map(|(kind, title)| DiscoveredSession {
            target: Target::new(kind, "6f59dcf3-95a7-4bc2-b7dc-006de33cb25a"),
            title: title.into(),
            directory: None,
            updated_at_ms: None,
            live: true,
            holder: None,
            host: None,
        })
        .collect()
    }
}

#[tokio::test]
async fn a_report_coexists_with_a_legacy_directory_and_has_no_authority() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let socket = home.join("run/core.sock");
    let config = Config {
        paths: CorePaths::for_socket(socket.clone()).unwrap(),
        home: home.into(),
        app_data_dir: home.into(),
        env: [
            ("AGENT_RELAY_STATUS_REPORTS".into(), "foo".into()),
            ("RELAYCAST_URL".into(), "http://127.0.0.1:9".into()),
        ]
        .into(),
        version: "0.0.0-test".into(),
        host_name: "test".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: PushTiming::default(),
        delivery_timing: DeliveryTiming::default(),
    };
    let reports = home.join("status-reports");
    std::fs::create_dir_all(&reports).unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let path = reports.join("foo.json");
    std::fs::write(&path,json!({"version":1,"observed_at_ms":now,"sessions":[{"id":"same","title":"Foo","state":"in_progress"}]}).to_string()).unwrap();
    paths::socket_directory(config.paths.directory()).unwrap();
    let bound = BoundSocket::bind(&config.paths).unwrap();
    let (core, signals) = Core::with_plugins(
        config,
        Plugins {
            sessions: Arc::new(Native),
            ..Plugins::default()
        },
    );
    let server = tokio::spawn(daemon::run(core.clone(), bound, signals));
    let wait = |count| {
        let core = core.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(14), async {
                loop {
                    let rows = local_methods::sessions_list(&core).await.sessions;
                    if rows.len() == count {
                        break rows;
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            })
            .await
            .unwrap()
        }
    };
    let rows = wait(3).await;
    let foo = rows
        .iter()
        .find(|row| row.target.kind == SessionKind::External)
        .unwrap();
    assert_eq!(foo.running, Some(false));
    assert!(rows
        .iter()
        .filter(|row| row.target.kind != SessionKind::External)
        .all(|row| row.running == Some(true)));
    assert_eq!(
        foo.work_status.unwrap().state,
        agent_relay_node::relay::session_status::SessionWorkState::InProgress
    );
    assert_eq!(foo.target.id, "report:foo:same");
    assert!(!foo.target.is_valid() && !foo.live && foo.registration.is_none());
    assert!(core.plugins.sessions.find_session(&foo.target).is_none());
    assert_eq!(foo.work_status.unwrap().observed_at_ms, Some(now as i64));
    // For manual compatibility testing only, allow a read-only bridge client
    // to query this temporary test socket. Never invoke an external program.
    if std::env::var_os("RELAY_TEST_WAIT_FOR_BRIDGE_CLIENT").is_some() {
        println!("TEST_SOCKET={}", socket.display());
        tokio::time::sleep(Duration::from_secs(8)).await;
    }
    std::fs::write(path, b"malformed").unwrap();
    let remaining = wait(2).await;
    assert!(remaining
        .iter()
        .all(|r| r.target.kind != SessionKind::External));
    core.request_shutdown();
    server.await.unwrap().unwrap();
}
