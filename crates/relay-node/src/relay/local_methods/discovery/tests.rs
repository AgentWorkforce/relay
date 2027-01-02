use super::*;
use crate::relay::{
    daemon::{Config, Plugins},
    delivery::DeliveryTiming,
    paths::CorePaths,
    push::PushTiming,
    store::SessionKind,
};

fn core(home: &std::path::Path) -> Arc<Core> {
    with_plugins(home, Plugins::default())
}
fn with_plugins(home: &std::path::Path, plugins: Plugins) -> Arc<Core> {
    Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app"),
            env: Default::default(),
            version: "test".into(),
            host_name: "test".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        },
        plugins,
    )
    .0
}
fn row(kind: SessionKind, id: &str) -> DiscoveredSession {
    DiscoveredSession {
        target: Target::new(kind, id),
        title: id.into(),
        directory: None,
        updated_at_ms: None,
        host: None,
        live: true,
        holder: None,
    }
}
fn complete(core: &Arc<Core>, generation: u64, found: Option<Vec<DiscoveredSession>>) {
    publish(
        core,
        Some(SessionPartition::Claude),
        Completed {
            slot: 0,
            started: std::time::Instant::now(),
            generation,
            found,
            inline: None,
            proof: Default::default(),
        },
    );
}

#[test]
fn unavailable_retains_rows_but_authoritative_empty_removes_only_its_domain() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path());
    let codex = row(SessionKind::Codex, "other");
    let claude = row(SessionKind::ClaudeTerminal, "retained");
    core.session_snapshot.lock().unwrap().1 = vec![codex.clone(), claude.clone()];
    complete(&core, 0, None);
    assert_eq!(
        core.session_snapshot.lock().unwrap().1,
        vec![codex.clone(), claude]
    );
    complete(&core, 0, Some(vec![]));
    assert_eq!(core.session_snapshot.lock().unwrap().1, vec![codex]);
}

/// `running` is that a process was found, not that the session is listed:
/// Codex lists its recent threads. A session that runs and cannot take a
/// message yet (a Grok TUI without its leader, an OpenCode window opened
/// before the plugin) stays running.
#[tokio::test]
async fn a_listed_session_runs_unless_its_provider_found_no_process() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path());
    let idle = |kind, id| DiscoveredSession {
        live: false,
        ..row(kind, id)
    };
    let publish = |partition, rows: Vec<DiscoveredSession>, ended: &[&str]| {
        let ended = rows
            .iter()
            .filter(|row| ended.contains(&row.target.id.as_str()))
            .map(|row| row.target.clone())
            .collect();
        publish(
            &core,
            Some(partition),
            Completed {
                slot: 0,
                started: std::time::Instant::now(),
                generation: 0,
                found: Some(rows),
                inline: None,
                proof: crate::relay::sessions::DiscoveryProof {
                    ended,
                    ..Default::default()
                },
            },
        );
    };
    let running = || async {
        let listed = cached_sessions_list(&core).await.sessions;
        listed
            .into_iter()
            .map(|row| (row.target.id, row.running.unwrap()))
            .collect::<std::collections::HashMap<_, _>>()
    };
    publish(
        SessionPartition::Grok,
        vec![idle(SessionKind::GrokOpen, "leaderless")],
        &[],
    );
    publish(
        SessionPartition::OpenCode,
        vec![idle(SessionKind::OpenCodeOpen, "pluginless")],
        &[],
    );
    let threads = || {
        vec![
            idle(SessionKind::Codex, "old"),
            idle(SessionKind::Codex, "held"),
            row(SessionKind::Codex, "live"),
        ]
    };
    publish(SessionPartition::Codex, threads(), &["old"]);
    let found = running().await;
    assert!(!found["old"]);
    for id in ["held", "live", "leaderless", "pluginless"] {
        assert!(found[id], "{id}");
    }
    // Opened again: the same rows, so only `running` tells clients.
    let mut events = core.hub.subscribe();
    publish(SessionPartition::Codex, threads(), &[]);
    assert!(running().await["old"]);
    assert!(events.try_recv().is_ok(), "clients are told");
    // Another provider's pass, or a failed one, says nothing of Codex.
    publish(SessionPartition::Codex, threads(), &["old"]);
    complete(&core, 0, Some(vec![]));
    assert!(!running().await["old"]);
    let codex_fails = || {
        super::publish(
            &core,
            Some(SessionPartition::Codex),
            Completed {
                slot: 0,
                started: std::time::Instant::now(),
                generation: 0,
                found: None,
                inline: None,
                proof: Default::default(),
            },
        )
    };
    codex_fails();
    assert!(!running().await["old"], "one failed read changes nothing");
    // Once its reads have failed for long enough, nobody knows.
    for at in core.session_snapshot.ended.lock().unwrap().values_mut() {
        *at -= crate::relay::session_status::TTL;
    }
    codex_fails();
    assert!(running().await["old"]);
    publish(SessionPartition::Codex, threads(), &["old"]);
    assert!(!running().await["old"], "shown again");
}

#[test]
fn a_launch_or_registration_generation_rejects_an_older_partition_result() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path());
    let launched = row(SessionKind::ClaudeTerminal, "just-launched");
    *core.session_snapshot.lock().unwrap() = (1, vec![launched.clone()]);
    complete(&core, 0, Some(vec![]));
    assert_eq!(core.session_snapshot.lock().unwrap().1, vec![launched]);
    complete(&core, 1, Some(vec![]));
    assert!(core.session_snapshot.lock().unwrap().1.is_empty());
}

#[test]
fn a_partition_cannot_publish_or_erase_another_providers_target() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path());
    let codex = row(SessionKind::Codex, "other");
    core.session_snapshot.lock().unwrap().1 = vec![codex.clone()];
    let claude = row(SessionKind::ClaudeTerminal, "new");
    complete(
        &core,
        0,
        Some(vec![row(SessionKind::Codex, "foreign"), claude.clone()]),
    );
    assert_eq!(core.session_snapshot.lock().unwrap().1, vec![codex, claude]);
}

#[test]
fn timestamp_only_updates_keep_the_current_presentation_and_order() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path());
    let codex = row(SessionKind::Codex, "other");
    let mut claude = row(SessionKind::ClaudeTerminal, "same");
    core.session_snapshot.lock().unwrap().1 = vec![claude.clone(), codex.clone()];
    claude.updated_at_ms = Some(42);
    complete(&core, 0, Some(vec![claude.clone()]));
    assert_eq!(core.session_snapshot.lock().unwrap().1, vec![claude, codex]);
}

/// A provider whose answer waits for the test.
struct Held {
    asked: std::sync::atomic::AtomicBool,
    answer: Mutex<std::sync::mpsc::Receiver<()>>,
}
impl crate::relay::sessions::SessionDirectory for Held {
    fn sessions(&self) -> Vec<DiscoveredSession> {
        self.asked.store(true, SeqCst);
        // Later passes find the sender gone and do not wait.
        let _ = self.answer.lock().unwrap().recv();
        vec![row(SessionKind::ClaudeTerminal, "slow")]
    }
}
fn held(home: &std::path::Path) -> (Arc<Held>, Arc<Core>, std::sync::mpsc::Sender<()>) {
    let (answer, waiting) = std::sync::mpsc::channel();
    let provider = Arc::new(Held {
        asked: Default::default(),
        answer: Mutex::new(waiting),
    });
    let core = with_plugins(
        home,
        Plugins {
            sessions: provider.clone(),
            ..Default::default()
        },
    );
    (provider, core, answer)
}
/// Without the clock, which one of the tests has stopped.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(20), "{what}");
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[tokio::test]
async fn a_list_is_said_to_be_complete_only_with_every_providers_sessions() {
    let home = tempfile::tempdir().unwrap();
    let (provider, core, answer) = held(home.path());
    let watching = tokio::spawn(super::super::watch(core.clone()));
    // From the first moment, before the watch has run at all.
    assert!(cached_sessions_list(&core).await.discovering);
    until("it is asked", || provider.asked.load(SeqCst)).await;
    assert!(cached_sessions_list(&core).await.discovering);
    drop(answer);
    let listed = loop {
        let listed = cached_sessions_list(&core).await;
        if !listed.discovering {
            break listed;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    assert_eq!(listed.sessions.len(), 1);
    watching.abort();
}

#[tokio::test(start_paused = true)]
async fn a_provider_that_hangs_holds_the_first_list_only_so_long() {
    let home = tempfile::tempdir().unwrap();
    let (provider, core, answer) = held(home.path());
    let watching = tokio::spawn(super::super::watch(core.clone()));
    until("it is asked", || provider.asked.load(SeqCst)).await;
    tokio::time::advance(FIRST_PASS_LIMIT - Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(cached_sessions_list(&core).await.discovering);
    tokio::time::advance(Duration::from_secs(2)).await;
    until("it stops waiting", || {
        !core.session_snapshot.discovering.load(SeqCst)
    })
    .await;
    assert!(cached_sessions_list(&core).await.sessions.is_empty());
    drop(answer);
    until("the late sessions follow", || {
        core.session_snapshot.lock().unwrap().1.len() == 1
    })
    .await;
    watching.abort();
}

#[tokio::test]
async fn session_status_reaches_the_existing_wire_without_registration_or_provider_io_on_read() {
    use crate::relay::{
        session_status::{SessionWorkSource, SessionWorkState, WorkObservation},
        sessions::SessionDirectory,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Provider(AtomicUsize);
    impl SessionDirectory for Provider {
        fn sessions(&self) -> Vec<DiscoveredSession> {
            vec![row(SessionKind::ClaudeTerminal, "unregistered")]
        }
        fn work_observations(
            &self,
            targets: &[Target],
        ) -> std::collections::HashMap<Target, WorkObservation> {
            self.0.fetch_add(1, Ordering::Relaxed);
            targets
                .iter()
                .map(|target| {
                    (
                        target.clone(),
                        WorkObservation {
                            state: SessionWorkState::Working,
                            source: SessionWorkSource::ClaudeRegistry,
                        },
                    )
                })
                .collect()
        }
    }
    let home = tempfile::tempdir().unwrap();
    let provider = Arc::new(Provider(AtomicUsize::new(0)));
    let core = with_plugins(
        home.path(),
        Plugins {
            sessions: provider.clone(),
            ..Default::default()
        },
    );
    let watch = tokio::spawn(watch(core.clone()));
    let rpc = || super::super::call(&core, "sessions.list", json!({}));
    let mut first = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let result = rpc().await.unwrap().unwrap();
            if result["sessions"][0]["work_status"]["state"] == "working" {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let previous = first["sessions"][0]["work_status"].clone();
    assert_eq!(previous["source"], "claude_registry");
    assert_eq!(previous["stale"], false);
    assert!(first["sessions"][0]["registration"].is_null());
    assert_eq!(first["sessions"][0]["running"], true);
    assert_eq!(
        rpc().await.unwrap().unwrap()["sessions"][0]["work_status"],
        previous
    );
    assert_eq!(provider.0.load(Ordering::Relaxed), 1);
    let shape = sessions_shape(&first);
    first["sessions"][0]["work_status"]["observed_at_ms"] = json!(42);
    assert_eq!(shape, sessions_shape(&first));
    first["sessions"][0]["work_status"]["state"] = json!("idle");
    assert_ne!(shape, sessions_shape(&first));
    first["sessions"][0]
        .as_object_mut()
        .unwrap()
        .remove("work_status");
    let legacy: LocalSessions = serde_json::from_value(first).unwrap();
    assert!(legacy.sessions[0].work_status.is_none());
    core.request_shutdown();
    watch.await.unwrap();
}

#[tokio::test]
async fn navigation_rechecks_the_exact_visible_claude_process_and_desktop_identity() {
    use crate::relay::{
        local::{LocalConfig, LocalSessions},
        process::{FakeProcess, FakeProcesses},
        session_status::SessionWorkState,
        sessions::SessionDirectory,
    };
    let home = tempfile::tempdir().unwrap();
    let mut config = LocalConfig::from_env(&|_| None, home.path());
    config.claude.app_sessions = Some(home.path().join("local-agent-mode-sessions"));
    let folder = home.path().join("claude-code-sessions/org/account");
    std::fs::create_dir_all(&folder).unwrap();
    let table = Arc::new(FakeProcesses::default());
    let uid = config.uid;
    let session = row(
        SessionKind::ClaudeTerminal,
        "11111111-2222-3333-4444-555555555555",
    );
    let id = &session.target.id;
    let records = config.claude.registry();
    std::fs::create_dir_all(&records).unwrap();
    let record = |pid, entry| {
        std::fs::write(
            records.join(format!("{pid}.json")),
            json!({
                "sessionId":id,"pid":pid,"procStart":42,"kind":"interactive",
                "entrypoint":entry,"status":"busy","messagingSocketPath":"/tmp/test.sock"
            })
            .to_string(),
        )
        .unwrap();
    };
    record(501, "cli");
    let terminal = FakeProcess {
        uid,
        start: 42,
        arguments: vec!["claude".into()],
        has_terminal: true,
        terminal_path: Some("/dev/ttys007".into()),
        ..Default::default()
    };
    table.insert(501, terminal.clone());
    let local = Arc::new(LocalSessions::new(config, table.clone()));
    let core = with_plugins(
        home.path(),
        Plugins {
            sessions: local.clone(),
            ..Default::default()
        },
    );
    let lookup = || {
        super::super::call(
            &core,
            "sessions.navigation",
            json!({"target":session.target}),
        )
    };
    assert_eq!(lookup().await.unwrap().unwrap()["action"], "unavailable");
    core.session_snapshot.lock().unwrap().1 = vec![session.clone()];
    let plan = lookup().await.unwrap().unwrap();
    assert_eq!(plan["action"], "focus_terminal");
    assert_eq!(plan["runtime"], "claude-terminal");
    assert_eq!(plan["process_start"], 42);
    assert_eq!(plan["pid"], 501);
    assert_eq!(plan["tty"], "/dev/ttys007");
    assert!(plan["url"].is_null());
    // `sessions.surfaces` says the same, so nobody needs to ask both.
    let surfaces = || async {
        let params = json!({"source": "claude", "session_id": id});
        super::super::call(&core, "sessions.surfaces", params)
            .await
            .unwrap()
            .unwrap()["surfaces"][0]
            .clone()
    };
    let focus = surfaces().await;
    assert_eq!(focus["kind"], "focus");
    assert_eq!(
        focus["focus"],
        json!({"runtime": "claude-terminal", "pid": 501, "process_start": 42,
               "tty": "/dev/ttys007"})
    );
    assert!(focus.get("url").is_none());
    table.insert(
        501,
        FakeProcess {
            start: 43,
            ..terminal.clone()
        },
    );
    assert_eq!(lookup().await.unwrap().unwrap()["action"], "unavailable");
    table.insert(
        500,
        FakeProcess {
            uid,
            parent: 1,
            executable: Some("/Applications/Claude.app/Contents/MacOS/Claude".into()),
            ..Default::default()
        },
    );
    table.insert(
        501,
        FakeProcess {
            uid,
            parent: 500,
            start: 42,
            arguments: vec![
                "claude".into(),
                "--input-format".into(),
                "stream-json".into(),
            ],
            ..Default::default()
        },
    );
    record(501, "claude-desktop");
    assert_eq!(lookup().await.unwrap().unwrap()["action"], "unavailable");
    let metadata = |key: &str, archived: bool| {
        std::fs::write(
            folder.join(format!("{key}.json")),
            json!({"cliSessionId":id,"sessionId":key,"isArchived":archived}).to_string(),
        )
        .unwrap();
    };
    metadata("local_exact", false);
    metadata("local_other", true);
    let plan = lookup().await.unwrap().unwrap();
    assert_eq!(plan["runtime"], "claude-desktop-local");
    assert!(plan["tty"].is_null());
    assert_eq!(plan["url"], "claude://code/continue?session=local_exact");
    let focus = surfaces().await;
    assert_eq!(focus["url"], plan["url"]);
    assert_eq!(focus["focus"]["runtime"], plan["runtime"]);
    assert_eq!(focus["focus"]["pid"], plan["pid"]);
    assert_eq!(
        local.work_observations(std::slice::from_ref(&session.target))[&session.target].state,
        SessionWorkState::Working
    );
    metadata("local_other", false);
    assert_eq!(lookup().await.unwrap().unwrap()["action"], "unavailable");
    record(502, "cli");
    table.insert(502, terminal);
    assert_eq!(lookup().await.unwrap().unwrap()["action"], "unavailable");
    assert_eq!(
        local.work_observations(std::slice::from_ref(&session.target))[&session.target].state,
        SessionWorkState::Unknown
    );
    let foreign = super::super::call(
        &core,
        "sessions.navigation",
        json!({"target":Target::new(SessionKind::Codex,id)}),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(foreign["action"], "unavailable");
}

#[tokio::test]
async fn navigation_distinguishes_codex_cli_app_and_shared_or_ambiguous_owners() {
    use crate::relay::{
        codex::processes::tests::{
            codex_process, process, trusted_table, writer, OTHER, SESSION, UID,
        },
        local::{LocalConfig, LocalSessions},
        process::FakeProcess,
    };
    let home = tempfile::tempdir().unwrap();
    let mut config = LocalConfig::from_env(&|_| None, home.path());
    config.uid = UID;
    let lock = |id: &str| writer(&home.path().join(".codex"), id);
    let table = Arc::new(trusted_table());
    let core = with_plugins(
        home.path(),
        Plugins {
            sessions: Arc::new(LocalSessions::new(config, table.clone())),
            ..Default::default()
        },
    );
    let session = row(SessionKind::Codex, SESSION);
    core.session_snapshot.lock().unwrap().1 = vec![session.clone()];
    let lookup = || {
        super::super::call(
            &core,
            "sessions.navigation",
            json!({"target":session.target}),
        )
    };
    let terminal = FakeProcess {
        open_files: vec![lock(SESSION)],
        has_terminal: true,
        ..codex_process(5, &["codex"])
    };
    table.insert(501, terminal.clone());
    let plan = lookup().await.unwrap().unwrap();
    assert_eq!(plan["action"], "focus_terminal");
    assert_eq!(plan["runtime"], "codex-terminal");
    table.insert(
        501,
        FakeProcess {
            open_files: vec![lock(SESSION)],
            ..codex_process(6, &["codex", "app-server"])
        },
    );
    assert_eq!(lookup().await.unwrap().unwrap()["action"], "unavailable");
    let executable = std::path::PathBuf::from("/Applications/Codex.app/Contents/Resources/codex");
    table.trust(executable.clone());
    table.insert(
        500,
        FakeProcess {
            executable: Some("/Applications/Codex.app/Contents/MacOS/Codex".into()),
            ..process(1, 2)
        },
    );
    let server = FakeProcess {
        parent: 500,
        executable: Some(executable),
        open_files: vec![lock(SESSION), lock(OTHER)],
        ..codex_process(7, &["codex", "app-server"])
    };
    table.insert(501, server.clone());
    let plan = lookup().await.unwrap().unwrap();
    assert_eq!(plan["runtime"], "codex-desktop");
    assert_eq!(plan["url"], format!("codex://threads/{SESSION}"));
    table.insert(502, terminal);
    assert_eq!(lookup().await.unwrap().unwrap()["action"], "unavailable");
    table.insert(502, FakeProcess::default());
    table.insert(
        501,
        FakeProcess {
            open_files: vec![lock(OTHER)],
            ..server
        },
    );
    assert_eq!(lookup().await.unwrap().unwrap()["action"], "unavailable");
}
