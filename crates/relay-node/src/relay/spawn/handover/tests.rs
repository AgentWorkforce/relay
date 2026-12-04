use super::*;
use crate::relay::contract::spawned::TakenOver;
use crate::relay::contract::transcript::LocalTranscriptEntry;
use crate::relay::harness::{claude, codex, RunningSession};
use crate::relay::spawn::intents::Intent;
use crate::relay::spawn::launch::{Launch, LaunchError, Launched, Started};
use crate::relay::spawn::ledger::LEDGERS;
use crate::relay::spawn::observe::Observe;
use crate::relay::store::{SessionKind, Target};
use crate::relay::workspace::Secret;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

const SESSION: &str = "0b6f2d0e-8a51-4a5c-9c3e-5d1f0a2b3c4d";
const HEADLESS: SpawnedProcess = SpawnedProcess { pid: 700, start: 7 };
const RESUMED: SpawnedProcess = SpawnedProcess { pid: 800, start: 8 };

/// A spawned Claude: its headless process runs until stopped (unless
/// `stubborn`), and `resumed` is the session the person opened.
struct FakeClaude {
    headless: AtomicBool,
    stubborn: bool,
    stops: AtomicU32,
    resumed: Mutex<Option<RunningSession>>,
    /// Test-owned stop barrier; default None preserves all existing fixtures.
    stop_hold: Mutex<Option<Arc<NativeStopGate>>>,
}

impl FakeClaude {
    fn new(stubborn: bool) -> Arc<FakeClaude> {
        Arc::new(FakeClaude {
            headless: AtomicBool::new(true),
            stubborn,
            stops: AtomicU32::new(0),
            resumed: Mutex::new(None),
            stop_hold: Mutex::new(None),
        })
    }

    fn resume(&self) {
        *self.resumed.lock().unwrap() = Some(RunningSession {
            process: RESUMED,
            directory: Some(PathBuf::from("/work/api")),
        });
    }
}

impl Spawner for FakeClaude {
    fn available(&self) -> Vec<HarnessId> {
        vec![claude::ID]
    }

    fn launch(&self, _: &Launch, _: Started) -> Result<Launched, LaunchError> {
        Err(LaunchError::Failed("not here".into()))
    }

    fn alive(&self, _: &Target, process: Option<&SpawnedProcess>) -> bool {
        match process {
            Some(&HEADLESS) => self.headless.load(Ordering::SeqCst),
            Some(&RESUMED) => self.resumed.lock().unwrap().is_some(),
            _ => false,
        }
    }

    fn stop(&self, _: &Target, process: Option<&SpawnedProcess>) {
        self.stops.fetch_add(1, Ordering::SeqCst);
        let gate = self.stop_hold.lock().unwrap().clone();
        if let Some(gate) = &gate {
            gate.enter_and_wait();
        }
        if process == Some(&HEADLESS) && !self.stubborn {
            self.headless.store(false, Ordering::SeqCst);
        }
        if let Some(gate) = gate {
            gate.finished.store(true, Ordering::SeqCst);
        }
    }

    fn hands_over(&self, target: &Target) -> bool {
        target.kind == SessionKind::ClaudeTerminal
    }

    fn transcript(
        &self,
        target: &Target,
        cursor: Option<&LocalTranscriptCursor>,
    ) -> Option<Result<LocalTranscriptPage, String>> {
        self.hands_over(target).then(|| {
            Ok(LocalTranscriptPage {
                entries: vec![LocalTranscriptEntry {
                    id: "0.0".into(),
                    role: "user".into(),
                    kind: "text".into(),
                    text: format!("from {:?}", cursor.map(|c| c.id)),
                    image_path: None,
                    timestamp_ms: 1,
                    truncated: false,
                }],
                next_cursor: None,
                follow_cursor: None,
            })
        })
    }

    fn session(&self, _: &Target) -> Option<RunningSession> {
        if self.headless.load(Ordering::SeqCst) {
            return Some(RunningSession {
                process: HEADLESS,
                directory: Some(PathBuf::from("/work/api")),
            });
        }
        self.resumed.lock().unwrap().clone()
    }
}

/// Says each agent works while `working` is set.
#[derive(Default)]
struct Turns {
    working: AtomicBool,
}

impl Observe for Turns {
    fn observe(&self, agents: &[Watched]) -> Vec<Observation> {
        let working = self.working.load(Ordering::SeqCst);
        agents
            .iter()
            .map(|agent| Observation {
                process: if agent.alive {
                    ProcessLiveness::Running
                } else {
                    ProcessLiveness::Exited
                },
                work: if working {
                    WorkState::Working
                } else {
                    WorkState::Idle
                },
                turn_in_progress: agent.alive && working,
            })
            .collect()
    }
}

fn core(home: &std::path::Path, spawner: Arc<FakeClaude>) -> (Arc<Core>, Arc<Turns>) {
    let (core, turns, _signals) = native_core_with_signals(home, spawner);
    (core, turns)
}

/// A spawned agent named `name` on `kind`, as a spawn saves it.
fn spawned(core: &Core, name: &str, kind: SessionKind, harness: HarnessId) {
    let intent = Intent {
        invocation_id: format!("inv_{name}"),
        gate_launch: false,
        name: name.into(),
        harness,
        approval_profile: None,
        node_id: "node_desktop_1".into(),
        node_name: "test-desk-desktop".into(),
        title: "Fix CI".into(),
        base_url: "https://cast.example".into(),
        workspace_key: Secret::new("rk_live_test0000".to_string()),
        workspace_id: None,
        machine_prefix: "test-desk".into(),
        message_id: format!("spawn-inv_{name}"),
        session_id: SESSION.into(),
        created_ms: 0,
        worker_cwd: None,
        ended: false,
        launch_failed: false,
        register_sent: false,
        agent_id: None,
        token: None,
        requester: None,
        launcher: None,
        target: None,
        process: None,
        control_url: None,
    };
    let process = (kind == SessionKind::ClaudeTerminal).then_some(HEADLESS);
    let registration = intent.registration(
        &format!("agent_{name}"),
        Target::new(kind, SESSION),
        process,
        ("node_desktop_1", "test-desk-desktop"),
    );
    let token = Secret::new(format!("at_live_{name}"));
    assert!(core
        .store
        .update(|store| store.add(registration, token))
        .unwrap());
}

fn named(core: &Core, name: &str) -> Registration {
    core.store.read(|store| {
        store
            .registrations
            .iter()
            .find(|r| r.name == name)
            .cloned()
            .unwrap()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_claude_is_stopped_and_handed_over_under_its_name() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, _) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    let before = core.session_spawn(&named(&core, "c1")).unwrap();
    assert!(before.can_take_over && !before.taken_over);
    assert_eq!(before.harness, "claude");

    let taken = core.take_over("c1", false, TURN_WAIT).await.unwrap();
    assert_eq!(
        taken,
        TakenOver {
            name: "c1".into(),
            target: Target::new(SessionKind::ClaudeTerminal, SESSION),
            directory: Some("/work/api".into()),
            interrupted: false,
        }
    );
    assert!(!claude.headless.load(Ordering::SeqCst));
    let registration = named(&core, "c1");
    let spawn = registration.spawn.clone().unwrap();
    assert!(spawn.taken_over_at.is_some());
    assert_eq!(spawn.process, None, "the headless process is gone");
    assert_eq!(
        registration.direct_address("test-desk"),
        "c1@test-desk-desktop"
    );
    let after = core.session_spawn(&registration).unwrap();
    assert!(!after.can_take_over && after.taken_over);

    // Asked again, it answers the same without stopping anything more.
    let again = core.take_over("c1", false, TURN_WAIT).await.unwrap();
    assert_eq!(again.target, taken.target);
    assert_eq!(claude.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_follows_the_session_the_person_opened() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, _) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    core.take_over("c1", false, TURN_WAIT).await.unwrap();

    // Opening: nothing runs the session yet, and the agent keeps its place.
    core.observe_spawned().await;
    let state = core.spawned_agent_state(&named(&core, "c1")).unwrap();
    assert!(state.holds_slot);
    assert_eq!(state.process.state, ProcessLiveness::Unknown);
    assert_eq!(state.unfinished, None);

    // Resumed: the agent's process is the person's client.
    claude.resume();
    core.observe_spawned().await;
    assert_eq!(named(&core, "c1").spawn.unwrap().process, Some(RESUMED));
    let state = core.spawned_agent_state(&named(&core, "c1")).unwrap();
    assert_eq!(state.process.state, ProcessLiveness::Running);
    assert!(core.spawned_live().contains(&named(&core, "c1").target));

    // Taking it off here, or Cloud releasing it, leaves the person's
    // client running.
    core.stop_spawned(&named(&core, "c1"));
    let released = core
        .clone()
        .answer_release(crate::relay::spawn::wire::ReleaseRequest {
            invocation_id: "inv_r1".into(),
            name: "c1".into(),
            expected_agent_id: Some("agent_c1".into()),
        })
        .await;
    assert_eq!(released["error"], Value::Null, "{released}");
    assert!(core.store.read(|store| store.registrations.is_empty()));
    assert_eq!(claude.stops.load(Ordering::SeqCst), 1);
}

#[test]
fn a_session_not_reopened_in_time_counts_as_ended() {
    let claude = FakeClaude::new(false);
    claude.headless.store(false, Ordering::SeqCst);
    let now = Utc::now();
    let agent = |name: &str| Watched {
        name: name.into(),
        target: Target::new(SessionKind::ClaudeTerminal, SESSION),
        process: None,
        alive: false,
    };
    let mut watched = [agent("recent"), agent("long ago"), agent("spawned")];
    let taken = [
        Some(now - chrono::Duration::seconds(10)),
        Some(now - OPENING_GRACE - chrono::Duration::seconds(1)),
        None,
    ];
    let (adopted, opening) = follow_sessions(claude.as_ref(), &mut watched, &taken, now);
    assert!(adopted.is_empty());
    assert_eq!(opening, [0]);
    claude.resume();
    let (adopted, opening) = follow_sessions(claude.as_ref(), &mut watched, &taken, now);
    assert_eq!(
        adopted,
        [
            ("recent".to_string(), RESUMED),
            ("long ago".to_string(), RESUMED)
        ]
    );
    assert!(opening.is_empty());
    assert!(watched[0].alive && watched[1].alive);
    assert!(!watched[2].alive, "only a session taken over is followed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_running_is_waited_for_or_interrupted_when_asked() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, turns) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    turns.working.store(true, Ordering::SeqCst);

    // Still working when the wait runs out: nothing is stopped.
    let error = core
        .take_over("c1", false, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert_eq!(error.data.kind, ErrorKind::Busy);
    assert!(
        error.message.contains("middle of a turn"),
        "{}",
        error.message
    );
    assert_eq!(claude.stops.load(Ordering::SeqCst), 0);
    assert!(named(&core, "c1").spawn.unwrap().taken_over_at.is_none());

    // The turn ends while it waits: taken over cleanly.
    let waiting = {
        let core = core.clone();
        tokio::spawn(async move { core.take_over("c1", false, TURN_WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(claude.stops.load(Ordering::SeqCst), 0, "waits for the turn");
    turns.working.store(false, Ordering::SeqCst);
    let taken = waiting.await.unwrap().unwrap();
    assert!(!taken.interrupted);
    assert_eq!(claude.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_asked_while_one_waits_stops_it_at_once() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, turns) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    turns.working.store(true, Ordering::SeqCst);
    let waiting = {
        let core = core.clone();
        tokio::spawn(async move { core.take_over("c1", false, TURN_WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let interrupted = core.take_over("c1", true, TURN_WAIT).await.unwrap();
    let taken = waiting.await.unwrap().unwrap();
    assert!(taken.interrupted);
    assert_eq!(interrupted, taken, "both calls answer alike");
    assert_eq!(claude.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claude_that_does_not_stop_is_not_handed_over() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(true);
    let (core, _) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    let error = core.take_over("c1", false, TURN_WAIT).await.unwrap_err();
    assert_eq!(error.data.kind, ErrorKind::Internal);
    assert!(error.message.contains("did not stop"), "{}", error.message);
    let spawn = named(&core, "c1").spawn.unwrap();
    assert_eq!(spawn.taken_over_at, None);
    assert_eq!(spawn.process, Some(HEADLESS));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_spawned_agent_that_hands_over_is_taken_over_or_read() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, _) = core(home.path(), claude.clone());
    spawned(&core, "x1", SessionKind::Codex, codex::ID);
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    let codex = core.take_over("x1", false, TURN_WAIT).await.unwrap_err();
    assert_eq!(codex.data.kind, ErrorKind::Refused);
    assert_eq!(
        codex.message,
        "A spawned Codex agent cannot be taken over; open its session in Codex instead."
    );
    let spawn = core.session_spawn(&named(&core, "x1")).unwrap();
    assert!(!spawn.can_take_over && !spawn.taken_over);
    let missing = core
        .take_over("nobody", false, TURN_WAIT)
        .await
        .unwrap_err();
    assert_eq!(missing.data.kind, ErrorKind::NotFound);
    assert_eq!(
        core.spawned_transcript("x1", None)
            .await
            .unwrap_err()
            .data
            .kind,
        ErrorKind::Refused
    );
    let page = core
        .spawned_transcript("c1", Some(LocalTranscriptCursor { ts_ms: 0, id: 42 }))
        .await
        .unwrap();
    assert_eq!(page.entries[0].text, "from Some(42)");
    assert_eq!(claude.stops.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_takeover_refuses_a_replacement_agent() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, turns) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    turns.working.store(true, Ordering::SeqCst);
    let waiting = {
        let core = core.clone();
        tokio::spawn(async move { core.take_over("c1", false, TURN_WAIT).await })
    };
    for _ in 0..100 {
        if core.ledger().lock().taking_over.contains_key("c1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(core.ledger().lock().taking_over.contains_key("c1"));
    core.store
        .update(|store| {
            let replacement = store
                .registrations
                .iter_mut()
                .find(|r| r.name == "c1")
                .unwrap();
            replacement.agent_id = "agent_replacement".into();
            replacement.target.id = "replacement-session".into();
        })
        .unwrap();
    turns.working.store(false, Ordering::SeqCst);
    let error = waiting.await.unwrap().unwrap_err();
    assert_eq!(error.data.kind, ErrorKind::Refused);
    assert_eq!(claude.stops.load(Ordering::SeqCst), 0);
    assert!(named(&core, "c1").spawn.unwrap().taken_over_at.is_none());
}

/// Waits until `done` holds, for at most about a second.
async fn until(done: impl Fn() -> bool) {
    for _ in 0..200 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never happened");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_under_way_is_waited_for_and_so_is_the_turn_it_starts() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, turns) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    let delivering = core.agent_locks.get("c1").lock_owned().await;
    let waiting = {
        let core = core.clone();
        tokio::spawn(async move { core.take_over("c1", false, TURN_WAIT).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        claude.stops.load(Ordering::SeqCst),
        0,
        "waits for the delivery"
    );

    // The message it delivered started a turn: that turn is waited for too.
    turns.working.store(true, Ordering::SeqCst);
    drop(delivering);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(claude.stops.load(Ordering::SeqCst), 0, "waits for the turn");
    turns.working.store(false, Ordering::SeqCst);
    let taken = waiting.await.unwrap().unwrap();
    assert!(!taken.interrupted);
    assert_eq!(claude.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_is_marked_taken_over_only_once_its_process_is_gone() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(true);
    let (core, _) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    let waiting = {
        let core = core.clone();
        tokio::spawn(async move { core.take_over("c1", false, TURN_WAIT).await })
    };
    until(|| claude.stops.load(Ordering::SeqCst) == 1).await;

    // Still stopping: not taken over, and no observation pass takes the
    // stop for the agent ending.
    let spawn = named(&core, "c1").spawn.unwrap();
    assert_eq!(spawn.taken_over_at, None);
    assert_eq!(spawn.process, Some(HEADLESS));
    assert!(core.ledger().lock().observing);

    claude.headless.store(false, Ordering::SeqCst);
    waiting.await.unwrap().unwrap();
    let spawn = named(&core, "c1").spawn.unwrap();
    assert!(spawn.taken_over_at.is_some());
    assert_eq!(spawn.process, None);
    assert!(!core.ledger().lock().observing);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_that_joins_one_gives_its_answer_even_a_refusal() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, turns) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    turns.working.store(true, Ordering::SeqCst);
    let waiting = {
        let core = core.clone();
        tokio::spawn(async move {
            core.take_over("c1", false, Duration::from_millis(600))
                .await
        })
    };
    until(|| core.ledger().lock().taking_over.contains_key("c1")).await;
    let joined = core.take_over("c1", false, TURN_WAIT).await.unwrap_err();
    let first = waiting.await.unwrap().unwrap_err();
    assert_eq!(first.data.kind, ErrorKind::Busy);
    assert_eq!(joined, first);
    assert_eq!(claude.stops.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_over_still_stopping_its_agent_offers_no_resume_yet() {
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(true);
    let (core, _) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    let taking = {
        let core = core.clone();
        tokio::spawn(async move { core.take_over("c1", false, TURN_WAIT).await })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while claude.stops.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // Nothing durable claims completion while the headless process still runs.
    assert!(named(&core, "c1").spawn.unwrap().taken_over_at.is_none());
    let pending = core.session_spawn(&named(&core, "c1")).unwrap();
    assert!(!pending.taken_over, "not resumable while it still runs");
    // A restarted core has no in-memory claim and must still refuse resume
    // and clean up the original headless process on release.
    let (restarted, _) = self::core(home.path(), claude.clone());
    let saved = named(&restarted, "c1");
    assert!(!restarted.session_spawn(&saved).unwrap().taken_over);
    let stops = claude.stops.load(Ordering::SeqCst);
    restarted.stop_spawned(&saved);
    assert_eq!(claude.stops.load(Ordering::SeqCst), stops + 1);
    // It never stops: the take over fails and nothing was handed over.
    assert!(taking.await.unwrap().is_err());
    let after = core.session_spawn(&named(&core, "c1")).unwrap();
    assert!(!after.taken_over && after.can_take_over);
}

fn native_core_with_signals(
    home: &std::path::Path,
    spawner: Arc<FakeClaude>,
) -> (
    Arc<Core>,
    Arc<Turns>,
    tokio::sync::mpsc::UnboundedReceiver<crate::relay::push::PushSignal>,
) {
    let config = crate::relay::daemon::Config {
        paths: crate::relay::paths::CorePaths::for_socket(home.join("core.sock")).unwrap(),
        home: home.into(),
        app_data_dir: home.join("app-data"),
        env: [(
            "RELAYCAST_URL".to_string(),
            "http://localhost:9".to_string(),
        )]
        .into(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: crate::relay::push::PushTiming::default(),
        delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
    };
    let plugins = crate::relay::daemon::Plugins {
        spawner,
        ..crate::relay::daemon::Plugins::default()
    };
    let (core, signals) = Core::with_plugins(config, plugins);
    LEDGERS.lock().unwrap().remove(&core.config.app_data_dir);
    let turns = Arc::new(Turns::default());
    core.ledger().set_observer(turns.clone());
    (core, turns, signals)
}

/// The blocking fake stop, before stop_headless starts its alive deadline.
/// This has no real process effect and never changes default fixture behavior.
#[derive(Default)]
struct NativeStopGate {
    state: Mutex<(bool, bool)>, // entered, released
    changed: std::sync::Condvar,
    finished: AtomicBool,
    wait_returned: AtomicBool,
    backstop_expired: AtomicBool,
}
impl NativeStopGate {
    fn enter_and_wait(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        self.changed.notify_all();
        // Backstop only; normal completion uses explicit release below.
        let (state, _) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(20), |s| !s.1)
            .unwrap();
        self.backstop_expired.store(!state.1, Ordering::SeqCst);
        self.wait_returned.store(true, Ordering::SeqCst);
    }
    fn entered(&self) -> bool {
        self.state.lock().unwrap().0
    }
    fn holding(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.0 && !state.1 && !self.wait_returned.load(Ordering::SeqCst)
    }
    fn release(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}
struct NativeDaemonStop(Arc<Core>);
impl Drop for NativeDaemonStop {
    fn drop(&mut self) {
        self.0.request_shutdown();
    }
}

struct NativeStopRelease(Arc<NativeStopGate>);
impl Drop for NativeStopRelease {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Never delete backing state during a failed assertion with admitted work
/// outstanding. Successful, joined teardown explicitly takes/drops this dir.
struct NativeDrainHome(Option<tempfile::TempDir>);
impl Drop for NativeDrainHome {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            eprintln!(
                "retained undrained native-takeover fixture: {}",
                dir.keep().display()
            );
        }
    }
}

async fn native_rpc_response(
    reader: &mut tokio::io::BufReader<crate::relay::transport::CoreReadHalf>,
    id: u64,
) -> Option<serde_json::Value> {
    use tokio::io::AsyncBufReadExt;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.ok()? == 0 {
                return None;
            }
            let value: serde_json::Value = serde_json::from_str(&line).ok()?;
            if value.get("id") == Some(&serde_json::json!(id)) {
                return Some(value);
            }
        }
    })
    .await
    .ok()
    .flatten()
}

// Positive observation tolerates dropped unrelated events, but only the exact
// warning proves the admitted-call grace was crossed. Closed is termination.
async fn native_drain_warning(
    events: &mut tokio::sync::broadcast::Receiver<crate::relay::protocol::Event>,
) -> bool {
    loop {
        match events.recv().await {
            Ok(event)
                if event.data["message"]
                    == "Waiting for admitted calls to finish before stopping." =>
            {
                return true;
            }
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
        }
    }
}

// Unlike positive observation, a no-warning claim needs the whole tail. A
// lagged receiver cannot prove absence, even if the retained events are quiet.
fn native_drain_warning_tail(
    events: &mut tokio::sync::broadcast::Receiver<crate::relay::protocol::Event>,
) -> (bool, bool) {
    let mut warned = false;
    let mut complete = true;
    loop {
        match events.try_recv() {
            Ok(event) => {
                warned |= event.data["message"]
                    == "Waiting for admitted calls to finish before stopping.";
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => complete = false,
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => return (warned, complete),
            Err(tokio::sync::broadcast::error::TryRecvError::Closed) => return (warned, false),
        }
    }
}

#[tokio::test]
async fn native_drain_warning_lag_needs_a_retained_warning_and_closed_terminates() {
    use crate::relay::protocol::{Event, Topic};
    let event = |message: &str| Event {
        topic: Topic::Activity,
        seq: 1,
        data: serde_json::json!({"message": message}),
    };
    let warning = "Waiting for admitted calls to finish before stopping.";
    // Capacity one guarantees Lagged before the retained exact warning.
    let (tx, mut rx) = tokio::sync::broadcast::channel(1);
    tx.send(event("unrelated old event")).unwrap();
    tx.send(event(warning)).unwrap();
    drop(tx);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), native_drain_warning(&mut rx)).await,
        Ok(true)
    );
    // A warning that was itself lost must not be invented from the lag.
    let (tx, mut rx) = tokio::sync::broadcast::channel(1);
    tx.send(event(warning)).unwrap();
    tx.send(event("retained unrelated event")).unwrap();
    drop(tx);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), native_drain_warning(&mut rx)).await,
        Ok(false)
    );
}

#[test]
fn native_drain_warning_negative_requires_a_complete_event_tail() {
    use crate::relay::protocol::{Event, Topic};
    let event = |message: &str| Event {
        topic: Topic::Activity,
        seq: 1,
        data: serde_json::json!({"message": message}),
    };
    let warning = "Waiting for admitted calls to finish before stopping.";
    let (tx, mut rx) = tokio::sync::broadcast::channel(1);
    tx.send(event(warning)).unwrap();
    tx.send(event("retained unrelated event")).unwrap();
    assert_eq!(native_drain_warning_tail(&mut rx), (false, false));
    let (tx, mut rx) = tokio::sync::broadcast::channel(1);
    tx.send(event("unrelated old event")).unwrap();
    tx.send(event(warning)).unwrap();
    assert_eq!(native_drain_warning_tail(&mut rx), (true, false));
    let (tx, mut rx) = tokio::sync::broadcast::channel(4);
    tx.send(event("quiet complete tail")).unwrap();
    assert_eq!(native_drain_warning_tail(&mut rx), (false, true));
    drop(tx);
    assert_eq!(native_drain_warning_tail(&mut rx), (false, false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_takeover_shutdown_drains_admitted_stop_and_persists_handover() {
    use crate::relay::daemon::{self, BoundSocket};
    use crate::relay::store::StoreHandle;
    use crate::relay::transport::CoreStream;
    use tokio::io::AsyncWriteExt;
    // The delayed case crosses the actual server grace; quick is the positive
    // with identical RPC/admission/bookkeeping and no stop hold at shutdown.
    for delayed in [true, false] {
        let mut retained = NativeDrainHome(Some(tempfile::tempdir().unwrap()));
        let home = retained.0.as_ref().unwrap().path().to_path_buf();
        let claude = FakeClaude::new(false);
        let gate = Arc::new(NativeStopGate::default());
        *claude.stop_hold.lock().unwrap() = Some(gate.clone());
        let mut release = Some(NativeStopRelease(gate.clone()));
        let (core, _turns, signals) = native_core_with_signals(&home, claude.clone());
        let persisted_at_real_exit = Arc::new(AtomicBool::new(false));
        let exit_flag = persisted_at_real_exit.clone();
        let exit_gate = gate.clone();
        let exit_claude = claude.clone();
        let _exit_probe =
            daemon::exit_probe::ExitProbe::new(&core.store.path(), move |core, success| {
                let durable = StoreHandle::open(core.store.path(), "test-desk").read(|s| {
                    s.registrations
                        .iter()
                        .find(|r| r.name == "c1")
                        .and_then(|r| r.spawn.as_ref())
                        .is_some_and(|spawn| {
                            spawn.taken_over_at.is_some() && spawn.process.is_none()
                        })
                });
                exit_flag.store(
                    success
                        && durable
                        && exit_gate.finished.load(Ordering::SeqCst)
                        && !exit_claude.headless.load(Ordering::SeqCst),
                    Ordering::SeqCst,
                );
            });
        let _stop_on_early_panic = NativeDaemonStop(core.clone());
        spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
        // No provider traffic: any optional background queue/socket attempts
        // stay at the existing fixture's deliberately refused loopback origin.
        core.store
            .update_current(|s| {
                s.registrations[0].base_url = "http://127.0.0.1:9".into();
            })
            .unwrap();
        let bound = BoundSocket::bind(&core.config.paths).unwrap();
        let mut daemon = tokio::spawn(daemon::run_with_manual_replies(
            core.clone(),
            bound,
            signals,
        ));
        let stream = CoreStream::connect(&core.config.paths.socket)
            .await
            .unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(read);
        let hello = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{
            "bridge_version":crate::relay::protocol::BRIDGE_VERSION}});
        write
            .write_all(format!("{hello}\n").as_bytes())
            .await
            .unwrap();
        let greeted = native_rpc_response(&mut reader, 1).await.unwrap();
        assert!(
            greeted.get("result").is_some(),
            "actual native hello: {greeted}"
        );
        let request = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"agents.take_over",
            "params":{"name":"c1","interrupt":false}});
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let entered = tokio::time::timeout(Duration::from_secs(5), async {
            while !gate.entered() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        let unmarked_while_running = named(&core, "c1")
            .spawn
            .is_some_and(|s| s.taken_over_at.is_none() && s.process == Some(HEADLESS));
        let mut events = core.hub.subscribe();
        // Quick control waits for the actual admitted RPC's response, not
        // merely the fake stop release: durable bookkeeping must finish first.
        // Record failure until after owned cleanup instead of panicking here.
        let quick_response = if !delayed {
            drop(release.take());
            native_rpc_response(&mut reader, 2).await
        } else {
            None
        };
        core.request_shutdown();
        let mut early_exit = None;
        let warned = if delayed && entered {
            tokio::time::timeout(Duration::from_secs(15), async {
                tokio::select! {
                    result = &mut daemon => { early_exit = Some(result); false }
                    warned = native_drain_warning(&mut events) => warned,
                }
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        let actively_held_before_release = gate.holding();
        let pending_before_release = !daemon.is_finished();
        let running_before_release = claude.headless.load(Ordering::SeqCst);
        let not_finished_before_release = !gate.finished.load(Ordering::SeqCst);
        // Release BEFORE any assertions, then join the actual daemon/server
        // drain; do not equate dropped futures with cancelled blocking work.
        drop(release.take());
        let exit = match early_exit {
            Some(result) => Some(result),
            None => tokio::time::timeout(Duration::from_secs(15), &mut daemon)
                .await
                .ok(),
        };
        let (extra_warning, events_complete) = native_drain_warning_tail(&mut events);
        let persisted_at_exit = persisted_at_real_exit.load(Ordering::SeqCst);
        let worker_finished = tokio::time::timeout(Duration::from_secs(5), async {
            while !gate.finished.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        drop(write);
        drop(reader);
        let saved = StoreHandle::open(core.store.path(), "test-desk")
            .read(|s| s.registrations.iter().find(|r| r.name == "c1").cloned());
        // On failure leave original directory retained; the guard is outside
        // both admitted-call task and blocking fake. No held state is deleted.
        assert!(entered, "actual native RPC reached fake Spawner.stop");
        assert!(unmarked_while_running);
        if delayed {
            assert!(
                warned,
                "crossed actual one-second admitted-call grace, not a guessed sleep"
            );
            assert!(
                actively_held_before_release
                    && pending_before_release
                    && running_before_release
                    && not_finished_before_release
            );
        }
        if !delayed {
            assert!(
                matches!(&quick_response, Some(response)
                    if response.get("result").is_some() && response.get("error").is_none()),
                "quick case must complete the actual takeover RPC before requesting shutdown: {quick_response:?}"
            );
            assert!(events_complete && !extra_warning, "quick admitted-call drain must not emit the grace warning through actual daemon exit");
        }
        assert!(
            persisted_at_exit,
            "takeover stop and persisted handoff must precede observed daemon success"
        );
        assert!(worker_finished);
        assert!(
            !gate.backstop_expired.load(Ordering::SeqCst),
            "a backstop return cannot masquerade as held stop ownership"
        );
        assert!(
            matches!(exit, Some(Ok(Ok(())))),
            "daemon must finish only after admitted bookkeeping: {exit:?}"
        );
        let saved = saved.unwrap();
        let spawn = saved.spawn.as_ref().unwrap();
        assert!(spawn.taken_over_at.is_some());
        assert_eq!(spawn.process, None);
        assert_eq!(claude.stops.load(Ordering::SeqCst), 1);
        let (reopened, _) = self::core(&home, claude.clone());
        let loaded = reopened
            .store
            .read(|store| store.registrations.iter().find(|r| r.name == "c1").cloned())
            .expect("reopened Core must load the completed c1 registration");
        assert_eq!(
            loaded.spawn.as_ref().unwrap().taken_over_at,
            spawn.taken_over_at
        );
        assert_eq!(loaded.spawn.as_ref().unwrap().process, None);
        assert!(reopened.session_spawn(&loaded).unwrap().taken_over);
        // A resumed client's ability is keyed by durable completion, not a late
        // socket response; shutdown may intentionally drop that response.
        drop(reopened);
        drop(core);
        drop(retained.0.take().unwrap());
    }
}

#[tokio::test]
async fn n31_followed_takeover_retires_only_the_exact_reclaimed_process_binding() {
    for foreign_reclaimed in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let claude = FakeClaude::new(false);
        let (core, _) = core(home.path(), claude.clone());
        spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
        core.store
            .update_current(|store| {
                let row = store
                    .registrations
                    .iter_mut()
                    .find(|r| r.name == "c1")
                    .unwrap();
                row.base_url = "http://localhost:9".into();
                row.spawn.as_mut().unwrap().taken_over_at =
                    Some((Utc::now() - OPENING_GRACE - chrono::Duration::seconds(1)).to_rfc3339());
            })
            .unwrap();
        core.observe_spawned().await;
        claude.headless.store(false, Ordering::SeqCst);
        core.observe_spawned().await;
        let before = named(&core, "c1");
        let old_scope = super::super::SpawnStopScope::of(&before).unwrap();
        let actually_reclaimed = {
            let ledger = core.ledger();
            let state = ledger.lock();
            state.reclaimed.iter().any(|r| r.name == "c1")
                && state.reclaimed_spawn_scopes.get("c1") == Some(&old_scope)
        };
        let mut foreign = old_scope.clone();
        foreign.process = Some(SpawnedProcess {
            pid: 999,
            start: 99,
        });
        if foreign_reclaimed {
            core.ledger()
                .lock()
                .reclaimed_spawn_scopes
                .insert("c1".into(), foreign.clone());
        }
        // The real follow_sessions callback discovers RESUMED; the actual
        // deciding Store save and advance_observation handoff run unchanged.
        claude.resume();
        core.observe_spawned().await;
        let followed = named(&core, "c1");
        let new_scope = super::super::SpawnStopScope::of(&followed).unwrap();
        let (binding, reclaimed, reclaimed_binding) = {
            let ledger = core.ledger();
            let state = ledger.lock();
            (
                state.record_spawn_scopes.get("c1").cloned(),
                state.reclaimed.iter().any(|r| r.name == "c1"),
                state.reclaimed_spawn_scopes.get("c1").cloned(),
            )
        };
        let other = crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix);
        other.update_current(|store| store.remove("c1")).unwrap();
        let cleanup = core.stop_absent_spawned(&followed);
        let stops = claude.stops.load(Ordering::SeqCst);
        core.stop().await;

        assert!(actually_reclaimed);
        assert_eq!(followed.spawn.as_ref().unwrap().process, Some(RESUMED));
        assert_eq!(binding, Some(new_scope));
        assert_eq!(stops, 0, "a taken-over client's process is left running");
        if foreign_reclaimed {
            assert!(reclaimed);
            assert_eq!(reclaimed_binding, Some(foreign));
            assert!(
                matches!(cleanup, Ok(false)),
                "foreign process evidence still vetoes cleanup"
            );
        } else {
            assert!(!reclaimed && reclaimed_binding.is_none());
            assert!(
                matches!(cleanup, Ok(true)),
                "actual revived process can retire its absent scope"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn n35_saved_takeover_retires_only_its_actual_preprocess_scope_before_absence() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n35_saved_takeover_retires_only_its_actual_preprocess_scope_before_absence"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    for competing in ["none", "invocation", "process"] {
        let home = tempfile::tempdir().unwrap();
        let claude = FakeClaude::new(false);
        let (core, _) = core(home.path(), claude.clone());
        spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
        core.observe_spawned().await;
        let original = named(&core, "c1");
        let old_scope = crate::relay::spawn::SpawnStopScope::of(&original).unwrap();
        let token = core.store.read(|s| s.tokens["c1"].clone());
        let other = crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix);
        let foreign = if competing != "none" {
            let mut next = original.clone();
            if competing == "invocation" {
                next.spawn.as_mut().unwrap().invocation_id = "competing-invocation".into();
            } else {
                claude.resume();
                next.spawn.as_mut().unwrap().process = Some(RESUMED);
            }
            other
                .update_current(|s| {
                    s.remove("c1");
                    s.add(next.clone(), token.clone());
                })
                .unwrap();
            core.store.update_current(|_| ()).unwrap();
            core.observe_spawned().await;
            let scope = crate::relay::spawn::SpawnStopScope::of(&next).unwrap();
            other
                .update_current(|s| {
                    s.remove("c1");
                    s.add(original.clone(), token.clone());
                })
                .unwrap();
            core.store.update_current(|_| ()).unwrap();
            core.observe_spawned().await;
            Some(scope)
        } else {
            None
        };
        core.take_over("c1", false, TURN_WAIT).await.unwrap();
        let exact_old_retired = !core
            .ledger()
            .lock()
            .observed_spawn_scopes
            .get("c1")
            .is_some_and(|rows| rows.contains(&old_scope));
        core.observe_spawned().await;
        let captured = named(&core, "c1");
        let current_scope = crate::relay::spawn::SpawnStopScope::of(&captured).unwrap();
        let history = core
            .ledger()
            .lock()
            .observed_spawn_scopes
            .get("c1")
            .cloned()
            .unwrap_or_default();
        other.update_current(|s| s.remove("c1")).unwrap();
        let action = core.lock_spawn_action("c1").await;
        let first = core.stop_absent_spawned(&captured).unwrap();
        if let Some(scope) = &foreign {
            core.ledger().lock().retire_observed_scope(scope);
        }
        let final_cleanup = if foreign.is_some() {
            core.stop_absent_spawned(&captured).unwrap()
        } else {
            first
        };
        drop(action);
        let stops = claude.stops.load(Ordering::SeqCst);
        core.stop().await;
        assert!(
            exact_old_retired,
            "actual saved takeover superseded exact pre-scope"
        );
        assert!(history.contains(&current_scope));
        if let Some(scope) = foreign {
            assert!(history.contains(&scope));
            assert!(!first, "competing scope still vetoes absence cleanup");
        } else {
            assert!(first);
        }
        assert!(final_cleanup);
        assert_eq!(
            stops, 1,
            "taken-over session cleanup never stops the resumed user process"
        );
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[cfg(unix)]
#[tokio::test]
async fn n35_busy_adoption_suppresses_only_its_sample_until_saved_and_ticket_advanced() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n35_busy_adoption_suppresses_only_its_sample_until_saved_and_ticket_advanced"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    let home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, turns) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    core.observe_spawned().await;
    core.take_over("c1", false, TURN_WAIT).await.unwrap();
    core.observe_spawned().await;
    let saved = named(&core, "c1");
    assert!(saved.spawn.as_ref().unwrap().process.is_none());
    let before = core.ledger().lock().record_for(&saved).cloned().unwrap();
    claude.resume();
    let mut second = saved.clone();
    second.name = "c2".into();
    second.agent_id = "agent_c2".into();
    second.target.id = "0b6f2d0e-8a51-4a5c-9c3e-5d1f0a2b3c4e".into();
    let origin = second.spawn.as_mut().unwrap();
    origin.invocation_id = "inv_c2".into();
    origin.taken_over_at = None;
    origin.process = Some(RESUMED);
    core.store
        .update_current(|s| s.add(second.clone(), Secret::new("at_second_fixture")))
        .unwrap();
    turns.working.store(true, Ordering::SeqCst);
    let action = core.lock_spawn_action("c1").await;
    core.observe_spawned().await;
    let held = named(&core, "c1");
    let record_held = core.ledger().lock().record_for(&held).cloned();
    let ordinary_work = core
        .ledger()
        .lock()
        .record_for(&second)
        .and_then(|r| r.work)
        .map(|s| s.state);
    drop(action);
    core.observe_spawned().await;
    let current = named(&core, "c1");
    let after = core.ledger().lock().record_for(&current).cloned();
    core.stop().await;
    assert_eq!(held, saved, "busy action never saved replacement");
    assert_eq!(
        record_held,
        Some(before),
        "P1 sample cannot publish under saved P0/None scope"
    );
    assert_eq!(
        ordinary_work,
        Some(WorkState::Working),
        "non-adoption-dependent sample still publishes"
    );
    assert_eq!(current.spawn.as_ref().unwrap().process, Some(RESUMED));
    let after = after.unwrap();
    assert_eq!(after.process.unwrap().state, ProcessLiveness::Running);
    assert_eq!(after.work.unwrap().state, WorkState::Working);
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n37_followed_process_keeps_previous_exit_bound_until_actual_publication() {
    use crate::relay::daemon::lifecycle_probe::{joined_within, within};
    let mut home = tempfile::tempdir().unwrap();
    let claude = FakeClaude::new(false);
    let (core, _) = core(home.path(), claude.clone());
    spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
    core.store
        .update_current(|store| {
            let row = store
                .registrations
                .iter_mut()
                .find(|r| r.name == "c1")
                .unwrap();
            row.base_url = "http://localhost:9".into();
            row.spawn.as_mut().unwrap().taken_over_at =
                Some((Utc::now() - OPENING_GRACE - chrono::Duration::seconds(1)).to_rfc3339());
        })
        .unwrap();
    core.observe_spawned().await;
    claude.headless.store(false, Ordering::SeqCst);
    core.observe_spawned().await;
    let previous = named(&core, "c1");
    let old_scope = crate::relay::spawn::SpawnStopScope::of(&previous).unwrap();
    let ended_before = core
        .ledger()
        .lock()
        .record_for(&previous)
        .is_some_and(|r| !r.holds_slot());
    // Seed a retained exact pending-end episode before real adoption.
    core.ledger()
        .lock()
        .unfinished_ends
        .insert("c1".into(), (old_scope.clone(), true));
    claude.resume();
    let (mut publication, waiting) =
        super::super::reconcile::publication_probe::arm(&core.store.path());
    let owned = core.clone();
    home.disable_cleanup(true);
    let mut observing = tokio::spawn(async move { owned.observe_spawned().await });
    let reached = matches!(within(Duration::from_secs(5), waiting).await, Ok(Ok(())));
    let followed = named(&core, "c1");
    let new_scope = crate::relay::spawn::SpawnStopScope::of(&followed).unwrap();
    let deferred = {
        let ledger = core.ledger();
        let state = ledger.lock();
        (
            state.record_spawn_scopes.get("c1").cloned(),
            state.record_for(&followed).cloned(),
            state.unfinished_ends.get("c1").cloned(),
        )
    };
    let inventory = core.spawn_advertisement_from(&[], &[], &[followed.clone()]);
    // Refuse the actual locked publication after the real followed-process
    // save/ticket advance, so the deferred state must remain conservative.
    let bytes = std::fs::read(core.store.path()).unwrap();
    if reached {
        std::fs::write(core.store.path(), b"{ invalid publication fixture").unwrap();
    }
    publication.release();
    let (on_time, result) = joined_within(Duration::from_secs(5), &mut observing).await;
    if result.is_err() {
        observing.abort();
        let _ = observing.await;
    }
    let malformed_unchanged = std::fs::read(core.store.path()).ok().as_deref()
        == Some(b"{ invalid publication fixture".as_slice());
    std::fs::write(core.store.path(), bytes).unwrap();
    core.store.update_current(|_| ()).unwrap();
    let binding_after_deferral = core.ledger().lock().record_spawn_scopes.get("c1").cloned();
    core.observe_spawned().await;
    let healthy = core
        .ledger()
        .lock()
        .record_for(&followed)
        .is_some_and(|record| {
            record.holds_slot()
                && record
                    .process
                    .is_some_and(|process| process.state == ProcessLiveness::Running)
        });
    core.stop().await;
    if on_time && matches!(result, Ok(Ok(()))) {
        home.disable_cleanup(false);
    }
    assert!(ended_before && reached && on_time && matches!(result, Ok(Ok(()))));
    assert_eq!(followed.spawn.as_ref().unwrap().process, Some(RESUMED));
    assert_ne!(old_scope, new_scope);
    assert_eq!(deferred.0, Some(old_scope.clone()));
    assert!(
        deferred.1.is_none(),
        "the replacement cannot inherit P0's lifecycle record"
    );
    assert_eq!(deferred.2, Some((old_scope.clone(), true)));
    assert_eq!(binding_after_deferral, Some(old_scope));
    assert!(inventory.live.agents[0].holds_slot && inventory.live.slots.held == 1);
    assert!(
        malformed_unchanged && healthy,
        "failed publication keeps the old binding; a real later sample publishes P1"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n41_takeover_reports_actual_poststop_absence_separately_from_replacement() {
    use crate::relay::daemon::lifecycle_probe::{joined_within, within};
    use crate::relay::store::StoreHandle;
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n41_takeover_reports_actual_poststop_absence_separately_from_replacement"
        ),
        Duration::from_secs(45),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    struct Release(Arc<NativeStopGate>);
    impl Drop for Release {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    for phase in ["absent", "replacement", "same"] {
        let home = tempfile::tempdir_in(&child_home).unwrap();
        let claude = FakeClaude::new(false);
        let (core, _turns) = core(home.path(), claude.clone());
        spawned(&core, "c1", SessionKind::ClaudeTerminal, claude::ID);
        core.observe_spawned().await;
        let old = named(&core, "c1");
        let token = core.store.read(|s| s.tokens["c1"].clone());
        let held = Arc::new(NativeStopGate::default());
        *claude.stop_hold.lock().unwrap() = Some(held.clone());
        let release = Release(held.clone());
        let working = core.clone();
        let mut taking =
            tokio::spawn(async move { working.take_over("c1", false, TURN_WAIT).await });
        let reached = within(Duration::from_secs(5), async {
            while !held.entered() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        let saved = if reached {
            other
                .update_current(|s| {
                    if phase != "same" {
                        s.remove("c1");
                        if phase == "replacement" {
                            let mut next = old.clone();
                            next.agent_id = "current-replacement".into();
                            next.spawn.as_mut().unwrap().invocation_id =
                                "new-takeover-invocation".into();
                            s.add(next, Secret::new("at_takeover_replacement_fixture"));
                        }
                    }
                })
                .is_ok()
        } else {
            false
        };
        let before = other.snapshot();
        drop(release);
        let (timely, joined) = joined_within(Duration::from_secs(5), &mut taking).await;
        if joined.is_err() {
            taking.abort();
            let _ = taking.await;
        }
        let after = StoreHandle::open(core.store.path(), &core.machine_prefix).snapshot();
        let stopped = claude.stops.load(Ordering::SeqCst);
        let backstop = held.backstop_expired.load(Ordering::SeqCst);
        core.stop().await;
        assert!(
            reached && saved && timely && !backstop,
            "actual held stop/update/join before original budget"
        );
        assert_eq!(stopped, 1);
        let result = joined
            .expect("owned timely join")
            .expect("takeover task did not panic");
        if phase == "absent" {
            assert!(
                matches!(result,Err(ref e) if e.data.kind==ErrorKind::NotFound && e.message.contains("no longer present") && !e.message.contains("registration was kept"))
            );
            assert_eq!(after, before, "missing row/token not recreated or marked");
        } else if phase == "replacement" {
            assert!(
                matches!(result,Err(ref e) if e.data.kind==ErrorKind::Busy && e.message.contains("registration was kept"))
            );
            assert_eq!(
                after, before,
                "whole replacement and its credential preserved"
            );
        } else {
            result.unwrap();
            let row = after.registration_named("c1").unwrap();
            assert_eq!(after.tokens.get("c1"), Some(&token));
            assert!(row.spawn.as_ref().unwrap().taken_over_at.is_some());
            assert!(row.spawn.as_ref().unwrap().process.is_none());
        }
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}
