use super::*;
use crate::relay::{
    contract::agents::SessionNavigationAction,
    process::{FakeProcess, FakeProcesses, StartClock},
    sessions::SessionDirectory,
};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
const ID: &str = "22222222-2222-4222-8222-222222222222";

fn install(path: &Path, data: serde_json::Value) {
    std::fs::write(path, data.to_string()).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn terminal(uid: u32, start: i64) -> FakeProcess {
    FakeProcess {
        uid,
        start: start as u64 * 1000,
        has_terminal: true,
        terminal_path: Some("/dev/ttys041".into()),
        ..Default::default()
    }
}

#[test]
fn grok_session_requires_unique_current_owner_and_fresh_native_events() {
    let home = tempfile::tempdir().unwrap();
    let config = LocalConfig::from_env(&|_| None, home.path());
    let table = Arc::new(FakeProcesses {
        clock: Some(StartClock::Micros),
        ..Default::default()
    });
    let now = now_ms();
    let root = config.grok.session_dir("/project", ID);
    std::fs::create_dir_all(&root).unwrap();
    let registry = config.grok.active_sessions();
    let row = json!({"pid":523,"session_id":ID,"cwd":"/project","opened_at":chrono::DateTime::from_timestamp_millis(now-5000).unwrap().to_rfc3339()});
    install(&registry, json!([row]));
    let event = root.join("events.jsonl");
    install(
        &event,
        json!({"type":"permission_requested","session_id":ID,"ts":now-2000}),
    );
    let mut p = terminal(config.uid, now - 10000);
    p.executable = Some("/bin/grok".into());
    table.insert(523, p.clone());
    let local = LocalSessions::new(config, table.clone());
    let target = Target::new(SessionKind::GrokOpen, ID);
    let managed = Target::new(SessionKind::Grok, ID);
    let plan = || local.navigation(&target);
    let sample = || local.timed_work_observations(&[managed.clone(), target.clone()], now);
    assert_eq!(sample().len(), 1);
    let (at, work) = sample()[&target];
    assert_eq!(
        local.work_observations(&[target.clone()])[&target].state,
        State::WaitingForApproval
    );
    assert_eq!((at, work.state), (now - 2000, State::WaitingForApproval));
    assert_eq!(plan().tty.as_deref(), Some("/dev/ttys041"));
    assert_eq!(plan().runtime.as_deref(), Some("grok-open"));
    assert_eq!(
        local.navigation(&managed).action,
        SessionNavigationAction::Unavailable
    );
    install(&event, json!({"type":"turn_started","ts":now-6000}));
    assert!(sample().is_empty());
    install(&registry, json!([row, row]));
    assert!(plan().pid.is_none());
    install(&registry, json!([row]));
    p.start = now as u64 * 1000;
    table.insert(523, p);
    assert!(plan().pid.is_none());
    assert!(sample().is_empty());
}

#[test]
fn pi_and_omp_require_the_exact_live_instance_for_status_and_terminal_focus() {
    let home = tempfile::tempdir().unwrap();
    let mut config = LocalConfig::from_env(&|_| None, home.path());
    let table = Arc::new(FakeProcesses::default());
    let now = now_ms();
    let instance = "123456789012345678901234567890ab";
    let mut paths = Vec::new();
    let uid = config.uid;
    for (kind, flavor, pid, idle) in [
        (SessionKind::Pi, &mut config.pi, 701, true),
        (SessionKind::Omp, &mut config.omp, 702, false),
    ] {
        flavor.enabled = true;
        flavor.runtime = home.path().join(kind.as_str());
        let dir = flavor.runtime.join(instance);
        std::fs::create_dir_all(&dir).unwrap();
        for d in [&dir, &flavor.runtime] {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = dir.join("session.json");
        install(
            &path,
            json!({"version":1,"pid":pid,"instance":instance,"sessionId":ID,"cwd":"/a","title":"test"}),
        );
        let mut p = terminal(uid, now - 5000);
        p.terminal_path = Some(format!("/dev/ttys{pid}").into());
        p.open_files = vec![path.canonicalize().unwrap()];
        table.insert(pid, p);
        let work = dir.join("work.json");
        install(
            &work,
            json!({"version":1,"instance":instance,"sessionId":ID,"harness":kind.as_str(),"observedAtMs":now-100,"idle":idle}),
        );
        paths.push(work);
    }
    let local = LocalSessions::new(config, table.clone());
    let targets = [
        Target::new(SessionKind::Pi, ID),
        Target::new(SessionKind::Omp, ID),
    ];
    let sample = || local.timed_work_observations(&targets, now);
    let plan = |i: usize| local.navigation(&targets[i]);
    let work = sample();
    assert_eq!(work[&targets[0]].1.state, State::Idle);
    assert_eq!(work[&targets[1]].1.state, State::InProgress);
    assert_eq!(plan(0).pid, Some(701));
    assert_eq!(plan(1).pid, Some(702));
    for (harness, nonce, at) in [
        ("omp", instance, now),
        ("pi", "previous", now),
        ("pi", instance, now + 60000),
    ] {
        install(
            &paths[0],
            json!({"version":1,"instance":nonce,"sessionId":ID,"harness":harness,"observedAtMs":at,"idle":false}),
        );
        assert!(!sample().contains_key(&targets[0]));
    }
    install(
        &paths[0],
        json!({"version":1,"instance":instance,"sessionId":ID,"harness":"pi","observedAtMs":now-60000,"idle":false}),
    );
    assert!(!local.work_observations(&targets).contains_key(&targets[0]));
    std::fs::write(&paths[0], b"{").unwrap();
    assert_eq!(sample().len(), 1);
    table.insert(702, terminal(uid, now));
    assert!(sample().is_empty());
    assert!(plan(1).pid.is_none());
    assert_eq!(plan(0).pid, Some(701));
}

fn clocked() -> Arc<FakeProcesses> {
    Arc::new(FakeProcesses {
        clock: Some(StartClock::Micros),
        ..Default::default()
    })
}

#[test]
fn muse_run_is_scoped_to_stream_run_and_current_registry_incarnation() {
    let home = tempfile::tempdir().unwrap();
    let mut config = LocalConfig::from_env(&|_| None, home.path());
    config.muse_open = true;
    let table = clocked();
    let now = now_ms();
    let mut p = terminal(config.uid, now - 60000);
    p.executable = Some("/bin/muse".into());
    p.cwd = Some("/work".into());
    table.insert(501, p.clone());
    let dir = config.muse.registry_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let row = json!({"session_id":ID,"process_generation_hint":"pid=501","target_eligibility":"message_capable"});
    install(&dir.join(format!("{ID}.json")), row.clone());
    let path = config
        .muse
        .data_dir
        .join("sessions/2026/11/30")
        .join(ID)
        .join("session.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let local = LocalSessions::new(config, table.clone());
    let t = Target::new(SessionKind::MuseOpen, ID);
    let state = || {
        local
            .work_observations(std::slice::from_ref(&t))
            .get(&t)
            .map(|w| w.state)
    };
    let run = |id: &str, r: &str, kind: &str, at: i64| {
        json!({"stream":{"id":id},"recorded_at":at*1000,
        "payload_type":"runtime.session","payload":{"kind":"run","run_id":r,"event":{"kind":kind,"terminal":"completed"}}}).to_string()
    };
    assert_eq!(local.navigation(&t).tty.as_deref(), Some("/dev/ttys041"));
    assert_eq!(state(), None);
    let begin = run(ID, "new", "started", now - 2000);
    let mixed = format!(
        "{begin}\n{}\n{}",
        run("child", "new", "terminal", now - 1500),
        run(ID, "old", "terminal", now - 1200)
    );
    std::fs::write(&path, &mixed).unwrap();
    assert_eq!(state(), Some(State::InProgress));
    std::fs::write(
        &path,
        format!("{mixed}\n{}", run(ID, "new", "terminal", now - 1000)),
    )
    .unwrap();
    assert_eq!(state(), Some(State::Idle));
    for bad in [
        format!("{begin}\n{{"),
        run(ID, "stale", "started", now - 31000),
        run(ID, "future", "started", now + 60000),
        run(ID, "old", "terminal", now - 100),
    ] {
        std::fs::write(&path, bad).unwrap();
        assert_eq!(state(), None);
    }
    std::fs::write(path, begin).unwrap();
    install(&dir.join("duplicate.json"), row);
    assert_eq!(state(), None);
    assert!(local.navigation(&t).pid.is_none());
}

#[test]
fn cursor_current_generation_requires_verified_holder_and_cannot_reopen_after_stop() {
    let home = tempfile::tempdir().unwrap();
    let config = LocalConfig::from_env(&|_| None, home.path());
    let dir = config
        .cursor
        .chats()
        .join("87460ce610ea3b92e1e9d04e6e66eac4")
        .join(ID);
    std::fs::create_dir_all(&dir).unwrap();
    let store = dir.join("store.db");
    std::fs::write(&store, b"").unwrap();
    let now = now_ms();
    let table = clocked();
    let mut p = terminal(config.uid, now - 60000);
    p.executable = Some("/bin/cursor-agent".into());
    p.arguments = vec!["cursor-agent".into()];
    p.open_files = vec![store];
    table.insert(410, p.clone());
    let local = LocalSessions::new(config, table.clone());
    let t = Target::new(SessionKind::CursorCli, ID);
    let state = || {
        local
            .work_observations(std::slice::from_ref(&t))
            .get(&t)
            .map(|w| w.state)
    };
    let send = |parent, event: &str, generation: &str, at: i64| {
        table.insert(
            420,
            FakeProcess {
                parent,
                executable: Some("/bin/sh".into()),
                ..terminal(p.uid, at)
            },
        );
        let payload = json!({"hook_event_name":event,"conversation_id":ID,"status":"completed","generation_id":generation});
        cursor_cli::run_hook(
            &local.config.cursor,
            &*table,
            420,
            &payload,
            None,
            &mut |_| true,
        );
    };
    assert_eq!(local.navigation(&t).pid, Some(410));
    send(1, "beforeSubmitPrompt", "spoof", now - 7000);
    assert_eq!(state(), None);
    send(410, "beforeSubmitPrompt", "first", now - 6000);
    assert_eq!(state(), Some(State::InProgress));
    send(410, "beforeSubmitPrompt", "next", now - 5000);
    send(410, "stop", "first", now - 4000);
    assert_eq!(state(), Some(State::InProgress));
    send(410, "stop", "next", now - 3000);
    send(410, "postToolUse", "next", now - 2000);
    assert_eq!(state(), Some(State::Idle));
    send(410, "beforeSubmitPrompt", "follow", now - 1500);
    let _ = cursor_cli::send(
        &local.config.cursor,
        &*table,
        p.uid,
        ID,
        "fixture",
        "next message",
    );
    send(410, "stop", "follow", now - 1000);
    assert_eq!(state(), None);
    let mut headless = p.clone();
    headless.arguments.push("-p".into());
    table.insert(410, headless);
    assert!(local.navigation(&t).pid.is_none());
    table.insert(410, p.clone());
    send(410, "beforeSubmitPrompt", "newest", now - 500);
    assert_eq!(state(), Some(State::InProgress));
    table.insert(411, p.clone());
    assert_eq!(state(), None);
    assert!(local.navigation(&t).pid.is_none());
}

#[test]
fn devin_hook_and_navigation_require_a_single_live_local_session() {
    let home = tempfile::tempdir().unwrap();
    let config = LocalConfig::from_env(&|_| None, home.path());
    let dir = config.devin.session_locks();
    std::fs::create_dir_all(&dir).unwrap();
    let lock = dir.join("real-gallium.lock");
    std::fs::write(&lock, "500").unwrap();
    let table = clocked();
    let now = now_ms();
    let uid = config.uid;
    let mut p = terminal(uid, now - 50000);
    p.executable = Some("/bin/devin".into());
    p.arguments = vec!["devin".into()];
    p.open_files = vec![lock];
    table.insert(500, p.clone());
    let local = LocalSessions::new(config, table.clone());
    let t = Target::new(SessionKind::Devin, "real-gallium");
    let other = Target::new(SessionKind::Devin, "other");
    let state = || local.work_observations(&[t.clone(), other.clone()]);
    let send = |id: &str, event: &str, at: i64, continued| {
        table.insert(
            501,
            FakeProcess {
                parent: 500,
                ..terminal(uid, at)
            },
        );
        devin::activity::observe(
            &local.config.devin,
            &*table,
            501,
            &json!({"session_id":id,"hook_event_name":event}),
            continued,
        )
    };
    assert!(state().is_empty());
    assert_eq!(local.navigation(&t).pid, Some(500));
    assert!(send("other", "Stop", now - 3000, false).is_none());
    assert!(send("real-gallium", "Stop", now - 31000, false).is_none());
    assert!(state().is_empty());
    send("real-gallium", "UserPromptSubmit", now - 5000, false).unwrap();
    send("real-gallium", "Stop", now - 6000, false).unwrap();
    assert_eq!(state()[&t].state, State::InProgress);
    send("real-gallium", "Stop", now - 4000, true).unwrap();
    assert_eq!(state()[&t].state, State::Unknown);
    send("real-gallium", "Stop", now - 3000, false).unwrap();
    assert_eq!(state()[&t].state, State::Idle);
    let second = dir.join("other.lock");
    std::fs::write(&second, "500").unwrap();
    p.open_files.push(second);
    table.insert(500, p.clone());
    assert!(state().is_empty());
    assert!(local.navigation(&t).pid.is_none());
    p.open_files.pop();
    p.start = now as u64 * 1000;
    p.arguments.push("acp".into());
    table.insert(500, p);
    assert!(state().is_empty());
    assert!(local.navigation(&t).pid.is_none());
}

#[test]
fn journal_window_discards_only_a_split_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal");
    for prefix in ["old\n", "old:"] {
        let mut text = format!("{prefix}started\n");
        text.push_str(&"x".repeat(128 * 1024 - "started\n".len()));
        std::fs::write(&path, text).unwrap();
        let (tail, _) = super::journal_tail(&path).unwrap();
        assert_eq!(tail.starts_with(b"started\n"), prefix.ends_with('\n'));
        assert!(tail.ends_with(b"xxxx"));
    }
}
