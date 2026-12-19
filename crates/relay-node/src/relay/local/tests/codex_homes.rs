//! Delivery into, and reading from, Codex threads in another shared Codex
//! home (`local::codex_homes`), against fake routes that record which home's
//! queue each message went to.
use super::*;
use crate::relay::codex_dirs::CodexHomes;
use crate::relay::inject::InputStore;
use crate::relay::local::codex_homes::{
    HomeKey, HOMES_UNREADABLE, HOME_NOT_SHARED, IN_SEVERAL_HOMES,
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
    assert_eq!(
        injector.home_index.get(THREAD),
        Some(HomeKey::Home(second.clone()))
    );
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

    // Never proven there, the unshared home is not looked at: the thread is
    // the default home's, as before other homes.
    let fresh = injector_with(&world, config, &sent, inbox);
    assert!(matches!(fresh.codex_route(&target), CodexRoute::Default));
    assert!(handed(&fresh.inject(&target, "never-shared", "hello")));
    assert_eq!(*sent.lock().unwrap(), [(default, THREAD.to_string())]);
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
    assert_eq!(
        sessions.codex_home_index.get(THREAD),
        Some(HomeKey::Home(second.clone()))
    );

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
    assert_eq!(
        sessions.codex_home_index.get(THREAD),
        Some(HomeKey::Home(second.clone()))
    );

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
