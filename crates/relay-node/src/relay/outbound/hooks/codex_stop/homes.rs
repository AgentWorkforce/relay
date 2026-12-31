//! A hook call is answered from the inbox of the Codex home it names, and
//! only for a thread proven in that home: a claim one home's hook takes
//! never settles another home's message, and a home that is not shared or
//! not watched is refused (`codex::stop_hook::HomeHooks`).

use super::*;
use crate::relay::{
    codex::{
        stop_hook::{HomeHooks, StopHookInbox},
        turn_hook::{Claimed, TurnInbox},
    },
    daemon::{Config, Core, Plugins},
    delivery::DeliveryTiming,
    outbound::{RelaySend, ServingPath},
    paths::CorePaths,
    push::PushTiming,
    sessions::SessionDirectory,
    setup::DirectDelivery,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

/// A thread in the default home.
const DEFAULT_THREAD: &str = "550e8400-e29b-41d4-a716-446655440000";
/// A thread in `~/.codex-2`.
const HOME_THREAD: &str = "550e8400-e29b-41d4-a716-446655440002";
/// A session so new no catalog holds it yet.
const NEW_THREAD: &str = "550e8400-e29b-41d4-a716-446655440009";
const PID: i32 = 42;
const TURN: &str = "fixture-turn";

/// Each thread's proven home, and a writer that holds its running turn.
struct Sessions {
    second: PathBuf,
}
impl SessionDirectory for Sessions {
    fn sessions(&self) -> Vec<DiscoveredSession> {
        Vec::new()
    }
    fn codex_hook_turn_matches(&self, pid: i32, thread: &str, turn: &str) -> bool {
        pid == PID && turn == TURN && [DEFAULT_THREAD, HOME_THREAD].contains(&thread)
    }
    fn codex_hook_home(&self, thread: &str) -> Option<Option<PathBuf>> {
        match thread {
            DEFAULT_THREAD | NEW_THREAD => Some(None),
            HOME_THREAD => Some(Some(self.second.clone())),
            _ => None,
        }
    }
    fn codex_hook_thread_is_new(&self, thread: &str) -> bool {
        thread == NEW_THREAD
    }
}

struct Direct;
impl DirectDelivery for Direct {
    fn delivers_directly(&self) -> bool {
        true
    }
    fn managed_value(&self) -> Option<String> {
        None
    }
    fn user_choice(&self) -> Option<String> {
        None
    }
    fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
        Ok(())
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    outbound: Outbound,
    hooks: Arc<HomeHooks>,
    second: PathBuf,
    /// The default home's inbox.
    default: Arc<StopHookInbox>,
    /// `~/.codex-2`'s inbox.
    other: Arc<StopHookInbox>,
}

fn fixture() -> Result<Fixture, String> {
    let temp = tempfile::tempdir()
        .map_err(|error| format!("the system temp folder is writable: {error}"))?;
    let home = std::fs::canonicalize(temp.path())
        .map_err(|error| format!("the temp folder was just created: {error}"))?;
    let (codex, second) = (home.join(".codex"), home.join(".codex-2"));
    for folder in [&codex, &second] {
        std::fs::create_dir_all(folder)
            .map_err(|error| format!("the test owns its new temp folder: {error}"))?;
    }
    let config = Config {
        paths: CorePaths::for_socket(home.join("core.sock")).map_err(|error| {
            format!("a socket in the test's own temp folder is allowed: {error}")
        })?,
        home: home.clone(),
        app_data_dir: home.join("data"),
        env: BTreeMap::new(),
        version: "test".into(),
        host_name: "Test Desk".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: PushTiming::default(),
        delivery_timing: DeliveryTiming::default(),
    };
    let default = Arc::new(StopHookInbox::with_turns(TurnInbox::open(
        home.join("data/codex-turn-hook.json"),
    )));
    let hooks = Arc::new(HomeHooks::new(
        codex,
        default.clone(),
        Some(home.join("data")),
    ));
    hooks.set_shared(std::slice::from_ref(&second));
    let other = hooks.inbox(&second);
    default.set_ready(true);
    other.set_ready(true);
    let direct = Arc::new(Direct);
    let plugins = Plugins {
        sessions: Arc::new(Sessions {
            second: second.clone(),
        }),
        codex_stop_hook: Some(default.clone()),
        codex_home_hooks: Some(hooks.clone()),
        relay_send: Some(RelaySend {
            socket: home.join("relay.sock"),
            pointer: home.join("pointer"),
            direct_delivery: direct.clone(),
            serving: ServingPath::default(),
            agent_led_defaults_at_start: false,
        }),
        ..Plugins::default()
    };
    let (core, _) = Core::with_plugins(config, plugins);
    Ok(Fixture {
        _temp: temp,
        outbound: Outbound::new(core, direct),
        hooks,
        second,
        default,
        other,
    })
}

/// A Stop already continuing from a block, from `thread`'s running turn in
/// the Codex home `home` (`None`: the default home, named by no
/// `CODEX_HOME`).
fn stop(thread: &str, home: Option<&Path>) -> Map<String, Value> {
    let mut fields = Map::new();
    fields.insert("session_id".into(), json!(thread));
    fields.insert("hook_event_name".into(), json!("Stop"));
    fields.insert("turn_id".into(), json!(TURN));
    fields.insert("stop_hook_active".into(), json!(true));
    if let Some(home) = home {
        fields.insert("codex_home".into(), json!(home));
    }
    fields
}

fn handed(answer: &Value, text: &str) -> bool {
    answer["decision"] == "block" && answer["reason"].as_str().is_some_and(|r| r.contains(text))
}

#[tokio::test]
async fn a_hook_claim_from_one_home_never_settles_another_homes_message() {
    let f = fixture().unwrap();
    let uid = f.outbound.uid;
    // The same message offered to a thread in each home, as two routers
    // would; and a second message for the other home's thread alone.
    f.other
        .turns()
        .offer(HOME_THREAD, "m1", "for home two")
        .unwrap();
    f.default
        .turns()
        .offer(DEFAULT_THREAD, "m1", "for the default home")
        .unwrap();
    f.other
        .turns()
        .offer(HOME_THREAD, "m2", "second message")
        .unwrap();

    // The default home's hook takes its own message only.
    let answer = f
        .outbound
        .codex_stop_hook(PID, uid, &stop(DEFAULT_THREAD, None))
        .await
        .unwrap();
    assert!(handed(&answer, "for the default home"), "{answer}");
    assert!(matches!(
        f.default.turns().claimed("m1"),
        Claimed::Hook { .. }
    ));
    assert_eq!(f.other.turns().claimed("m1"), Claimed::Offered);

    // A call that names no home for the other home's thread reads the
    // default inbox, and is refused: the thread is not in the default home.
    f.default
        .turns()
        .offer(HOME_THREAD, "m3", "misrouted")
        .unwrap();
    assert!(f
        .outbound
        .codex_stop_hook(PID, uid, &stop(HOME_THREAD, None))
        .await
        .is_err());
    assert_eq!(f.default.turns().claimed("m3"), Claimed::Offered);

    // That home's own hook takes its messages, from its own inbox.
    let answer = f
        .outbound
        .codex_stop_hook(PID, uid, &stop(HOME_THREAD, Some(&f.second)))
        .await
        .unwrap();
    assert!(handed(&answer, "for home two"), "{answer}");
    assert!(matches!(
        f.other.turns().claimed("m1"),
        Claimed::Hook { .. }
    ));
    assert_eq!(f.other.turns().claimed("m2"), Claimed::Offered);

    // A call naming the other home for a thread of the default home is
    // refused, and takes nothing.
    f.default
        .turns()
        .offer(DEFAULT_THREAD, "m4", "default again")
        .unwrap();
    assert!(f
        .outbound
        .codex_stop_hook(PID, uid, &stop(DEFAULT_THREAD, Some(&f.second)))
        .await
        .is_err());
    assert_eq!(f.default.turns().claimed("m4"), Claimed::Offered);
    assert_eq!(f.other.turns().claimed("m2"), Claimed::Offered);
}

#[tokio::test]
async fn a_hook_call_naming_an_unshared_or_unknown_home_is_refused() {
    let f = fixture().unwrap();
    let uid = f.outbound.uid;
    f.other
        .turns()
        .offer(HOME_THREAD, "m1", "for home two")
        .unwrap();
    let work = f.second.with_file_name(".codex-work");
    std::fs::create_dir_all(&work).unwrap();
    for home in [work.as_path(), Path::new(".codex-2")] {
        assert!(f
            .outbound
            .codex_stop_hook(PID, uid, &stop(HOME_THREAD, Some(home)))
            .await
            .is_err());
    }
    let mut odd = stop(HOME_THREAD, None);
    odd.insert("codex_home".into(), json!(7));
    assert!(f.outbound.codex_stop_hook(PID, uid, &odd).await.is_err());
    // Unshared: refused, though the thread and its message are still there.
    f.hooks.set_shared(&[]);
    assert!(f
        .outbound
        .codex_stop_hook(PID, uid, &stop(HOME_THREAD, Some(&f.second)))
        .await
        .is_err());
    assert!(!f.other.is_ready());
    assert_eq!(f.other.turns().claimed("m1"), Claimed::Offered);
    // A SessionStart from there gets no preamble either.
    let mut start = stop(HOME_THREAD, Some(&f.second));
    start.insert("hook_event_name".into(), json!("SessionStart"));
    assert!(f.outbound.codex_stop_hook(PID, uid, &start).await.is_err());
}

#[tokio::test]
async fn early_hook_events_are_refused_from_another_homes_thread() {
    let f = fixture().unwrap();
    let uid = f.outbound.uid;
    let event = |thread: &str, home: Option<&Path>, name: &str| {
        let mut fields = stop(thread, home);
        fields.insert("hook_event_name".into(), json!(name));
        fields
    };
    // A thread proven in `~/.codex-2` starting with no home named, and one
    // proven in the default home asking a question while naming another.
    assert!(f
        .outbound
        .codex_stop_hook(PID, uid, &event(HOME_THREAD, None, "SessionStart"))
        .await
        .is_err());
    assert!(f
        .outbound
        .codex_stop_hook(
            PID,
            uid,
            &event(DEFAULT_THREAD, Some(&f.second), "PreToolUse")
        )
        .await
        .is_err());
    assert!(f
        .outbound
        .codex_stop_hook(PID, uid, &event(HOME_THREAD, Some(&f.second), "PreToolUse"))
        .await
        .is_ok());
}

#[tokio::test]
async fn only_a_new_session_may_name_another_home_at_session_start() {
    let f = fixture().unwrap();
    let allows = |thread: &'static str, inbox: Arc<StopHookInbox>, starting: bool| {
        let outbound = &f.outbound;
        async move {
            outbound
                .codex_hook_home_allows(&inbox, thread, starting)
                .await
        }
    };
    // A thread in the default home's catalog never names another home.
    assert!(!allows(DEFAULT_THREAD, f.other.clone(), true).await);
    assert!(allows(DEFAULT_THREAD, f.default.clone(), true).await);
    // A session no catalog holds yet may, at SessionStart alone.
    assert!(allows(NEW_THREAD, f.other.clone(), true).await);
    assert!(!allows(NEW_THREAD, f.other.clone(), false).await);
    // A thread proven in `~/.codex-2` only there.
    assert!(allows(HOME_THREAD, f.other.clone(), true).await);
    assert!(!allows(HOME_THREAD, f.default.clone(), true).await);
}
