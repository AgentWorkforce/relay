//! Retained UI rows do not authorize a new automatic registration.
use super::*;
use crate::relay::daemon::{Config, Core, Plugins};
use crate::relay::delivery::DeliveryTiming;
use crate::relay::paths::CorePaths;
use crate::relay::push::PushTiming;

#[path = "../../../../tests/support/fake_relaycast.rs"]
mod fake_relaycast;

fn writer() -> FakeProcess {
    FakeProcess {
        executable: Some(codex_exe()),
        arguments: vec!["codex".into(), "resume".into(), THREAD.into()],
        has_terminal: true,
        ..process(1, 52)
    }
}

#[tokio::test]
async fn a_retained_closed_codex_row_cannot_create_an_automatic_registration() {
    let world = world();
    let home = world._temp.path();
    let codex_home = &world.sessions.config.codex.home;
    std::fs::create_dir_all(codex_home).unwrap();
    let path = codex_home.join("state_5.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(&format!(
        "create table threads (id text, title text, cwd text, archived integer, source text, updated_at integer);
         insert into threads values ('{THREAD}', 'Retained title', '/code/relay', 0, 'cli', 1790000000);"
    )).unwrap();
    drop(db);
    let readable = std::fs::read(&path).unwrap();
    world.table.insert(500, writer());
    let target = Target::new(SessionKind::Codex, THREAD);
    let live = world
        .sessions
        .sessions()
        .into_iter()
        .find(|row| row.target == target)
        .unwrap();
    assert!(
        live.live,
        "the cache starts with actual live provider evidence"
    );

    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let data = home.join("app-data");
    fake_relaycast::sign_in_store(&data, fake_relaycast::WORKSPACE_KEY, &fake.base_url);
    let sessions = Arc::new(world.sessions);
    let (core, _signals) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: data,
            env: Default::default(),
            version: "test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        },
        Plugins {
            sessions: sessions.clone(),
            ..Default::default()
        },
    );
    core.rediscover_workspace();
    core.store
        .update(|store| store.auto_activate = Some(true))
        .unwrap();
    assert!(core.store.read(|store| store.registrations.is_empty()));

    world.table.remove(500);
    std::fs::write(&path, b"not a database").unwrap();
    let retained = sessions
        .sessions()
        .into_iter()
        .find(|row| row.target == target)
        .unwrap();
    assert_eq!(retained.title, "Retained title");
    assert!(sessions
        .discover_partition(SessionPartition::Codex)
        .is_none());
    assert!(sessions.find_session(&target).is_none());
    assert!(core.activate_new_sessions().await.is_empty());
    assert_eq!(
        fake.calls("POST", "/v1/agents").len(),
        0,
        "retained presentation cannot create a registration"
    );
    assert!(core.store.read(|store| store.registrations.is_empty()));
    assert!(!sessions
        .auto_activation_sessions()
        .iter()
        .any(|row| row.target == target));
    assert_eq!(
        sessions
            .sessions()
            .into_iter()
            .find(|row| row.target == target)
            .unwrap()
            .title,
        "Retained title",
        "failed automatic proof keeps presentation"
    );

    std::fs::write(&path, readable).unwrap();
    world.table.insert(500, writer());
    assert!(sessions
        .auto_activation_sessions()
        .iter()
        .any(|row| row.target == target));
    assert!(core.activate_new_sessions().await.is_empty());
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 1);
    assert!(core
        .store
        .read(|store| store.registrations.iter().any(|row| row.target == target)));
}

#[tokio::test]
async fn windows_t3_activates_the_top_level_claude_chat_and_excludes_nested_runs() {
    let world = world_with_clock(StartClock::Windows);
    let home = world._temp.path();
    let host = r"C:\Users\me\AppData\Local\Programs\T3 Code (Beta)\T3 Code (Beta).exe";
    let entry = r"C:\Users\me\AppData\Local\Programs\T3 Code (Beta)\resources\server.asar\apps\server\dist\bin.mjs";
    world.table.insert(
        280,
        FakeProcess {
            executable: Some(host.into()),
            ..process(1, 80)
        },
    );
    world.table.insert(
        290,
        FakeProcess {
            executable: Some(host.into()),
            arguments: vec![
                host.into(),
                entry.into(),
                "--bootstrap-fd".into(),
                "3".into(),
            ],
            ..process(280, 90)
        },
    );

    let nested = "22222222-3333-4444-5555-666666666666";
    for (id, pid, parent, start) in [(CLAUDE, 300, 290, 100), (nested, 400, 300, 140)] {
        std::fs::write(
            home.join(format!(".claude/sessions/{pid}.json")),
            serde_json::json!({
                "sessionId": id, "pid": pid, "procStart": start, "peerProtocol": 1,
                "messagingSocketPath": home.join(format!("{pid}.sock")),
                "cwd": "C:/Users/me/api", "kind": "interactive", "entrypoint": "t3-code",
            })
            .to_string(),
        )
        .unwrap();
        world.table.insert(
            pid,
            FakeProcess {
                arguments: vec![
                    "claude.exe".into(),
                    "--input-format=stream-json".into(),
                    "--output-format".into(),
                    "stream-json".into(),
                ],
                has_terminal: true,
                ..process(parent, start)
            },
        );
    }
    assert_eq!(
        world
            .sessions
            .auto_activation_sessions()
            .iter()
            .map(|row| row.target.id.as_str())
            .collect::<Vec<_>>(),
        [CLAUDE]
    );
    assert_eq!(
        target_of(&world, 320),
        Some(Target::new(SessionKind::ClaudeTerminal, CLAUDE))
    );
    // The command from a nested run still resolves to that run; it cannot
    // borrow the registered top-level chat's identity.
    world.table.insert(410, process(400, 150));
    assert_eq!(
        target_of(&world, 410),
        Some(Target::new(SessionKind::ClaudeTerminal, nested))
    );
    let server = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let (core, _signals) = core_over(home, &server, Arc::new(world.sessions));
    core.store
        .update(|store| store.auto_activate = Some(true))
        .unwrap();
    let failures = core.activate_new_sessions().await;
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(server.calls("POST", "/v1/agents").len(), 1);
    assert_eq!(
        core.store.read(|store| store
            .registrations
            .iter()
            .map(|row| row.target.id.clone())
            .collect::<Vec<_>>()),
        [CLAUDE]
    );
}

const PI_SESSION: &str = "12345678-1234-4234-8234-123456789abc";

/// A live Pi session in `world`'s Pi runtime, as Agent Relay's extension
/// records it: a private registry its process (pid 600) holds open.
fn live_pi_session(world: &mut World) -> Target {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let uid = crate::relay::peer::current_uid();
    world.sessions.config.uid = uid;
    let runtime = world.sessions.config.pi.runtime.clone();
    let instance = runtime.join("123456789012345678901234567890ab");
    std::fs::create_dir_all(&instance).unwrap();
    for dir in [&runtime, &instance] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let registry = instance.join("session.json");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&registry)
        .unwrap();
    std::io::Write::write_all(
        &mut file,
        serde_json::json!({"version": 1, "pid": 600, "sessionId": PI_SESSION,
            "instance": "123456789012345678901234567890ab", "cwd": "/code/pi-project",
            "title": "Pi task"})
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    world.table.insert(
        600,
        FakeProcess {
            uid,
            executable: Some("/usr/local/bin/pi".into()),
            open_files: vec![registry.canonicalize().unwrap()],
            has_terminal: true,
            ..process(1, 60)
        },
    );
    Target::new(SessionKind::Pi, PI_SESSION)
}

/// A core over `sessions`, signed in to `fake`'s workspace.
fn core_over(
    home: &std::path::Path,
    fake: &fake_relaycast::FakeRelaycast,
    sessions: Arc<LocalSessions>,
) -> (
    Arc<Core>,
    tokio::sync::mpsc::UnboundedReceiver<crate::relay::push::PushSignal>,
) {
    let data = home.join("app-data");
    fake_relaycast::sign_in_store(&data, fake_relaycast::WORKSPACE_KEY, &fake.base_url);
    let (core, signals) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: data,
            env: Default::default(),
            version: "test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        },
        Plugins {
            sessions,
            ..Default::default()
        },
    );
    core.rediscover_workspace();
    (core, signals)
}

// `auto_activate` on alone (the desktop's Auto-activate switch) leaves an
// open Pi session joining only when added; `pi_auto_activate`, which
// `relay init` turns on for a person who chose Pi, puts it on the relay by
// itself, pinned to the live extension that holds it.
#[tokio::test]
async fn a_pi_session_auto_activates_only_with_its_own_opt_in() {
    let mut world = world();
    let target = live_pi_session(&mut world);
    let home = world._temp.path().to_path_buf();
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let sessions = Arc::new(world.sessions);
    assert!(
        sessions
            .auto_activation_sessions()
            .iter()
            .any(|row| row.target == target),
        "a live Pi session is eligible like a Codex thread"
    );
    let (core, _signals) = core_over(&home, &fake, sessions);
    core.store
        .update(|store| store.auto_activate = Some(true))
        .unwrap();
    assert!(core.activate_new_sessions().await.is_empty());
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 0);
    assert!(core.store.read(|store| store.registrations.is_empty()));

    // OpenCode's opt-in does not widen Pi.
    core.store
        .update(|store| store.extras.opencode_auto_activate = Some(true))
        .unwrap();
    assert!(core.activate_new_sessions().await.is_empty());
    assert!(core.store.read(|store| store.registrations.is_empty()));

    core.store
        .update(|store| store.extras.pi_auto_activate = Some(true))
        .unwrap();
    assert!(core.activate_new_sessions().await.is_empty());
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 1);
    let registration = core
        .store
        .read(|store| store.registration_for(&target).cloned())
        .expect("the Pi session joined by itself");
    assert!(
        registration
            .route_binding
            .as_deref()
            .is_some_and(|binding| binding.starts_with("pi:600:")),
        "{:?}",
        registration.route_binding
    );
}

// An explicit Auto-activate off, or none, is honored over the Pi opt-in.
#[tokio::test]
async fn the_pi_opt_in_needs_auto_activate_on() {
    let mut world = world();
    live_pi_session(&mut world);
    let home = world._temp.path().to_path_buf();
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let (core, _signals) = core_over(&home, &fake, Arc::new(world.sessions));
    for auto_activate in [Some(false), None] {
        core.store
            .update(|store| {
                store.auto_activate = auto_activate;
                store.extras.pi_auto_activate = Some(true);
            })
            .unwrap();
        assert!(core.activate_new_sessions().await.is_empty());
        assert_eq!(
            fake.calls("POST", "/v1/agents").len(),
            0,
            "{auto_activate:?}"
        );
    }
}

/// A desktop-configured core (an account whose default is on) treats an
/// unset `auto_activate` as on and keeps an explicit Off, while a core
/// without one (the CLI's) leaves it unset. Either way an open Pi, Oh My Pi
/// or OpenCode session never joins by itself without its own opt-in.
#[tokio::test]
async fn the_desktop_account_turns_automatic_activation_on_unless_turned_off() {
    use crate::relay::agents::auto_activation::{activation_applies, ActivationSettings};
    use crate::relay::test_account::TestAccount;
    let start = |home: &Path, default_on: Option<bool>, saved: Option<bool>| {
        let data = home.join("app-data");
        std::fs::create_dir_all(&data).unwrap();
        if let Some(saved) = saved {
            let store = crate::relay::store::StoreHandle::open_agent_store(
                data.join(crate::relay::app_store::STORE_FILE),
                "test-desk",
            );
            store
                .update(|store| store.auto_activate = Some(saved))
                .unwrap();
        }
        let account = default_on.map(|on| {
            let mut account = TestAccount::new();
            account.auto_activate_by_default = on;
            account.into_plugin()
        });
        let (core, _signals) = Core::with_plugins(
            Config {
                paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
                home: home.into(),
                app_data_dir: data,
                env: Default::default(),
                version: "test".into(),
                host_name: "Test Desk.local".into(),
                rediscover_every: Duration::from_secs(3600),
                push_timing: PushTiming::default(),
                delivery_timing: DeliveryTiming::default(),
            },
            Plugins {
                account,
                ..Default::default()
            },
        );
        core.store.read(|store| store.auto_activate)
    };
    let home = tempfile::tempdir().unwrap();
    assert_eq!(start(&home.path().join("cli"), None, None), None);
    assert_eq!(start(&home.path().join("plain"), Some(false), None), None);
    assert_eq!(
        start(&home.path().join("desktop"), Some(true), None),
        Some(true)
    );
    assert_eq!(
        start(&home.path().join("off"), Some(true), Some(false)),
        Some(false),
        "an explicit Off is kept"
    );
    let on = ActivationSettings {
        auto_activate: Some(true),
        ..ActivationSettings::default()
    };
    for kind in [SessionKind::Pi, SessionKind::Omp, SessionKind::OpenCodeOpen] {
        assert!(
            !activation_applies(&on, kind),
            "{kind:?} needs its own opt-in"
        );
    }
    assert!(activation_applies(&on, SessionKind::Codex));
}

// A session a remote source hides (a Devin review: an automation started
// it, so nobody is in it to talk to) is neither listed nor auto-activated;
// one a person started still is.
#[test]
fn a_hidden_remote_session_is_never_listed_or_auto_activated() {
    let mut world = world();
    let review = "7b26a9f9201f4d3380a655e33b20e887";
    let person = "d4005cc839f84411aa3df250a51ce5fa";
    let mut remote = FakeRemote::new(&[
        (review, "Review delivery projection changes"),
        (person, "Setting up Devin's laptop"),
    ]);
    remote.hidden = vec![review];
    with_remote(&mut world, Arc::new(remote));
    let activated: Vec<String> = world
        .sessions
        .auto_activation_sessions()
        .into_iter()
        .map(|session| session.target.id)
        .collect();
    assert_eq!(activated, [person]);
    let listed: Vec<String> = world
        .sessions
        .sessions()
        .into_iter()
        .map(|session| session.target.id)
        .collect();
    assert!(listed.iter().any(|id| id == person));
    assert!(!listed.iter().any(|id| id == review));
}

#[tokio::test]
async fn a_registered_hidden_session_is_not_recreated_as_an_offline_session() {
    let mut world = world();
    let review = "7b26a9f9201f4d3380a655e33b20e887";
    let person = "d4005cc839f84411aa3df250a51ce5fa";
    let mut remote = FakeRemote::new(&[(review, "Review")]);
    remote.hidden = vec![review];
    with_remote(&mut world, Arc::new(remote));
    let home = world._temp.path();
    let (core, _signals) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app-data"),
            env: Default::default(),
            version: "test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        },
        Plugins {
            sessions: Arc::new(world.sessions),
            ..Default::default()
        },
    );
    core.store
        .update(|store| {
            for id in [review, person] {
                store.registrations.push(
                    serde_json::from_value(serde_json::json!({
                        "name": id, "agentID": id,
                        "target": Target::new(SessionKind::Devin, id),
                        "title": id, "baseURL": "https://example.invalid",
                        "registeredAt": "2026-10-28T00:00:00Z"
                    }))
                    .unwrap(),
                );
            }
        })
        .unwrap();
    let listed = crate::relay::local_methods::sessions_list(&core).await;
    assert_eq!(listed.sessions.len(), 1);
    assert_eq!(listed.sessions[0].target.id, person);
    assert_eq!(listed.sessions[0].running, Some(false));
    // Keep registration removal available independently of session presentation.
    assert_eq!(core.store.snapshot().registrations.len(), 2);
}

/// A signed-in core for one build (`build`, its data folder under `home`)
/// whose account shares `claims` with the other builds on the computer.
fn build_over(
    home: &std::path::Path,
    build: &str,
    claims: Option<&std::path::Path>,
    fake: &fake_relaycast::FakeRelaycast,
    sessions: Arc<LocalSessions>,
) -> Arc<Core> {
    use crate::relay::test_account::TestAccount;
    let data = home.join(build);
    fake_relaycast::sign_in_store(&data, fake_relaycast::WORKSPACE_KEY, &fake.base_url);
    let mut account = TestAccount::new();
    account.auto_activate_by_default = true;
    account.auto_activation_claims_dir = claims.map(Into::into);
    let (core, _signals) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join(format!("{build}.sock"))).unwrap(),
            home: home.into(),
            app_data_dir: data,
            env: Default::default(),
            version: "test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        },
        Plugins {
            sessions,
            account: Some(account.into_plugin()),
            ..Default::default()
        },
    );
    core.rediscover_workspace();
    core.store
        .update(|store| store.extras.pi_auto_activate = Some(true))
        .unwrap();
    core
}

// Two builds of the desktop on one computer (the app and a site profile
// build) both discover the same chat. Only the first to claim it puts it on
// the relay; the other leaves it to that build, so the workspace sees one
// identity for the chat, not one per build.
#[tokio::test]
async fn only_one_build_on_a_computer_activates_a_session() {
    let mut world = world();
    let target = live_pi_session(&mut world);
    let home = world._temp.path().to_path_buf();
    let claims = home.join("claims");
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let sessions = Arc::new(world.sessions);
    let main = build_over(&home, "desktop", Some(&claims), &fake, sessions.clone());
    let skip = build_over(
        &home,
        "desktop.skip",
        Some(&claims),
        &fake,
        sessions.clone(),
    );

    assert!(main.activate_new_sessions().await.is_empty());
    assert!(skip.activate_new_sessions().await.is_empty());
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 1);
    assert!(main.store.read(|s| s.registration_for(&target).is_some()));
    assert!(skip.store.read(|s| s.registrations.is_empty()));
    // The owner keeps it on every later pass, and the other build still
    // leaves it alone.
    assert!(main.activate_new_sessions().await.is_empty());
    assert!(skip.activate_new_sessions().await.is_empty());
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 1);
    assert!(main.store.read(|s| s
        .registration_for(&target)
        .is_some_and(|r| r.missing_since.is_none())));
    assert!(!main.activated_elsewhere(&target, false).await);
    assert!(skip.activated_elsewhere(&target, false).await);
}

// A build whose registration fails lets its claim go at once, so a build
// that can put the chat on is not kept waiting for it.
#[tokio::test]
async fn a_build_whose_activation_fails_lets_its_claim_go() {
    let mut world = world();
    let target = live_pi_session(&mut world);
    let home = world._temp.path().to_path_buf();
    let claims = home.join("claims");
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let sessions = Arc::new(world.sessions);
    let main = build_over(&home, "desktop", Some(&claims), &fake, sessions.clone());
    let skip = build_over(
        &home,
        "desktop.skip",
        Some(&claims),
        &fake,
        sessions.clone(),
    );
    fake.set_api_error("POST /v1/agents", Some((400, "invalid_request")));
    assert!(!main.activate_new_sessions().await.is_empty());
    assert!(main.store.read(|s| s.registration_for(&target).is_none()));
    assert!(!skip.activated_elsewhere(&target, false).await);
    fake.set_api_error("POST /v1/agents", None);
    assert!(skip.activate_new_sessions().await.is_empty());
    assert!(skip.store.read(|s| s.registration_for(&target).is_some()));
}

// With this pass's admission budget spent, a chat no build holds is still
// journaled as waiting for the rate limit, and one another build holds is
// cleared instead: nothing here blocks it.
#[tokio::test]
async fn with_the_budget_spent_only_an_unheld_session_waits() {
    let mut world = world();
    let target = live_pi_session(&mut world);
    let home = world._temp.path().to_path_buf();
    let claims = home.join("claims");
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let sessions = Arc::new(world.sessions);
    let main = build_over(&home, "desktop", Some(&claims), &fake, sessions.clone());
    let skip = build_over(
        &home,
        "desktop.skip",
        Some(&claims),
        &fake,
        sessions.clone(),
    );
    let failure = |core: &Core| {
        core.store.read(|s| {
            s.auto_activation_failures
                .as_ref()
                .and_then(|failures| failures.get(&target.key()))
                .map(|failure| failure.message.clone())
        })
    };
    let spend_budget = |core: &Core| {
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        core.store
            .update(|s| {
                s.auto_activation_events = Some(vec![
                        now;
                        crate::relay::agents::AUTO_ACTIVATE_MAX_PER_WINDOW
                    ])
            })
            .unwrap();
    };

    spend_budget(&main);
    assert!(main.activate_new_sessions().await.is_empty());
    assert_eq!(
        failure(&main).as_deref(),
        Some("Waiting for the auto-activation rate limit."),
        "nobody holds it: it waits"
    );
    assert!(main.store.read(|s| s.registration_for(&target).is_none()));

    assert!(skip.activate_new_sessions().await.is_empty());
    assert!(skip.store.read(|s| s.registration_for(&target).is_some()));
    spend_budget(&main);
    assert!(main.activate_new_sessions().await.is_empty());
    assert_eq!(failure(&main), None, "the other build holds it: cleared");
    assert!(main.store.read(|s| s.registration_for(&target).is_none()));
}

// A build whose activation failed, and that then leaves the chat to another
// build which put it on, no longer reports the chat as blocked.
#[tokio::test]
async fn a_failure_is_cleared_once_another_build_holds_the_session() {
    let mut world = world();
    let target = live_pi_session(&mut world);
    let home = world._temp.path().to_path_buf();
    let claims = home.join("claims");
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let sessions = Arc::new(world.sessions);
    let main = build_over(&home, "desktop", Some(&claims), &fake, sessions.clone());
    let skip = build_over(
        &home,
        "desktop.skip",
        Some(&claims),
        &fake,
        sessions.clone(),
    );
    let blocked = |core: &Core| {
        core.store.read(|s| {
            s.auto_activation_failures
                .as_ref()
                .is_some_and(|failures| failures.contains_key(&target.key()))
        })
    };

    fake.set_api_error("POST /v1/agents", Some((400, "invalid_request")));
    assert!(!main.activate_new_sessions().await.is_empty());
    assert!(blocked(&main), "the failure is journaled");
    fake.set_api_error("POST /v1/agents", None);
    assert!(skip.activate_new_sessions().await.is_empty());
    assert!(skip.store.read(|s| s.registration_for(&target).is_some()));

    main.activate_new_sessions().await;
    assert!(
        !blocked(&main),
        "the other build holds it: nothing blocks it here"
    );
    assert!(main.store.read(|s| s.registration_for(&target).is_none()));
}

// An earlier duplicate that carries a webhook stays: leaving would delete
// the webhook and its channel rather than hand them to the kept agent.
#[tokio::test]
async fn a_duplicate_with_a_webhook_is_not_retired() {
    let mut world = world();
    let target = live_pi_session(&mut world);
    let home = world._temp.path().to_path_buf();
    let claims = home.join("claims");
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let sessions = Arc::new(world.sessions);
    let old_skip = build_over(&home, "desktop.skip", None, &fake, sessions.clone());
    assert!(old_skip.activate_new_sessions().await.is_empty());
    old_skip
        .store
        .update(|store| {
            let registration = store
                .registrations
                .iter_mut()
                .find(|r| r.target == target)
                .unwrap();
            registration.webhook = Some(crate::relay::store::Webhook {
                id: "wh_1".into(),
                url: "https://example.test/hook".into(),
                token: crate::relay::workspace::Secret::new("wh_live_x"),
                channel_name: "hook".into(),
                channel_id: "ch_1".into(),
            });
        })
        .unwrap();
    drop(old_skip);
    let main = build_over(&home, "desktop", Some(&claims), &fake, sessions.clone());
    assert!(main.activate_new_sessions().await.is_empty());
    let skip = build_over(
        &home,
        "desktop.skip",
        Some(&claims),
        &fake,
        sessions.clone(),
    );
    assert!(skip.activate_new_sessions().await.is_empty());
    assert!(skip.store.read(|s| s
        .registration_for(&target)
        .is_some_and(|r| r.missing_since.is_none())));
}

// A build from before claims already put the chat on the relay, and so did
// another: once both share claims, the one that claims first keeps its
// agent and the other's automatic agent starts its grace to leave.
#[tokio::test]
async fn an_earlier_duplicate_leaves_once_another_build_holds_the_session() {
    let mut world = world();
    let target = live_pi_session(&mut world);
    let home = world._temp.path().to_path_buf();
    let claims = home.join("claims");
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let sessions = Arc::new(world.sessions);
    let old_skip = build_over(&home, "desktop.skip", None, &fake, sessions.clone());
    assert!(old_skip.activate_new_sessions().await.is_empty());
    drop(old_skip);
    let main = build_over(&home, "desktop", Some(&claims), &fake, sessions.clone());
    assert!(main.activate_new_sessions().await.is_empty());
    assert!(main.store.read(|s| s.registration_for(&target).is_some()));
    let posts = fake.calls("POST", "/v1/agents").len();

    let skip = build_over(
        &home,
        "desktop.skip",
        Some(&claims),
        &fake,
        sessions.clone(),
    );
    let registration = |core: &Core| core.store.read(|s| s.registration_for(&target).cloned());
    assert!(registration(&skip).is_some_and(|r| r.auto_activated == Some(true)));
    assert!(skip.activate_new_sessions().await.is_empty());
    assert!(
        registration(&skip).is_some_and(|r| r.missing_since.is_some()),
        "the duplicate is no longer eligible and leaves after the grace"
    );
    assert!(main.activate_new_sessions().await.is_empty());
    assert!(registration(&main).is_some_and(|r| r.missing_since.is_none()));
    assert_eq!(fake.calls("POST", "/v1/agents").len(), posts);
}

// Without a shared folder (the CLI's core) each core decides alone.
#[tokio::test]
async fn builds_without_shared_claims_each_activate_a_session() {
    let mut world = world();
    let target = live_pi_session(&mut world);
    let home = world._temp.path().to_path_buf();
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let sessions = Arc::new(world.sessions);
    let one = build_over(&home, "one", None, &fake, sessions.clone());
    let two = build_over(&home, "two", None, &fake, sessions.clone());
    assert!(one.activate_new_sessions().await.is_empty());
    assert!(two.activate_new_sessions().await.is_empty());
    for core in [&one, &two] {
        assert!(core.store.read(|s| s.registration_for(&target).is_some()));
    }
}

#[test]
fn source_admission_handles_cloud_chats_without_local_directories() {
    use crate::relay::session_sources::{RemoteSessions, RemoteSources};
    struct Source(Option<bool>);
    impl RemoteSessions for Source {
        fn sessions(&self, _: &LocalConfig, _: SessionKind) -> Vec<DiscoveredSession> {
            Vec::new()
        }
        fn may_join(&self, _: &DiscoveredSession) -> Option<bool> {
            self.0
        }
    }
    let mut world = world();
    let mut row = DiscoveredSession {
        target: Target::new(SessionKind::ClaudeCloud, "cse_test_chat"),
        title: "Chat".into(),
        directory: None,
        updated_at_ms: Some(1),
        host: Some("claude.ai".into()),
        live: true,
        holder: None,
    };
    assert!(!world.sessions.auto_activates(&row));
    world.sessions.config.sources.remote = RemoteSources(vec![Arc::new(Source(Some(true)))]);
    assert!(world.sessions.auto_activates(&row));
    row.live = false;
    assert!(
        !world.sessions.auto_activates(&row),
        "a source cannot resurrect a non-live row"
    );
    row.live = true;
    world.sessions.config.sources.remote = RemoteSources(vec![Arc::new(Source(Some(false)))]);
    assert!(!world.sessions.auto_activates(&row));
    world.sessions.config.sources.remote = RemoteSources(vec![Arc::new(Source(None))]);
    assert!(
        !world.sessions.auto_activates(&row),
        "unclaimed rows retain ordinary admission checks"
    );
    row.target = Target::new(SessionKind::Codex, THREAD);
    row.directory = Some("/source-admission/allowed".into());
    world.sessions.config.auto_activate_excluded_dirs = vec!["/source-admission/excluded".into()];
    assert!(
        world.sessions.auto_activates(&row),
        "an unclaimed live local row passes ordinary admission"
    );
    world.sessions.config.sources.remote = RemoteSources(vec![Arc::new(Source(Some(false)))]);
    assert!(
        !world.sessions.auto_activates(&row),
        "an explicit source veto must override otherwise admissible local policy"
    );
}

#[tokio::test]
async fn source_authority_is_rechecked_after_workspace_refresh_before_registration() {
    use crate::relay::session_sources::{RemoteSessions, RemoteSources};
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Source {
        checks: AtomicUsize,
        after_two: Option<bool>,
        row: DiscoveredSession,
    }
    impl RemoteSessions for Source {
        fn sessions(&self, _: &LocalConfig, kind: SessionKind) -> Vec<DiscoveredSession> {
            if kind == SessionKind::ClaudeCloud {
                vec![self.row.clone()]
            } else {
                Vec::new()
            }
        }
        fn may_join(&self, row: &DiscoveredSession) -> Option<bool> {
            if row.target != self.row.target {
                return None;
            }
            // Discovery and the first admission check succeed. Authority is
            // revoked or withdrawn when registration rechecks after refresh.
            if self.checks.fetch_add(1, Ordering::SeqCst) < 2 {
                Some(true)
            } else {
                self.after_two
            }
        }
    }
    for after_two in [Some(true), Some(false), None] {
        let mut world = world();
        let target = Target::new(SessionKind::ClaudeCloud, "cse_01AbCdEfGhIjKlMn");
        let source = Arc::new(Source {
            checks: AtomicUsize::new(0),
            after_two,
            row: DiscoveredSession {
                target: target.clone(),
                title: "Cloud chat".into(),
                directory: None,
                updated_at_ms: Some(1),
                host: Some("claude.ai".into()),
                live: true,
                holder: None,
            },
        });
        world.sessions.config.sources.remote = RemoteSources(vec![source.clone()]);
        let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
        let (core, _signals) = core_over(world._temp.path(), &fake, Arc::new(world.sessions));
        core.store
            .update(|store| store.auto_activate = Some(true))
            .unwrap();
        core.activate_new_sessions().await;
        assert!(
            source.checks.load(Ordering::SeqCst) >= 3,
            "final admission check must run: {after_two:?}"
        );
        let allowed = after_two == Some(true);
        assert_eq!(
            fake.calls("POST", "/v1/agents").len(),
            usize::from(allowed),
            "stale source authority: {after_two:?}"
        );
        assert_eq!(
            core.store
                .read(|store| store.registration_for(&target).is_some()),
            allowed,
            "stale registration: {after_two:?}"
        );
    }
}

#[tokio::test]
async fn source_authority_withdrawn_during_a_name_conflict_prevents_another_post() {
    use crate::relay::session_sources::{RemoteSessions, RemoteSources};
    use std::sync::atomic::{AtomicU8, Ordering};
    struct Source {
        authority: AtomicU8,
        row: DiscoveredSession,
    }
    impl RemoteSessions for Source {
        fn sessions(&self, _: &LocalConfig, kind: SessionKind) -> Vec<DiscoveredSession> {
            if kind == SessionKind::ClaudeCloud {
                vec![self.row.clone()]
            } else {
                Vec::new()
            }
        }
        fn may_join(&self, row: &DiscoveredSession) -> Option<bool> {
            if row.target != self.row.target {
                return None;
            }
            match self.authority.load(Ordering::SeqCst) {
                0 => Some(true),
                1 => Some(false),
                _ => None,
            }
        }
    }
    for authority in 0..4 {
        let mut world = world();
        let target = Target::new(SessionKind::ClaudeCloud, "cse_01AbCdEfGhIjKlMn");
        let source = Arc::new(Source {
            authority: AtomicU8::new(0),
            row: DiscoveredSession {
                target: target.clone(),
                title: "Cloud chat".into(),
                directory: None,
                updated_at_ms: Some(1),
                host: Some("claude.ai".into()),
                live: true,
                holder: None,
            },
        });
        world.sessions.config.sources.remote = RemoteSources(vec![source.clone()]);
        let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
        fake.seed_agent(
            &crate::relay::agents::suggested_name(&source.row),
            "agent",
            serde_json::json!({}),
        );
        let release = fake.hold("POST /v1/agents");
        let (core, _signals) = core_over(world._temp.path(), &fake, Arc::new(world.sessions));
        core.store
            .update(|store| store.auto_activate = Some(true))
            .unwrap();
        let activation = tokio::spawn({
            let core = core.clone();
            async move { core.activate_new_sessions().await }
        });
        fake.wait_for("first conflicting registration", |fake| {
            fake.held("POST /v1/agents") == 1
        })
        .await;
        source
            .authority
            .store(if authority == 3 { 0 } else { authority }, Ordering::SeqCst);
        if authority == 3 {
            core.store
                .update(|store| store.auto_activate = Some(false))
                .unwrap();
        }
        release.send(true).unwrap();
        activation.await.unwrap();
        let allowed = authority == 0;
        assert_eq!(
            fake.calls("POST", "/v1/agents").len(),
            if allowed { 2 } else { 1 },
            "retry used stale authority: {authority}"
        );
        assert_eq!(
            core.store
                .read(|store| store.registration_for(&target).is_some()),
            allowed
        );
    }
}

#[test]
fn late_source_veto_rejects_previously_admitted_local_candidate() {
    use crate::relay::session_sources::{RemoteSessions, RemoteSources};
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Source(AtomicBool);
    impl RemoteSessions for Source {
        fn sessions(&self, _: &LocalConfig, _: SessionKind) -> Vec<DiscoveredSession> {
            Vec::new()
        }
        fn may_join(&self, _: &DiscoveredSession) -> Option<bool> {
            self.0.load(Ordering::SeqCst).then_some(false)
        }
    }
    let mut w = world();
    let target = live_pi_session(&mut w);
    let source = Arc::new(Source(AtomicBool::new(false)));
    w.sessions.config.sources.remote = RemoteSources(vec![source.clone()]);
    let candidate = w
        .sessions
        .automatic_candidates()
        .into_iter()
        .find(|c| c.session.target == target)
        .unwrap();
    assert!(!candidate.source_admitted);
    assert_eq!(candidate.runtime.is_some(), false);
    assert!(w.sessions.automatic_candidate_current(&candidate));
    source.0.store(true, Ordering::SeqCst);
    assert!(!w.sessions.automatic_candidate_current(&candidate));
    source.0.store(false, Ordering::SeqCst);
    assert!(w.sessions.automatic_candidate_current(&candidate));
}
