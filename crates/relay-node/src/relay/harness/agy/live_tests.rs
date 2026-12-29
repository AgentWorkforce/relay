//! Spawning against the real `agy` on this Mac. Ignored by default: each
//! run spends a little of the person's Antigravity quota, so the prompts
//! are a few words. Run from `crates/relay-node` with
//! `AGY_LIVE=1 cargo test --lib harness::agy::live_tests -- --ignored --nocapture`
//! (`AGY_BIN` names another `agy`). It never accepts agy's first-run terms
//! for anyone: `-p` runs without them.

use super::*;
use crate::relay::antigravity::{discover, Host};
use crate::relay::process::SystemProcesses;

fn agy() -> Option<PathBuf> {
    if std::env::var("AGY_LIVE").ok().as_deref() != Some("1") {
        eprintln!("skipped: set AGY_LIVE=1 to run against a real agy");
        return None;
    }
    let path = std::env::var_os("AGY_BIN")
        .map(PathBuf::from)
        .or_else(|| {
            crate::relay::paths::home()
                .ok()
                .map(|home| home.join(".local/bin/agy"))
        })
        .expect("AGY_LIVE=1 needs AGY_BIN or a home folder");
    // Asked for: a missing agy fails the run rather than passing it.
    assert!(
        path.is_file(),
        "AGY_LIVE=1 but no agy at {}",
        path.display()
    );
    Some(path)
}

/// The last turn agy finished in `output`: its `result` event's body.
fn last_result(output: &str) -> Option<Value> {
    output
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|event| event["event"] == "result")
        .last()
        .map(|event| event["result"].clone())
}

/// Whether `output` ends a successful turn of `sid` whose answer is `answer`.
fn answered(output: &str, sid: &str, answer: &str) -> bool {
    last_result(output).is_some_and(|result| {
        result["conversation_id"] == sid
            && result["status"] == "SUCCESS"
            && result["response"].as_str().map(str::trim) == Some(answer)
    })
}

/// Stops the spawned agy when dropped, so a failed assertion does not
/// leave it running.
struct StopOnDrop<'a> {
    agy: &'a AgyAdapter,
    target: Target,
    process: SpawnedProcess,
}

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.agy.stop(&self.target, Some(&self.process));
    }
}

fn wait_for(what: &str, within: Duration, mut done: impl FnMut() -> bool) {
    let until = Instant::now() + within;
    while !done() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// A spawned agy is the conversation it names, the one discovery finds
/// for it (one agent, not two); a later message is its next turn on its
/// input while it is idle; and stopping it ends the chat.
#[test]
#[ignore = "spends Antigravity quota; run with AGY_LIVE=1"]
fn a_spawned_agy_is_its_discovered_conversation_and_answers_a_second_turn() {
    let Some(executable) = agy() else {
        return;
    };
    let scratch = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(scratch.path()).unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let home = crate::relay::paths::home().unwrap();
    // The CLI's real conversations; the hook inbox in the scratch folder,
    // never the running core's.
    let mut config = AntigravityConfig::from_env(&|_| None, &root.join("home"));
    config.cli_data_dir = home.join(".gemini/antigravity-cli");
    let table = Arc::new(SystemProcesses::default());
    let uid = crate::relay::peer::current_uid();
    let agy = AgyAdapter {
        executable: Some(executable),
        table: table.clone(),
        environment: None,
        logs: root.join(crate::relay::spawn::launch::SPAWN_LOGS),
        systemd_run: None,
        antigravity: Some(config.clone()),
        ready_timeout: READY_TIMEOUT,
    };
    let launch = Launch {
        model_options: Default::default(),
        harness: ID,
        name: "agy-live".into(),
        text: "Reply with exactly: HI. Do not use any tools.".into(),
        directory: workspace,
        full_access: false,
        message_id: "live-first".into(),
        session_id: crate::relay::store::random_uuid(),
        fork: None,
        account: None,
    };
    let launched = agy.launch(&launch, &|_, _| {}).expect("agy starts");
    eprintln!("launched: {launched:?}");
    let target = launched.target.clone();
    let process = launched.process.expect("its process");
    let _stop = StopOnDrop {
        agy: &agy,
        target: target.clone(),
        process,
    };
    assert_eq!(target.kind, SessionKind::Antigravity);
    assert!(is_uuid(&target.id));
    assert!(agy.owns(&target));

    // Discovery finds the same conversation, held by the agy we started.
    let discovered = || {
        discover(&config, table.as_ref(), uid)
            .expect("discovery reads")
            .into_iter()
            .filter(|row| row.host.as_deref() == Some("Antigravity CLI"))
            .map(|row| row.target)
            .collect::<Vec<_>>()
    };
    assert!(
        discovered().contains(&target),
        "discovered as the same chat"
    );
    assert_eq!(
        crate::relay::antigravity::proof::host(table.as_ref(), process.pid, uid).map(|(_, h)| h),
        Some(Host::Cli)
    );

    let name = agy.channel(&target.id).unwrap();
    let log = channel::log_path(&agy.logs, &name);
    let output = || std::fs::read_to_string(&log).unwrap_or_default();
    wait_for("the first turn's result", Duration::from_secs(150), || {
        agy.idle(&name)
    });
    assert!(answered(&output(), &target.id, "HI"), "{}", output());

    // The next message is its next turn.
    let message = Message {
        delivery_id: "live-second",
        message_id: "live-second",
        text: "Reply with exactly: PONG. Do not use any tools.",
        native: false,
        codex_full_access_cwd: None,
    };
    let before = output().len();
    assert_eq!(
        agy.deliver(&target, &message),
        Some(InjectOutcome::Delivered)
    );
    wait_for("the second turn's result", Duration::from_secs(150), || {
        agy.idle(&name)
    });
    let printed = output();
    eprintln!("agy output:\n{printed}");
    // The second turn's own result, written after it was sent.
    assert!(
        answered(&printed[before..], &target.id, "PONG"),
        "agy answered the second turn"
    );
    assert_eq!(
        conversation_id(printed.as_bytes()).as_deref(),
        Some(target.id.as_str())
    );
    assert!(discovered().contains(&target), "live between turns");

    // Stopped: the chat ends and is offline.
    agy.stop(&target, Some(&process));
    wait_for("agy to end", Duration::from_secs(30), || {
        !agy.alive(&target, Some(&process))
    });
    wait_for("the chat to go offline", Duration::from_secs(30), || {
        !discovered().contains(&target)
    });
}
