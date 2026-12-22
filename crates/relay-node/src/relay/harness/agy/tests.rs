use super::*;
use crate::relay::process::{FakeProcess, FakeProcesses};

const SID: &str = "15c782ea-728f-47c9-be33-722f414b9f5b";
const LAUNCH: &str = "5f7c1f64-8f53-4c33-9d2f-7c1d2f1f0a11";

/// What agy 1.5.25 wrote for one turn (`init` shortened).
const ONE_TURN: &str = concat!(
    r#"{"event":"init","conversation_id":"15c782ea-728f-47c9-be33-722f414b9f5b","init":{"cwd":"/w","tools":["view_file"],"permission_mode":"request-review"}}"#,
    "\n",
    r#"{"event":"step_update","step_update":{"conversation_id":"15c782ea-728f-47c9-be33-722f414b9f5b","step_index":0,"state":"DONE","step_type":"user_input"}}"#,
    "\n",
    r#"{"event":"step_update","step_update":{"conversation_id":"15c782ea-728f-47c9-be33-722f414b9f5b","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"HI"}}"#,
    "\n",
    r#"{"event":"result","result":{"conversation_id":"15c782ea-728f-47c9-be33-722f414b9f5b","status":"SUCCESS","response":"HI\n","num_turns":1}}"#,
    "\n",
);

fn adapter(home: &Path, table: Arc<dyn ProcessTable>) -> AgyAdapter {
    AgyAdapter {
        executable: None,
        table,
        environment: None,
        logs: home
            .join("app-data")
            .join(crate::relay::spawn::launch::SPAWN_LOGS),
        systemd_run: None,
        antigravity: None,
        ready_timeout: Duration::from_secs(2),
    }
}

fn intent(target: Option<&str>, process: Option<SpawnedProcess>) -> Intent {
    Intent {
        orchestrator: None,
        task_id: None,
        account: None,
        invocation_id: "inv-1".into(),
        gate_launch: false,
        name: "a1".into(),
        harness: ID,
        approval_profile: None,
        approval_profile_defaulted: false,
        codex_full_access: false,
        node_id: "node-1".into(),
        node_name: "mac-desktop".into(),
        title: "the task".into(),
        base_url: "https://relay.example".into(),
        workspace_key: crate::relay::workspace::Secret::new("rk_live_x"),
        workspace_id: None,
        machine_prefix: "mac".into(),
        message_id: "m1".into(),
        session_id: LAUNCH.into(),
        created_ms: 0,
        worker_cwd: None,
        ended: false,
        launch_failed: false,
        register_sent: false,
        agent_id: Some("agent-1".into()),
        token: None,
        requester: None,
        launcher: None,
        target: target.map(|id| Target::new(SessionKind::Antigravity, id)),
        process,
        control_url: None,
    }
}

fn write_log(agy: &AgyAdapter, launch: &str, lines: &str) {
    std::fs::create_dir_all(&agy.logs).unwrap();
    std::fs::write(agy.logs.join(format!("agy-{launch}.jsonl")), lines).unwrap();
}

fn watched(alive: bool) -> Watched {
    Watched {
        name: "a1".into(),
        target: Target::new(SessionKind::Antigravity, SID),
        process: Some(SpawnedProcess {
            pid: 4242,
            start: 7,
        }),
        alive,
    }
}

#[test]
fn agy_runs_as_one_headless_stream_json_chat_with_access_as_chosen() {
    assert_eq!(
        arguments(true),
        [
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--dangerously-skip-permissions",
            "-p="
        ]
    );
    assert_eq!(
        arguments(false),
        [
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--mode",
            "accept-edits",
            "-p="
        ]
    );
}

#[test]
fn each_turn_is_one_stream_json_user_line() {
    let line = user_turn("say \"hi\"\nthen stop");
    assert!(!line.contains('\n'));
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap(),
        serde_json::json!({"event": "user", "message": {"content": "say \"hi\"\nthen stop"}})
    );
}

#[test]
fn its_output_names_the_conversation_and_shows_the_message_taken() {
    let init = ONE_TURN.lines().next().unwrap();
    assert_eq!(conversation_id(init.as_bytes()).as_deref(), Some(SID));
    // Only the init event yet: named, but the message not yet taken.
    assert!(!task_taken(init.as_bytes(), SID));
    assert!(task_taken(ONE_TURN.as_bytes(), SID));
    assert!(!task_taken(
        ONE_TURN.as_bytes(),
        "00000000-0000-4000-8000-000000000000"
    ));
    // Without init, any event's conversation counts; a partial line or a
    // non-uuid names none.
    let step = ONE_TURN.lines().nth(1).unwrap();
    assert_eq!(conversation_id(step.as_bytes()).as_deref(), Some(SID));
    assert_eq!(conversation_id(&init.as_bytes()[..40]), None);
    assert_eq!(
        conversation_id(br#"{"event":"init","conversation_id":"../x"}"#),
        None
    );
    assert_eq!(conversation_id(b""), None);
}

#[test]
fn a_turn_runs_until_its_result_is_the_last_event() {
    assert_eq!(log_state(b""), None);
    assert_eq!(log_state(b"not json\n"), None);
    let mut lines: Vec<&str> = ONE_TURN.lines().collect();
    assert_eq!(log_state(ONE_TURN.as_bytes()), Some(WorkState::Idle));
    lines.pop();
    assert_eq!(
        log_state(lines.join("\n").as_bytes()),
        Some(WorkState::Working)
    );
    // A partial last line is passed over.
    let partial = format!("{ONE_TURN}{{\"event\":\"step_upd");
    assert_eq!(log_state(partial.as_bytes()), Some(WorkState::Idle));
}

#[test]
fn a_result_longer_than_the_tail_still_ends_the_turn() {
    let home = tempfile::tempdir().unwrap();
    let agy = adapter(home.path(), Arc::new(FakeProcesses::default()));
    let mut lines: Vec<String> = ONE_TURN.lines().map(String::from).collect();
    lines.pop();
    let answer = "x".repeat(3 * LOG_TAIL as usize);
    lines.push(
        serde_json::json!({"event": "result", "result": {
            "conversation_id": SID, "status": "SUCCESS", "response": answer}})
        .to_string(),
    );
    write_log(&agy, LAUNCH, &(lines.join("\n") + "\n"));
    agy.bind(SID, LAUNCH).unwrap();
    let log = channel::log_path(&agy.logs, &format!("agy-{LAUNCH}"));
    assert_eq!(
        read_tail(&log, LOG_TAIL).and_then(|tail| log_state(&tail)),
        None
    );
    assert!(agy.idle(&format!("agy-{LAUNCH}")));
    assert_eq!(
        last_state(&log, LOG_TAIL, LOG_EVENT_MAX),
        Some(WorkState::Idle)
    );
    // Read no further than `max`: an event longer than that is not seen.
    assert_eq!(last_state(&log, 1024, 2 * LOG_TAIL), None);
    // A cut first line is never taken for an event.
    let cut = format!(
        "{}\n{}\n",
        r#"x","event":"result"}"#,
        ONE_TURN.lines().nth(1).unwrap()
    );
    std::fs::write(&log, format!("{}{cut}", "y".repeat(100))).unwrap();
    assert_eq!(
        last_state(&log, cut.len() as u64, 1 << 20),
        Some(WorkState::Working)
    );
}

#[test]
fn it_is_offered_where_agy_is_installed() {
    let home = tempfile::tempdir().unwrap();
    let env = BTreeMap::new();
    // No system `agy`, whatever this computer has.
    assert_eq!(find_executable_in(&env, home.path(), &[]), None);
    // It is installed exactly when it has an `agy` to run.
    let table: Arc<dyn ProcessTable> = Arc::new(FakeProcesses::default());
    let mut agy = adapter(home.path(), table);
    assert_eq!(agy.detect(), Installed::No);
    agy.executable = Some(home.path().join("agy"));
    assert_eq!(agy.detect(), Installed::Yes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let agy = bin.join("agy");
        std::fs::write(&agy, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            find_executable_in(&env, home.path(), &[]),
            Some(agy.clone())
        );
        // Elsewhere on PATH: offered on macOS, where Google's signature
        // proves it wherever it is, but not on Linux, where only the
        // installer's folders do, so its chats could not reply.
        let other = tempfile::tempdir().unwrap();
        let env = BTreeMap::from([("PATH".to_string(), bin.display().to_string())]);
        assert_eq!(
            find_executable_in(&env, other.path(), &[]),
            cfg!(target_os = "macos").then(|| agy.clone())
        );
        if !cfg!(target_os = "macos") {
            // A system folder's `agy` is offered, but not one that is a
            // link to a file elsewhere.
            let system = tempfile::tempdir().unwrap();
            let linked = system.path().join("agy");
            std::os::unix::fs::symlink(&agy, &linked).unwrap();
            assert_eq!(find_executable_in(&env, other.path(), &[&linked]), None);
            let copy = system.path().join("agy-copy");
            std::fs::copy(&agy, &copy).unwrap();
            assert_eq!(
                find_executable_in(&env, other.path(), &[&copy]),
                Some(copy.clone())
            );
            // One that other users could change is never run.
            std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o775)).unwrap();
            assert_eq!(find_executable_in(&env, other.path(), &[&copy]), None);
        }
        // Nor in `~/.local/bin`, on any Unix.
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert_eq!(find_executable_in(&BTreeMap::new(), home.path(), &[]), None);
    }
}

/// A restart finds a spawn by the conversation agy named, never by the
/// launch's placeholder, which is not the chat's and would never reach it.
#[test]
fn a_restart_finds_the_conversation_agy_named_never_its_placeholder() {
    let home = tempfile::tempdir().unwrap();
    let agy = adapter(home.path(), Arc::new(FakeProcesses::default()));
    let conversation = Target::new(SessionKind::Antigravity, SID);
    // Caught before agy named one, and no longer running: not found.
    assert_eq!(agy.find(&intent(Some(LAUNCH), None)), None);
    assert_eq!(agy.find(&intent(None, None)), None);
    // Named in its output, though the intent kept the placeholder.
    write_log(&agy, LAUNCH, ONE_TURN);
    assert_eq!(
        agy.find(&intent(Some(LAUNCH), None)),
        Some((conversation.clone(), None))
    );
    assert_eq!(agy.channel(SID).unwrap(), format!("agy-{LAUNCH}"));
    // The intent already names the conversation.
    let other = tempfile::tempdir().unwrap();
    let agy = adapter(other.path(), Arc::new(FakeProcesses::default()));
    assert_eq!(
        agy.find(&intent(Some(SID), None)),
        Some((conversation, None))
    );
}

#[test]
fn only_conversations_it_started_are_its_own() {
    let home = tempfile::tempdir().unwrap();
    let agy = adapter(home.path(), Arc::new(FakeProcesses::default()));
    let conversation = Target::new(SessionKind::Antigravity, SID);
    let placeholder = Target::new(SessionKind::Antigravity, LAUNCH);
    // A chat the person opened, or one in the desktop app.
    assert!(!agy.owns(&conversation));
    assert!(!agy.owns(&placeholder));
    // Launched: its own files, before agy names its conversation.
    write_log(&agy, LAUNCH, "");
    assert!(agy.owns(&placeholder));
    assert!(!agy.owns(&conversation));
    // Named: the conversation is the launch's.
    agy.bind(SID, LAUNCH).unwrap();
    assert!(agy.owns(&conversation));
    assert_eq!(agy.channel(SID).unwrap(), format!("agy-{LAUNCH}"));
    assert!(!agy.owns(&Target::new(SessionKind::ClaudeTerminal, SID)));
    // A record naming no launch of this computer, or a path, owns nothing.
    std::fs::write(agy.logs.join(format!("agy-{SID}.spawn")), "../etc").unwrap();
    assert!(!agy.owns(&conversation));
    assert!(!agy.owns(&Target::new(SessionKind::Antigravity, "../x")));
}

#[test]
fn a_running_agy_is_working_until_its_turn_has_a_result() {
    let home = tempfile::tempdir().unwrap();
    let agy = adapter(home.path(), Arc::new(FakeProcesses::default()));
    let mut first: Vec<&str> = ONE_TURN.lines().collect();
    first.pop();
    write_log(&agy, LAUNCH, &(first.join("\n") + "\n"));
    agy.bind(SID, LAUNCH).unwrap();
    let observed = agy.observe(&[watched(true)]);
    assert_eq!(observed[0].process, ProcessLiveness::Running);
    assert_eq!(observed[0].work, WorkState::Working);
    assert!(observed[0].turn_in_progress);
    write_log(&agy, LAUNCH, ONE_TURN);
    let observed = agy.observe(&[watched(true)]);
    assert_eq!(observed[0].work, WorkState::Idle);
    assert!(!observed[0].turn_in_progress);
}

#[test]
fn an_ended_agy_is_completed_after_a_result_and_unfinished_mid_turn() {
    let home = tempfile::tempdir().unwrap();
    let agy = adapter(home.path(), Arc::new(FakeProcesses::default()));
    write_log(&agy, LAUNCH, ONE_TURN);
    agy.bind(SID, LAUNCH).unwrap();
    let observed = agy.observe(&[watched(false)]);
    assert_eq!(observed[0].process, ProcessLiveness::Exited);
    assert_eq!(observed[0].work, WorkState::Completed);
    // Ended after the next turn was written and before agy began it: that
    // turn is unfinished, whatever the last `result` says.
    let log = channel::log_path(&agy.logs, &format!("agy-{LAUNCH}"));
    submitted().insert(log.clone(), (length(&log), Instant::now()));
    let observed = agy.observe(&[watched(false)]);
    assert!(observed[0].turn_in_progress);
    assert_ne!(observed[0].work, WorkState::Completed);
    submitted().remove(&log);
    let mid = ONE_TURN.lines().take(2).collect::<Vec<_>>().join("\n");
    write_log(&agy, LAUNCH, &mid);
    let observed = agy.observe(&[watched(false)]);
    assert_eq!(observed[0].work, WorkState::Unknown);
    assert!(observed[0].turn_in_progress);
}

#[test]
fn a_spawned_agy_that_exited_unreaped_is_not_alive() {
    let home = tempfile::tempdir().unwrap();
    let table = Arc::new(FakeProcesses::default());
    table.insert(
        700,
        FakeProcess {
            start: 42,
            ..FakeProcess::default()
        },
    );
    let agy = adapter(home.path(), table.clone());
    let target = Target::new(SessionKind::Antigravity, SID);
    let process = SpawnedProcess {
        pid: 700,
        start: 42,
    };
    assert!(agy.alive(&target, Some(&process)));
    assert!(!agy.alive(&target, None));
    assert!(!agy.alive(
        &target,
        Some(&SpawnedProcess {
            pid: 700,
            start: 43
        })
    ));
    table.insert(
        700,
        FakeProcess {
            start: 42,
            zombie: true,
            ..FakeProcess::default()
        },
    );
    assert!(!agy.alive(&target, Some(&process)));
}

#[test]
fn messages_for_chats_it_did_not_start_take_their_usual_route() {
    let home = tempfile::tempdir().unwrap();
    let agy = adapter(home.path(), Arc::new(FakeProcesses::default()));
    let message = Message {
        delivery_id: "d1",
        message_id: "m1",
        text: "hello",
        native: true,
        codex_full_access_cwd: None,
    };
    assert!(agy
        .deliver(&Target::new(SessionKind::Antigravity, SID), &message)
        .is_none());
    // Its own chat whose input is gone: agy ended.
    write_log(&agy, LAUNCH, ONE_TURN);
    agy.bind(SID, LAUNCH).unwrap();
    assert!(matches!(
        agy.deliver(&Target::new(SessionKind::Antigravity, SID), &message),
        Some(InjectOutcome::Waiting(_))
    ));
    assert!(!agy.native_input(&Target::new(SessionKind::Antigravity, SID)));
}

/// A stand-in `agy` started through the real launcher: it records its
/// arguments and each input line in its folder and answers every line with
/// one turn of agy's stream-json, naming one conversation.
#[cfg(unix)]
mod launched {
    use super::*;
    use crate::relay::process::SystemProcesses;

    const FAKE_AGY: &str = r#"#!/bin/sh
sid=15c782ea-728f-47c9-be33-722f414b9f5b
printf '%s\n' "$@" > args
n=0
while IFS= read -r line; do
  n=$((n+1))
  printf '%s\n' "$line" >> input
  [ "$n" = 1 ] && printf '{"event":"init","conversation_id":"%s","init":{"cwd":"%s"}}\n' "$sid" "$PWD"
  printf '{"event":"step_update","step_update":{"conversation_id":"%s","step_index":0,"state":"DONE","step_type":"user_input"}}\n' "$sid"
  case "$line" in *hold*) i=0; while [ ! -e release ] && [ "$i" -lt 200 ]; do sleep 0.05; i=$((i+1)); done ;; esac
  printf '{"event":"result","result":{"conversation_id":"%s","status":"SUCCESS","response":"turn %s"}}\n' "$sid" "$n"
done
"#;

    struct Spawned {
        _home: tempfile::TempDir,
        workspace: PathBuf,
        agy: AgyAdapter,
        launched: Launched,
        started: Vec<Target>,
    }

    fn spawn(text: &str) -> Spawned {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(home.path()).unwrap();
        let executable = root.join("agy");
        std::fs::write(&executable, FAKE_AGY).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut agy = adapter(&root, Arc::new(SystemProcesses::default()));
        agy.executable = Some(executable);
        agy.antigravity = Some(AntigravityConfig::from_env(&|_| None, &root));
        let launch = Launch {
            model_options: crate::relay::spawn::wire::ModelOptions {
                model: Some("gemini".into()),
                reasoning_effort: Some("medium".into()),
            },
            harness: ID,
            name: "a1".into(),
            text: text.into(),
            directory: workspace.clone(),
            full_access: true,
            message_id: "first".into(),
            session_id: LAUNCH.into(),
            fork: None,
            account: None,
        };
        let started = Mutex::new(Vec::new());
        let launched = agy
            .launch(&launch, &|target, process| {
                assert!(process.is_some(), "its identity is read at once");
                started.lock().unwrap().push(target.clone());
            })
            .expect("the stand-in agy starts");
        Spawned {
            _home: home,
            workspace,
            agy,
            launched,
            started: started.into_inner().unwrap(),
        }
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < until, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn inputs(workspace: &Path) -> Vec<Value> {
        std::fs::read_to_string(workspace.join("input"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn message<'a>(id: &'a str, text: &'a str) -> Message<'a> {
        Message {
            delivery_id: id,
            message_id: id,
            text,
            native: false,
            codex_full_access_cwd: None,
        }
    }

    #[test]
    fn a_spawned_agy_is_its_conversation_and_takes_each_turn_on_its_input() {
        let spawned = spawn("the task");
        let target = Target::new(SessionKind::Antigravity, SID);
        // The conversation agy named, the one discovery finds: one agent.
        assert_eq!(spawned.launched.target, target);
        assert_eq!(spawned.launched.task, TaskHandoff::Confirmed);
        assert_eq!(
            spawned.started,
            [
                Target::new(SessionKind::Antigravity, LAUNCH),
                target.clone()
            ]
        );
        let process = spawned.launched.process.expect("its process");
        assert!(spawned.agy.alive(&target, Some(&process)));
        assert!(spawned.agy.owns(&target));
        assert!(spawned.agy.native_input(&target));
        let args = std::fs::read_to_string(spawned.workspace.join("args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                ["--model", "gemini", "--effort", "medium"]
                    .map(String::from)
                    .to_vec(),
                arguments(true)
            ]
            .concat(),
            "started in its workspace as asked"
        );
        assert_eq!(
            inputs(&spawned.workspace),
            [serde_json::json!({"event": "user", "message": {"content": "the task"}})]
        );

        // Idle between turns: the next message is its next input line, and
        // the hook route can never hand it over again.
        wait_for("the first turn's result", || {
            spawned.agy.idle(&format!("agy-{LAUNCH}"))
        });
        assert_eq!(
            spawned.agy.deliver(&target, &message("m2", "hold on")),
            Some(InjectOutcome::Delivered)
        );
        let config = spawned.agy.antigravity.clone().unwrap();
        assert!(matches!(
            crate::relay::antigravity::send(
                &config,
                spawned.agy.table.as_ref(),
                0,
                SID,
                "b",
                "m2",
                "hold on"
            ),
            InjectOutcome::InDoubt(_)
        ));
        // While that turn runs, its hooks are the route.
        assert_eq!(spawned.agy.deliver(&target, &message("m3", "later")), None);
        std::fs::write(spawned.workspace.join("release"), "").unwrap();
        wait_for("the second turn's result", || {
            spawned.agy.observe(&[Watched {
                name: "a1".into(),
                target: target.clone(),
                process: Some(process),
                alive: true,
            }])[0]
                .work
                == WorkState::Idle
        });
        assert_eq!(
            spawned.agy.deliver(&target, &message("m3", "later")),
            Some(InjectOutcome::Delivered)
        );
        wait_for("the third input line", || {
            inputs(&spawned.workspace).len() == 3
        });
        assert_eq!(
            inputs(&spawned.workspace)[1..],
            [
                serde_json::json!({"event": "user", "message": {"content": "hold on"}}),
                serde_json::json!({"event": "user", "message": {"content": "later"}}),
            ]
        );

        // Stopped: it ends, and a message waits for it.
        spawned.agy.stop(&target, Some(&process));
        wait_for("agy to end", || !spawned.agy.alive(&target, Some(&process)));
        wait_for("its input to go", || !spawned.agy.native_input(&target));
        assert!(matches!(
            spawned.agy.deliver(&target, &message("m4", "gone")),
            Some(InjectOutcome::Waiting(_))
        ));
    }

    /// The verified owner's message takes the guarded route
    /// (`deliver_checked`): written as the next turn while agy is idle,
    /// never written once its admission is withdrawn, and left waiting for
    /// agy's input while a turn runs.
    #[test]
    fn the_owners_message_is_the_next_turn_only_while_admitted() {
        let spawned = spawn("the task");
        let target = Target::new(SessionKind::Antigravity, SID);
        let process = spawned.launched.process.expect("its process");
        let owner = |id, text| Message {
            native: true,
            ..message(id, text)
        };
        wait_for("the first turn's result", || {
            spawned.agy.idle(&format!("agy-{LAUNCH}"))
        });
        // Admission withdrawn: refused, nothing written, nothing claimed.
        assert!(matches!(
            spawned
                .agy
                .deliver_checked(&target, &owner("m2", "hold on"), &|| false),
            Some(InjectOutcome::Refused(_))
        ));
        assert_eq!(inputs(&spawned.workspace).len(), 1);
        // Admitted: the same message is its next turn.
        assert_eq!(
            spawned
                .agy
                .deliver_checked(&target, &owner("m2", "hold on"), &|| true),
            Some(InjectOutcome::Delivered)
        );
        // While that turn runs, it waits for agy's input (`None` under a
        // native-only route) instead of being written mid-turn.
        assert_eq!(
            spawned
                .agy
                .deliver_checked(&target, &owner("m3", "later"), &|| true),
            None
        );
        std::fs::write(spawned.workspace.join("release"), "").unwrap();
        wait_for("the second input line", || {
            inputs(&spawned.workspace).len() == 2
        });
        assert_eq!(
            inputs(&spawned.workspace)[1],
            serde_json::json!({"event": "user", "message": {"content": "hold on"}})
        );
        // A line a write could not finish is in its input: nothing more is
        // written there, so no message joins it.
        let name = format!("agy-{LAUNCH}");
        wait_for("the second turn's result", || spawned.agy.idle(&name));
        mark_unfinished(&channel::log_path(&spawned.agy.logs, &name));
        assert_eq!(
            spawned
                .agy
                .deliver_checked(&target, &owner("m3", "later"), &|| true),
            None
        );
        assert_eq!(inputs(&spawned.workspace).len(), 2);
        spawned.agy.stop(&target, Some(&process));
        wait_for("agy to end", || !spawned.agy.alive(&target, Some(&process)));
    }

    /// A spawn the restart caught before agy named its conversation, and
    /// that never names one by the launch deadline, is stopped, not kept.
    #[test]
    fn a_restart_stops_an_agy_that_never_names_its_conversation() {
        let home = tempfile::tempdir().unwrap();
        let table = Arc::new(SystemProcesses::default());
        let mut agy = adapter(home.path(), table.clone());
        agy.ready_timeout = Duration::from_millis(300);
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let process = SpawnedProcess::of(table.process(pid).expect("its process"));
        // Begun just now: it is given the rest of its launch deadline.
        let begun = Intent {
            created_ms: crate::relay::state::now_ms(),
            ..intent(Some(LAUNCH), Some(process))
        };
        let asked = Instant::now();
        assert_eq!(agy.find(&begun), None);
        assert!(asked.elapsed() >= Duration::from_millis(200));
        wait_for("it to be stopped", || child.try_wait().unwrap().is_some());
    }

    #[test]
    fn an_agy_that_never_names_a_conversation_is_stopped_and_the_launch_fails() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(home.path()).unwrap();
        let executable = root.join("agy");
        std::fs::write(&executable, "#!/bin/sh\necho starting\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let table = Arc::new(SystemProcesses::default());
        let mut agy = adapter(&root, table.clone());
        agy.executable = Some(executable);
        let launch = Launch {
            model_options: Default::default(),
            harness: ID,
            name: "a1".into(),
            text: "the task".into(),
            directory: root.clone(),
            full_access: false,
            message_id: "first".into(),
            session_id: LAUNCH.into(),
            fork: None,
            account: None,
        };
        let process = Mutex::new(None);
        let error = agy
            .launch(&launch, &|_, launched| *process.lock().unwrap() = launched)
            .unwrap_err();
        let LaunchError::Failed(reason) = error else {
            panic!("{error:?}");
        };
        assert!(reason.contains("named no conversation"), "{reason}");
        let process = process.into_inner().unwrap().expect("it started");
        wait_for("the stalled agy to be stopped", || {
            !process.is(table.process(process.pid)) || table.zombie(process.pid)
        });
    }
}
