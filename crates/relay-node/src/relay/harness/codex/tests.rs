use super::*;
use crate::relay::codex::app_server::tests::{server_frame, FakeAppServer};
use crate::relay::codex::runner::tests::FakeRunner;
use crate::relay::process::{FakeProcess, FakeProcesses};
use serde_json::json;

const THREAD: &str = "01a1235e-70e1-7cb1-8619-e2c8bf3bdb7b";

fn adapter(codex: CodexConfig, runner: Arc<dyn CodexRunner>) -> CodexAdapter {
    CodexAdapter {
        codex,
        table: Arc::new(FakeProcesses::default()),
        uid: 501,
        runner,
        systemd_run: None,
        homes: crate::relay::codex_dirs::CodexHomes::default(),
        index: crate::relay::local::CodexHomeIndex::default(),
    }
}

fn config(home: &Path) -> CodexConfig {
    let env = |key: &str| (key == "PATH").then(|| "/usr/bin".to_string());
    CodexConfig::from_env(&env, home)
}

/// An app-server thread is not an interactive session, so the session list
/// skips it. A fork still copies it, and never an archived one.
#[test]
fn a_fork_reads_an_unarchived_thread_of_any_source() {
    let home = tempfile::tempdir().unwrap();
    let directory = if cfg!(windows) {
        r"C:\work\repo"
    } else {
        "/work/repo"
    };
    let codex_home = home.path().join(".codex");
    std::fs::create_dir_all(&codex_home).unwrap();
    let db = rusqlite::Connection::open(codex_home.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "create table threads (id text, name text, title text, cwd text, updated_at integer, archived integer, source text, rollout_path text)",
    )
    .unwrap();
    let insert = |id: &str, archived: i64| {
        db.execute(
            "insert into threads values (?1, '', 'Work', ?2, 1, ?3, 'appServer', null)",
            (id, directory, archived),
        )
        .unwrap();
    };
    let live = "10000000-0000-0000-0000-000000000010";
    let archived = "10000000-0000-0000-0000-000000000011";
    insert(live, 0);
    insert(archived, 1);
    drop(db);
    let codex = config(home.path());
    let adapter = adapter(codex.clone(), Arc::new(FakeRunner::default()));
    assert_eq!(
        adapter
            .fork_directory(&Target::new(SessionKind::Codex, live))
            .as_deref(),
        Some(Path::new(directory))
    );
    assert!(adapter
        .fork_directory(&Target::new(SessionKind::Codex, archived))
        .is_none());
    assert!(threads::read_one(&codex, live).is_none());
}

fn launch(home: &Path) -> Launch {
    Launch {
        model_options: Default::default(),
        harness: ID,
        name: "w1".into(),
        text: "hi".into(),
        directory: home.to_path_buf(),
        full_access: true,
        message_id: "m1".into(),
        session_id: "s1".into(),
        fork: None,
        account: None,
    }
}

#[test]
fn codex_is_offered_only_where_its_daemon_can_run() {
    let home = tempfile::tempdir().unwrap();
    let mut codex = config(home.path());
    let system = |codex: CodexConfig| adapter(codex, Arc::new(SystemRunner));
    codex.executable = None;
    assert_eq!(system(codex.clone()).detect(), Installed::No);
    // Installed through npm or a version manager only: no daemon.
    codex.executable = Some(PathBuf::from("/usr/bin/true"));
    assert_eq!(
        system(codex.clone()).detect(),
        Installed::Unusable(CODEX_NO_DAEMON.into())
    );
    let refused = system(codex.clone()).launch(&launch(home.path()), &|_, _| {});
    assert!(matches!(&refused, Err(LaunchError::Unavailable(reason)) if reason == CODEX_NO_DAEMON));
    let (package, standalone) = if cfg!(windows) {
        (
            "packages/app-server-daemon/current/bin/codex.exe",
            "packages/standalone/current/codex.exe",
        )
    } else {
        (
            "packages/app-server-daemon/current/bin/codex",
            "packages/standalone/current/codex",
        )
    };
    for layout in [
        "app-server-control/app-server-control.sock",
        package,
        standalone,
    ] {
        let codex_home = tempfile::tempdir().unwrap();
        // A managed binary counts once it can run, as the starter needs.
        install_codex(codex_home.path(), layout);
        let mut codex = codex.clone();
        codex.home = codex_home.path().to_path_buf();
        assert_eq!(system(codex).detect(), Installed::Yes, "{layout}");
    }
    // A managed package file that cannot run is not offered: the starter
    // would skip it and fall back to the older command-line Codex.
    #[cfg(unix)]
    {
        let codex_home = tempfile::tempdir().unwrap();
        let file = codex_home
            .path()
            .join("packages/app-server-daemon/current/bin/codex");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        let mut codex = codex.clone();
        codex.home = codex_home.path().to_path_buf();
        assert_eq!(
            system(codex).detect(),
            Installed::Unusable(CODEX_NO_DAEMON.into())
        );
    }
}

fn install_codex(home: &Path, relative: &str) -> PathBuf {
    let path = home.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

/// codex-cli 0.154, installed through a version manager, exits `daemon start`
/// when the home has `packages/app-server-daemon` and no `packages/standalone`.
/// The proxy then closes and the spawn fails (`spawn_failed`).
#[test]
fn spawn_starts_the_managed_package_not_the_older_cli() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let (package_rel, standalone_rel, cli, tui) = if cfg!(windows) {
        (
            "packages/app-server-daemon/current/bin/codex.exe",
            "packages/standalone/current/codex.exe",
            PathBuf::from(r"C:\cli\codex.exe"),
            PathBuf::from(r"C:\tui\codex.exe"),
        )
    } else {
        (
            "packages/app-server-daemon/current/bin/codex",
            "packages/standalone/current/codex",
            PathBuf::from("/usr/local/bin/codex"),
            PathBuf::from("/opt/tui/codex"),
        )
    };
    let package = install_codex(home, package_rel);
    let standalone = install_codex(home, standalone_rel);
    assert_eq!(managed_daemon_executable(home), Some(package.clone()));
    // The standalone installer is used when it is the only managed package.
    std::fs::remove_file(&package).unwrap();
    assert_eq!(managed_daemon_executable(home), Some(standalone.clone()));
    let package = install_codex(home, package_rel);

    let mut codex = config(home);
    codex.home = home.to_path_buf();
    codex.executable = Some(cli.clone());
    let table = Arc::new(FakeProcesses::default());
    table.trust(tui.clone());
    table.insert(
        7,
        FakeProcess {
            uid: 501,
            executable: Some(tui.clone()),
            arguments: vec!["codex".into()],
            ..FakeProcess::default()
        },
    );
    let runner = Arc::new(FakeRunner::default());
    let launched = CodexAdapter {
        codex: codex.clone(),
        table: table.clone(),
        uid: 501,
        runner: runner.clone(),
        systemd_run: None,
        homes: crate::relay::codex_dirs::CodexHomes::default(),
        index: crate::relay::local::CodexHomeIndex::default(),
    }
    .launch(&launch(home), &|_, _| {});
    assert!(launched.is_err(), "no app-server was scripted");
    let runs = runner.runs.lock().unwrap();
    assert_eq!(runs[0].0, package);
    assert_eq!(
        runs[0].1,
        vec!["app-server".to_string(), "daemon".into(), "start".into()]
    );
    assert_eq!(
        runner.proxies.lock().unwrap().as_slice(),
        &[package.clone()]
    );
    assert_ne!(&runs[0].0, &cli);
    assert_ne!(runner.proxies.lock().unwrap()[0], tui);

    let live = PathBuf::from(if cfg!(windows) {
        r"C:\live\codex.exe"
    } else {
        "/live/codex"
    });
    table.trust(live.clone());
    table.insert(
        8,
        FakeProcess {
            uid: 501,
            executable: Some(live.clone()),
            arguments: vec![
                "codex".into(),
                "app-server".into(),
                "--listen".into(),
                "unix://".into(),
            ],
            // Its daemon runs in this home: its binary speaks the proxy.
            environment: [(
                "CODEX_HOME".to_string(),
                codex.home.to_string_lossy().into_owned(),
            )]
            .into(),
            ..FakeProcess::default()
        },
    );
    let runner = Arc::new(FakeRunner::default());
    let systemd = PathBuf::from(if cfg!(windows) {
        r"C:\Windows\systemd-run.exe"
    } else {
        "/usr/bin/systemd-run"
    });
    let _ = CodexAdapter {
        codex,
        table,
        uid: 501,
        runner: runner.clone(),
        systemd_run: Some(systemd.clone()),
        homes: crate::relay::codex_dirs::CodexHomes::default(),
        index: crate::relay::local::CodexHomeIndex::default(),
    }
    .launch(&launch(home), &|_, _| {});
    let runs = runner.runs.lock().unwrap();
    assert_eq!(runs[0].0, systemd);
    assert!(
        runs[0]
            .1
            .iter()
            .any(|argument| argument == &package.to_string_lossy()),
        "the scope must start the package, not the CLI: {:?}",
        runs[0].1
    );
    assert!(runs[0]
        .1
        .iter()
        .all(|argument| argument != &cli.to_string_lossy()));
    assert_eq!(runner.proxies.lock().unwrap().as_slice(), &[live]);
}

#[test]
fn a_codex_thread_whose_first_turn_is_refused_is_archived() {
    let home = tempfile::tempdir().unwrap();
    let mut codex = config(home.path());
    codex.executable = Some(PathBuf::from("/usr/bin/true"));
    let socket = codex
        .home
        .join("app-server-control/app-server-control.sock");
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    std::fs::write(&socket, "").unwrap();
    let answer = |request: &serde_json::Value, result: serde_json::Value| {
        Some(server_frame(
            &serde_json::json!({"id": request["id"], "result": result}),
        ))
    };
    let starting = FakeAppServer::new(move |request| match request["method"].as_str() {
        Some("config/read") => answer(request, serde_json::json!({"config": {}})),
        Some("thread/start") => answer(request, serde_json::json!({"thread": {"id": "T-1"}})),
        Some("turn/start") => Some(server_frame(&serde_json::json!({
            "id": request["id"], "error": {"code": -32600, "message": "model unavailable"}
        }))),
        _ => None,
    });
    let archiving = FakeAppServer::new(move |request| {
        (request["method"] == "thread/archive").then(|| answer(request, serde_json::json!({})))?
    });
    let archived = archiving.seen.clone();
    let runner = FakeRunner::default();
    runner.streams.lock().unwrap().push_back(Box::new(starting));
    runner
        .streams
        .lock()
        .unwrap()
        .push_back(Box::new(archiving));
    let launched = adapter(codex, Arc::new(runner)).launch(&launch(home.path()), &|_, _| {});
    assert!(
        matches!(&launched, Err(LaunchError::Failed(reason)) if reason.contains("refused the first turn")),
        "{:?}",
        launched.err()
    );
    let archived = archived.lock().unwrap();
    let archive = archived
        .iter()
        .find(|r| r["method"] == "thread/archive")
        .expect("the refused thread is archived");
    assert_eq!(archive["params"]["threadId"], "T-1");
}

#[test]
fn a_released_codex_agent_has_its_thread_archived() {
    let home = tempfile::tempdir().unwrap();
    let mut codex = config(home.path());
    codex.executable = Some(PathBuf::from("/usr/bin/true"));
    let server = FakeAppServer::new(|request| {
        (request["method"] == "thread/archive")
            .then(|| server_frame(&serde_json::json!({"id": request["id"], "result": {}})))
    });
    let seen = server.seen.clone();
    let runner = FakeRunner::default();
    runner.streams.lock().unwrap().push_back(Box::new(server));
    adapter(codex, Arc::new(runner)).stop(&Target::new(SessionKind::Codex, "t-1"), None);
    let seen = seen.lock().unwrap();
    let archive = seen
        .iter()
        .find(|r| r["method"] == "thread/archive")
        .unwrap();
    assert_eq!(archive["params"]["threadId"], "t-1");
}

#[test]
fn a_release_succeeds_only_once_codex_archived_the_thread() {
    let home = tempfile::tempdir().unwrap();
    let mut codex = config(home.path());
    codex.executable = Some(PathBuf::from("/usr/bin/true"));
    let target = Target::new(SessionKind::Codex, "t-1");
    let archiving = |error: bool| {
        FakeAppServer::new(move |request| {
            (request["method"] == "thread/archive").then(|| {
                server_frame(&match error {
                    false => serde_json::json!({"id": request["id"], "result": {}}),
                    true => serde_json::json!({"id": request["id"],
                        "error": {"code": -32600, "message": "thread is busy"}}),
                })
            })
        })
    };
    let runner = Arc::new(FakeRunner::default());
    let released = adapter(codex.clone(), runner.clone());
    runner
        .streams
        .lock()
        .unwrap()
        .push_back(Box::new(archiving(false)));
    assert_eq!(released.release(&target, None), Ok(()));
    // Codex refused, or no app-server could be reached: the thread may
    // still run, so the release says so instead of forgetting it.
    runner
        .streams
        .lock()
        .unwrap()
        .push_back(Box::new(archiving(true)));
    let refused = released.release(&target, None).unwrap_err();
    assert!(
        refused.starts_with("Codex did not archive its thread"),
        "{refused}"
    );
    let unreachable = released.release(&target, None).unwrap_err();
    assert!(
        unreachable.starts_with("could not reach Codex's app-server"),
        "{unreachable}"
    );
}

#[test]
fn it_owns_codex_threads_only() {
    let home = tempfile::tempdir().unwrap();
    let codex = adapter(config(home.path()), Arc::new(SystemRunner));
    assert!(codex.owns(&Target::new(SessionKind::Codex, THREAD)));
    assert!(!codex.owns(&Target::new(SessionKind::ClaudeTerminal, THREAD)));
    // A thread recorded on the intent is found as it is.
    let intent = Intent {
        orchestrator: None,
        task_id: None,
        account: None,
        invocation_id: "inv_w1".into(),
        gate_launch: false,
        name: "w1".into(),
        harness: ID,
        approval_profile: None,
        approval_profile_defaulted: false,
        codex_full_access: false,
        node_id: "node_desktop_1".into(),
        node_name: "mac-desktop".into(),
        title: "Fix CI".into(),
        base_url: "https://cast.example".into(),
        workspace_key: crate::relay::workspace::Secret::new("rk_live_test0000".to_string()),
        workspace_id: None,
        machine_prefix: "mac".into(),
        message_id: "m1".into(),
        session_id: "s1".into(),
        created_ms: 0,
        worker_cwd: None,
        ended: false,
        launch_failed: false,
        register_sent: false,
        agent_id: None,
        token: None,
        requester: None,
        launcher: None,
        target: Some(Target::new(SessionKind::Codex, THREAD)),
        process: None,
        control_url: None,
    };
    assert_eq!(
        codex.find(&intent),
        Some((Target::new(SessionKind::Codex, THREAD), None))
    );
}

fn watched(alive: bool) -> Watched {
    Watched {
        name: "w1".into(),
        target: Target::new(SessionKind::Codex, THREAD),
        process: None,
        alive,
    }
}

fn write_rollout(home: &Path, thread: &str, lines: &str) {
    let day = home.join("codex/sessions/2026/10/14");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::write(
        day.join(format!("rollout-2026-10-14T10-00-00-{thread}.jsonl")),
        lines,
    )
    .unwrap();
}

#[test]
fn codex_liveness_follows_the_app_server_and_work_the_rollout() {
    // Not hosted is paused, not ended: it keeps its place.
    assert_eq!(
        CodexDaemon::NotRunning.hosts(THREAD),
        ProcessLiveness::Unknown
    );
    let loaded = |ids: &[&str]| CodexDaemon::Loaded(ids.iter().map(|s| s.to_string()).collect());
    assert_eq!(
        loaded(&[THREAD]).hosts(&THREAD.to_uppercase()),
        ProcessLiveness::Running
    );
    assert_eq!(loaded(&["other"]).hosts(THREAD), ProcessLiveness::Unknown);
    assert_eq!(loaded(&[]).hosts(THREAD), ProcessLiveness::Unknown);

    let home = tempfile::tempdir().unwrap();
    let env =
        |key: &str| (key == "CODEX_HOME").then(|| home.path().join("codex").display().to_string());
    let observer = adapter(
        CodexConfig::from_env(&env, home.path()),
        Arc::new(SystemRunner),
    );
    // No Codex runs (an empty process table): the thread is paused, so
    // it keeps its place until it is archived.
    let paused = observer.observe(&[watched(true)]);
    assert_eq!(
        paused,
        vec![Observation {
            process: ProcessLiveness::Unknown,
            work: WorkState::Idle,
            turn_in_progress: false
        }]
    );
    let mut record = lifecycle::AgentRecord::default();
    record.apply(paused[0], chrono::Utc::now());
    assert!(record.holds_slot());
    // A turn had started when Codex stopped.
    write_rollout(
        home.path(),
        THREAD,
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\",\"turn_id\":\"t1\"}}\n",
    );
    assert_eq!(
        observer.observe(&[watched(true)]),
        vec![Observation {
            process: ProcessLiveness::Unknown,
            work: WorkState::Working,
            turn_in_progress: true
        }]
    );
    assert_eq!(
        observer.work(THREAD),
        (WorkState::Working, true),
        "while hosted, the same rollout reads as working"
    );
    let approval = crate::relay::codex::app_server::drive::open_request(
        THREAD,
        json!({"id": 901, "method": "item/fileChange/requestApproval",
            "params": {"threadId": THREAD}}),
    );
    assert_eq!(
        observer.work(THREAD),
        (WorkState::Waiting, true),
        "an open approval is a visible waiting state"
    );
    assert_eq!(
        crate::relay::codex::app_server::drive::answer(
            THREAD,
            &approval.reference,
            Some("owner"),
            Some("owner"),
            false,
        ),
        crate::relay::codex::app_server::drive::ReplyResult::Answered
    );
    assert_eq!(observer.work(THREAD), (WorkState::Working, true));
    // Archived: completed.
    assert_eq!(
        observer.observe(&[watched(false)])[0],
        Observation {
            process: ProcessLiveness::Exited,
            work: WorkState::Completed,
            turn_in_progress: false
        }
    );
}

// #550 review: a rollout that cannot be read is not an idle thread, so a
// follow-up waits rather than starting a turn into a busy one.
#[test]
#[cfg(unix)]
fn a_follow_up_waits_while_the_rollout_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let mut codex = config(home.path());
    codex.home = home.path().join("codex");
    write_rollout(home.path(), THREAD, "{}\n");
    let day = home.path().join("codex/sessions/2026/10/14");
    let file = day.join(format!("rollout-2026-10-14T10-00-00-{THREAD}.jsonl"));
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&file).is_ok() {
        return; // Running as root: every file is readable.
    }
    let runner = Arc::new(FakeRunner::default());
    let codex = adapter(codex, runner.clone());
    let message = crate::relay::spawn::launch::Message {
        delivery_id: "d1",
        message_id: "m1",
        text: "follow-up",
        native: false,
        codex_full_access_cwd: None,
    };
    assert_eq!(
        codex.deliver(&Target::new(SessionKind::Codex, THREAD), &message),
        Some(InjectOutcome::WaitingForTurn(
            "Codex is finishing its current turn".into()
        ))
    );
    assert!(
        runner.proxies.lock().unwrap().is_empty(),
        "no proxy was opened"
    );
}

/// A follow-up to a spawned thread proxies as the launch did: an older
/// terminal Codex beside the managed package is never the proxy, or the
/// message would go to a CLI that cannot reach the thread's daemon.
#[test]
fn a_follow_up_proxies_with_the_managed_package_not_a_terminal_codex() {
    // Delivery claims are process-wide, even when the test homes differ.
    let thread = "c3190443-1e47-4778-b902-81ef4a16e450";
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let mut codex = config(home);
    codex.home = home.join("codex");
    codex.sqlite_home = home.join("codex");
    write_rollout(home, thread, "{}\n");
    let db = rusqlite::Connection::open(home.join("codex/state_5.sqlite")).unwrap();
    db.execute_batch(&format!(
        "create table threads (id text, archived integer); insert into threads values ('{thread}', 0);"
    ))
    .unwrap();
    drop(db);
    let package = install_codex(
        &codex.home,
        if cfg!(windows) {
            "packages/app-server-daemon/current/bin/codex.exe"
        } else {
            "packages/app-server-daemon/current/bin/codex"
        },
    );
    let tui = PathBuf::from(if cfg!(windows) {
        r"C:\tui\codex.exe"
    } else {
        "/opt/tui/codex"
    });
    let table = Arc::new(FakeProcesses::default());
    table.trust(tui.clone());
    table.insert(
        7,
        FakeProcess {
            uid: 501,
            executable: Some(tui.clone()),
            arguments: vec!["codex".into()],
            ..FakeProcess::default()
        },
    );
    let runner = Arc::new(FakeRunner::default());
    let adapter = CodexAdapter {
        codex,
        table,
        uid: 501,
        runner: runner.clone(),
        systemd_run: None,
        homes: crate::relay::codex_dirs::CodexHomes::default(),
        index: crate::relay::local::CodexHomeIndex::default(),
    };
    let message = crate::relay::spawn::launch::Message {
        delivery_id: "d1",
        message_id: "m1",
        text: "follow-up",
        native: false,
        codex_full_access_cwd: None,
    };
    let _ = adapter.deliver(&Target::new(SessionKind::Codex, thread), &message);
    assert_eq!(runner.proxies.lock().unwrap().as_slice(), &[package]);
}

/// The standalone package's binary, as `managed_binaries` names it here.
const STANDALONE: &str = if cfg!(windows) {
    "packages/standalone/current/codex.exe"
} else {
    "packages/standalone/current/codex"
};

/// A default Codex home with its managed package and a `.codex-work`
/// sibling signed in (its `auth.json`), both watched and shared; the
/// choices are kept in `codex-homes.json` beside them.
fn homes_with_work(home: &Path) -> (CodexConfig, PathBuf, CodexHomes) {
    let mut codex = config(home);
    codex.home = home.join(".codex");
    codex.sqlite_home = codex.home.clone();
    codex.executable = Some(home.join("bin/codex"));
    install_codex(&codex.home, STANDALONE);
    let work = home.join(".codex-work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("auth.json"), "{}").unwrap();
    let homes = CodexHomes::at(Some(home.join("codex-homes.json")), Vec::new());
    (codex, work, homes)
}

#[test]
fn every_watched_codex_home_is_listed_with_its_sharing() {
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = homes_with_work(home.path());
    let mut adapter = adapter(codex.clone(), Arc::new(FakeRunner::default()));
    adapter.homes = homes.clone();
    let listed = adapter.accounts().unwrap();
    assert_eq!(
        listed,
        [
            SpawnAccount::new(codex.home.clone(), true, true),
            SpawnAccount::new(work.clone(), false, true),
        ]
    );
    assert_eq!(listed[1].label, ".codex-work");
    homes
        .set_shared(&work.to_string_lossy(), false, &codex.home)
        .unwrap();
    assert!(!adapter.accounts().unwrap()[1].shared);
}

#[test]
fn a_spawn_into_a_chosen_codex_home_runs_its_daemon_there_without_login_overrides() {
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = homes_with_work(home.path());
    let runner = Arc::new(FakeRunner::default());
    let mut chosen = adapter(codex.clone(), runner.clone());
    chosen.homes = homes;
    let mut into_work = launch(home.path());
    into_work.account = Some(work.clone());
    let launched = chosen.launch(&into_work, &|_, _| {});
    assert!(launched.is_err(), "no app-server was scripted");
    // `CODEX_HOME` and `CODEX_SQLITE_HOME` are the chosen home, for the
    // daemon and the proxy alike, and both went the account's way.
    assert_eq!(runner.run_homes.lock().unwrap().as_slice(), [work.clone()]);
    assert_eq!(
        runner.run_sqlite_homes.lock().unwrap().as_slice(),
        [work.clone()]
    );
    assert_eq!(
        runner.proxy_homes.lock().unwrap().as_slice(),
        [work.clone()]
    );
    assert_eq!(
        runner.account_homes.lock().unwrap().as_slice(),
        [work.clone(), work.clone()]
    );
    // The default home's own package starts it: the other home has none.
    assert_eq!(
        runner.runs.lock().unwrap()[0].0,
        codex.home.join(STANDALONE)
    );

    // Without an account, the default home as before, no account route.
    let runner = Arc::new(FakeRunner::default());
    let plain = adapter(codex.clone(), runner.clone());
    let _ = plain.launch(&launch(home.path()), &|_, _| {});
    assert_eq!(
        runner.run_homes.lock().unwrap().as_slice(),
        [codex.home.clone()]
    );
    assert_eq!(
        runner.proxy_homes.lock().unwrap().as_slice(),
        [codex.home.clone()]
    );
    assert!(runner.account_homes.lock().unwrap().is_empty());
}

#[test]
fn a_spawn_into_a_codex_home_no_longer_shared_starts_nothing() {
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = homes_with_work(home.path());
    homes
        .set_shared(&work.to_string_lossy(), false, &codex.home)
        .unwrap();
    let runner = Arc::new(FakeRunner::default());
    let mut chosen = adapter(codex, runner.clone());
    chosen.homes = homes;
    let mut into_work = launch(home.path());
    into_work.account = Some(work);
    let refused = chosen.launch(&into_work, &|_, _| {});
    assert!(
        matches!(&refused, Err(LaunchError::Failed(reason)) if reason.contains("no longer a shared Codex home")),
        "{refused:?}"
    );
    assert!(runner.runs.lock().unwrap().is_empty());
    assert!(runner.proxies.lock().unwrap().is_empty());
}

#[test]
fn a_thread_spawned_in_another_home_is_reached_there_until_that_home_is_turned_off() {
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = homes_with_work(home.path());
    let mut adapter = adapter(codex.clone(), Arc::new(FakeRunner::default()));
    adapter.homes = homes.clone();
    assert_eq!(adapter.config_for(THREAD), Some(codex.clone()));
    assert!(adapter.index.bind_found(THREAD, &work));
    assert_eq!(
        adapter.config_for(THREAD).map(|config| config.home),
        Some(work.clone())
    );
    homes
        .set_shared(&work.to_string_lossy(), false, &codex.home)
        .unwrap();
    assert_eq!(adapter.config_for(THREAD), None);
    let target = Target::new(SessionKind::Codex, THREAD);
    let message = Message {
        delivery_id: "d1",
        message_id: "m1",
        text: "hi",
        native: false,
        codex_full_access_cwd: None,
    };
    assert_eq!(
        adapter.deliver(&target, &message),
        Some(InjectOutcome::Refused(HOME_NOT_SHARED.into()))
    );
    // Never read in the default home, so never taken for ended there.
    assert!(adapter.alive(&target, None));
    assert!(adapter.release(&target, None).is_err());
}

/// An app-server is running with `environment`: without `CODEX_HOME`, in
/// `~/.codex`, not a test's home.
fn running_app_server(table: &FakeProcesses) -> PathBuf {
    running_app_server_with(table, &[])
}

fn running_app_server_with(table: &FakeProcesses, environment: &[(&str, &Path)]) -> PathBuf {
    let live = PathBuf::from(if cfg!(windows) {
        r"C:\live\codex.exe"
    } else {
        "/live/codex"
    });
    table.trust(live.clone());
    table.insert(
        8,
        FakeProcess {
            uid: 501,
            executable: Some(live.clone()),
            arguments: vec![
                "codex".into(),
                "app-server".into(),
                "--listen".into(),
                "unix://".into(),
            ],
            environment: environment
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string_lossy().into_owned()))
                .collect(),
            ..FakeProcess::default()
        },
    );
    live
}

#[test]
fn a_release_starts_its_own_homes_daemon_while_another_app_server_runs() {
    let home = tempfile::tempdir().unwrap();
    let (codex, _work, _homes) = homes_with_work(home.path());
    let table = Arc::new(FakeProcesses::default());
    running_app_server(&table);
    let runner = Arc::new(FakeRunner::default());
    let mut adapter = adapter(codex.clone(), runner.clone());
    adapter.table = table;
    let _ = adapter.release(&Target::new(SessionKind::Codex, THREAD), None);
    let runs = runner.runs.lock().unwrap();
    assert_eq!(
        runs.first().map(|run| run.1.clone()),
        Some(vec![
            "app-server".to_string(),
            "daemon".into(),
            "start".into()
        ]),
        "the default home's daemon is started for the release"
    );
    assert_eq!(runner.run_homes.lock().unwrap().as_slice(), [codex.home]);
}

#[test]
fn another_homes_proxy_runs_the_package_its_daemon_runs_not_any_live_app_server() {
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = homes_with_work(home.path());
    let table = Arc::new(FakeProcesses::default());
    let live = running_app_server(&table);
    let runner = Arc::new(FakeRunner::default());
    let mut chosen = adapter(codex.clone(), runner.clone());
    chosen.homes = homes;
    chosen.table = table;
    let mut into_work = launch(home.path());
    into_work.account = Some(work);
    let _ = chosen.launch(&into_work, &|_, _| {});
    let package = codex.home.join(STANDALONE);
    assert_eq!(runner.proxies.lock().unwrap().as_slice(), [package]);
    assert_ne!(runner.proxies.lock().unwrap()[0], live);
}

#[test]
fn the_default_homes_proxy_runs_its_own_daemons_binary_not_another_homes() {
    let home = tempfile::tempdir().unwrap();
    let (codex, work, _homes) = homes_with_work(home.path());
    let package = codex.home.join(STANDALONE);

    // The only app-server runs in `.codex-work`: the default home's
    // package, not that binary.
    let table = Arc::new(FakeProcesses::default());
    let elsewhere = running_app_server_with(&table, &[("CODEX_HOME", &work)]);
    let runner = Arc::new(FakeRunner::default());
    let mut plain = adapter(codex.clone(), runner.clone());
    plain.table = table;
    let _ = plain.launch(&launch(home.path()), &|_, _| {});
    assert_eq!(runner.proxies.lock().unwrap().as_slice(), [package]);
    assert_ne!(runner.proxies.lock().unwrap()[0], elsewhere);

    // Its own daemon runs: that binary speaks its protocol.
    let table = Arc::new(FakeProcesses::default());
    let own = running_app_server_with(&table, &[("CODEX_HOME", &codex.home)]);
    let runner = Arc::new(FakeRunner::default());
    let mut plain = adapter(codex.clone(), runner.clone());
    plain.table = table;
    let _ = plain.launch(&launch(home.path()), &|_, _| {});
    assert_eq!(runner.proxies.lock().unwrap().as_slice(), [own]);
}

#[test]
fn a_spawn_into_a_chosen_home_never_reuses_a_daemon_signed_in_by_a_key() {
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = homes_with_work(home.path());
    let key = Path::new("sk-test");
    for (case, override_key) in crate::relay::codex::runner::LOGIN_OVERRIDES
        .iter()
        .enumerate()
    {
        let table = Arc::new(FakeProcesses::default());
        running_app_server_with(&table, &[("CODEX_HOME", &work), (override_key, key)]);
        let runner = Arc::new(FakeRunner::default());
        let mut chosen = adapter(codex.clone(), runner.clone());
        chosen.homes = homes.clone();
        chosen.table = table;
        let mut into_work = launch(home.path());
        into_work.account = Some(work.clone());
        let refused = chosen.launch(&into_work, &|_, _| {});
        assert!(
            matches!(&refused, Err(LaunchError::Failed(reason)) if reason.contains(override_key) && reason.contains("would not use that login")),
            "case {case}: {refused:?}"
        );
        assert!(runner.runs.lock().unwrap().is_empty(), "case {case}");
        assert!(runner.proxies.lock().unwrap().is_empty(), "case {case}");
    }

    // A daemon whose environment cannot be read may be one: refused.
    let table = Arc::new(FakeProcesses::default());
    running_app_server_with(&table, &[("CODEX_HOME", &work)]);
    table.unreadable_environment.lock().unwrap().insert(8);
    let runner = Arc::new(FakeRunner::default());
    let mut chosen = adapter(codex.clone(), runner.clone());
    chosen.homes = homes.clone();
    chosen.table = table;
    let mut into_work = launch(home.path());
    into_work.account = Some(work.clone());
    let refused = chosen.launch(&into_work, &|_, _| {});
    assert!(
        matches!(&refused, Err(LaunchError::Failed(reason)) if reason.contains("cannot read")),
        "{refused:?}"
    );
    assert!(runner.runs.lock().unwrap().is_empty());

    // A clean daemon there, or a keyed one in another home, is used.
    for other in [&work, &codex.home] {
        let table = Arc::new(FakeProcesses::default());
        let keyed = if other == &work {
            None
        } else {
            Some(("OPENAI_API_KEY", key))
        };
        let mut environment = vec![("CODEX_HOME", other.as_path())];
        environment.extend(keyed);
        running_app_server_with(&table, &environment);
        let runner = Arc::new(FakeRunner::default());
        let mut chosen = adapter(codex.clone(), runner.clone());
        chosen.homes = homes.clone();
        chosen.table = table;
        let mut into_work = launch(home.path());
        into_work.account = Some(work.clone());
        let _ = chosen.launch(&into_work, &|_, _| {});
        assert_eq!(runner.account_homes.lock().unwrap().len(), 2, "{other:?}");
    }
}

#[test]
fn delivery_into_a_chosen_home_waits_while_its_daemon_carries_a_key() {
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = homes_with_work(home.path());
    let table = Arc::new(FakeProcesses::default());
    running_app_server_with(
        &table,
        &[
            ("CODEX_HOME", &work),
            ("OPENAI_API_KEY", Path::new("sk-test")),
        ],
    );
    let runner = Arc::new(FakeRunner::default());
    let mut adapter = adapter(codex, runner.clone());
    adapter.homes = homes;
    adapter.table = table;
    assert!(adapter.index.bind_found(THREAD, &work));
    let message = Message {
        delivery_id: "d1",
        message_id: "m1",
        text: "hi",
        native: false,
        codex_full_access_cwd: None,
    };
    let outcome = adapter.deliver(&Target::new(SessionKind::Codex, THREAD), &message);
    assert!(
        matches!(&outcome, Some(InjectOutcome::Waiting(reason)) if reason.contains("OPENAI_API_KEY")),
        "{outcome:?}"
    );
    assert!(runner.proxies.lock().unwrap().is_empty());
}

/// Only `.codex-work` has a Codex whose daemon can start: the default home
/// (`homes_with_work`'s, with its package removed) has none. A fixture
/// `auth.json` only, never a real login.
fn only_work_usable(home: &Path) -> (CodexConfig, PathBuf, CodexHomes) {
    let (codex, work, homes) = homes_with_work(home);
    std::fs::remove_dir_all(codex.home.join("packages")).unwrap();
    install_codex(&work, STANDALONE);
    (codex, work, homes)
}

/// The adapter as the core spawns through it.
fn registry_of(adapter: CodexAdapter) -> crate::relay::spawn::launch::RegistrySpawner {
    crate::relay::spawn::launch::RegistrySpawner(crate::relay::harness::Registry::new(vec![
        Arc::new(adapter),
    ]))
}

#[test]
fn a_shared_home_with_a_usable_codex_hosts_a_spawn_when_the_default_cannot() {
    use crate::relay::spawn::launch::Spawner;
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = only_work_usable(home.path());
    let runner = Arc::new(FakeRunner::default());
    let mut chosen = adapter(codex.clone(), runner.clone());
    chosen.homes = homes.clone();
    assert_eq!(chosen.detect(), Installed::Unusable(CODEX_NO_DAEMON.into()));
    assert!(chosen.spawnable_in(&work));
    assert!(!chosen.spawnable_in(&codex.home));
    let spawner = registry_of(chosen);
    // The default login cannot host an agent, so a spawn without an account
    // is still not offered one; the harness is, for `.codex-work` only.
    assert!(spawner.available().is_empty());
    assert!(!spawner.is_available(ID));
    assert_eq!(spawner.offered(), [ID]);
    assert!(spawner.available_in(ID, &work));
    assert!(!spawner.available_in(ID, &codex.home));
    let offered = crate::relay::spawn::account::offered(&spawner, ID, Some(home.path()));
    assert_eq!(
        offered,
        [SpawnAccount {
            path: PathBuf::from(".codex-work"),
            label: ".codex-work".into(),
            default: false,
            shared: true,
        }]
    );
    // A spawn into it starts that home's own daemon, on the account route.
    let mut into_work = launch(home.path());
    into_work.account = Some(work.clone());
    assert!(
        spawner.launch(&into_work, &|_, _| {}).is_err(),
        "no app-server was scripted"
    );
    assert_eq!(
        runner.run_homes.lock().unwrap().as_slice(),
        std::slice::from_ref(&work)
    );
    assert_eq!(runner.runs.lock().unwrap()[0].0, work.join(STANDALONE));
    assert_eq!(
        runner.account_homes.lock().unwrap().as_slice(),
        [work.clone(), work.clone()]
    );
    // No longer shared: neither offered nor hosting.
    homes
        .set_shared(&work.to_string_lossy(), false, &codex.home)
        .unwrap();
    assert!(!spawner.available_in(ID, &work));
    assert!(spawner.offered().is_empty());
    assert!(crate::relay::spawn::account::offered(&spawner, ID, Some(home.path())).is_empty());
}

#[test]
fn no_home_hosts_a_spawn_when_none_has_a_usable_codex() {
    use crate::relay::spawn::launch::Spawner;
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = homes_with_work(home.path());
    std::fs::remove_dir_all(codex.home.join("packages")).unwrap();
    let mut neither = adapter(codex.clone(), Arc::new(FakeRunner::default()));
    neither.homes = homes;
    assert!(!neither.spawnable_in(&work));
    assert!(!neither.spawnable_in(&codex.home));
    let spawner = registry_of(neither);
    assert!(spawner.available().is_empty());
    assert!(spawner.offered().is_empty());
    assert!(crate::relay::spawn::account::offered(&spawner, ID, Some(home.path())).is_empty());
    // A home the core does not watch is never one, whatever it holds.
    let other = home.path().join("elsewhere/.codex-x");
    install_codex(&other, STANDALONE);
    assert!(!spawner.available_in(ID, &other));
    // Nor is any home without a Codex command line at all.
    let second = tempfile::tempdir().unwrap();
    let (mut codex, work, homes) = only_work_usable(second.path());
    assert!(work.is_dir());
    codex.executable = None;
    let mut missing = adapter(codex, Arc::new(FakeRunner::default()));
    missing.homes = homes;
    assert!(!missing.spawnable_in(&work));
}

/// A daemon's case name, its environment, and whether that environment is
/// unreadable.
type KeyedDaemonCase<'a> = (String, Vec<(&'a str, &'a Path)>, bool);

#[test]
fn an_only_usable_home_whose_daemon_carries_a_key_still_refuses_an_account_spawn() {
    use crate::relay::spawn::launch::Spawner;
    let home = tempfile::tempdir().unwrap();
    let (codex, work, homes) = only_work_usable(home.path());
    // Fixture values only, never a real key or token.
    let key = Path::new("fixture-not-a-key");
    let mut cases: Vec<KeyedDaemonCase> = crate::relay::codex::runner::LOGIN_OVERRIDES
        .iter()
        .map(|override_key| {
            (
                override_key.to_string(),
                vec![("CODEX_HOME", work.as_path()), (*override_key, key)],
                false,
            )
        })
        .collect();
    // A daemon whose environment cannot be read may be one too.
    cases.push((
        "unreadable".into(),
        vec![("CODEX_HOME", work.as_path())],
        true,
    ));
    for (case, environment, unreadable) in cases {
        let table = Arc::new(FakeProcesses::default());
        running_app_server_with(&table, &environment);
        if unreadable {
            table.unreadable_environment.lock().unwrap().insert(8);
        }
        let runner = Arc::new(FakeRunner::default());
        let mut chosen = adapter(codex.clone(), runner.clone());
        chosen.homes = homes.clone();
        chosen.table = table;
        // The newly admitted case: the default home cannot host, this one can.
        assert_eq!(chosen.detect(), Installed::Unusable(CODEX_NO_DAEMON.into()));
        let spawner = registry_of(chosen);
        assert!(spawner.available_in(ID, &work), "{case}");
        let mut into_work = launch(home.path());
        into_work.account = Some(work.clone());
        let refused = spawner.launch(&into_work, &|_, _| {});
        let expected = if unreadable {
            "cannot read".to_string()
        } else {
            case.clone()
        };
        assert!(
            matches!(&refused, Err(LaunchError::Failed(reason)) if reason.contains(&expected)),
            "{case}: {refused:?}"
        );
        // Nothing started there, and no thread reached the keyed daemon.
        assert!(runner.runs.lock().unwrap().is_empty(), "{case}");
        assert!(runner.proxies.lock().unwrap().is_empty(), "{case}");
    }
}

/// A proxy that exits before answering, as `codex app-server proxy` does
/// when no daemon runs.
struct ExitedProxy;

impl crate::relay::codex::runner::ProxyStream for ExitedProxy {
    fn write_all(&mut self, _: &[u8], _: std::time::Instant) -> std::io::Result<()> {
        Ok(())
    }
    fn read(&mut self, _: std::time::Instant) -> std::io::Result<Vec<u8>> {
        Ok(Vec::new())
    }
    fn closed_reason(&mut self, _: std::time::Instant) -> Option<String> {
        Some("exit status 1; stderr: Error: failed to connect to socket".into())
    }
}

/// linuyc (#2567): the home's managed package is gone, so a version-managed
/// codex-cli 0.154 cannot start the daemon, and the proxy then finds no
/// control socket. The spawn's failure carries both answers.
#[test]
fn a_spawn_whose_daemon_cannot_start_says_why() {
    use crate::relay::codex::runner::RunOutcome;
    let home = tempfile::tempdir().unwrap();
    let mut codex = config(home.path());
    codex.executable = Some(PathBuf::from("/home/u/.local/bin/codex"));
    // A control socket link left behind by a daemon that has since died.
    let socket = codex
        .home
        .join("app-server-control/app-server-control.sock");
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    std::fs::write(&socket, "").unwrap();
    let runner = FakeRunner::answering([RunOutcome::Exited {
        code: 1,
        stdout: String::new(),
        stderr: "Error: managed standalone Codex install not found at /home/u/.codex/packages/standalone/current/codex; reinstall with: curl -fsSL https://chatgpt.com/codex/install.sh | sh\n".into(),
    }]);
    runner
        .streams
        .lock()
        .unwrap()
        .push_back(Box::new(ExitedProxy));
    let launched = adapter(codex, Arc::new(runner)).launch(&launch(home.path()), &|_, _| {});
    let Err(LaunchError::Failed(reason)) = launched else {
        panic!("the spawn must fail: {:?}", launched.err());
    };
    assert!(
        reason.starts_with(
            "Codex did not start a thread: Codex app-server closed the proxy (proxy exit status 1; stderr: Error: failed to connect to socket); "
        ),
        "{reason}"
    );
    assert!(
        reason.contains(
            "`/home/u/.local/bin/codex app-server daemon start` exited 1: Error: managed standalone Codex install not found at /home/u/.codex/packages/standalone/current/codex"
        ),
        "{reason}"
    );
}

#[test]
fn a_daemon_start_that_succeeds_adds_nothing() {
    use crate::relay::codex::runner::RunOutcome;
    let starter = Path::new("/c/codex");
    let exited = |code: i32, stdout: &str, stderr: &str| RunOutcome::Exited {
        code,
        stdout: stdout.into(),
        stderr: stderr.into(),
    };
    assert_eq!(daemon_start_problem(starter, &exited(0, "", "warn")), None);
    assert_eq!(
        daemon_start_problem(starter, &exited(2, "only stdout\n", " ")).as_deref(),
        Some("`/c/codex app-server daemon start` exited 2: only stdout")
    );
    assert_eq!(
        daemon_start_problem(starter, &exited(3, "", "")).as_deref(),
        Some("`/c/codex app-server daemon start` exited 3 with no output")
    );
    assert_eq!(
        daemon_start_problem(starter, &RunOutcome::TimedOut).as_deref(),
        Some("`/c/codex app-server daemon start` did not finish within 20s")
    );
}
