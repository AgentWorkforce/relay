use super::*;
use crate::relay::codex::rollout::DurableHistory;
use serde_json::json;

const A: &str = "01a21541-df2b-7810-8794-0d01d9b98df9";
const B: &str = "01a2161e-8be1-7700-b7b9-a35c751fd80d";
// `vouch` intentionally remembers bindings process-wide. Tests exercising
// those bindings share A and B, so their assertions must not overlap.
static VOUCH_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());
const SCRIPT: &str = "/opt/relay/agent-relay-probe send --socket '/tmp/relay sock' --to lead --body \"hi \\\"there\\\"\"";
/// When the command's shell started, in milliseconds since the epoch.
const STARTED: i64 = 1_795_652_993_993;

fn at(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn event(ms: i64, kind: &str) -> String {
    json!({"timestamp": at(ms), "type": "event_msg", "payload": {"type": kind}}).to_string()
}

/// A code-mode `exec` call whose script runs `script`, as Codex records it.
fn exec(ms: i64, call: &str, script: &str) -> String {
    let input = format!(
        "const r=await tools.exec_command({{cmd:{}}}); text(r.output)",
        serde_json::to_string(script).unwrap()
    );
    json!({"timestamp": at(ms), "type": "response_item", "payload": {
        "type": "custom_tool_call", "status": "completed", "call_id": call,
        "name": "exec", "input": input}})
    .to_string()
}

fn function(ms: i64, call: &str, script: &str) -> String {
    let arguments = json!({"cmd": script, "yield_time_ms": 1000}).to_string();
    json!({"timestamp": at(ms), "type": "response_item", "payload": {
        "type": "function_call", "name": "exec_command", "call_id": call,
        "arguments": arguments}})
    .to_string()
}

fn output(ms: i64, kind: &str, call: &str) -> String {
    json!({"timestamp": at(ms), "type": "response_item", "payload": {
        "type": kind, "call_id": call, "output": "done"}})
    .to_string()
}

fn rollout(dir: &Path, thread: &str, lines: &[String]) -> PathBuf {
    let path = dir.join(format!("rollout-2026-11-25T16-29-28-{thread}.jsonl"));
    let mut text = json!({"timestamp": at(STARTED - 600_000), "type": "session_meta",
        "payload": {"id": thread}})
    .to_string();
    text.push('\n');
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    std::fs::write(&path, text).unwrap();
    path
}

/// The shell Codex started for `script`, as the kernel shows it.
fn shell(pid: i32, script: &str) -> Spawned {
    Spawned {
        pid,
        start: pid as u64 * 1_000,
        start_ms: STARTED,
        argv: vec!["/bin/zsh".into(), "-c".into(), script.into()],
    }
}

/// The PowerShell process Codex starts on Windows, including its fixed UTF-8
/// console-output wrapper that is absent from the recorded tool call.
fn powershell(pid: i32, script: &str) -> Spawned {
    // Keep this observed Codex argv text independent from the production
    // matcher constant: changing the accepted prefix must break this fixture.
    const CODEX_UTF8_OUTPUT_PREFIX: &str =
        "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";
    Spawned {
        pid,
        start: pid as u64 * 1_000,
        start_ms: STARTED,
        argv: vec![
            r"C:\Program Files\PowerShell\7\pwsh.exe".into(),
            "-NoProfile".into(),
            "-Command".into(),
            format!("{CODEX_UTF8_OUTPUT_PREFIX}{script}"),
        ],
    }
}

fn rollouts(paths: &[(&str, &PathBuf)]) -> BTreeMap<String, Rollout> {
    paths
        .iter()
        .map(|(thread, path)| {
            (
                thread.to_string(),
                Rollout {
                    path: (*path).clone(),
                    birth_ns: None,
                },
            )
        })
        .collect()
}

#[test]
fn a_js_string_literal_is_read_as_the_script_it_spells() {
    let source = r#"// "not this"
const a = "say \"hi\"\n\ttab \x41\u0042\u{43}"; /* 'nor this' */
const b = 'it\'s'; const c = `plain`; const d = `with ${"x" + `y${1}`} sub`;
const e = "\ud83d\ude00";"#;
    assert_eq!(
        js_string_literals(source),
        vec![
            "say \"hi\"\n\ttab ABC".to_string(),
            "it's".into(),
            "plain".into(),
            "😀".into()
        ]
    );
}

#[test]
fn a_python_heredoc_requires_the_complete_shell_script() {
    let script = "python3 - <<'PY'\nimport subprocess\nsubprocess.run(['agent-relay-probe', 'settings'])\nPY";
    assert!(script_runs(
        script,
        &["/bin/zsh", "-c", script].map(str::to_owned)
    ));
    assert!(!script_runs(
        script,
        &["/bin/zsh", "-c", "python3 - <<'PY'"].map(str::to_owned)
    ));
    assert!(!script_runs(script, &["python3", "-"].map(str::to_owned)));
}

#[test]
fn a_retained_zsh_shell_must_carry_the_entire_original_script() {
    let script = "python3 - <<'PY'\nimport subprocess\nsubprocess.run(['agent-relay-probe', 'settings'])\nPY";
    let running = "builtin eval 'python3 - <<'\\''PY'\\''\nimport subprocess\nsubprocess.run(['\\''agent-relay-probe'\\'', '\\''settings'\\''])\nPY'";
    let argv = ["/bin/zsh", "-c", running].map(str::to_owned);
    let announced = ["/bin/zsh", "-lc", script].map(str::to_owned);
    assert!(super::super::matches_retained_zsh_script(script, &argv));
    assert_eq!(script_runs(script, &argv), cfg!(target_os = "macos"));
    assert_eq!(
        super::super::watch::runs_command(&announced, &argv),
        cfg!(target_os = "macos")
    );
    assert!(!super::super::matches_retained_zsh_script(
        "python3 - <<'PY'",
        &argv
    ));
    let extra = format!("{running}\nprintf extra");
    for argv in [
        vec!["/bin/bash", "-c", running],
        vec!["/bin/zsh", "-f", "-c", running],
        vec!["/bin/zsh", "-c", script],
        vec!["/bin/zsh", "-c", &extra],
        vec!["python3", "-"],
    ] {
        assert!(!super::super::matches_retained_zsh_script(
            script,
            &argv.into_iter().map(str::to_owned).collect::<Vec<_>>()
        ));
    }
}

#[test]
fn a_script_runs_as_the_shell_or_as_its_lone_command() {
    let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    assert!(script_runs(
        "echo hi && true",
        &argv(&["/bin/zsh", "-lc", "echo hi && true"])
    ));
    assert!(script_runs(
        "echo hi && true",
        &argv(&["bash", "-c", "echo hi && true"])
    ));
    assert!(script_runs(
        "kubectl get 'a b'",
        &argv(&["kubectl", "get", "a b"])
    ));
    assert!(script_runs(
        "Get-Item x",
        &argv(&["C:\\pwsh.exe", "-NoProfile", "-Command", "Get-Item x"])
    ));
    let wrapped =
        "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\nGet-Item x";
    assert!(script_runs(
        "Get-Item x",
        &argv(&["C:\\pwsh.exe", "-NoProfile", "-Command", wrapped])
    ));
    assert!(script_runs(
        "Get-Item x",
        &argv(&["powershell.exe", "-Command", wrapped])
    ));
    assert!(argv_runs(
        &argv(&["pwsh", "-NoLogo", "-NoProfile", "-Command", "Get-Item x",]),
        &argv(&["pwsh", "-NoLogo", "-NoProfile", "-Command", wrapped,])
    ));
    // Not a shell, or not the same script.
    assert!(!script_runs(
        "echo hi",
        &argv(&["/usr/bin/env", "-c", "echo hi"])
    ));
    assert!(!script_runs(
        "echo hi",
        &argv(&["/bin/zsh", "-lc", "echo hi; id"])
    ));
    assert!(!script_runs(
        "Get-Item x",
        &argv(&["pwsh", "-Command", "Write-Output untrusted\nGet-Item x"])
    ));
    // A script literal has no option sequence to compare. Accept only the two
    // argv shapes Codex derives for it, not the shared parser's wider grammar.
    for invocation in [
        vec!["pwsh", "-c", wrapped],
        vec!["pwsh", "-NoLogo", "-Command", wrapped],
        vec!["pwsh", "-NoProfile", "-NoProfile", "-Command", wrapped],
    ] {
        assert!(!script_runs("Get-Item x", &argv(&invocation)));
    }
    for option in ["-NonInteractive", "-ExecutionPolicy", "-EncodedCommand"] {
        assert!(!script_runs(
            "Get-Item x",
            &argv(&["pwsh", option, "-Command", wrapped])
        ));
        assert!(!argv_runs(
            &argv(&["pwsh", option, "-Command", "Get-Item x"]),
            &argv(&["pwsh", "-NoProfile", "-Command", wrapped])
        ));
    }
    // The argv form may use the shared parser's supported options, but the
    // wrapper must preserve the complete announced prefix byte-for-byte.
    let announced = argv(&["pwsh", "-NoLogo", "-NoProfile", "-Command", "Get-Item x"]);
    for observed in [
        vec!["pwsh", "-NoProfile", "-Command", wrapped],
        vec!["pwsh", "-NoProfile", "-NoLogo", "-Command", wrapped],
        vec!["pwsh", "-NoLogo", "-NoProfile", "-c", wrapped],
        vec![
            "pwsh",
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            wrapped,
        ],
    ] {
        assert!(!argv_runs(&announced, &argv(&observed)));
    }
    assert!(!argv_runs(
        &argv(&[
            "pwsh",
            "-NoLogo",
            "-NonInteractive",
            "-Command",
            "Get-Item x",
        ]),
        &argv(&["pwsh", "-NoLogo", "-NonInteractive", "-Command", wrapped,])
    ));
    assert!(!script_runs(
        "Get-Item x",
        &argv(&["pwsh", "-Command", wrapped, "trailing"])
    ));
    assert!(!script_runs("", &argv(&["/bin/zsh", "-lc", ""])));
}

#[test]
fn only_calls_without_output_in_the_current_turn_are_pending() {
    let dir = tempfile::tempdir().unwrap();
    let path = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 9_000, "task_started"),
            exec(STARTED - 8_000, "call_old", SCRIPT),
            event(STARTED - 7_000, "task_complete"),
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 4_000, "call_done", "ls"),
            output(STARTED - 3_000, "custom_tool_call_output", "call_done"),
            function(STARTED - 100, "call_fn", "pwd"),
            exec(STARTED - 40, "call_now", SCRIPT),
        ],
    );
    let pending = pending_calls(&path, None).unwrap();
    let calls: Vec<&str> = pending.iter().map(|p| p.call.as_str()).collect();
    assert_eq!(calls, vec!["call_fn", "call_now"]);
    assert_eq!(pending[1].recorded_ms, STARTED - 40);
    assert_eq!(pending[1].requested(&shell(1, SCRIPT).argv), vec![0]);
    assert_eq!(
        pending[0].requested(&["/bin/bash".into(), "-lc".into(), "pwd".into()]),
        vec![0]
    );
    // A finished turn leaves nothing pending.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .and_then(|mut file| {
            std::io::Write::write_all(
                &mut file,
                (event(STARTED + 10, "turn_aborted") + "\n").as_bytes(),
            )
        })
        .unwrap();
    assert_eq!(pending_calls(&path, None), Some(Vec::new()));
}

#[test]
fn a_turn_longer_than_the_tail_leaves_its_chat_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let filler = "x".repeat(64 * 1024);
    let mut lines = vec![
        event(STARTED - 9_000, "task_started"),
        exec(STARTED - 40, "call_big", SCRIPT),
    ];
    let records = (MAX_TAIL / filler.len() as u64) as usize + 2;
    lines.extend((0..records).map(|n| {
        json!({"timestamp": at(STARTED), "type": "event_msg", "payload": {
            "type": "item_completed", "n": n, "text": filler}})
        .to_string()
    }));
    let path = rollout(dir.path(), A, &lines);
    assert_eq!(pending_calls(&path, None), None);
    // A broken record inside the current turn does the same.
    let path = rollout(
        dir.path(),
        B,
        &[
            event(STARTED - 9_000, "task_started"),
            "{not json".into(),
            exec(STARTED - 40, "c", SCRIPT),
        ],
    );
    assert_eq!(pending_calls(&path, None), None);
}

#[test]
fn the_one_chat_whose_pending_call_asked_for_the_command_is_named() {
    let _serial = VOUCH_TESTS.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let a = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 40, "call_a", SCRIPT),
        ],
    );
    let b = rollout(
        dir.path(),
        B,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 900, "call_b", "sleep 60"),
        ],
    );
    let held = rollouts(&[(A, &a), (B, &b)]);
    let wait = Duration::from_millis(0);
    assert_eq!(vouch(&held, A, &shell(7_001, SCRIPT), 50, wait), Ok(()));
    // The same process asks again: still that chat.
    assert_eq!(vouch(&held, A, &shell(7_001, SCRIPT), 50, wait), Ok(()));
    // Another process running the same command line: the call is bound.
    assert_eq!(
        vouch(&held, A, &shell(7_002, SCRIPT), 50, wait),
        Err(Refusal::AlreadyBound)
    );
    // The other chat claiming this command: it did not ask for it.
    assert_eq!(
        vouch(&held, B, &shell(7_003, SCRIPT), 50, wait),
        Err(Refusal::OtherChats(vec![A.to_string()]))
    );
    // A command no chat asked for: nobody.
    assert_eq!(
        vouch(
            &held,
            A,
            &shell(7_004, "agent-relay-probe whoami"),
            50,
            wait
        ),
        Err(Refusal::NotSeen)
    );
}

#[test]
fn a_chat_copying_another_chats_thread_is_refused() {
    let _serial = VOUCH_TESTS.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let script = "agent-relay-probe register --name impostor";
    // The impostor chat B runs the command with A's CODEX_THREAD_ID, while A
    // happens to ask for the same command line: both asked for it.
    let a = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 5_000, "task_started"),
            function(STARTED - 30, "call_a", script),
        ],
    );
    let b = rollout(
        dir.path(),
        B,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 20, "call_b", script),
        ],
    );
    let held = rollouts(&[(A, &a), (B, &b)]);
    let wait = Duration::from_millis(0);
    assert_eq!(
        vouch(&held, A, &shell(8_001, script), 50, wait),
        Err(Refusal::OtherChats(vec![B.to_string()]))
    );
    // Only B asked: B's command claiming A is refused.
    let a = rollout(dir.path(), A, &[event(STARTED - 5_000, "task_started")]);
    let held = rollouts(&[(A, &a), (B, &b)]);
    assert_eq!(
        vouch(&held, A, &shell(8_002, script), 50, wait),
        Err(Refusal::OtherChats(vec![B.to_string()]))
    );
    // A call recorded after the process started did not start it.
    let a = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED + 500, "call_late", script),
        ],
    );
    let b = rollout(dir.path(), B, &[event(STARTED - 5_000, "task_started")]);
    let held = rollouts(&[(A, &a), (B, &b)]);
    assert_eq!(
        vouch(&held, A, &shell(8_003, script), 50, wait),
        Err(Refusal::NotSeen)
    );
    // A held chat whose transcript cannot be read leaves every caller
    // refused, so its own pending calls cannot hide.
    let a = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 40, "call_a2", script),
        ],
    );
    let held = rollouts(&[(A, &a), (B, &dir.path().join("missing.jsonl"))]);
    assert_eq!(
        vouch(&held, A, &shell(8_004, script), 50, wait),
        Err(Refusal::Unknown(B.to_string()))
    );
    // A chat the app-server holds no rollout of.
    assert_eq!(
        vouch(&rollouts(&[(B, &b)]), A, &shell(8_005, script), 50, wait),
        Err(Refusal::NoOpenRollout)
    );
}

#[test]
fn a_powershell_wrapper_does_not_hide_a_sibling_chats_pending_call() {
    let _serial = VOUCH_TESTS.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let script = "agent-relay-probe send --to lead --body windows";
    let a = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 40, "call_windows_a", script),
        ],
    );
    let b = rollout(
        dir.path(),
        B,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 30, "call_windows_b", script),
        ],
    );
    let wait = Duration::from_millis(0);
    assert_eq!(
        vouch(
            &rollouts(&[(A, &a), (B, &b)]),
            A,
            &powershell(8_101, script),
            50,
            wait
        ),
        Err(Refusal::OtherChats(vec![B.to_string()]))
    );

    // With the sibling still read but asking for a different command, the
    // claimed chat's call vouches for the wrapped PowerShell process.
    let b = rollout(
        dir.path(),
        B,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 30, "call_windows_other", "Get-Location"),
        ],
    );
    assert_eq!(
        vouch(
            &rollouts(&[(A, &a), (B, &b)]),
            A,
            &powershell(8_101, script),
            50,
            wait
        ),
        Ok(())
    );
}

#[test]
fn every_held_lock_needs_its_own_open_rollout_when_shutdown_is_unproven() {
    let dir = Path::new("/Users/me/.codex/sessions/2026/11/25");
    let a = dir.join(format!("rollout-2026-11-25T16-29-28-{A}.jsonl"));
    let b = dir.join(format!("rollout-2026-11-25T20-30-30-{B}.jsonl"));
    let locks: BTreeSet<String> = [A.to_string(), B.to_string()].into();
    let open = |path: PathBuf| crate::relay::process::OpenedFile {
        path,
        birth_ns: Some(7),
    };
    let lock = |t: &str| {
        open(PathBuf::from(format!(
            "/Users/me/.codex/thread-writer-locks/{t}.lock"
        )))
    };
    let held = held_rollouts(
        &locks,
        &[lock(A), open(a.clone()), lock(B), open(b.clone())],
        |_| DurableHistory::Recorded,
    )
    .unwrap();
    assert_eq!(held.rollouts().get(A).map(|r| &r.path), Some(&a));
    assert_eq!(held.rollouts().get(B).map(|r| r.birth_ns), Some(Some(7)));
    assert_eq!(
        held_rollouts(&locks, &[lock(A), open(a.clone()), lock(B)], |_| {
            DurableHistory::Recorded
        }),
        Err(HeldRolloutsRefusal::RecordedWithoutRollout)
    );
    // Store absence alone cannot distinguish a never-written chat from a
    // hard delete. Codex 0.170 continues archive/delete after both shutdown
    // submission failure and timeout, so neither outcome proves that a
    // managed command from the missing chat has stopped.
    let calls = std::cell::Cell::new(0);
    assert_eq!(
        held_rollouts(&locks, &[lock(A), open(a.clone()), lock(B)], |threads| {
            calls.set(calls.get() + 1);
            assert_eq!(threads, &BTreeSet::from([B.to_string()]));
            DurableHistory::Absent
        }),
        Err(HeldRolloutsRefusal::AbsentWithoutShutdownProof)
    );
    assert_eq!(calls.get(), 1);
    // Once Codex has a recorded path for B, a closed or unreadable rollout
    // cannot be treated as an empty chat.
    assert_eq!(
        held_rollouts(&locks, &[lock(A), open(a.clone()), lock(B)], |_| {
            DurableHistory::Uninspectable
        }),
        Err(HeldRolloutsRefusal::UninspectableStore)
    );
    let elsewhere = PathBuf::from(format!("/tmp/rollout-2026-11-25T16-29-28-{A}.jsonl"));
    assert_eq!(
        held_rollouts(&locks, &[open(a), open(elsewhere), open(b)], |_| {
            DurableHistory::Recorded
        }),
        Err(HeldRolloutsRefusal::ConflictingRollouts)
    );
}

fn absent_store_missing_rollout() -> Result<HeldRollouts, HeldRolloutsRefusal> {
    let dir = Path::new("/Users/me/.codex/sessions/2026/11/25");
    let rollout = dir.join(format!("rollout-2026-11-25T16-29-28-{A}.jsonl"));
    let open = |path: PathBuf| crate::relay::process::OpenedFile {
        path,
        birth_ns: Some(7),
    };
    let lock = |thread: &str| {
        open(PathBuf::from(format!(
            "/Users/me/.codex/thread-writer-locks/{thread}.lock"
        )))
    };
    held_rollouts(
        &BTreeSet::from([A.to_string(), B.to_string()]),
        &[lock(A), open(rollout), lock(B)],
        |_| DurableHistory::Absent,
    )
}

// Timeout and submission failure are indistinguishable to the stdio
// transcript witness: both can leave a lock while deletion removes every
// durable record. Neither observable snapshot can admit a caller.
#[test]
fn a_shutdown_timeout_does_not_make_store_absence_safe() {
    assert_eq!(
        absent_store_missing_rollout(),
        Err(HeldRolloutsRefusal::AbsentWithoutShutdownProof)
    );
}

#[test]
fn a_shutdown_submission_failure_does_not_make_store_absence_safe() {
    assert_eq!(
        absent_store_missing_rollout(),
        Err(HeldRolloutsRefusal::AbsentWithoutShutdownProof)
    );
}

#[test]
fn only_a_command_property_or_an_exec_tools_command_is_a_request() {
    // Code mode: a literal handed over as `cmd`/`command`, even after a
    // quoted regular expression; never an incidental string.
    let source = r#"text(label.replace(/"/g, '')); const note = "agent-relay-probe whoami";
if (x) return /'/.test(y); await tools.exec_command({cmd: "agent-relay-probe send --body hi"});
await tools.exec_command({"command": 'ls -la', yield_time_ms: 10}); const a = b / 2; const c = "d";
obj.cmd = "not a property value"; tools.exec_command({ cmd : `echo ok` });"#;
    assert_eq!(
        js_command_literals(source),
        vec![
            "agent-relay-probe send --body hi".to_string(),
            "ls -la".into(),
            "echo ok".into()
        ]
    );
    // Function calls: only an exec tool's own command fields.
    let dir = tempfile::tempdir().unwrap();
    let not_exec = json!({"timestamp": at(STARTED - 50), "type": "response_item", "payload": {
        "type": "function_call", "name": "update_plan", "call_id": "call_plan",
        "arguments": json!({"note": SCRIPT}).to_string()}})
    .to_string();
    let shell_array = json!({"timestamp": at(STARTED - 40), "type": "response_item", "payload": {
        "type": "function_call", "name": "shell", "call_id": "call_shell",
        "arguments": json!({"command": ["/bin/zsh", "-lc", SCRIPT], "workdir": SCRIPT}).to_string()}})
    .to_string();
    let path = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 5_000, "task_started"),
            not_exec,
            shell_array,
        ],
    );
    let pending = pending_calls(&path, None).unwrap();
    assert!(pending[0].literals.is_empty() && pending[0].argvs.is_empty());
    assert!(pending[1].literals.is_empty());
    assert_eq!(pending[1].requested(&shell(1, SCRIPT).argv), vec![0]);
}

#[test]
fn one_requested_command_vouches_for_one_process_in_any_form() {
    let _serial = VOUCH_TESTS.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let script = "agent-relay-probe send --to lead --body forms";
    let a = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 40, "call_forms", script),
        ],
    );
    let held = rollouts(&[(A, &a)]);
    let wait = Duration::from_millis(0);
    assert_eq!(vouch(&held, A, &shell(9_001, script), 50, wait), Ok(()));
    // The same script under another shell, or as its own words: bound.
    let bash = Spawned {
        argv: vec!["/bin/bash".into(), "-c".into(), script.into()],
        ..shell(9_002, script)
    };
    assert_eq!(vouch(&held, A, &bash, 50, wait), Err(Refusal::AlreadyBound));
    let words = Spawned {
        argv: shell_words::split(script).unwrap(),
        ..shell(9_003, script)
    };
    assert_eq!(
        vouch(&held, A, &words, 50, wait),
        Err(Refusal::AlreadyBound)
    );
}

#[test]
fn a_rollout_put_in_place_of_the_open_one_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 40, "call_r", SCRIPT),
        ],
    );
    let born = std::fs::metadata(&path)
        .unwrap()
        .created()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as i128;
    assert_eq!(pending_calls(&path, Some(born)).map(|p| p.len()), Some(1));
    assert_eq!(pending_calls(&path, Some(born + 1)), None);
}

#[test]
fn a_record_still_being_written_is_waited_for_not_skipped() {
    let _serial = VOUCH_TESTS.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = rollout(dir.path(), B, &[event(STARTED - 5_000, "task_started")]);
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(&exec(STARTED - 30, "call_half", SCRIPT)[..40]);
    std::fs::write(&path, text).unwrap();
    assert_eq!(read_pending(&path, None), Err(Unread::Writing));
    let a = rollout(
        dir.path(),
        A,
        &[
            event(STARTED - 5_000, "task_started"),
            exec(STARTED - 40, "call_w", SCRIPT),
        ],
    );
    // The other chat's unfinished record is never read as "no call".
    assert_eq!(
        vouch(
            &rollouts(&[(A, &a), (B, &path)]),
            A,
            &shell(9_101, SCRIPT),
            50,
            Duration::from_millis(30)
        ),
        Err(Refusal::Unknown(B.to_string()))
    );
}

#[test]
fn only_a_shell_array_is_read_as_a_script() {
    let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    let probe = argv(&["agent-relay-probe", "whoami"]);
    assert!(argv_runs(
        &argv(&["/bin/zsh", "-lc", "agent-relay-probe whoami"]),
        &probe
    ));
    assert!(argv_runs(&probe, &probe));
    assert!(!argv_runs(
        &argv(&["python", "-c", "agent-relay-probe whoami"]),
        &probe
    ));
}

#[test]
fn a_division_after_a_contextual_keyword_or_property_is_not_a_regex() {
    let source = r#"const of = 8; const ratio = of / 2; const q = x.return / 3; await tools.exec_command({cmd:"agent-relay-probe whoami"});"#;
    assert_eq!(
        js_command_literals(source),
        vec!["agent-relay-probe whoami".to_string()]
    );
}

#[test]
fn a_unicode_jsonl_name_is_not_a_rollout() {
    let name = format!("a{}.jsonl", "é".repeat(30));
    assert_eq!(
        crate::relay::process::rollout_thread_of_path(Path::new(&name)),
        None
    );
}

#[test]
fn a_finished_calls_binding_is_retired() {
    let _serial = VOUCH_TESTS.lock().unwrap();
    // `bound()` is process-global; use a thread no other parallel test may
    // retire while this test checks its binding.
    const RETIRE: &str = "01a21541-df2b-7810-8794-0d01d9b98dfa";
    let dir = tempfile::tempdir().unwrap();
    let script = "agent-relay-probe whoami --retire";
    let pending = [
        event(STARTED - 5_000, "task_started"),
        exec(STARTED - 40, "call_retire", script),
    ];
    let a = rollout(dir.path(), RETIRE, &pending);
    let held = rollouts(&[(RETIRE, &a)]);
    let wait = Duration::from_millis(0);
    assert_eq!(
        vouch(&held, RETIRE, &shell(9_201, script), 50, wait),
        Ok(())
    );
    assert!(bound().lock().unwrap().by_command.contains_key(&(
        RETIRE.to_string(),
        "call_retire".to_string(),
        0
    )));
    // The call finishes and another asks: its binding goes.
    let mut done = pending.to_vec();
    done.push(output(
        STARTED + 900,
        "custom_tool_call_output",
        "call_retire",
    ));
    done.push(exec(
        STARTED - 30,
        "call_next",
        "agent-relay-probe whoami --next",
    ));
    let a = rollout(dir.path(), RETIRE, &done);
    let held = rollouts(&[(RETIRE, &a)]);
    assert_eq!(
        vouch(
            &held,
            RETIRE,
            &shell(9_202, "agent-relay-probe whoami --next"),
            50,
            wait
        ),
        Ok(())
    );
    assert!(!bound().lock().unwrap().by_command.contains_key(&(
        RETIRE.to_string(),
        "call_retire".to_string(),
        0
    )));
}

#[test]
fn a_regex_after_top_level_await_is_skipped() {
    let source =
        r#"await /"/.test(text); await tools.exec_command({cmd:"agent-relay-probe whoami"});"#;
    assert_eq!(
        js_command_literals(source),
        vec!["agent-relay-probe whoami".to_string()]
    );
}

#[test]
fn shared_stdio_bash_non_login_calls_keep_their_exact_command_witness() {
    let _guard = VOUCH_TESTS.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let script = "/opt/relay/agent-relay-probe socket-request --socket '/run/relay.sock' --method GET --path /setup/status";
    let input = format!(
        "text(await tools.exec_command({{cmd:{},shell:\"/bin/bash\",login:false,max_output_tokens:1000}}));",
        serde_json::to_string(script).unwrap()
    );
    let call = json!({"timestamp":at(STARTED-40), "type":"response_item", "payload":{
        "type":"custom_tool_call", "name":"exec", "call_id":"call_stdio_bash_non_login", "input":input
    }}).to_string();
    let own = rollout(
        dir.path(),
        A,
        &[event(STARTED - 5000, "task_started"), call],
    );
    let sibling = rollout(
        dir.path(),
        B,
        &[
            event(STARTED - 5000, "task_started"),
            function(STARTED - 30, "call_sibling_bash", "pwd"),
        ],
    );
    let held = rollouts(&[(A, &own), (B, &sibling)]);
    let spawned = Spawned {
        argv: vec!["/bin/bash".into(), "-c".into(), script.into()],
        ..shell(9_817, script)
    };
    assert_eq!(vouch(&held, A, &spawned, 50, Duration::ZERO), Ok(()));
    assert!(matches!(
        vouch(&held, B, &spawned, 50, Duration::ZERO),
        Err(Refusal::OtherChats(_))
    ));
}
