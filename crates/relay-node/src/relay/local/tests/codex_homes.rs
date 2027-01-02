//! Delivery into, and reading from, Codex threads in another shared Codex
//! home (`local::codex_homes`), against fake routes that record which home's
//! queue each message went to.
use super::*;
use crate::relay::codex_dirs::CodexHomes;
use crate::relay::inject::InputStore;
use crate::relay::local::codex_homes::{
    HomeKey, HOMES_UNREADABLE, HOME_NOT_SHARED, INDEX_FILE, IN_SEVERAL_HOMES, LEFT_HOME,
};

/// What one home's routes were asked to queue: (home, thread).
type Sent = Arc<Mutex<Vec<(PathBuf, String)>>>;

/// A live terminal Codex in `home` whose queue takes every message.
struct HomeQueue {
    home: PathBuf,
    sent: Sent,
}

impl CodexRoutes for HomeQueue {
    fn input_store(&self) -> Option<InputStore> {
        Some(InputStore::Codex {
            home: self.home.clone(),
            sqlite_home: self.home.clone(),
        })
    }
    /// Codex recorded every handoff once the test marks the home so.
    fn recorded(&self, _: &str, _: &str) -> bool {
        self.home.join("RECORDED").exists()
    }
    fn queue_waiting(&self, _: &str, _: &str) -> Option<bool> {
        Some(false)
    }
    fn relay_waiting(&self, _: &str) -> Option<bool> {
        Some(false)
    }
    /// A turn is running once the test marks the home so.
    fn idle(&self, _: &str) -> bool {
        !self.home.join("BUSY").exists()
    }
    fn thread_live(&self, _: &str) -> bool {
        self.home.join("BUSY").exists()
    }
    fn app_server(&self, _: &str, _: &str, _: &str) -> Result<bool, TurnError> {
        Ok(false)
    }
    fn window(&self, _: &str, _: &str, _: &str) -> Result<bool, TurnError> {
        Ok(false)
    }
    fn terminal_live(&self, _: &str) -> bool {
        true
    }
    fn queue_send(&self, thread: &str, _: &str) -> Result<(), QueueError> {
        self.sent
            .lock()
            .unwrap()
            .push((self.home.clone(), thread.to_string()));
        Ok(())
    }
    fn cleanup(&self, _: &str, _: &str) {}
    /// A Conductor chat once the test marks the home so.
    fn conductor_owned(&self, _: &str) -> bool {
        self.home.join("CONDUCTOR").exists()
    }
}

/// The default home, and the `.codex-2` and `.codex-3` siblings beside it.
/// What the index keeps for a thread bound to `home`: its real path.
fn bound(home: &Path) -> HomeKey {
    HomeKey::Home(crate::relay::config_dirs::real(home))
}

fn homes(world: &World) -> (PathBuf, PathBuf, PathBuf) {
    let root = world._temp.path();
    (
        root.join(".codex"),
        root.join(".codex-2"),
        root.join(".codex-3"),
    )
}

/// An injector over `config` whose every router, the default's and each
/// other home's, records its queue into `sent`; the default router holds
/// `inbox`.
fn injector_with(
    world: &World,
    config: LocalConfig,
    sent: &Sent,
    inbox: Arc<codex::stop_hook::StopHookInbox>,
) -> LocalInjector {
    let default = HomeQueue {
        home: config.codex.home.clone(),
        sent: sent.clone(),
    };
    let sent = sent.clone();
    LocalInjector::new(
        config,
        world.table.clone(),
        CodexRouter::new(Arc::new(default)).with_stop_hook(inbox),
        ServingPath::default(),
    )
    .with_home_routes(Arc::new(
        move |config: CodexConfig, _: Arc<dyn ProcessTable>, _: u32| {
            Arc::new(HomeQueue {
                home: config.home,
                sent: sent.clone(),
            }) as Arc<dyn CodexRoutes>
        },
    ))
}

fn injector(world: &World, sent: &Sent) -> LocalInjector {
    injector_with(
        world,
        world.sessions.config.clone(),
        sent,
        Arc::new(codex::stop_hook::StopHookInbox::default()),
    )
}

fn sent() -> Sent {
    Arc::new(Mutex::new(Vec::new()))
}

/// Delivered, or handed to the queue and waiting for Codex to record it.
fn handed(outcome: &InjectOutcome) -> bool {
    matches!(
        outcome,
        InjectOutcome::Delivered | InjectOutcome::Accepted(_)
    )
}

#[test]
fn a_thread_in_another_shared_home_is_delivered_through_that_homes_queue() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&default, OTHER_THREAD);
    seed_codex_thread(&second, THREAD);
    let sent = sent();
    let inbox = Arc::new(codex::stop_hook::StopHookInbox::default());
    inbox.set_ready(true);
    let injector = injector_with(&world, world.sessions.config.clone(), &sent, inbox);
    let target = Target::new(SessionKind::Codex, THREAD);

    let outcome = injector.inject(&target, "home-message", "hello");
    assert!(handed(&outcome), "{outcome:?}");
    assert_eq!(
        *sent.lock().unwrap(),
        [(second.clone(), THREAD.to_string())]
    );
    assert_eq!(injector.home_index.get(THREAD), Some(bound(&second)));
    // That home's router has no hook yet, though the default home's is
    // ready: its threads take the queue route.
    let CodexRoute::Home(router, config) = injector.codex_route(&target) else {
        panic!("the thread's own home");
    };
    assert_eq!(config.home, second);
    assert_eq!(config.sqlite_home, second);
    assert!(!router.hook_ready());
    assert!(injector.codex.hook_ready());
    // Its input store is that home's, and a Connect handoff goes there too.
    assert_eq!(
        injector.prepare_input_store(&target, "pinned-message"),
        Some(InputStore::Codex {
            home: second.clone(),
            sqlite_home: second.clone(),
        })
    );
    sent.lock().unwrap().clear();
    let outcome = injector.inject_connect(&target, "connect-message", "hello");
    assert!(handed(&outcome), "{outcome:?}");
    assert_eq!(*sent.lock().unwrap(), [(second, THREAD.to_string())]);
    // Replies are checked in that home, which says the same as the default.
    assert_eq!(injector.codex_config_for(&target), Some(config));
}

#[test]
fn a_thread_in_two_homes_is_refused() {
    let world = world();
    let (default, second, third) = homes(&world);
    seed_codex_thread(&second, THREAD);
    seed_codex_thread(&third, THREAD);
    let sent = sent();
    let injector = injector(&world, &sent);
    let target = Target::new(SessionKind::Codex, THREAD);

    assert!(matches!(
        injector.inject(&target, "two-homes", "hello"),
        InjectOutcome::Refused(reason) if reason == IN_SEVERAL_HOMES
    ));
    assert!(matches!(
        injector.inject_connect(&target, "two-homes-connect", "hello"),
        InjectOutcome::Refused(reason) if reason == IN_SEVERAL_HOMES
    ));
    assert_eq!(
        injector.prepare_input_store(&target, "two-homes"),
        Some(InputStore::Unavailable)
    );
    assert_eq!(injector.codex_config_for(&target), None);
    assert!(sent.lock().unwrap().is_empty());

    // The default home counts as one of the two.
    std::fs::remove_dir_all(&third).unwrap();
    seed_codex_thread(&default, THREAD);
    assert!(matches!(
        injector.inject(&target, "default-and-another", "hello"),
        InjectOutcome::Refused(reason) if reason == IN_SEVERAL_HOMES
    ));
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn an_unshared_home_is_never_used() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let file = world._temp.path().join("relay").join("codex-homes.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut config = world.sessions.config.clone();
    config.codex_homes = CodexHomes::at(Some(file), Vec::new());
    let target = Target::new(SessionKind::Codex, THREAD);

    // Proven in the shared home first.
    let sent = sent();
    let inbox = Arc::new(codex::stop_hook::StopHookInbox::default());
    let injector = injector_with(&world, config.clone(), &sent, inbox.clone());
    assert!(handed(&injector.inject(&target, "while-shared", "hello")));
    assert_eq!(
        *sent.lock().unwrap(),
        [(second.clone(), THREAD.to_string())]
    );
    sent.lock().unwrap().clear();

    // Turned off: once proven there, the thread never falls back to the
    // default home's queue.
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    assert!(matches!(
        injector.inject(&target, "after-unsharing", "hello"),
        InjectOutcome::Refused(reason) if reason == HOME_NOT_SHARED
    ));
    assert_eq!(injector.codex_config_for(&target), None);
    assert_eq!(injector.final_answer(&target, "123456abcdef"), None);
    assert!(sent.lock().unwrap().is_empty());

    // After a restart the binding is read back: still refused.
    let fresh = injector_with(&world, config.clone(), &sent, inbox.clone());
    assert!(matches!(
        fresh.codex_route(&target),
        CodexRoute::Refused(reason) if reason == HOME_NOT_SHARED
    ));

    // Never proven there, the unshared home is not looked at: the thread is
    // the default home's, as before other homes.
    add_thread(&second, OTHER_THREAD);
    let other = Target::new(SessionKind::Codex, OTHER_THREAD);
    assert!(matches!(fresh.codex_route(&other), CodexRoute::Default));
    assert!(handed(&fresh.inject(&other, "never-shared", "hello")));
    assert_eq!(*sent.lock().unwrap(), [(default, OTHER_THREAD.to_string())]);
}

#[test]
fn a_fleet_worker_still_beats_a_shared_home() {
    let world = world();
    let (_, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let fleet_home = world._temp.path().join(".codex/relay-agents/fleet-codex");
    seed_codex_thread_with_source(&fleet_home, THREAD, "future-fleet-source");
    world.table.insert(
        500,
        FakeProcess {
            environment: [(
                "CODEX_SQLITE_HOME".into(),
                fleet_home.to_string_lossy().into_owned(),
            )]
            .into(),
            ..process(1, 50)
        },
    );
    let sent = sent();
    let injector = injector(&world, &sent);
    let target = Target::new(SessionKind::Codex, THREAD);

    assert!(matches!(
        injector.codex_route(&target),
        CodexRoute::Unavailable(reason) if reason.contains("not published")
    ));
    assert!(matches!(
        injector.inject_connect(&target, "fleet-first", "hello"),
        InjectOutcome::Retry(reason) if reason.contains("not published")
    ));
    assert!(matches!(
        injector.inject(&target, "fleet-first-message", "hello"),
        InjectOutcome::Waiting(reason) if reason.contains("not published")
    ));
    assert_eq!(
        injector.prepare_input_store(&target, "fleet-first"),
        Some(InputStore::Unavailable)
    );
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn work_needs_a_live_holder_and_reads_only_the_shared_threads_home() {
    use crate::relay::session_status::SessionWorkState as State;
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    for (home, kind) in [(&default, "task_complete"), (&second, "task_started")] {
        let dir = home.join("sessions/2026/12/19");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("rollout-2026-12-19T08-00-00-{THREAD}.jsonl")),
            serde_json::json!({"type":"event_msg","payload":{"type":kind,"turn_id":"t"}})
                .to_string(),
        )
        .unwrap();
    }
    let target = Target::new(SessionKind::Codex, THREAD);
    let injector = injector(&world, &sent());
    // Establish the same home hint used during normal discovery.
    assert!(injector.prepare_input_store(&target, "test").is_some());
    let sessions = LocalSessions::new(world.sessions.config.clone(), world.table.clone())
        .with_codex_home_index(injector.home_index.clone());
    let read = || sessions.work_observations(std::slice::from_ref(&target));
    assert!(read().is_empty());
    let unshared = world._temp.path().join("private-home");
    let terminal = |home: &Path| FakeProcess {
        executable: Some(codex_exe()),
        arguments: vec!["codex".into(), "resume".into(), THREAD.into()],
        has_terminal: true,
        terminal_path: Some("/dev/ttys035".into()),
        open_files: vec![crate::relay::codex::processes::tests::writer(home, THREAD)],
        ..process(1, 500)
    };
    world.table.insert(500, terminal(&unshared));
    assert!(read().is_empty());
    assert!(sessions.navigation(&target).pid.is_none());
    world.table.insert(501, terminal(&second));
    let owner = || {
        let mut proof = crate::relay::sessions::DiscoveryProof::default();
        sessions
            .discover_with_proof(crate::relay::sessions::SessionPartition::Codex, &mut proof)
            .unwrap();
        proof.owners.remove(&target)
    };
    let first = owner().unwrap();
    assert_eq!(first.0, 501);
    world.table.insert(
        501,
        FakeProcess {
            start: 777,
            ..terminal(&second)
        },
    );
    assert_ne!(owner().unwrap(), first);
    assert_eq!(read()[&target].state, State::InProgress);
    assert_eq!(sessions.navigation(&target).pid, Some(501));
    world.table.remove(500);
    let legacy = |home: &Path| FakeProcess {
        open_files: vec![],
        environment: [("CODEX_HOME".into(), home.display().to_string())].into(),
        ..terminal(home)
    };
    world.table.insert(501, legacy(&unshared));
    assert!(read().is_empty());
    assert!(sessions.navigation(&target).pid.is_none());
    world.table.insert(501, legacy(&second));
    assert_eq!(read()[&target].state, State::InProgress);
    assert_eq!(sessions.navigation(&target).pid, Some(501));
}

#[test]
fn the_final_answer_is_read_from_the_threads_own_home() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let fixture = include_str!("../../../../tests/fixtures/codex/rollout.jsonl");
    let write = |home: &Path, answer: &str| {
        let directory = home.join("sessions/2026/12/19");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join(format!("rollout-2026-12-19T08-00-00-{THREAD}.jsonl")),
            fixture.replace("Codex answer", answer),
        )
        .unwrap();
    };
    write(&second, "answer from the second home");
    // A stray rollout under the default home must not be read.
    write(&default, "answer from the default home");
    let sent = sent();
    let injector = injector(&world, &sent);
    let target = Target::new(SessionKind::Codex, THREAD);

    assert_eq!(
        injector.final_answer(&target, "123456abcdef").as_deref(),
        Some("answer from the second home")
    );
    assert!(injector.codex_recorded(&target, "123456abcdef"));
    // The session directory reads the same home.
    let sessions = LocalSessions::new(world.sessions.config.clone(), world.table.clone())
        .with_codex_home_index(injector.home_index.clone());
    let activity = sessions.activity(&[(target.clone(), None)]);
    assert!(matches!(
        activity.get(&target).and_then(|seen| seen.turn.as_ref()),
        Some(crate::relay::activity::AgentTurn::Idle)
    ));
}

#[test]
fn an_input_store_for_an_unknown_or_unshared_home_is_refused() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let file = world._temp.path().join("relay").join("codex-homes.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut config = world.sessions.config.clone();
    config.codex_homes = CodexHomes::at(Some(file), Vec::new());
    let sent = sent();
    let injector = injector_with(
        &world,
        config.clone(),
        &sent,
        Arc::new(codex::stop_hook::StopHookInbox::default()),
    );
    let target = Target::new(SessionKind::Codex, THREAD);
    let store = |home: &Path| InputStore::Codex {
        home: home.to_path_buf(),
        sqlite_home: home.to_path_buf(),
    };

    // A shared home's store reaches that home's own router.
    let router = injector
        .original_input_router(Some(&store(&second)))
        .expect("a shared home's router");
    assert_eq!(router.input_store(), Some(store(&second)));
    // The default home's is the default router, as before.
    assert!(Arc::ptr_eq(
        &injector
            .original_input_router(Some(&store(&default)))
            .unwrap(),
        &injector.codex
    ));
    // No known home: refused, never read.
    let unknown = world._temp.path().join("elsewhere");
    assert!(injector
        .original_input_router(Some(&store(&unknown)))
        .is_none());
    assert_eq!(
        injector.progress_input_handoff(&target, "m", "text", Some(&store(&unknown)), false),
        None
    );
    assert_eq!(
        injector.consumed_input_in_store(&target, "m", "text", Some(&store(&unknown))),
        None
    );
    // A home no longer shared: refused too.
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    assert!(injector
        .original_input_router(Some(&store(&second)))
        .is_none());
    assert!(!injector.input_store_allowed(&second, &second));
}

#[test]
fn the_default_homes_threads_are_delivered_as_before() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&default, THREAD);
    let sent = sent();
    let inbox = Arc::new(codex::stop_hook::StopHookInbox::default());
    inbox.set_ready(true);

    // No other home: the default router, with no catalog read at all.
    let alone = injector_with(&world, world.sessions.config.clone(), &sent, inbox.clone());
    let target = Target::new(SessionKind::Codex, THREAD);
    assert!(matches!(alone.codex_route(&target), CodexRoute::Default));
    assert_eq!(alone.home_index.get(THREAD), None);
    assert!(handed(&alone.inject(&target, "alone", "hello")));
    assert_eq!(
        *sent.lock().unwrap(),
        [(default.clone(), THREAD.to_string())]
    );
    sent.lock().unwrap().clear();

    // Another home beside it, holding other threads: still the default.
    seed_codex_thread(&second, OTHER_THREAD);
    let beside = injector_with(&world, world.sessions.config.clone(), &sent, inbox);
    assert!(matches!(beside.codex_route(&target), CodexRoute::Default));
    assert!(handed(&beside.inject(&target, "beside", "hello")));
    assert_eq!(
        *sent.lock().unwrap(),
        [(default.clone(), THREAD.to_string())]
    );
    assert!(beside.codex.hook_ready());
    assert_eq!(
        beside.prepare_input_store(&target, "beside-pinned"),
        Some(InputStore::Codex {
            home: default.clone(),
            sqlite_home: default,
        })
    );
    assert!(beside.home_codex.lock().unwrap().is_empty());
}

/// A catalog Codex cannot have written: no `archived` column, so it can
/// never be read as holding or not holding a thread.
fn unreadable_catalog(home: &Path) {
    std::fs::create_dir_all(home).unwrap();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute_batch("create table threads (id text)").unwrap();
}

/// A config whose Codex home choices are kept in a file, so a test can turn
/// one off.
fn with_choices(world: &World) -> LocalConfig {
    let file = world._temp.path().join("relay").join("codex-homes.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let mut config = world.sessions.config.clone();
    config.codex_homes = CodexHomes::at(Some(file), Vec::new());
    config
}

/// Another unarchived thread in `home`'s catalog.
fn add_thread(home: &Path, thread: &str) {
    rusqlite::Connection::open(home.join("state_5.sqlite"))
        .unwrap()
        .execute(
            "insert into threads values (?1, 'Codex thread', 0, 'cli')",
            [thread],
        )
        .unwrap();
}

fn archive(home: &Path, thread: &str) {
    rusqlite::Connection::open(home.join("state_5.sqlite"))
        .unwrap()
        .execute("update threads set archived = 1 where id = ?1", [thread])
        .unwrap();
}

#[test]
fn an_unreadable_catalog_leaves_a_thread_unproven() {
    let world = world();
    let (default, second, third) = homes(&world);
    seed_codex_thread(&default, OTHER_THREAD);
    seed_codex_thread(&second, THREAD);
    // A third home whose catalog cannot be read may hold a second copy.
    unreadable_catalog(&third);
    let sent = sent();
    let injector = injector(&world, &sent);
    let target = Target::new(SessionKind::Codex, THREAD);
    assert!(matches!(
        injector.inject(&target, "unproven", "hello"),
        InjectOutcome::Waiting(reason) if reason == HOMES_UNREADABLE
    ));
    assert!(matches!(
        injector.inject_connect(&target, "unproven-connect", "hello"),
        InjectOutcome::Retry(reason) if reason == HOMES_UNREADABLE
    ));
    assert_eq!(injector.codex_config_for(&target), None);
    assert!(sent.lock().unwrap().is_empty());

    // An unreadable default catalog counts too.
    std::fs::remove_dir_all(&third).unwrap();
    std::fs::remove_dir_all(&default).unwrap();
    unreadable_catalog(&default);
    assert!(matches!(
        injector.inject(&target, "default-unreadable", "hello"),
        InjectOutcome::Waiting(reason) if reason == HOMES_UNREADABLE
    ));
    assert!(sent.lock().unwrap().is_empty());

    // A home with no catalog at all (signed in, never run) holds nothing.
    std::fs::remove_dir_all(&default).unwrap();
    std::fs::create_dir_all(&default).unwrap();
    std::fs::create_dir_all(&third).unwrap();
    std::fs::write(third.join("auth.json"), "{}").unwrap();
    assert!(handed(&injector.inject(&target, "readable", "hello")));
    assert_eq!(*sent.lock().unwrap(), [(second, THREAD.to_string())]);
}

#[cfg(unix)]
#[test]
fn a_catalog_that_cannot_be_looked_at_is_not_absence() {
    use std::os::unix::fs::PermissionsExt;
    let world = world();
    let (_, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    // A home named in the environment, so it is watched without a marker,
    // whose folder cannot be searched: its catalog cannot even be looked at.
    let locked = world._temp.path().join("locked-home");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::metadata(locked.join("state_5.sqlite")).is_ok() {
        // Running with privileges that bypass the folder's mode.
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let mut config = world.sessions.config.clone();
    config.codex_homes = CodexHomes::at(None, vec![locked.clone()]);
    let sent = sent();
    let injector = injector_with(
        &world,
        config,
        &sent,
        Arc::new(codex::stop_hook::StopHookInbox::default()),
    );
    let target = Target::new(SessionKind::Codex, THREAD);
    let route = injector.codex_route(&target);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        route,
        CodexRoute::Unavailable(reason) if reason == HOMES_UNREADABLE
    ));
    assert!(sent.lock().unwrap().is_empty());
}

#[test]
fn disabling_the_default_home_revokes_cached_and_implicit_runtime_hints() {
    let world = world();
    let (default, _, _) = homes(&world);
    let config = with_choices(&world);
    seed_codex_thread(&default, THREAD);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    assert!(sessions.codex_home_index.record(THREAD, HomeKey::Default));
    assert!(sessions.rollout_homes()(THREAD).is_some());
    config
        .codex_homes
        .set_shared(default.to_str().unwrap(), false, &default)
        .unwrap();
    assert!(sessions.rollout_homes()(THREAD).is_none());
    assert!(sessions.rollout_homes()("uncached").is_none());
    let (_, second, _) = homes(&world);
    seed_codex_thread(&second, OTHER_THREAD);
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), true, &default)
        .unwrap();
    let fresh = LocalSessions::new(config.clone(), world.table.clone());
    assert!(fresh.rollout_homes()(THREAD).is_none());
    assert_eq!(fresh.rollout_homes()(OTHER_THREAD).unwrap().home, second);
}

#[test]
fn an_unshared_default_home_is_not_counted() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&default, THREAD);
    seed_codex_thread(&second, THREAD);
    let config = with_choices(&world);
    config
        .codex_homes
        .set_shared(default.to_str().unwrap(), false, &default)
        .unwrap();
    let sent = sent();
    let injector = injector_with(
        &world,
        config,
        &sent,
        Arc::new(codex::stop_hook::StopHookInbox::default()),
    );
    let target = Target::new(SessionKind::Codex, THREAD);
    assert!(handed(&injector.inject(&target, "only-shared", "hello")));
    assert_eq!(*sent.lock().unwrap(), [(second, THREAD.to_string())]);
}

#[test]
fn activity_stops_once_a_home_is_unshared() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let fixture = include_str!("../../../../tests/fixtures/codex/rollout.jsonl");
    let directory = second.join("sessions/2026/12/19");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join(format!("rollout-2026-12-19T08-00-00-{THREAD}.jsonl")),
        fixture,
    )
    .unwrap();
    let config = with_choices(&world);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    let target = Target::new(SessionKind::Codex, THREAD);
    let turn = |sessions: &LocalSessions| {
        sessions
            .activity(&[(target.clone(), None)])
            .get(&target)
            .and_then(|seen| seen.turn.clone())
    };
    assert!(matches!(
        turn(&sessions),
        Some(crate::relay::activity::AgentTurn::Idle)
    ));
    // The rollout found before is not read once its home is turned off.
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    assert_eq!(turn(&sessions), None);
}

#[test]
fn a_thread_archived_in_another_home_is_found_after_a_restart() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&default, OTHER_THREAD);
    seed_codex_thread(&second, THREAD);
    archive(&second, THREAD);
    // A fresh index, as after a restart.
    let sessions = LocalSessions::new(world.sessions.config.clone(), world.table.clone());
    let target = Target::new(SessionKind::Codex, THREAD);
    let other = Target::new(SessionKind::Codex, OTHER_THREAD);
    assert_eq!(
        sessions.archived(&[target.clone(), other.clone()]),
        HashSet::from([target.clone()])
    );
    // Its home is now known: delivery refuses rather than using the default.
    assert_eq!(sessions.codex_home_index.get(THREAD), Some(bound(&second)));

    // Archived in two homes, or archived in one and live in another, it is
    // never archived: that would release a live agent.
    let fresh = LocalSessions::new(world.sessions.config.clone(), world.table.clone());
    seed_codex_thread(&homes(&world).2, THREAD);
    assert!(fresh.archived(&[target.clone()]).is_empty());
    archive(&homes(&world).2, THREAD);
    let fresh = LocalSessions::new(world.sessions.config.clone(), world.table.clone());
    assert!(fresh.archived(&[target]).is_empty());
}

#[test]
fn unsharing_the_last_other_home_never_archives_from_a_default_copy() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    // An archived copy of the same thread in the default home.
    seed_codex_thread(&default, THREAD);
    archive(&default, THREAD);
    let config = with_choices(&world);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    let target = Target::new(SessionKind::Codex, THREAD);
    assert!(sessions.codex_config_for(THREAD).is_some());
    assert_eq!(sessions.codex_home_index.get(THREAD), Some(bound(&second)));

    // Its home, the only other one, is turned off: the default copy says
    // nothing about the thread, so its agent is not released.
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    assert!(sessions.archived(std::slice::from_ref(&target)).is_empty());
}

#[test]
fn a_home_turned_off_is_not_observed_through_its_cached_router() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let config = with_choices(&world);
    let sent = sent();
    let injector = injector_with(
        &world,
        config.clone(),
        &sent,
        Arc::new(codex::stop_hook::StopHookInbox::default()),
    );
    let target = Target::new(SessionKind::Codex, THREAD);
    assert!(handed(
        &injector.inject_connect(&target, "handoff", "hello")
    ));
    std::fs::write(second.join("RECORDED"), "").unwrap();
    assert_eq!(
        injector.observe_connect(&target, "handoff", "hello"),
        InjectOutcome::Delivered
    );

    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    // Its rollout is no longer read: the handoff stays in doubt.
    assert!(matches!(
        injector.observe_connect(&target, "handoff", "hello"),
        InjectOutcome::InDoubt(reason) if reason.contains(HOME_NOT_SHARED)
    ));
    assert!(injector.hinted_home_router(&target).is_none());
    assert!(injector.bookkeeping_router(&target).is_none());
    // Withdrawing the relay's own handoff still reaches it.
    assert!(injector.cleanup_router(&target).is_some());
}

#[test]
fn another_homes_router_shares_no_hook_inbox() {
    let world = world();
    let (_, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let sent = sent();
    let inbox = Arc::new(codex::stop_hook::StopHookInbox::default());
    inbox.set_ready(true);
    let injector = injector_with(&world, world.sessions.config.clone(), &sent, inbox);
    let CodexRoute::Home(router, _) =
        injector.codex_route(&Target::new(SessionKind::Codex, THREAD))
    else {
        panic!("the thread's own home");
    };
    assert!(!router.hook_ready());
    assert!(!router.has_stop_hook());
}

#[test]
fn a_title_is_never_changed_in_the_default_home_for_a_thread_proven_elsewhere() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let config = with_choices(&world);
    let index = CodexHomeIndex::default();
    assert_eq!(
        crate::relay::local::proven_codex_config(&config, &index, THREAD).map(|c| c.home),
        Some(second.clone())
    );
    // A copy appears in the default home and the other home is turned off.
    seed_codex_thread(&default, THREAD);
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    assert_eq!(
        crate::relay::local::proven_codex_config(&config, &index, THREAD),
        None
    );
}

// Discovery (phase 3): every shared home's threads are listed, with the
// same proofs as the default home's.

/// A catalog in `home` with `threads`, each in `/code/relay`, as Codex
/// writes it for discovery.
fn seed_catalog(home: &Path, threads: &[&str]) {
    std::fs::create_dir_all(home).unwrap();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute_batch(
        "create table threads (id text, title text, cwd text, archived integer, source text, updated_at integer)",
    )
    .unwrap();
    for thread in threads {
        db.execute(
            "insert into threads values (?1, 'Codex thread', '/code/relay', 0, 'cli', 1790000000)",
            [thread],
        )
        .unwrap();
    }
}

/// A terminal Codex (pid `pid`) holding `thread`'s writer lock under
/// `home`'s `thread-writer-locks/`.
fn terminal_in(world: &World, pid: i32, home: &Path, thread: &str) {
    let locks = home.join("thread-writer-locks");
    std::fs::create_dir_all(&locks).unwrap();
    let lock = locks.join(format!("{thread}.lock"));
    std::fs::write(&lock, "").unwrap();
    world.table.insert(
        pid,
        FakeProcess {
            executable: Some(codex_exe()),
            arguments: vec!["codex".into()],
            has_terminal: true,
            open_files: vec![lock],
            ..process(1, 150)
        },
    );
}

/// The Codex rows one discovery pass lists, by thread: whether each is live.
fn listed(sessions: &LocalSessions) -> HashMap<String, bool> {
    sessions
        .discover_partition(SessionPartition::Codex)
        .unwrap_or_default()
        .into_iter()
        .map(|row| (row.target.id, row.live))
        .collect()
}

fn admitted(sessions: &LocalSessions, thread: &str) -> bool {
    sessions
        .auto_activation_sessions()
        .iter()
        .any(|row| row.target.id == thread)
}

#[test]
fn a_second_homes_session_is_discovered_and_bound_to_its_home() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_catalog(&default, &[OTHER_THREAD]);
    seed_catalog(&second, &[THREAD]);
    let sessions = LocalSessions::new(with_choices(&world), world.table.clone());

    // Listed, not live: nothing holds its writer lock.
    assert_eq!(
        listed(&sessions),
        HashMap::from([(OTHER_THREAD.into(), false), (THREAD.into(), false)])
    );
    assert_eq!(sessions.codex_home_index.get(THREAD), Some(bound(&second)));
    assert!(!admitted(&sessions, THREAD));

    // A lock under the default home proves nothing about `.codex-2`.
    terminal_in(&world, 600, &default, THREAD);
    assert_eq!(listed(&sessions).get(THREAD), Some(&false));
    world.table.remove(600);

    // A terminal Codex holding its lock under `.codex-2`: live, and
    // admitted automatically like a default home's thread.
    terminal_in(&world, 601, &second, THREAD);
    assert_eq!(listed(&sessions).get(THREAD), Some(&true));
    assert!(admitted(&sessions, THREAD));
    // The writer must be a trusted Codex of this user.
    world.table.insert(
        601,
        FakeProcess {
            executable: Some(codex_exe()),
            arguments: vec!["codex".into()],
            has_terminal: true,
            open_files: vec![second.join(format!("thread-writer-locks/{THREAD}.lock"))],
            uid: UID + 1,
            ..process(1, 150)
        },
    );
    assert_eq!(listed(&sessions).get(THREAD), Some(&false));
}

#[test]
fn an_unshared_home_is_not_listed() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_catalog(&default, &[OTHER_THREAD]);
    seed_catalog(&second, &[THREAD]);
    terminal_in(&world, 600, &second, THREAD);
    let config = with_choices(&world);
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    assert_eq!(
        listed(&sessions),
        HashMap::from([(OTHER_THREAD.into(), false)])
    );
    assert!(!admitted(&sessions, THREAD));
    assert_eq!(sessions.codex_home_index.get(THREAD), None);

    // Turned off after it was listed: gone from the next pass, and from
    // the rows kept for presentation.
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), true, &default)
        .unwrap();
    assert!(listed(&sessions).contains_key(THREAD));
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    assert!(!listed(&sessions).contains_key(THREAD));
    assert!(!sessions
        .sessions()
        .iter()
        .any(|row| row.target.id == THREAD));

    // The default home turned off is not listed either.
    config
        .codex_homes
        .set_shared(default.to_str().unwrap(), false, &default)
        .unwrap();
    assert!(listed(&sessions).is_empty());
}

#[test]
fn a_running_only_home_is_remembered_but_not_listed_until_shared() {
    use crate::relay::agents::SettingsExtension;
    let world = world();
    let (default, _, _) = homes(&world);
    seed_catalog(&default, &[OTHER_THREAD]);
    // A home neither a sibling, named nor added: only a running Codex's
    // `CODEX_HOME` names it.
    let work = world._temp.path().join("accounts").join("work");
    seed_catalog(&work, &[THREAD]);
    std::fs::write(work.join("auth.json"), "{}").unwrap();
    world.table.insert(
        610,
        FakeProcess {
            uid: crate::relay::peer::current_uid(),
            executable: Some(codex_exe()),
            arguments: vec!["codex".into()],
            environment: [("CODEX_HOME".to_string(), work.display().to_string())].into(),
            ..process(1, 160)
        },
    );
    let config = with_choices(&world);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    let target = Target::new(SessionKind::Codex, THREAD);

    // The pass remembers it, but a process's claim shares nothing.
    assert_eq!(
        listed(&sessions),
        HashMap::from([(OTHER_THREAD.into(), false)])
    );
    assert_eq!(config.codex_homes.recorded().running, vec![work.clone()]);
    assert_eq!(sessions.codex_home_index.get(THREAD), None);
    // Settings lists it, unshared.
    let settings = crate::relay::codex_dirs::CodexHomeSettings {
        homes: config.codex_homes.clone(),
        default: default.clone(),
        home: world._temp.path().to_path_buf(),
    };
    let row = |settings: &crate::relay::codex_dirs::CodexHomeSettings| {
        settings.get()["codex_homes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["path"] == work.display().to_string())
            .cloned()
            .unwrap()
    };
    assert_eq!(row(&settings)["origin"], "running");
    assert_eq!(row(&settings)["shared"], false);
    // Nor is anything delivered there.
    let sent = sent();
    let injector = injector_with(
        &world,
        config.clone(),
        &sent,
        Arc::new(codex::stop_hook::StopHookInbox::default()),
    );
    assert!(matches!(injector.codex_route(&target), CodexRoute::Default));

    // The person turns it on: listed, bound, and delivered to there.
    config
        .codex_homes
        .set_shared(work.to_str().unwrap(), true, &default)
        .unwrap();
    assert_eq!(row(&settings)["shared"], true);
    assert!(listed(&sessions).contains_key(THREAD));
    assert_eq!(sessions.codex_home_index.get(THREAD), Some(bound(&work)));
    assert!(handed(&injector.inject(&target, "running-home", "hello")));
    assert_eq!(*sent.lock().unwrap(), [(work.clone(), THREAD.to_string())]);
    // Still never trusted to hold a Codex program.
    assert!(!config.codex_homes.install_homes(&default).contains(&work));
}

#[test]
fn a_threads_home_survives_a_restart() {
    let world = world();
    let (_, second, _) = homes(&world);
    seed_catalog(&second, &[THREAD]);
    let config = with_choices(&world);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    assert!(listed(&sessions).contains_key(THREAD));
    let file = world._temp.path().join("relay").join(INDEX_FILE);
    assert!(file.exists());
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "kept privately");
    }

    // The thread leaves every catalog, and the core restarts.
    rusqlite::Connection::open(second.join("state_5.sqlite"))
        .unwrap()
        .execute("delete from threads", [])
        .unwrap();
    let restarted = LocalSessions::new(config.clone(), world.table.clone());
    assert_eq!(restarted.codex_home_index.get(THREAD), Some(bound(&second)));
    let sent = sent();
    let injector = injector_with(
        &world,
        config,
        &sent,
        Arc::new(codex::stop_hook::StopHookInbox::default()),
    );
    let target = Target::new(SessionKind::Codex, THREAD);
    // Refused in its own home, never sent to the default's.
    assert!(matches!(
        injector.codex_route(&target),
        CodexRoute::Refused(reason) if reason == LEFT_HOME
    ));
    assert!(matches!(
        injector.inject(&target, "after-restart", "hello"),
        InjectOutcome::Refused(_)
    ));
    assert!(sent.lock().unwrap().is_empty());
    // A Connect handoff accepted before the restart is observed in the
    // store that took it, not settled in doubt against the default's.
    std::fs::write(second.join("RECORDED"), "").unwrap();
    assert_eq!(
        injector.observe_connect(&target, "accepted-before", "hello"),
        InjectOutcome::Delivered
    );
    // And withdrawing it reaches that home's queue.
    assert!(injector.cleanup_router(&target).is_some());
}

#[test]
fn a_thread_in_two_homes_is_listed_in_neither() {
    let world = world();
    let (default, second, third) = homes(&world);
    seed_catalog(&second, &[THREAD]);
    seed_catalog(&third, &[THREAD, OTHER_THREAD]);
    terminal_in(&world, 600, &second, THREAD);
    let sessions = LocalSessions::new(with_choices(&world), world.table.clone());
    assert_eq!(
        listed(&sessions),
        HashMap::from([(OTHER_THREAD.into(), false)])
    );
    assert!(!admitted(&sessions, THREAD));
    assert_eq!(sessions.codex_home_index.get(THREAD), None);

    // The default home counts as one of the two: listed in neither.
    std::fs::remove_dir_all(&third).unwrap();
    seed_catalog(&default, &[THREAD]);
    assert!(!listed(&sessions).contains_key(THREAD));
    assert_eq!(sessions.codex_home_index.get(THREAD), None);

    // Proven in `.codex-2`, then found only in `.codex-3`: delivery refuses
    // it there, so it is not listed there either.
    std::fs::remove_dir_all(&default).unwrap();
    assert!(listed(&sessions).contains_key(THREAD));
    let was = bound(&second);
    std::fs::remove_dir_all(&second).unwrap();
    seed_catalog(&third, &[THREAD]);
    assert!(!listed(&sessions).contains_key(THREAD));
    assert_eq!(sessions.codex_home_index.get(THREAD), Some(was));
}

#[test]
fn the_default_homes_listing_is_unchanged() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_catalog(&default, &[THREAD]);
    terminal_in(&world, 600, &default, THREAD);
    let config = with_choices(&world);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    // No other home: listed as before, nothing recorded or kept.
    assert_eq!(listed(&sessions), HashMap::from([(THREAD.into(), true)]));
    assert_eq!(sessions.codex_home_index.get(THREAD), None);
    assert!(!world._temp.path().join("relay").join(INDEX_FILE).exists());

    // Another home beside it with its own thread changes nothing here.
    seed_catalog(&second, &[OTHER_THREAD]);
    assert_eq!(
        listed(&sessions),
        HashMap::from([(THREAD.into(), true), (OTHER_THREAD.into(), false)])
    );
    assert_eq!(sessions.codex_home_index.get(THREAD), None);
    sessions
        .discover_with_proof(SessionPartition::Codex, &mut Default::default())
        .unwrap();
    assert_eq!(sessions.codex_home_index.get(THREAD), None);
}

/// The list is Codex's recent threads: only those a process holds run, whether
/// or not they can take a message.
#[test]
fn a_recent_thread_no_process_holds_has_ended() {
    const HELD: &str = "01900000-0000-7000-8000-0000000000aa";
    let world = world();
    let (default, _, _) = homes(&world);
    seed_catalog(&default, &[THREAD, OTHER_THREAD, HELD]);
    terminal_in(&world, 600, &default, THREAD);
    // Another program's app-server: it holds the thread and runs no queue.
    world.table.insert(
        601,
        FakeProcess {
            executable: Some(codex_exe()),
            arguments: vec!["codex".into(), "app-server".into()],
            open_files: vec![crate::relay::codex::processes::tests::writer(
                &default, HELD,
            )],
            ..process(1, 601)
        },
    );
    let sessions = LocalSessions::new(world.sessions.config.clone(), world.table.clone());
    let ended = || {
        let mut proof = crate::relay::sessions::DiscoveryProof::default();
        let rows = sessions
            .discover_with_proof(SessionPartition::Codex, &mut proof)
            .unwrap();
        let live: HashMap<_, _> = rows.into_iter().map(|r| (r.target.id, r.live)).collect();
        assert_eq!(live[HELD], false);
        let mut ended: Vec<_> = proof.ended.into_iter().map(|t| t.id).collect();
        ended.sort();
        ended
    };
    assert_eq!(ended(), [OTHER_THREAD]);
    world.table.insert(600, FakeProcess::default());
    let mut both = vec![THREAD.to_string(), OTHER_THREAD.to_string()];
    both.sort();
    assert_eq!(ended(), both);

    // None of these shows which thread it holds, so nothing is shown to have
    // ended. Each pass reads the processes anew.
    let codex = |arguments: &[&str]| FakeProcess {
        executable: Some(codex_exe()),
        arguments: arguments.iter().map(|a| a.to_string()).collect(),
        has_terminal: true,
        ..process(1, 602)
    };
    let unseen = [
        ("a terminal too old for locks", codex(&["codex"])),
        (
            "one that may have switched",
            codex(&["codex", "resume", THREAD]),
        ),
        ("an exec without a lock", codex(&["codex", "exec", "hi"])),
        (
            "one whose executable cannot be read",
            FakeProcess {
                executable: None,
                ..codex(&["/opt/bin/codex"])
            },
        ),
        (
            "one whose signature is not trusted",
            FakeProcess {
                executable: Some("/elsewhere/codex".into()),
                ..codex(&["codex"])
            },
        ),
    ];
    for (why, unseen) in unseen {
        world.table.insert(602, unseen);
        assert!(ended().is_empty(), "{why}");
    }
    // These hold no thread.
    for server in ["app-server", "exec-server", "mcp-server"] {
        world.table.insert(602, codex(&["codex", server]));
        assert_eq!(ended(), both, "{server} with nothing loaded");
    }
    world
        .table
        .open_files_errors
        .lock()
        .unwrap()
        .insert(602, crate::relay::process::OpenFilesError::TimedOut);
    assert!(ended().is_empty(), "an unfinished scan");
    world.table.insert(
        602,
        FakeProcess {
            zombie: true,
            ..codex(&["codex"])
        },
    );
    assert_eq!(ended(), both, "one that has exited");
}

// Review follow-ups on discovery and the persisted index.

#[test]
fn two_cores_sharing_a_relay_home_keep_each_others_bindings() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join(INDEX_FILE);
    let default = temp.path().join(".codex");
    let (release, dev) = (CodexHomeIndex::default(), CodexHomeIndex::default());
    // Both attached before either binds anything.
    release.attach(file.clone(), &default);
    dev.attach(file.clone(), &default);
    let second = temp.path().join(".codex-2");
    let third = temp.path().join(".codex-3");
    assert!(release.bind_found(THREAD, &second));
    assert!(dev.bind_found(OTHER_THREAD, &third));
    let restarted = CodexHomeIndex::default();
    restarted.attach(file, &default);
    assert_eq!(restarted.get(THREAD), Some(bound(&second)));
    assert_eq!(restarted.get(OTHER_THREAD), Some(bound(&third)));
}

#[test]
fn a_malformed_saved_binding_loses_only_itself() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join(INDEX_FILE);
    let second = temp.path().join(".codex-2");
    std::fs::write(
        &file,
        serde_json::json!({"threads": {
            THREAD: second,
            OTHER_THREAD: 7,
            "not-a-thread": second,
            "019a0000-0000-7000-8000-000000000003": "relative/home",
        }})
        .to_string(),
    )
    .unwrap();
    let index = CodexHomeIndex::default();
    index.attach(file, &temp.path().join(".codex"));
    assert_eq!(index.get(THREAD), Some(bound(&second)));
    assert_eq!(index.get(OTHER_THREAD), None);
    assert_eq!(index.get("019a0000-0000-7000-8000-000000000003"), None);
}

#[test]
fn a_binding_that_could_not_be_saved_is_saved_once_it_can_be() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let relay = temp.path().join("relay");
    std::fs::create_dir_all(&relay).unwrap();
    let file = relay.join(INDEX_FILE);
    let index = CodexHomeIndex::default();
    index.attach(file.clone(), &temp.path().join(".codex"));
    std::fs::set_permissions(&relay, std::fs::Permissions::from_mode(0o500)).unwrap();
    if std::fs::write(relay.join("probe"), "").is_ok() {
        // Running with privileges that bypass the folder's mode.
        std::fs::set_permissions(&relay, std::fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let second = temp.path().join(".codex-2");
    assert!(index.bind_found(THREAD, &second));
    std::fs::set_permissions(&relay, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!file.exists());
    // The same binding found again is written now.
    assert!(index.bind_found(THREAD, &second));
    let restarted = CodexHomeIndex::default();
    restarted.attach(file, &temp.path().join(".codex"));
    assert_eq!(restarted.get(THREAD), Some(bound(&second)));
}

#[test]
fn a_home_that_became_the_default_is_no_other_home_after_a_restart() {
    let world = world();
    let (_, second, _) = homes(&world);
    seed_catalog(&second, &[THREAD]);
    let config = with_choices(&world);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    assert!(listed(&sessions).contains_key(THREAD));
    // The core restarts with `CODEX_HOME=~/.codex-2`.
    let mut promoted = config;
    promoted.codex = CodexConfig {
        startup_executable: None,
        home: second.clone(),
        sqlite_home: second.clone(),
        ..promoted.codex
    };
    let restarted = LocalSessions::new(promoted.clone(), world.table.clone());
    assert_eq!(restarted.codex_home_index.get(THREAD), None);
    assert!(listed(&restarted).contains_key(THREAD));
    let sent = sent();
    let injector = injector_with(
        &world,
        promoted,
        &sent,
        Arc::new(codex::stop_hook::StopHookInbox::default()),
    );
    assert!(matches!(
        injector.codex_route(&Target::new(SessionKind::Codex, THREAD)),
        CodexRoute::Default
    ));
}

#[test]
fn a_binding_through_a_link_stays_with_the_home_it_named() {
    let temp = tempfile::tempdir().unwrap();
    let (second, third) = (temp.path().join(".codex-2"), temp.path().join(".codex-3"));
    std::fs::create_dir_all(&second).unwrap();
    std::fs::create_dir_all(&third).unwrap();
    let link = temp.path().join("work-link");
    std::os::unix::fs::symlink(&second, &link).unwrap();
    let file = temp.path().join(INDEX_FILE);
    let index = CodexHomeIndex::default();
    index.attach(file.clone(), &temp.path().join(".codex"));
    // Found through the link: bound to the folder it names, which is the
    // watched `.codex-2` too.
    assert!(index.bind_found(THREAD, &link));
    let real = std::fs::canonicalize(&second).unwrap();
    assert_eq!(index.get(THREAD), Some(bound(&real)));
    assert!(index.bind_found(THREAD, &second));
    // The link now names `.codex-3`: the same thread found through it is
    // another home's, before and after a restart.
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&third, &link).unwrap();
    assert!(!index.bind_found(THREAD, &link));
    let restarted = CodexHomeIndex::default();
    restarted.attach(file, &temp.path().join(".codex"));
    assert_eq!(restarted.get(THREAD), Some(HomeKey::Home(real)));
    assert!(!restarted.bind_found(THREAD, &link));
}

#[test]
fn a_core_keeps_another_cores_binding_to_its_own_default_home() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join(INDEX_FILE);
    let (default, second) = (temp.path().join(".codex"), temp.path().join(".codex-2"));
    std::fs::create_dir_all(&second).unwrap();
    let release = CodexHomeIndex::default();
    release.attach(file.clone(), &default);
    assert!(release.bind_found(THREAD, &second));
    // A Dev build whose default home is `.codex-2` ignores that binding,
    // and writing one of its own keeps it in the file.
    let dev = CodexHomeIndex::default();
    dev.attach(file.clone(), &second);
    assert_eq!(dev.get(THREAD), None);
    assert!(dev.bind_found(OTHER_THREAD, &temp.path().join(".codex-3")));
    let restarted = CodexHomeIndex::default();
    restarted.attach(file, &default);
    assert_eq!(
        restarted.get(THREAD),
        Some(HomeKey::Home(std::fs::canonicalize(&second).unwrap()))
    );
}

#[test]
fn the_published_listing_drops_a_home_turned_off_while_reads_fail() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_catalog(&default, &[OTHER_THREAD]);
    seed_catalog(&second, &[THREAD]);
    let config = with_choices(&world);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    let published = sessions
        .discover_partition(SessionPartition::Codex)
        .unwrap();
    assert_eq!(published.len(), 2);
    // The default catalog breaks, so its partition keeps the last rows,
    // and the second home is turned off meanwhile.
    std::fs::write(default.join("state_5.sqlite"), b"not a database").unwrap();
    assert!(sessions
        .discover_partition(SessionPartition::Codex)
        .is_none());
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    // The filter reads no file: the next pass, failed again, refreshes it.
    assert!(sessions
        .discover_partition(SessionPartition::Codex)
        .is_none());
    let ids = |rows: Vec<DiscoveredSession>| {
        rows.into_iter()
            .map(|row| row.target.id)
            .collect::<HashSet<_>>()
    };
    assert_eq!(
        ids(sessions.filter_presentation(published.clone())),
        HashSet::from([OTHER_THREAD.to_string()])
    );
    // The default turned off too: nothing, and a pass says so even while
    // its catalog cannot be read.
    config
        .codex_homes
        .set_shared(default.to_str().unwrap(), false, &default)
        .unwrap();
    assert_eq!(
        sessions.discover_partition(SessionPartition::Codex),
        Some(Vec::new())
    );
    assert!(ids(sessions.filter_presentation(published)).is_empty());
    // A registration of a thread in a home turned off is not listed as an
    // offline row either.
    assert!(sessions.presentation_hides(&Target::new(SessionKind::Codex, THREAD)));
    assert!(sessions.presentation_hides(&Target::new(SessionKind::Codex, OTHER_THREAD)));
    assert!(!sessions.presentation_hides(&Target::new(SessionKind::Droid, THREAD)));
}

#[test]
fn a_confirmed_rename_in_another_home_survives_a_failed_read() {
    let world = world();
    let (_, second, third) = homes(&world);
    seed_catalog(&second, &[THREAD]);
    let sessions = LocalSessions::new(with_choices(&world), world.table.clone());
    assert!(listed(&sessions).contains_key(THREAD));
    sessions
        .set_codex_title(THREAD, || Ok("Renamed".to_string()))
        .unwrap();
    // Another home's catalog cannot be read: the kept row has the new title.
    unreadable_catalog(&third);
    let row = sessions
        .discover_partition(SessionPartition::Codex)
        .unwrap()
        .into_iter()
        .find(|row| row.target.id == THREAD)
        .unwrap();
    assert_eq!(row.title, "Renamed");
    assert!(!row.live);
}

#[test]
fn a_kept_row_is_dropped_once_a_readable_home_also_holds_it() {
    let world = world();
    let (_, second, third) = homes(&world);
    seed_catalog(&second, &[THREAD]);
    let sessions = LocalSessions::new(with_choices(&world), world.table.clone());
    assert!(listed(&sessions).contains_key(THREAD));
    // A copy appears in `.codex-3` while a fourth home cannot be read.
    seed_catalog(&third, &[THREAD]);
    unreadable_catalog(&world._temp.path().join(".codex-4"));
    // The pass completes (the publisher would keep the old rows on `None`)
    // and leaves the thread out.
    let rows = sessions
        .discover_partition(SessionPartition::Codex)
        .expect("the pass completes");
    assert!(!rows.iter().any(|row| row.target.id == THREAD));
}

#[test]
fn a_codex_candidate_is_not_admitted_once_its_home_is_turned_off() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_catalog(&second, &[THREAD]);
    terminal_in(&world, 600, &second, THREAD);
    let config = with_choices(&world);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    let candidate = sessions
        .automatic_candidates()
        .into_iter()
        .find(|candidate| candidate.session.target.id == THREAD)
        .unwrap();
    assert!(sessions.automatic_candidate_current(&candidate));
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    assert!(!sessions.automatic_candidate_current(&candidate));
}

#[test]
fn openidea_checks_the_shared_sqlite_home_for_catalog_and_runtime_candidates() {
    let world = world();
    let (_, second, _) = homes(&world);
    seed_catalog(&second, &[THREAD]);
    let sessions = LocalSessions::new(with_choices(&world), world.table.clone());
    world.table.insert(
        500,
        FakeProcess {
            executable: Some(codex::processes::openidea_app()),
            ..process(1, 5)
        },
    );
    terminal_in(&world, 600, &second, THREAD);
    let mut task = world.table.processes.lock().unwrap()[&600].clone();
    task.parent = 500;
    task.has_terminal = false;
    task.arguments.push("app-server".into());
    for runtime in [false, true] {
        if runtime {
            rusqlite::Connection::open(second.join("state_5.sqlite"))
                .unwrap()
                .execute_batch("alter table threads add column has_user_event integer default 1")
                .unwrap();
            let rollout = second.join(format!("rollout-test-{THREAD}.jsonl"));
            let header = serde_json::json!({"type":"session_meta","payload":{"id":THREAD,"thread_source":"user"}});
            std::fs::write(&rollout, format!("{header}\n")).unwrap();
            task.open_files.push(rollout);
        }
        task.environment.clear();
        world.table.insert(600, task.clone());
        assert_eq!(listed(&sessions).get(THREAD), Some(&true));
        let candidate = sessions
            .automatic_candidates()
            .into_iter()
            .find(|c| c.session.target.id == THREAD)
            .unwrap();
        assert_eq!(candidate.runtime.is_some(), runtime);
        assert!(sessions.automatic_candidate_current(&candidate));

        if runtime {
            // The runtime enumeration sees the rollout and lock both times,
            // then the writer exits during the OpenIDEA profile check.
            let files = world.table.opened_files(600);
            let target = &candidate.session.target;
            assert!(sessions.present_targets(&[]).contains(target));
            world
                .table
                .opened_files_sequence
                .lock()
                .unwrap()
                .insert(600, vec![files.clone(), files, Vec::new()]);
            assert!(!sessions.present_targets(&[]).contains(target));
            world
                .table
                .opened_files_sequence
                .lock()
                .unwrap()
                .remove(&600);
        }

        task.environment.insert(
            "CODEX_SQLITE_HOME".into(),
            world._temp.path().display().to_string(),
        );
        world.table.insert(600, task.clone());
        assert_eq!(
            listed(&sessions).get(THREAD),
            Some(&false),
            "runtime={runtime}"
        );
        assert!(!sessions.automatic_candidate_current(&candidate));
        assert!(!sessions
            .automatic_candidates()
            .iter()
            .any(|c| c.session.target.id == THREAD));
    }
}

#[test]
fn a_second_home_candidate_is_not_admitted_once_its_terminal_exits() {
    let world = world();
    let (_, second, _) = homes(&world);
    seed_catalog(&second, &[THREAD]);
    terminal_in(&world, 600, &second, THREAD);
    let sessions = LocalSessions::new(with_choices(&world), world.table.clone());
    let candidate = sessions
        .automatic_candidates()
        .into_iter()
        .find(|candidate| candidate.session.target.id == THREAD)
        .unwrap();
    assert!(candidate.runtime.is_none());
    assert!(sessions.automatic_candidate_current(&candidate));
    // The row is still in the catalog and shared, but nothing drains the
    // queue now.
    world.table.remove(600);
    assert!(!sessions.automatic_candidate_current(&candidate));
}

#[test]
fn a_thread_bound_by_another_core_first_keeps_that_home() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join(INDEX_FILE);
    let default = temp.path().join(".codex");
    let (second, third) = (temp.path().join(".codex-2"), temp.path().join(".codex-3"));
    let (release, dev) = (CodexHomeIndex::default(), CodexHomeIndex::default());
    release.attach(file.clone(), &default);
    dev.attach(file.clone(), &default);
    assert!(release.bind_found(THREAD, &second));
    // The other core, never told, finds it in `.codex-3`: the saved first
    // binding stands, in its memory and on disk.
    assert!(!dev.bind_found(THREAD, &third));
    assert_eq!(dev.get(THREAD), Some(bound(&second)));
    let restarted = CodexHomeIndex::default();
    restarted.attach(file, &default);
    assert_eq!(restarted.get(THREAD), Some(bound(&second)));
}

#[test]
fn a_proof_of_another_home_yields_to_a_binding_another_core_saved_first() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join(INDEX_FILE);
    let default = temp.path().join(".codex");
    let (second, third) = (temp.path().join(".codex-2"), temp.path().join(".codex-3"));
    let (release, dev) = (CodexHomeIndex::default(), CodexHomeIndex::default());
    release.attach(file.clone(), &default);
    dev.attach(file, &default);
    assert!(release.record(THREAD, HomeKey::Home(second.clone())));
    // Delivery in the other core proves `.codex-3`: recording it merges the
    // saved `.codex-2`, so the proof must not stand (`HOME_CHANGED`).
    assert!(!dev.record(THREAD, HomeKey::Home(third)));
    assert!(!dev.record(THREAD, HomeKey::Default));
    assert_eq!(dev.get(THREAD), Some(bound(&second)));
    // Its own binding again is fine.
    assert!(dev.record(THREAD, HomeKey::Home(second)));
}

#[test]
fn an_index_file_that_cannot_be_read_is_never_replaced() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join(INDEX_FILE);
    let default = temp.path().join(".codex");
    let second = temp.path().join(".codex-2");
    std::fs::write(
        &file,
        serde_json::json!({"threads": {OTHER_THREAD: second}}).to_string(),
    )
    .unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o200)).unwrap();
    if std::fs::read(&file).is_ok() {
        // Running with privileges that bypass the file's mode.
        return;
    }
    let index = CodexHomeIndex::default();
    index.attach(file.clone(), &default);
    assert!(index.bind_found(THREAD, &temp.path().join(".codex-3")));
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    // The other core's binding is still there, and this one is saved once
    // the file can be read.
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains(OTHER_THREAD) && !saved.contains(THREAD));
    assert!(index.bind_found(THREAD, &temp.path().join(".codex-3")));
    let restarted = CodexHomeIndex::default();
    restarted.attach(file, &default);
    assert_eq!(restarted.get(OTHER_THREAD), Some(bound(&second)));
    assert!(restarted.get(THREAD).is_some());
}

/// The default home's hook inbox and each other home's, kept in `world`.
fn home_hooks(world: &World) -> Arc<codex::stop_hook::HomeHooks> {
    let (default, _, _) = homes(world);
    let data = world._temp.path().join("app-data");
    Arc::new(codex::stop_hook::HomeHooks::new(
        default,
        Arc::new(codex::stop_hook::StopHookInbox::with_turns(
            codex::turn_hook::TurnInbox::open(data.join(codex::turn_hook::RECORD)),
        )),
        Some(data),
    ))
}

#[test]
fn a_home_thread_uses_the_hook_route_once_its_hook_is_ready() {
    let world = world();
    let (_, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let hooks = home_hooks(&world);
    hooks.default_inbox().set_ready(true);
    let sent = sent();
    let injector = injector_with(
        &world,
        world.sessions.config.clone(),
        &sent,
        hooks.default_inbox().clone(),
    )
    .with_codex_home_hooks(hooks.clone());
    let target = Target::new(SessionKind::Codex, THREAD);
    let CodexRoute::Home(router, _) = injector.codex_route(&target) else {
        panic!("the thread's own home");
    };
    // Its own inbox, not the default home's, and not ready while the hook
    // is not in that home, though the default home's is.
    let inbox = hooks.inbox(&second);
    assert!(router.has_stop_hook());
    assert!(!router.hook_ready());
    let outcome = injector.inject(&target, "before", "queued");
    assert!(handed(&outcome), "{outcome:?}");
    assert_eq!(
        *sent.lock().unwrap(),
        [(second.clone(), THREAD.to_string())]
    );

    // Installed and trusted there: the running turn's hook takes the next
    // message, from that home's inbox alone.
    std::fs::write(second.join("BUSY"), "").unwrap();
    inbox.set_ready(true);
    assert!(router.hook_ready());
    let outcome = injector.inject(&target, "after", "through the hook");
    assert!(
        matches!(outcome, InjectOutcome::WaitingForTurn(_)),
        "{outcome:?}"
    );
    assert_eq!(sent.lock().unwrap().len(), 1, "not queued");
    assert!(inbox.turns().has_offered(THREAD));
    assert!(!hooks.default_inbox().turns().has_offered(THREAD));
    assert_eq!(
        hooks.default_inbox().turns().claimed("after"),
        codex::turn_hook::Claimed::Free
    );
    // The hook in that home takes it; nothing is sent again.
    let answer = inbox
        .turns()
        .answer(THREAD, codex::turn_hook::HookEvent::PostToolUse);
    assert!(answer.to_string().contains("through the hook"), "{answer}");
    let outcome = injector.inject(&target, "after", "through the hook");
    assert!(handed(&outcome), "{outcome:?}");
    assert_eq!(sent.lock().unwrap().len(), 1);

    // Its turns are never steered or interrupted, whichever route.
    assert!(!router.recovers());

    // Unshared, its hook is no longer ready.
    hooks.set_shared(&[]);
    assert!(!router.hook_ready());
}

#[test]
fn a_connect_handoff_to_another_home_is_never_held_for_a_stop_hook() {
    let world = world();
    let (_, second, _) = homes(&world);
    seed_codex_thread(&second, THREAD);
    let hooks = home_hooks(&world);
    let sent = sent();
    let injector = injector_with(
        &world,
        world.sessions.config.clone(),
        &sent,
        hooks.default_inbox().clone(),
    )
    .with_codex_home_hooks(hooks.clone());
    let target = Target::new(SessionKind::Codex, THREAD);
    // A working Conductor chat in a home whose hook is ready.
    for marker in ["BUSY", "CONDUCTOR"] {
        std::fs::write(second.join(marker), "").unwrap();
    }
    let inbox = hooks.inbox(&second);
    inbox.set_ready(true);
    // A relayed message waits for its Stop hook...
    assert_eq!(
        injector.inject(&target, "relayed", "hello"),
        InjectOutcome::Accepted(codex::stop_hook::HELD.into())
    );
    assert!(inbox.is_held("relayed"));
    assert!(sent.lock().unwrap().is_empty());
    // ...but Connect, which only observes the queue and rollout, queues.
    let outcome = injector.inject_connect(&target, "connect", "hello");
    assert!(!inbox.is_held("connect"), "{outcome:?}");
    assert_eq!(*sent.lock().unwrap(), [(second, THREAD.to_string())]);
}

#[test]
fn the_hook_home_is_the_one_the_thread_is_proven_in() {
    let world = world();
    let (default, second, _) = homes(&world);
    seed_codex_thread(&default, OTHER_THREAD);
    seed_codex_thread(&second, THREAD);
    let config = with_choices(&world);
    let sessions = LocalSessions::new(config.clone(), world.table.clone());
    assert_eq!(sessions.codex_hook_home(OTHER_THREAD), Some(None));
    assert_eq!(sessions.codex_hook_home(THREAD), Some(Some(second.clone())));
    // Only a session no catalog holds is new; the default's own is not.
    let new = "550e8400-e29b-41d4-a716-4466554400ff";
    assert_eq!(sessions.codex_hook_home(new), Some(None));
    assert!(sessions.codex_hook_thread_is_new(new));
    assert!(!sessions.codex_hook_thread_is_new(OTHER_THREAD));
    assert!(!sessions.codex_hook_thread_is_new(THREAD));
    // Unshared: no home's, the default's neither.
    config
        .codex_homes
        .set_shared(second.to_str().unwrap(), false, &default)
        .unwrap();
    assert_eq!(sessions.codex_hook_home(THREAD), None);
}
