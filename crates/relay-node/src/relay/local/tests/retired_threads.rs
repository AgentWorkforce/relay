//! A Codex thread taken off the relay is not put back on it by automatic
//! activation, across a restart, until it shows genuinely new activity.
use super::*;
use crate::relay::daemon::{Config, Core, Plugins};
use crate::relay::delivery::DeliveryTiming;
use crate::relay::paths::CorePaths;
use crate::relay::push::PushTiming;
use crate::relay::store::{RETIRED_KEEP_MS, RETIRED_SETTLE_MS};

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

struct Host {
    temp: tempfile::TempDir,
    _table: Arc<FakeProcesses>,
    sessions: Arc<LocalSessions>,
    db: std::path::PathBuf,
    fake: fake_relaycast::FakeRelaycast,
    target: Target,
}

impl Host {
    /// A live Codex thread last updated `updated_s` (seconds), on a signed-in
    /// computer with automatic activation on.
    async fn start(updated_s: i64) -> Host {
        let world = world();
        let codex_home = world.sessions.config.codex.home.clone();
        std::fs::create_dir_all(&codex_home).unwrap();
        let db = codex_home.join("state_5.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(&format!(
            "create table threads (id text, title text, cwd text, archived integer, source text, updated_at integer);
             insert into threads values ('{THREAD}', 'Delegated task', '/code/relay', 0, 'cli', {updated_s});"
        ))
        .unwrap();
        drop(conn);
        world.table.insert(500, writer());
        let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
        let data = world._temp.path().join("app-data");
        fake_relaycast::sign_in_store(&data, fake_relaycast::WORKSPACE_KEY, &fake.base_url);
        let World {
            sessions,
            table,
            _temp,
        } = world;
        Host {
            temp: _temp,
            _table: table,
            sessions: Arc::new(sessions),
            db,
            fake,
            target: Target::new(SessionKind::Codex, THREAD),
        }
    }

    /// A core over this computer: a second call is a restart.
    fn core(&self) -> Arc<Core> {
        let home = self.temp.path();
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
                sessions: self.sessions.clone(),
                ..Default::default()
            },
        );
        core.rediscover_workspace();
        core.store
            .update(|store| store.auto_activate = Some(true))
            .unwrap();
        core
    }

    /// The thread records an update at `updated_ms`.
    fn touch(&self, updated_ms: i64) {
        let conn = rusqlite::Connection::open(&self.db).unwrap();
        conn.execute(
            "update threads set updated_at = ?1 where id = ?2",
            rusqlite::params![updated_ms / 1000, THREAD],
        )
        .unwrap();
    }

    fn registrations(&self) -> usize {
        self.fake.calls("POST", "/v1/agents").len()
    }

    fn registered(&self, core: &Core) -> Option<String> {
        core.store
            .read(|store| store.registration_for(&self.target).map(|r| r.name.clone()))
    }

    /// Activation registers the thread, then it is unregistered: retired.
    async fn retire(&self, core: &Core) -> i64 {
        let failures = core.activate_new_sessions().await;
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(self.registrations(), 1, "the live thread joins by itself");
        let name = self.registered(core).expect("registered");
        core.unregister(&name).await.unwrap();
        assert!(self.registered(core).is_none());
        core.store
            .read(|store| store.codex_thread_retired_at(&self.target))
            .expect("the unregister retires the thread")
    }
}

fn now_s() -> i64 {
    crate::relay::state::now_ms() / 1000
}

#[tokio::test]
async fn an_unregistered_codex_thread_stays_off_the_relay_across_a_restart() {
    let host = Host::start(now_s() - 3600).await;
    let core = host.core();
    host.retire(&core).await;

    // The next pass, which a Codex Stop hook starts at once, leaves it off,
    // and quietly: the pass's own filter skips it, so the registration's
    // re-check never has to refuse it (no failure is recorded).
    let failures = core.activate_new_sessions().await;
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(host.registrations(), 1, "not registered again");
    assert!(host.registered(&core).is_none());

    // A restart reads the mark back from the store.
    drop(core);
    let restarted = host.core();
    restarted.activate_new_sessions().await;
    assert_eq!(host.registrations(), 1, "not registered after a restart");
    assert!(host.registered(&restarted).is_none());
    assert!(restarted
        .store
        .read(|store| store.codex_thread_retired_at(&host.target))
        .is_some());
}

#[tokio::test]
async fn new_activity_in_a_retired_thread_lets_it_join_again() {
    let host = Host::start(now_s() - 3600).await;
    let core = host.core();
    let retired = host.retire(&core).await;

    // A genuinely new turn, well after the retirement.
    host.touch(retired + RETIRED_SETTLE_MS + 60_000);
    assert!(core.activate_new_sessions().await.is_empty());
    assert_eq!(host.registrations(), 2, "registered again on new activity");
    assert!(host.registered(&core).is_some());
    assert!(
        core.store
            .read(|store| store.codex_thread_retired_at(&host.target))
            .is_none(),
        "the mark is cleared"
    );
}

#[tokio::test]
async fn a_replayed_or_trailing_update_does_not_end_the_retirement() {
    let host = Host::start(now_s() - 3600).await;
    let core = host.core();
    let retired = host.retire(&core).await;

    // The stopped turn's last write, inside the settle window, and an old
    // update read again (a replayed transcript) are not new activity.
    for updated in [retired + 30_000, retired - 3_600_000] {
        host.touch(updated);
        core.activate_new_sessions().await;
        assert_eq!(host.registrations(), 1, "held at update {updated}");
        assert!(host.registered(&core).is_none());
        assert!(core
            .store
            .read(|store| store.codex_thread_retired_at(&host.target))
            .is_some());
    }
}

#[tokio::test]
async fn joining_a_retired_thread_by_hand_still_works_and_clears_it() {
    let host = Host::start(now_s() - 3600).await;
    let core = host.core();
    host.retire(&core).await;

    // A kit's own fallback resumes the same thread at once, by hand.
    core.register_target(&host.target, Some("layered-relay"), None)
        .await
        .unwrap();
    assert_eq!(host.registrations(), 2);
    assert!(core
        .store
        .read(|store| store.codex_thread_retired_at(&host.target))
        .is_none());
}

/// Moves the thread's retirement to `retired` (ms) and its last update an
/// hour before that, as if both happened that long ago. Written to the store
/// file while no core runs, as a merge keeps the latest retirement.
fn age(host: &Host, retired: i64) {
    let path = host.temp.path().join("app-data/injectable-agents.json");
    let mut store: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    store["retiredCodexThreads"][THREAD.to_ascii_lowercase()] = retired.into();
    std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();
    host.touch(retired - 3_600_000);
}

/// A still-running, idle thread across a restart: held just before the
/// 30-day keep time, and back by itself just after it. Expiry alone lets a
/// live idle thread return; this is the bound the Desktop journal keeps too.
#[tokio::test]
async fn a_live_idle_thread_is_held_until_the_keep_time_then_returns() {
    let host = Host::start(now_s() - 3600).await;
    let core = host.core();
    host.retire(&core).await;
    drop(core);
    let now = crate::relay::state::now_ms();

    let retired = now - RETIRED_KEEP_MS + 60_000;
    age(&host, retired);
    let restarted = host.core();
    assert_eq!(
        restarted
            .store
            .read(|s| s.codex_thread_retired_at(&host.target)),
        Some(retired)
    );
    restarted.activate_new_sessions().await;
    assert_eq!(host.registrations(), 1, "held just before 30 days");
    assert!(host.registered(&restarted).is_none());
    drop(restarted);

    age(&host, now - RETIRED_KEEP_MS - 60_000);
    let restarted = host.core();
    assert!(restarted.activate_new_sessions().await.is_empty());
    assert_eq!(
        host.registrations(),
        2,
        "a live thread returns after 30 days"
    );
    assert!(host.registered(&restarted).is_some());
}

/// A stopped thread across a restart: after the keep time its mark is gone,
/// but with no running process there is no runtime proof, so it is still not
/// registered.
#[tokio::test]
async fn a_stopped_thread_does_not_return_after_the_keep_time() {
    let host = Host::start(now_s() - 3600).await;
    let core = host.core();
    host.retire(&core).await;
    drop(core);
    host._table.remove(500);
    let now = crate::relay::state::now_ms();

    for retired in [
        now - RETIRED_KEEP_MS + 60_000,
        now - RETIRED_KEEP_MS - 60_000,
    ] {
        age(&host, retired);
        let restarted = host.core();
        restarted.activate_new_sessions().await;
        assert_eq!(host.registrations(), 1, "retired at {retired}");
        assert!(host.registered(&restarted).is_none());
    }
}

/// The automatic registration re-checks the mark itself, apart from the
/// pass's filter: a candidate that reaches it for a held thread (a race with
/// the unregister) is refused, and is admitted once there is new activity.
#[tokio::test]
async fn an_automatic_registration_of_a_held_thread_is_refused_on_its_own() {
    let host = Host::start(now_s() - 3600).await;
    let core = host.core();
    let retired = host.retire(&core).await;
    let candidate = || {
        host.sessions
            .automatic_candidates()
            .into_iter()
            .find(|c| c.session.target == host.target)
            .expect("the live thread is a candidate")
    };

    let refused = core.auto_activate_for_test(&candidate()).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|message| message.contains("taken off the relay")),
        "{refused:?}"
    );
    assert_eq!(host.registrations(), 1, "nothing registered");

    host.touch(retired + RETIRED_SETTLE_MS + 60_000);
    core.auto_activate_for_test(&candidate()).await.unwrap();
    assert_eq!(host.registrations(), 2);
}
