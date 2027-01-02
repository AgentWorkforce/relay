//! Pairing changes and admission cache boundaries.
use super::*;
use crate::relay::harness::messaging::{FramingPolicy, MessagePayload, MessagingHarness};

#[test]
fn repeated_send_auth_refusals_back_off_despite_successful_handshakes() {
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    let route = ui::UiMessaging(Arc::new(world.adapter));
    let target = Target::new(SessionKind::T3, "env-1/chat");
    let message = MessagePayload::new("auth", "Hello");
    for seconds in [60, 120, 240] {
        world.fake.queue("t3_thread_send", &[Behavior::Status(403)]);
        assert!(matches!(
            route.wake(&target, &message, FramingPolicy::Any),
            InjectOutcome::Waiting(_)
        ));
        let mut state = route.0.signed_out.lock().unwrap();
        let state = state.as_mut().unwrap();
        assert_eq!(state.backoff, Duration::from_secs(seconds));
        state.until = Instant::now() - Duration::from_secs(1);
    }
    assert_eq!(
        route.wake(&target, &message, FramingPolicy::Any),
        InjectOutcome::Delivered
    );
    assert!(route.0.signed_out.lock().unwrap().is_none());
}

#[test]
fn changing_the_endpoint_resets_the_old_pairing_backoff() {
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    let credential = world.access.credential().unwrap();
    world.adapter.note_sign_in(&credential, true);
    assert!(world.adapter.held_back(&credential));
    world
        .access
        .set(|credential| credential.mcp_url.push_str("?new-endpoint"));
    assert!(!world.adapter.held_back(&world.access.credential().unwrap()));
    assert_eq!(world.adapter.ui_sessions().unwrap().len(), 1);
}

#[test]
fn pairing_rotation_before_catalog_commit_leaves_no_old_rows() {
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    *world.access.1.lock().unwrap() = Some((2, "new-pairing".into()));
    assert!(world.adapter.ui_sessions().is_none());
}

#[test]
fn pairing_rotation_during_archive_scan_does_not_move_the_cursor() {
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    world.fake.script().archived = true;
    let previous = Target::new(SessionKind::T3, "env-1/before");
    *world.adapter.ui_archive_after.lock().unwrap() = Some(previous.clone());
    *world.access.1.lock().unwrap() = Some((1, "new-pairing".into()));
    assert!(world
        .adapter
        .archived_ui_targets(&[Target::new(SessionKind::T3, "env-1/chat")])
        .is_empty());
    assert_eq!(
        *world.adapter.ui_archive_after.lock().unwrap(),
        Some(previous)
    );
}

#[test]
fn a_changed_worktree_invalidates_the_original_automatic_admission() {
    use crate::relay::local::{LocalConfig, LocalSessions};
    use crate::relay::sessions::SessionDirectory;
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    let mut config = LocalConfig::from_env(&|_| None, world._root.path());
    config.auto_activate_excluded_dirs.clear();
    let sessions = LocalSessions::new(
        config,
        Arc::new(crate::relay::process::FakeProcesses::default()),
    )
    .with_t3(Some(Arc::new(world.adapter)));
    let candidates = sessions.automatic_candidates();
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.session.target.kind == SessionKind::T3)
        .unwrap();
    assert!(sessions.automatic_candidate_current(candidate));
    world.fake.script().ui_threads[0]["worktreePath"] = json!(world._root.path().join("unshared"));
    assert!(!sessions.automatic_candidate_current(candidate));
}

#[test]
fn two_live_claude_routes_for_one_t3_thread_defer_new_admission() {
    use crate::relay::local::{LocalConfig, LocalSessions};
    use crate::relay::sessions::SessionDirectory;
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    let config = LocalConfig::from_env(&|_| None, world._root.path());
    let (table, first) = t3_claude_process(&config, "chat", &world.project);
    table.insert(
        31,
        crate::relay::process::FakeProcess {
            uid: config.uid,
            parent: 12,
            start: 200,
            executable: Some("/opt/bin/claude".into()),
            arguments: vec![
                "claude".into(),
                "--input-format=stream-json".into(),
                "--output-format=stream-json".into(),
            ],
            environment: [(THREAD_ENV.into(), "chat".into())].into(),
            ..Default::default()
        },
    );
    let second = Target::new(
        SessionKind::ClaudeTerminal,
        "22222222-2222-3333-4444-555555555555",
    );
    std::fs::write(config.claude.home.join("sessions/31.json"), json!({
        "sessionId": second.id, "pid": 31, "procStart": "200", "kind": "interactive",
        "cwd": world.project, "peerProtocol": 1, "messagingSocketPath": config.claude.home.join("peer2.sock")
    }).to_string()).unwrap();
    let directory = LocalSessions::new(config, table).with_t3(Some(Arc::new(world.adapter)));
    let registered = first.clone();
    directory.registered_targets_from(Arc::new(move || HashSet::from([registered.clone()])));
    assert!(directory.registration_alias(&first).is_err());
    assert!(directory.registration_alias(&second).is_err());
    assert!(directory
        .registration_alias(&Target::new(SessionKind::T3, "env-1/chat"))
        .is_err());
}

#[test]
fn discovery_preserves_worktrees_and_reauthorization_invalidates_old_candidates() {
    let world = world();
    let path = world
        ._root
        .path()
        .join("feature")
        .to_string_lossy()
        .into_owned();
    let mut thread = ui_thread("chat", "user", "web");
    thread["worktreePath"] = json!(path);
    world.fake.script().ui_threads = vec![thread];
    let rows = world.adapter.ui_sessions().unwrap();
    assert_eq!(rows[0].directory.as_deref(), Some(path.as_str()));
    let candidate = world.adapter.current_ui_session(&rows[0]).unwrap();
    world
        .access
        .set(|credential| credential.sign_in = "new-pairing".into());
    world.fake.script().ui_threads[0]["worktreePath"] = Value::Null;
    assert!(world.adapter.current_ui_session(&candidate).is_none());
    let fresh = world.adapter.ui_sessions().unwrap();
    assert_eq!(
        fresh[0].directory.as_deref(),
        Some(world.project.to_str().unwrap())
    );
    assert_eq!(
        world
            .adapter
            .current_ui_session(&fresh[0])
            .unwrap()
            .directory,
        fresh[0].directory
    );
}
