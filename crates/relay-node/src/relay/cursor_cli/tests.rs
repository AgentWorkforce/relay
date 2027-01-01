// These tests use file births, modes and symlinks; the route is not
// available on Windows (`windows_tests`).
#![cfg(unix)]

use super::inbox::*;
use super::settings::*;
use super::*;
use crate::relay::agents::SettingsExtension;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::{FakeProcess, FakeProcesses, OpenedFile};
use serde_json::json;
use std::time::SystemTime;

const SESSION: &str = "6e0af963-e21c-4fb8-a8e8-7f34765b6d64";
const OTHER: &str = "97d763c9-121c-4438-a6c8-596ba4288c37";

fn uid() -> u32 {
    crate::relay::peer::current_uid()
}

fn config(home: &Path) -> CursorConfig {
    CursorConfig::from_env(&|_| None, home)
}

#[test]
fn explicit_setup_installs_hooks_before_the_first_cursor_chat() {
    let root = tempfile::tempdir().unwrap();
    let settings =
        CursorSettings::new(&config(root.path()), "agent-relay-probe cursor-hook".into());
    assert!(settings.get().is_empty());
    settings.set_enabled(true).unwrap();
    assert_eq!(settings.get()["cursor_direct_delivery"], true);
    settings.set_enabled(false).unwrap();
    settings.refresh().unwrap();
    assert!(
        settings.get().is_empty(),
        "refresh never re-enables an explicit Off"
    );
}

/// `<chats>/<workspace>/<id>/store.db`, created, as a holder keeps it open.
fn store(config: &CursorConfig, id: &str) -> PathBuf {
    let dir = config
        .chats()
        .join("87460ce610ea3b92e1e9d04e6e66eac4")
        .join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("store.db");
    std::fs::write(&path, b"").unwrap();
    path
}

fn cursor_process(parent: i32, open_files: Vec<PathBuf>) -> FakeProcess {
    FakeProcess {
        parent,
        uid: uid(),
        start: 100,
        executable: Some(PathBuf::from(
            "/home/u/.local/share/cursor-agent/versions/2026.10.22-27dcf5f/node",
        )),
        arguments: vec![
            "/home/u/.local/bin/cursor-agent".into(),
            "--use-system-ca".into(),
            "/home/u/.local/share/cursor-agent/versions/2026.10.22-27dcf5f/index.js".into(),
        ],
        open_files,
        cwd: Some(PathBuf::from("/work/api")),
        ..FakeProcess::default()
    }
}

#[test]
fn unified_cursor_alias_needs_a_cursor_store_and_excludes_other_modes() {
    let temp = tempfile::tempdir().unwrap();
    let config = config(temp.path());
    let store = store(&config, SESSION);
    let table = FakeProcesses::default();
    let mut process = cursor_process(1, vec![store]);
    process.executable = Some("/home/u/.grok/downloads/agent-host-2.0.25-linux-x86_64".into());
    process.arguments = vec!["/home/u/.local/bin/agent".into()];
    table.insert(400, process.clone());
    assert_eq!(held_sessions(&config, &table, uid())[0].session_id, SESSION);

    for args in [
        vec!["grok"],
        vec!["agent-host", "agent", "leader"],
        vec!["agent", "leader"],
        vec!["agent", "--leader"],
        vec!["cursor-agent", "--no-leader"],
        vec!["agent", "--leader-socket", "/tmp/grok.sock"],
        vec!["agent", "--leader-socket=/tmp/grok.sock"],
        vec!["cursor-agent", "worker-server"],
    ] {
        process.arguments = args.into_iter().map(String::from).collect();
        table.insert(400, process.clone());
        assert!(held_sessions(&config, &table, uid()).is_empty());
    }

    process.arguments = vec!["cursor-agent".into()];
    process.open_files.clear();
    table.insert(400, process);
    assert!(held_sessions(&config, &table, uid()).is_empty());
}

#[test]
fn a_unified_cursor_alias_requires_a_trusted_executable() {
    use crate::relay::process::{CommandLine, ProcessInfo, StartClock};
    use std::os::unix::fs::PermissionsExt;
    struct FilesystemTrust(FakeProcesses);
    impl ProcessTable for FilesystemTrust {
        fn process(&self, pid: i32) -> Option<ProcessInfo> {
            self.0.process(pid)
        }
        fn all_pids(&self) -> Vec<i32> {
            self.0.all_pids()
        }
        fn executable(&self, pid: i32) -> Option<PathBuf> {
            self.0.executable(pid)
        }
        fn is_trusted_codex(&self, _: &Path) -> bool {
            false
        }
        fn command_line(&self, pid: i32) -> CommandLine {
            self.0.command_line(pid)
        }
        fn open_files(&self, pid: i32) -> Vec<PathBuf> {
            self.0.open_files(pid)
        }
        fn cwd(&self, pid: i32) -> Option<PathBuf> {
            self.0.cwd(pid)
        }
        fn start_clock(&self) -> StartClock {
            self.0.start_clock()
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let config = config(temp.path());
    let executable = temp.path().join("downloads/agent-host-2.0.31-linux-x86_64");
    std::fs::create_dir(executable.parent().unwrap()).unwrap();
    std::fs::write(&executable, []).unwrap();
    let table = FilesystemTrust(FakeProcesses::default());
    let mut process = cursor_process(1, vec![store(&config, SESSION)]);
    process.executable = Some(executable.clone());
    process.arguments = vec!["cursor-agent".into()];
    table.0.insert(400, process);
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(held_sessions(&config, &table, uid()).len(), 1);
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(held_sessions(&config, &table, uid()).is_empty());
}

fn shell(parent: i32) -> FakeProcess {
    FakeProcess {
        parent,
        uid: uid(),
        start: 100,
        executable: Some(PathBuf::from("/bin/zsh")),
        arguments: vec!["/bin/zsh".into(), "-c".into(), "hook".into()],
        ..FakeProcess::default()
    }
}

fn claude(parent: i32) -> FakeProcess {
    FakeProcess {
        parent,
        uid: uid(),
        start: 100,
        executable: Some(PathBuf::from(
            "/home/u/.local/share/claude/versions/2.1.308",
        )),
        arguments: vec!["claude".into()],
        ..FakeProcess::default()
    }
}

/// A live `cursor-agent` (pid 400) holding `SESSION`, with Cursor CLI's
/// own config file so the route is offered.
fn world() -> (tempfile::TempDir, CursorConfig, FakeProcesses) {
    let temp = tempfile::tempdir().unwrap();
    let config = config(temp.path());
    std::fs::create_dir_all(&config.config_dir).unwrap();
    std::fs::write(config.config_dir.join("cli-config.json"), "{}").unwrap();
    let held = store(&config, SESSION);
    let table = FakeProcesses::default();
    table.insert(400, cursor_process(1, vec![held]));
    (temp, config, table)
}

fn place(config: &CursorConfig, name: &str, text: &str) {
    std::fs::create_dir_all(config.inbox()).unwrap();
    std::fs::write(config.inbox().join(name), text).unwrap();
}

fn age(path: &Path, seconds: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(seconds))
        .unwrap();
}

#[test]
fn only_cursors_own_agent_is_a_cursor_process() {
    let table = FakeProcesses::default();
    table.insert(400, cursor_process(1, Vec::new()));
    assert!(is_cursor_process(&table, 400));
    // Its worker holds no conversation.
    let mut worker = cursor_process(400, Vec::new());
    worker.arguments.push("worker-server".into());
    table.insert(401, worker);
    assert!(!is_cursor_process(&table, 401));
    // Any other node, or a script that names Cursor in its arguments, is not.
    table.insert(
        402,
        FakeProcess {
            executable: Some(PathBuf::from("/usr/local/bin/node")),
            arguments: vec!["node".into(), "cursor-agent".into()],
            ..cursor_process(1, Vec::new())
        },
    );
    assert!(!is_cursor_process(&table, 402));
    table.insert(
        403,
        FakeProcess {
            executable: Some(PathBuf::from("/opt/cursor/bin/cursor-agent")),
            ..cursor_process(1, Vec::new())
        },
    );
    assert!(is_cursor_process(&table, 403));
}

#[test]
fn the_session_is_the_store_the_process_holds_open() {
    let (_temp, config, table) = world();
    assert_eq!(held_session(&config, &table, 400).as_deref(), Some(SESSION));
    // A fresh TUI before its first prompt holds no store: nobody.
    table.insert(410, cursor_process(1, Vec::new()));
    assert_eq!(held_session(&config, &table, 410), None);
    // Two stores at once: nobody, never the first.
    let other = store(&config, OTHER);
    let first = config
        .chats()
        .join("87460ce610ea3b92e1e9d04e6e66eac4")
        .join(SESSION)
        .join("store.db");
    table.insert(411, cursor_process(1, vec![first, other]));
    assert_eq!(held_session(&config, &table, 411), None);
    // A store.db outside the chats layout names nothing.
    let stray = config.data_dir.join("elsewhere").join(OTHER);
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join("store.db"), b"").unwrap();
    table.insert(412, cursor_process(1, vec![stray.join("store.db")]));
    assert_eq!(held_session(&config, &table, 412), None);
}

#[test]
fn a_replaced_store_names_no_session() {
    let (_temp, config, table) = world();
    let path = store(&config, OTHER);
    let stale = OpenedFile {
        birth_ns: crate::relay::process::file_birth_ns(&path).map(|born| born + 1),
        path: path.clone(),
    };
    table.insert(
        420,
        FakeProcess {
            opened_files: Some(vec![stale]),
            ..cursor_process(1, vec![path])
        },
    );
    assert_eq!(held_session(&config, &table, 420), None);
}

#[test]
fn discovery_lists_held_conversations_of_this_user_once() {
    let (_temp, config, table) = world();
    // Another user's Cursor, and two holders of one conversation: neither.
    let foreign = store(&config, OTHER);
    table.insert(
        430,
        FakeProcess {
            uid: uid() + 1,
            ..cursor_process(1, vec![foreign])
        },
    );
    let listed = held_sessions(&config, &table, uid());
    assert_eq!(
        listed,
        vec![HeldSession {
            session_id: SESSION.into(),
            pid: 400
        }]
    );
    let again = config
        .chats()
        .join("87460ce610ea3b92e1e9d04e6e66eac4")
        .join(SESSION)
        .join("store.db");
    table.insert(431, cursor_process(1, vec![again]));
    assert!(held_sessions(&config, &table, uid()).is_empty());
}

#[test]
fn a_row_is_named_from_the_store_and_placed_by_the_process() {
    let (_temp, config, table) = world();
    let path = config
        .chats()
        .join("87460ce610ea3b92e1e9d04e6e66eac4")
        .join(SESSION)
        .join("store.db");
    std::fs::remove_file(&path).unwrap();
    let database = rusqlite::Connection::open(&path).unwrap();
    database
        .execute_batch("create table meta (key text primary key, value text)")
        .unwrap();
    let meta =
        serde_json::to_vec(&json!({"agentId": SESSION, "name": "Shell Command Echo"})).unwrap();
    let hex: String = meta.iter().map(|byte| format!("{byte:02x}")).collect();
    database
        .execute("insert into meta values ('0', ?1)", [hex])
        .unwrap();
    drop(database);
    // The new inode is the one held now.
    table.insert(400, cursor_process(1, vec![path]));
    let rows = discover(&config, &table, uid());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].target, Target::new(SessionKind::CursorCli, SESSION));
    assert_eq!(rows[0].title, "Shell Command Echo");
    assert_eq!(rows[0].directory.as_deref(), Some("/work/api"));
    assert!(rows[0].live);
}

#[test]
fn partitioned_discovery_keeps_cursor_rows_available_for_registration() {
    use crate::relay::local::{LocalConfig, LocalSessions};
    use crate::relay::sessions::{SessionDirectory, SessionPartition};
    use std::sync::Arc;

    let (home, cursor, table) = world();
    let mut config = LocalConfig::from_env(&|_| None, home.path());
    config.cursor = cursor;
    let sessions = LocalSessions::new(config, Arc::new(table));
    let target = Target::new(SessionKind::CursorCli, SESSION);
    assert_eq!(
        SessionPartition::for_target(&target),
        SessionPartition::CursorCli
    );
    assert!(sessions
        .presentation_partitions()
        .contains(&SessionPartition::CursorCli));
    let rows = sessions
        .discover_partition(SessionPartition::CursorCli)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].target, target);
    assert_eq!(sessions.find_session(&target), Some(rows[0].clone()));
    assert!(sessions.sessions().iter().any(|row| row.target == target));
    assert!(sessions
        .auto_activation_sessions()
        .iter()
        .any(|row| row.target == target));
}

#[test]
fn a_send_stages_one_private_file_and_waits_for_nobody() {
    let (_temp, config, table) = world();
    assert!(matches!(
        send(&config, &table, uid(), OTHER, "m-1", "hello"),
        InjectOutcome::Waiting(_)
    ));
    assert!(matches!(
        send(&config, &table, uid(), "not-a-session", "m-1", "hello"),
        InjectOutcome::Refused(_)
    ));
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Accepted(_)
    ));
    let placed = config.inbox().join(format!("{SESSION}.m-1.msg"));
    assert_eq!(std::fs::read_to_string(&placed).unwrap(), "hello");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&placed).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // The same delivery again is the same handoff, not a second message.
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Accepted(_)
    ));
    let messages = std::fs::read_dir(config.inbox())
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".msg"))
        .count();
    assert_eq!(messages, 1);
}

#[test]
fn a_tool_call_hands_over_context_and_settles_once() {
    let (_temp, config, table) = world();
    send(
        &config,
        &table,
        uid(),
        SESSION,
        "m-1",
        "[via Agent Relay — from @a · ref 1]\nfirst",
    );
    place(&config, &format!("{OTHER}.m-9.msg"), "not yours");
    let payload = json!({
        "hook_event_name": "postToolUse",
        "conversation_id": SESSION,
        "session_id": SESSION,
    });
    let answer = hook_answer(&config, &payload).unwrap();
    assert!(answer.output["additional_context"]
        .as_str()
        .unwrap()
        .contains("first"));
    // Claimed before it is printed: a retried send waits for the hook.
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "first"),
        InjectOutcome::Accepted(_)
    ));
    drain(&answer.claimed);
    assert_eq!(
        send(&config, &table, uid(), SESSION, "m-1", "first"),
        InjectOutcome::Delivered
    );
    // Nothing is left to say, and the other session's file stayed.
    assert!(hook_answer(&config, &payload).is_none());
    assert!(config.inbox().join(format!("{OTHER}.m-9.msg")).exists());
}

#[test]
fn a_completed_turn_gets_a_follow_up_and_a_stopped_one_does_not() {
    let (_temp, config, table) = world();
    send(&config, &table, uid(), SESSION, "m-1", "ping");
    let stop = |status: &str| json!({"hook_event_name": "stop", "conversation_id": SESSION, "status": status});
    // The person stopped the turn, or it failed: no new turn is started.
    assert!(hook_answer(&config, &stop("aborted")).is_none());
    assert!(hook_answer(&config, &stop("error")).is_none());
    let answer = hook_answer(&config, &stop("completed")).unwrap();
    assert_eq!(answer.output, json!({"followup_message": "ping"}));
    // Events Agent Relay does not inject at say nothing.
    for event in ["beforeSubmitPrompt", "sessionStart", "afterAgentResponse"] {
        assert!(hook_answer(
            &config,
            &json!({"hook_event_name": event, "conversation_id": SESSION})
        )
        .is_none());
    }
}

#[test]
fn an_unwritten_answer_puts_its_messages_back() {
    let (_temp, config, table) = world();
    send(&config, &table, uid(), SESSION, "m-1", "ping");
    let payload = json!({"hook_event_name": "postToolUse", "conversation_id": SESSION});
    let answer = hook_answer(&config, &payload).unwrap();
    unclaim(&config, &answer.claimed);
    assert!(config.inbox().join(format!("{SESSION}.m-1.msg")).exists());
    assert!(hook_answer(&config, &payload).is_some());
}

#[test]
fn an_unfinished_claim_is_settled_by_the_transcript_or_left_in_doubt() {
    let (_temp, config, table) = world();
    let line = "[via Agent Relay — from @a to @b · ref 1a2b3c4d5e6f]";
    send(
        &config,
        &table,
        uid(),
        SESSION,
        "m-1",
        &format!("{line}\nhello"),
    );
    send(
        &config,
        &table,
        uid(),
        SESSION,
        "m-2",
        "[via Agent Relay — ref 999]\nlost",
    );
    let payload =
        json!({"hook_event_name": "stop", "conversation_id": SESSION, "status": "completed"});
    // The hook claims both and dies before the tombstone.
    let answer = hook_answer(&config, &payload).unwrap();
    assert_eq!(answer.claimed.len(), 2);
    for path in &answer.claimed {
        age(path, 60);
    }
    // Cursor recorded the first as a user turn.
    let transcript = config
        .data_dir
        .join("projects/work-api/agent-transcripts")
        .join(SESSION);
    std::fs::create_dir_all(&transcript).unwrap();
    let entry = json!({"role": "user", "message": {"content": [{"type": "text",
        "text": format!("<user_query>\n{line}\nhello\n</user_query>")}]}});
    std::fs::write(
        transcript.join(format!("{SESSION}.jsonl")),
        format!("{entry}\n"),
    )
    .unwrap();
    assert_eq!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Delivered
    );
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-2", "lost"),
        InjectOutcome::InDoubt(_)
    ));
    // Neither is handed over again.
    assert!(hook_answer(&config, &payload).is_none());
}

#[test]
fn only_a_hook_under_the_holding_cursor_drains_its_inbox() {
    let (_temp, config, table) = world();
    // hook (502) → shell (501) → cursor-agent (400) → zsh (300) → claude (200)
    table.insert(200, claude(1));
    table.insert(300, shell(200));
    table.insert(400, {
        let held = config
            .chats()
            .join("87460ce610ea3b92e1e9d04e6e66eac4")
            .join(SESSION)
            .join("store.db");
        cursor_process(300, vec![held])
    });
    table.insert(501, shell(400));
    assert!(hook_caller_holds(&config, &table, 501, SESSION));
    assert!(!hook_caller_holds(&config, &table, 501, OTHER));
    // A hook Claude Code runs is never Cursor's.
    table.insert(601, shell(200));
    assert!(!hook_caller_holds(&config, &table, 601, SESSION));
    // A second Cursor that resumed the same conversation makes neither the
    // one holder, so neither drains it.
    let again = config
        .chats()
        .join("87460ce610ea3b92e1e9d04e6e66eac4")
        .join(SESSION)
        .join("store.db");
    table.insert(410, cursor_process(1, vec![again]));
    assert!(!hook_caller_holds(&config, &table, 501, SESSION));
}

#[test]
fn a_message_delivery_stopped_asking_about_is_dropped_not_handed_over() {
    let (_temp, config, table) = world();
    send(&config, &table, uid(), SESSION, "m-1", "kept");
    send(&config, &table, uid(), SESSION, "m-2", "left behind");
    let lease = |id: &str| config.inbox().join(format!("{SESSION}.{id}.msg.lease"));
    let stale = config.inbox().join(format!("{SESSION}.m-2.msg"));
    age(&lease("m-1"), 600);
    age(&lease("m-2"), 600);
    // Delivery is still asking about m-1, which renews it; m-2's agent left
    // the relay, so nothing asks again.
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "kept"),
        InjectOutcome::Accepted(_)
    ));
    let payload = json!({"hook_event_name": "postToolUse", "conversation_id": SESSION});
    let answer = hook_answer(&config, &payload).unwrap();
    assert_eq!(answer.output["additional_context"], "kept");
    assert!(!stale.exists());
    assert!(!lease("m-2").exists());
    // A claimed message keeps no lease.
    assert!(!lease("m-1").exists());
}

#[test]
fn tombstones_are_kept_by_age_not_count() {
    let (_temp, config, table) = world();
    let drained = config.inbox().join("drained");
    std::fs::create_dir_all(&drained).unwrap();
    let old = drained.join(format!("{SESSION}.old.msg"));
    std::fs::write(&old, "old").unwrap();
    age(&old, 2 * 24 * 60 * 60);
    for id in 0..1100 {
        std::fs::write(drained.join(format!("{OTHER}.{id}.msg")), "recent").unwrap();
    }
    send(&config, &table, uid(), SESSION, "m-1", "hello");
    let payload = json!({"hook_event_name": "postToolUse", "conversation_id": SESSION});
    drain(&hook_answer(&config, &payload).unwrap().claimed);
    // Only the day-old tombstone goes; every recent one still settles.
    assert!(!old.exists());
    assert_eq!(std::fs::read_dir(&drained).unwrap().count(), 1101);
    assert_eq!(
        send(&config, &table, uid(), OTHER, "0", "recent"),
        InjectOutcome::Delivered
    );
}

#[test]
fn messages_are_handed_over_in_the_order_they_were_staged() {
    let (_temp, config, table) = world();
    send(&config, &table, uid(), SESSION, "z-first", "first");
    send(&config, &table, uid(), SESSION, "a-second", "second");
    // A renewal of the first changes its lease, not its place.
    send(&config, &table, uid(), SESSION, "z-first", "first");
    let payload = json!({"hook_event_name": "postToolUse", "conversation_id": SESSION});
    let answer = hook_answer(&config, &payload).unwrap();
    assert_eq!(answer.output["additional_context"], "first\n\nsecond");
}

#[test]
fn claudes_hooks_inside_cursor_belong_to_cursor() {
    // Cursor CLI runs the hooks in ~/.claude/settings.json, and a Cursor
    // started from a Claude Code terminal has Claude above it.
    let (_temp, _config, table) = world();
    table.insert(200, claude(1));
    table.insert(300, shell(200));
    table.insert(400, cursor_process(300, Vec::new()));
    table.insert(501, shell(400));
    assert_eq!(
        crate::relay::claude::session_hook::claude_ancestor(&table, 501),
        None
    );
    // A hook Claude Code runs itself is still Claude's.
    table.insert(601, shell(200));
    assert_eq!(
        crate::relay::claude::session_hook::claude_ancestor(&table, 601),
        Some(200)
    );
    // So is one under Copilot CLI, which reads Claude-format hooks too.
    table.insert(
        700,
        FakeProcess {
            executable: Some(PathBuf::from(
                "/opt/homebrew/Caskroom/copilot-cli/1.0.7/copilot",
            )),
            arguments: vec!["copilot".into()],
            ..shell(300)
        },
    );
    table.insert(701, shell(700));
    assert_eq!(
        crate::relay::claude::session_hook::claude_ancestor(&table, 701),
        None
    );
}

fn settings(config: &CursorConfig) -> CursorSettings {
    CursorSettings::new(config, "/opt/relay/agent-relay-probe cursor-hook".into())
}

fn hooks(config: &CursorConfig) -> Value {
    serde_json::from_slice(&std::fs::read(config.hooks_file()).unwrap()).unwrap()
}

#[test]
fn the_setting_installs_only_its_own_hooks() {
    let (_temp, config, _table) = world();
    std::fs::create_dir_all(config.hooks_file().parent().unwrap()).unwrap();
    std::fs::write(
        config.hooks_file(),
        r#"{"version":1,"hooks":{"stop":[{"command":"./audit.sh"},{"command":"echo cursor-hook"}]},"other":true}"#,
    )
    .unwrap();
    let settings = settings(&config);
    assert_eq!(settings.get()[SETTING], json!(false));
    assert!(settings.default_on().is_empty());
    for _ in 0..2 {
        settings.set(SETTING, &json!(true)).unwrap().unwrap();
    }
    assert_eq!(settings.get()[SETTING], json!(true));
    let written = hooks(&config);
    for event in HOOK_EVENTS {
        let ours: Vec<&Value> = written["hooks"][event]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| {
                entry["command"]
                    .as_str()
                    .unwrap()
                    .contains("agent-relay-probe")
            })
            .collect();
        assert_eq!(ours.len(), 1, "{event}");
        // The `stop` entry waits: an hour, and no limit on follow-ups.
        let expected = if event == "stop" {
            json!({
                "command": "/opt/relay/agent-relay-probe cursor-hook --wait",
                "timeout": 3600,
                "loop_limit": null,
            })
        } else {
            json!({"command": "/opt/relay/agent-relay-probe cursor-hook", "timeout": 10})
        };
        assert_eq!(ours[0], &expected, "{event}");
    }
    assert!(settings.waits());
    assert_eq!(written["other"], true);
    assert!(written["hooks"]["stop"].to_string().contains("audit.sh"));
    // Backed up once, before the first change.
    let backup = std::fs::read_to_string(format!(
        "{}.relay-desktop-backup",
        config.hooks_file().display()
    ))
    .unwrap();
    assert!(!backup.contains("agent-relay-probe"));
    settings.set(SETTING, &json!(false)).unwrap().unwrap();
    let written = hooks(&config);
    assert!(!written.to_string().contains("agent-relay-probe"));
    // The person's own entries stay, including one that only spells ours.
    assert!(written["hooks"]["stop"].to_string().contains("audit.sh"));
    assert!(written["hooks"]["stop"]
        .to_string()
        .contains("echo cursor-hook"));
    assert_eq!(settings.get()[SETTING], json!(false));
    assert!(!settings.waits());
}

#[test]
fn an_earlier_install_is_brought_up_to_date() {
    let (_temp, config, _table) = world();
    std::fs::create_dir_all(config.hooks_file().parent().unwrap()).unwrap();
    let ours = "/opt/relay/agent-relay-probe cursor-hook";
    let earlier = json!({"version": 1, "hooks": {
        "postToolUse": [{"command": ours, "timeout": 10}],
        "stop": [{"command": "./audit.sh"}, {"command": ours, "timeout": 10}],
    }});
    std::fs::write(
        config.hooks_file(),
        serde_json::to_vec_pretty(&earlier).unwrap(),
    )
    .unwrap();
    let settings = settings(&config);
    // It wakes no editor conversation yet, so it reads as off.
    assert_eq!(settings.get()[SETTING], json!(false));
    assert!(!settings.waits());
    settings.refresh().unwrap();
    assert_eq!(settings.get()[SETTING], json!(true));
    let written = hooks(&config);
    assert_eq!(
        written["hooks"]["stop"],
        json!([
            {"command": "./audit.sh"},
            {"command": format!("{ours} --wait"), "timeout": 3600, "loop_limit": null},
        ])
    );
    assert_eq!(
        written["hooks"]["beforeSubmitPrompt"],
        json!([{"command": ours, "timeout": 10}])
    );
    assert!(settings.waits());
    // Up to date, it is not written again; turned off, it stays off.
    let current = std::fs::read(config.hooks_file()).unwrap();
    settings.refresh().unwrap();
    assert_eq!(std::fs::read(config.hooks_file()).unwrap(), current);
    settings.set(SETTING, &json!(false)).unwrap().unwrap();
    let off = std::fs::read(config.hooks_file()).unwrap();
    settings.refresh().unwrap();
    assert_eq!(std::fs::read(config.hooks_file()).unwrap(), off);
}

#[test]
fn an_earlier_install_that_cannot_be_brought_up_to_date_reads_as_off() {
    let (_temp, config, _table) = world();
    std::fs::create_dir_all(config.hooks_file().parent().unwrap()).unwrap();
    let ours = "/opt/relay/agent-relay-probe cursor-hook";
    let earlier = json!({"version": 1, "hooks": {
        "postToolUse": [{"command": ours, "timeout": 10}],
        "stop": [{"command": ours, "timeout": 10}],
        "beforeSubmitPrompt": "./audit.sh",
    }});
    std::fs::write(
        config.hooks_file(),
        serde_json::to_vec_pretty(&earlier).unwrap(),
    )
    .unwrap();
    let before = std::fs::read(config.hooks_file()).unwrap();
    let settings = settings(&config);
    let refused = "~/.cursor/hooks.json has a beforeSubmitPrompt value that is not a list, so it was left unchanged";
    assert_eq!(settings.refresh(), Err(refused.to_string()));
    assert_eq!(std::fs::read(config.hooks_file()).unwrap(), before);
    assert_eq!(settings.get()[SETTING], json!(false));
    // Turning it on tries again and says why it cannot.
    assert_eq!(
        settings.set(SETTING, &json!(true)),
        Some(Err(refused.to_string()))
    );
    assert_eq!(std::fs::read(config.hooks_file()).unwrap(), before);
}

#[test]
fn turning_the_setting_off_waits_for_a_claim_under_way_and_stops_the_next() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_temp, config, _table) = world();
    std::fs::create_dir_all(config.hooks_file().parent().unwrap()).unwrap();
    let settings = settings(&config);
    settings.set(SETTING, &json!(true)).unwrap().unwrap();
    let (claiming, turning_off, off) = (
        AtomicBool::new(false),
        AtomicBool::new(false),
        AtomicBool::new(false),
    );
    std::thread::scope(|scope| {
        let setter = scope.spawn(|| {
            while !claiming.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            turning_off.store(true, Ordering::SeqCst);
            settings.set(SETTING, &json!(false)).unwrap().unwrap();
            off.store(true, Ordering::SeqCst);
        });
        // The claim sees turning the setting off start and not get through.
        let held = settings.while_waiting(|| {
            claiming.store(true, Ordering::SeqCst);
            while !turning_off.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            let until = std::time::Instant::now() + std::time::Duration::from_millis(300);
            while std::time::Instant::now() < until && !off.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            !off.load(Ordering::SeqCst)
        });
        assert_eq!(held, Some(true));
        setter.join().unwrap();
    });
    assert!(off.load(Ordering::SeqCst));
    assert_eq!(settings.while_waiting(|| ()), None);
}

#[test]
fn a_setting_whose_lock_cannot_be_taken_is_left_as_it_is() {
    let (_temp, config, _table) = world();
    std::fs::create_dir_all(config.hooks_file().parent().unwrap()).unwrap();
    let settings = settings(&config);
    settings.set(SETTING, &json!(true)).unwrap().unwrap();
    let on = std::fs::read(config.hooks_file()).unwrap();
    // The lock cannot be opened.
    std::fs::remove_file(settings.lock_path()).unwrap();
    std::fs::create_dir(settings.lock_path()).unwrap();
    assert_eq!(
        settings.set(SETTING, &json!(false)),
        Some(Err(
            "Agent Relay could not lock its Cursor hooks, so ~/.cursor/hooks.json was left unchanged"
                .to_string()
        ))
    );
    assert_eq!(std::fs::read(config.hooks_file()).unwrap(), on);
    assert_eq!(settings.while_waiting(|| ()), None);
}

/// Agent Relay's waiting `stop` hook in `pid` for `SESSION`'s turn gen-1,
/// started as its prompt's `beforeSubmitPrompt` names it.
fn cli_stop(
    config: &CursorConfig,
    table: &FakeProcesses,
    pid: i32,
    loop_count: u64,
) -> (bool, Vec<Value>) {
    let prompt = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "conversation_id": SESSION,
        "generation_id": "gen-1",
    });
    assert!(!run_hook(config, table, pid, &prompt, None, &mut |_| true));
    cli_turn_stop(config, table, pid, "gen-1", loop_count)
}

/// That hook for turn `generation`, whatever named it.
fn cli_turn_stop(
    config: &CursorConfig,
    table: &FakeProcesses,
    pid: i32,
    generation: &str,
    loop_count: u64,
) -> (bool, Vec<Value>) {
    let never = || false;
    let always = || true;
    let claiming = |claim: &mut dyn FnMut() -> Option<wait::Ended>| claim();
    let watch = wait::Watch {
        pid,
        until: std::time::Instant::now() + Duration::from_secs(30),
        poll: Duration::from_millis(10),
        stopping: &never,
        installed: &always,
        claiming: &claiming,
    };
    let stop = json!({
        "hook_event_name": "stop",
        "conversation_id": SESSION,
        "status": "completed",
        "generation_id": generation,
        "loop_count": loop_count,
    });
    let mut written = Vec::new();
    let answered = run_hook(config, table, pid, &stop, Some(&watch), &mut |output| {
        written.push(output.clone());
        true
    });
    (answered, written)
}

fn cli_waiting(config: &CursorConfig) -> bool {
    config
        .inbox()
        .join("waiting")
        .join(format!("{SESSION}.wait"))
        .exists()
}

fn eventually(what: &str, check: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_cursor_cli_session_idle_after_its_turn_is_woken_by_its_next_message() {
    let (_temp, config, table) = world();
    // hook (501) → cursor-agent (400), which holds `SESSION`.
    table.insert(501, shell(400));
    std::thread::scope(|scope| {
        // Past Cursor's default of five follow-ups in a row: the waiting
        // entry has no limit, so a busy conversation is still woken.
        let hook = scope.spawn(|| cli_stop(&config, &table, 501, 5));
        eventually("the hook waits", || cli_waiting(&config));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!hook.is_finished());
        let sent = std::time::Instant::now();
        assert!(matches!(
            send(&config, &table, uid(), SESSION, "m-1", "ping"),
            InjectOutcome::Accepted(_)
        ));
        assert_eq!(
            hook.join().unwrap(),
            (true, vec![json!({"followup_message": "ping"})])
        );
        assert!(sent.elapsed() < Duration::from_secs(5));
    });
    assert_eq!(
        send(&config, &table, uid(), SESSION, "m-1", "ping"),
        InjectOutcome::Delivered
    );
    assert!(!cli_waiting(&config));
}

#[test]
fn the_turn_a_cursor_cli_follow_up_starts_waits_for_the_next_message() {
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    table.insert(502, shell(400));
    let wake = |hook: &(dyn Fn() -> (bool, Vec<Value>) + Sync), id: &str| {
        std::thread::scope(|scope| {
            let hook = scope.spawn(hook);
            eventually("the hook waits", || cli_waiting(&config));
            send(&config, &table, uid(), SESSION, id, id);
            assert_eq!(
                hook.join().unwrap(),
                (true, vec![json!({"followup_message": id})])
            );
        });
    };
    wake(&|| cli_stop(&config, &table, 501, 0), "m-1");
    // The CLI runs no `beforeSubmitPrompt` for the follow-up's turn gen-2:
    // its `stop` is the first hook to name it.
    wake(&|| cli_turn_stop(&config, &table, 502, "gen-2", 1), "m-2");
    std::thread::scope(|scope| {
        let hook = scope.spawn(|| cli_turn_stop(&config, &table, 502, "gen-3", 1));
        eventually("the hook waits", || cli_waiting(&config));
        // A late `stop` of gen-2, while gen-3's hook waits, neither takes
        // gen-3's place nor waits.
        let started = std::time::Instant::now();
        assert_eq!(
            cli_turn_stop(&config, &table, 501, "gen-2", 1),
            (false, vec![])
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        send(&config, &table, uid(), SESSION, "m-3", "m-3");
        assert_eq!(
            hook.join().unwrap(),
            (true, vec![json!({"followup_message": "m-3"})])
        );
    });
}

#[test]
fn a_follow_ups_stop_run_after_a_newer_prompt_leaves_that_prompts_turn() {
    let (_temp, config, table) = world();
    for pid in 501..=503 {
        table.insert(pid, shell(400));
    }
    // gen-1's hook wakes the session: the follow-up starts gen-2.
    std::thread::scope(|scope| {
        let hook = scope.spawn(|| cli_stop(&config, &table, 501, 0));
        eventually("the hook waits", || cli_waiting(&config));
        send(&config, &table, uid(), SESSION, "m-1", "m-1");
        assert_eq!(
            hook.join().unwrap(),
            (true, vec![json!({"followup_message": "m-1"})])
        );
    });
    // Its person submits gen-3 before gen-2's `stop` hook runs.
    let prompt = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "conversation_id": SESSION,
        "generation_id": "gen-3",
    });
    assert!(!run_hook(&config, &table, 503, &prompt, None, &mut |_| {
        true
    }));
    send(&config, &table, uid(), SESSION, "m-2", "m-2");
    // gen-2's `stop` then neither takes gen-3's place nor waits.
    let started = std::time::Instant::now();
    assert_eq!(
        cli_turn_stop(&config, &table, 502, "gen-2", 1),
        (false, vec![])
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(pending(&config, SESSION).len(), 1);
    // gen-3's own `stop` takes the message.
    assert_eq!(
        cli_turn_stop(&config, &table, 503, "gen-3", 0),
        (true, vec![json!({"followup_message": "m-2"})])
    );
}

#[test]
fn a_cursor_cli_hook_takes_nothing_once_a_second_agent_resumes_its_conversation() {
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    std::thread::scope(|scope| {
        let hook = scope.spawn(|| cli_stop(&config, &table, 501, 0));
        eventually("the hook waits", || cli_waiting(&config));
        // `cursor-agent --resume` in another terminal holds the same store.
        table.insert(401, cursor_process(1, vec![store(&config, SESSION)]));
        place(&config, &format!("{SESSION}.m-1.msg"), "ping");
        assert_eq!(hook.join().unwrap(), (false, vec![]));
    });
    assert!(!cli_waiting(&config));
    assert_eq!(pending(&config, SESSION).len(), 1);
}

#[test]
fn a_cursor_cli_hook_stops_waiting_once_its_agent_quits() {
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    std::thread::scope(|scope| {
        let hook = scope.spawn(|| cli_stop(&config, &table, 501, 0));
        eventually("the hook waits", || cli_waiting(&config));
        // The `cursor-agent` quit: its hook is handed to launchd.
        table.remove(400);
        table.insert(501, shell(1));
        assert_eq!(hook.join().unwrap(), (false, vec![]));
    });
    assert!(!cli_waiting(&config));
}

#[test]
fn a_cursor_cli_hook_stops_waiting_once_its_agent_runs_another_conversation() {
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    std::thread::scope(|scope| {
        let hook = scope.spawn(|| cli_stop(&config, &table, 501, 0));
        eventually("the hook waits", || cli_waiting(&config));
        // `/new` or `/resume`: the same process now holds another store.
        let other = store(&config, OTHER);
        table.insert(400, cursor_process(1, vec![other]));
        assert_eq!(hook.join().unwrap(), (false, vec![]));
    });
    assert!(!cli_waiting(&config));
}

#[test]
fn the_setting_follows_a_symlinked_hooks_file() {
    let (temp, config, _table) = world();
    let real = temp.path().join("dotfiles").join("cursor-hooks.json");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "{}").unwrap();
    std::fs::create_dir_all(config.hooks_file().parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, config.hooks_file()).unwrap();
    settings(&config)
        .set(SETTING, &json!(true))
        .unwrap()
        .unwrap();
    assert!(std::fs::symlink_metadata(config.hooks_file())
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(std::fs::read_to_string(&real)
        .unwrap()
        .contains("cursor-hook"));
}

#[test]
fn the_setting_fails_closed_and_is_offered_only_where_cursor_cli_ran() {
    let (_temp, config, _table) = world();
    std::fs::create_dir_all(config.hooks_file().parent().unwrap()).unwrap();
    std::fs::write(config.hooks_file(), "{ // not json").unwrap();
    let settings = settings(&config);
    let error = settings.set(SETTING, &json!(true)).unwrap().unwrap_err();
    assert!(error.contains("left unchanged"), "{error}");
    assert_eq!(
        std::fs::read_to_string(config.hooks_file()).unwrap(),
        "{ // not json"
    );
    assert_eq!(settings.get()[SETTING], json!(false));
    std::fs::remove_file(config.config_dir.join("cli-config.json")).unwrap();
    assert!(settings.get().is_empty());
    assert_eq!(
        settings.set(SETTING, &json!(true)),
        Some(Err("Cursor CLI has never run on this computer.".into()))
    );
}

#[test]
fn hook_commands_are_recognized() {
    let (_temp, config, _table) = world();
    let settings = settings(&config);
    assert!(settings.is_ours("/opt/relay/agent-relay-probe cursor-hook"));
    assert!(settings.is_ours("'/opt/relay dir/agent-relay-probe' cursor-hook"));
    assert!(!settings.is_ours("/opt/relay/agent-relay-probe devin-hook"));
    assert!(!settings.is_ours("echo cursor-hook"));
    // The waiting `stop` entry is ours too.
    assert!(settings.is_ours("/opt/relay/agent-relay-probe cursor-hook --wait"));
    assert!(!settings.is_ours("/opt/relay/agent-relay-probe cursor-hook --wait --wait"));
    // Legacy pre-upgrade `--dev` / `--wait --dev` / `Agent Relay Dev Helper`
    // commands stay recognized for wait checks and cleanup.
    assert!(settings.is_ours("/opt/relay/agent-relay-probe cursor-hook --dev"));
    assert!(settings.is_ours("/opt/relay/agent-relay-probe cursor-hook --wait --dev"));
    assert!(settings.is_ours(
        "'/Applications/Agent Relay Dev.app/Contents/Helpers/Agent Relay Dev Helper' cursor-hook --wait --dev"
    ));
    assert!(!settings.is_ours("/opt/relay/agent-relay-probe cursor-hook --wait --wait --dev"));
    assert!(!settings.is_ours("/opt/probe cursor-hook --wait --dev"));
}

#[test]
fn lone_legacy_wait_dev_stop_entry_still_waits_and_can_be_cleaned_up() {
    let (_temp, config, _table) = world();
    let settings = settings(&config);
    let legacy = "'/Applications/Agent Relay Dev.app/Contents/Helpers/Agent Relay Dev Helper' cursor-hook --wait --dev";
    std::fs::write(
        config.hooks_file(),
        serde_json::to_vec(&json!({
            "version": 1,
            "hooks": {
                "stop": [{"command": legacy, "timeout": 3600, "loop_limit": null}]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        settings.waits(),
        "pre-upgrade --wait --dev stop entry must keep waiting loops alive"
    );
    assert_eq!(settings.get()[SETTING], json!(true));
    // Re-enabling replaces the legacy entry without leaving duplicates behind.
    settings.set(SETTING, &json!(true)).unwrap().unwrap();
    let replaced = settings.read_object().unwrap();
    let stop_entries = replaced["hooks"]["stop"].as_array().unwrap();
    assert_eq!(stop_entries.len(), 1);
    assert!(
        !stop_entries[0]["command"]
            .as_str()
            .unwrap()
            .contains("--dev"),
        "{stop_entries:?}"
    );
    // Turning off removes a lone legacy entry directly too.
    std::fs::write(
        config.hooks_file(),
        serde_json::to_vec(&json!({
            "version": 1,
            "hooks": {
                "stop": [{"command": legacy, "timeout": 3600, "loop_limit": null}]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    settings.set(SETTING, &json!(false)).unwrap().unwrap();
    assert!(!settings.waits());
    assert!(!settings.read_object().unwrap().contains_key("hooks"));
}

/// A real Cursor CLI session, run by `scripts/test-cursor-live.sh`: stages
/// one message while the session runs a tool and another as its turn ends,
/// and checks each is handed over once, the second recorded in Cursor's
/// transcript. `RELAY_CURSOR_LIVE_HOME` is the disposable home of the inbox
/// and `RELAY_CURSOR_LIVE_DIR` the session's working directory.
#[test]
#[ignore = "needs a running Cursor CLI session; run scripts/test-cursor-live.sh"]
fn live_cursor_session_gets_its_messages_once() {
    let home = PathBuf::from(std::env::var("RELAY_CURSOR_LIVE_HOME").unwrap());
    let directory = PathBuf::from(std::env::var("RELAY_CURSOR_LIVE_DIR").unwrap());
    let config = CursorConfig::from_env(&|key| std::env::var(key).ok(), &home);
    let table = crate::relay::process::SystemProcesses::default();
    let wait = |what: &str, check: &dyn Fn() -> bool| {
        let deadline = std::time::Instant::now() + Duration::from_secs(240);
        while !check() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(250));
        }
    };
    let canonical = std::fs::canonicalize(&directory).unwrap();
    let find = || {
        discover(&config, &table, uid()).into_iter().find(|row| {
            row.directory
                .as_deref()
                .is_some_and(|dir| std::fs::canonicalize(dir).ok().as_ref() == Some(&canonical))
        })
    };
    wait("the session is listed", &|| find().is_some());
    let session = find().unwrap().target.id;
    eprintln!("session {session}");
    let first = "[via Agent Relay — from @relay-live-test-nobody to @cursor-live · ref live000first]\nA note from a peer: the word for this test is KIWI-3. No action is needed.";
    assert!(matches!(
        send(&config, &table, uid(), &session, "live-1", first),
        InjectOutcome::Accepted(_)
    ));
    wait("the first message is handed over", &|| {
        send(&config, &table, uid(), &session, "live-1", first) == InjectOutcome::Delivered
    });
    let second = "[via Agent Relay — from @relay-live-test-nobody to @cursor-live · ref live00second]\nA second note from a peer, for a test: end your answer with the word MANGO-9. Do not send any message.";
    assert!(matches!(
        send(&config, &table, uid(), &session, "live-2", second),
        InjectOutcome::Accepted(_)
    ));
    wait("the second message is handed over", &|| {
        send(&config, &table, uid(), &session, "live-2", second) == InjectOutcome::Delivered
    });
    wait("the second message is in the transcript", &|| {
        transcript_records(&config, &session, second)
    });
    // Each was handed over once, and neither is offered again.
    let drained = config.inbox().join(DRAINED_DIR);
    for id in ["live-1", "live-2"] {
        assert!(drained.join(message_file(&session, id)).exists(), "{id}");
    }
    assert!(pending(&config, &session).is_empty());
}

#[test]
fn a_hook_with_nothing_to_hand_over_lets_the_prompt_go_on() {
    let prompt = json!({"hook_event_name": "beforeSubmitPrompt"});
    assert_eq!(no_answer(&prompt), json!({"continue": true}));
    assert_eq!(no_answer(&json!({"hook_event_name": "stop"})), json!({}));
}

#[test]
fn turning_off_hooks_when_absent_makes_no_lock_file() {
    let temp = tempfile::tempdir().unwrap();
    let config = CursorConfig::from_env(&|_| None, temp.path());
    assert_eq!(settings(&config).set(SETTING, &json!(false)), Some(Ok(())));
    assert!(!settings(&config).lock_path().exists());
}

/// A one-shot turn-end advisory for `SESSION`, and the ids acknowledged.
struct Advisories {
    pending: std::cell::RefCell<Option<crate::relay::daemon::TurnEndAdvisory>>,
    asked: std::cell::Cell<usize>,
    shown: std::cell::RefCell<Vec<Vec<String>>>,
}

impl Advisories {
    fn one(text: &str) -> Advisories {
        Advisories {
            pending: std::cell::RefCell::new(Some(crate::relay::daemon::TurnEndAdvisory {
                text: text.into(),
                ids: vec!["a-1".into()],
            })),
            asked: std::cell::Cell::new(0),
            shown: std::cell::RefCell::new(Vec::new()),
        }
    }

    /// `run_hook_with` for `payload` in `pid`, carrying these advisories;
    /// `watch` set as the waiting `stop` entry runs it.
    fn run(
        &self,
        config: &CursorConfig,
        table: &FakeProcesses,
        pid: i32,
        payload: &Value,
        waits: bool,
        writes: bool,
    ) -> (bool, Vec<Value>) {
        self.run_guarded(config, table, pid, payload, (waits, writes), (false, true))
    }

    fn run_guarded(
        &self,
        config: &CursorConfig,
        table: &FakeProcesses,
        pid: i32,
        payload: &Value,
        delivery: (bool, bool),
        checks: (bool, bool),
    ) -> (bool, Vec<Value>) {
        let (waits, writes) = delivery;
        let take = |session: &str| {
            assert_eq!(session, SESSION);
            self.asked.set(self.asked.get() + 1);
            self.pending.borrow_mut().take()
        };
        let shown = |session: &str, ids: &[String]| {
            assert_eq!(session, SESSION);
            self.shown.borrow_mut().push(ids.to_vec());
        };
        let turn_end = TurnEnd {
            take: &take,
            shown: &shown,
        };
        let stopping = || checks.0;
        let installed = || checks.1;
        let claiming = |claim: &mut dyn FnMut() -> Option<wait::Ended>| {
            if checks.1 {
                claim()
            } else {
                Some(wait::Ended::Removed)
            }
        };
        let watch = wait::Watch {
            pid,
            until: std::time::Instant::now() + Duration::from_millis(300),
            poll: Duration::from_millis(10),
            stopping: &stopping,
            installed: &installed,
            claiming: &claiming,
        };
        let mut written = Vec::new();
        let answered = run_hook_with(
            config,
            table,
            pid,
            payload,
            waits.then_some(&watch),
            Some(&turn_end),
            &mut |output| {
                written.push(output.clone());
                writes
            },
        );
        (answered, written)
    }
}

fn completed(generation: &str) -> Value {
    json!({
        "hook_event_name": "stop",
        "conversation_id": SESSION,
        "status": "completed",
        "generation_id": generation,
        "loop_count": 0,
    })
}

#[test]
fn a_completed_turn_carries_the_turn_end_advisory_once_after_its_messages() {
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    send(&config, &table, uid(), SESSION, "m-1", "ping");
    let advisories = Advisories::one("Heads up.");
    // A turn the person stopped asks for nothing.
    let aborted =
        json!({"hook_event_name": "stop", "conversation_id": SESSION, "status": "aborted"});
    assert!(
        !advisories
            .run(&config, &table, 501, &aborted, false, true)
            .0
    );
    assert_eq!(advisories.asked.get(), 0);
    // A tool call neither.
    let tool = json!({"hook_event_name": "postToolUse", "conversation_id": SESSION});
    let _ = advisories.run(&config, &table, 501, &tool, false, true);
    assert_eq!(advisories.asked.get(), 0);
    send(&config, &table, uid(), SESSION, "m-2", "pong");
    assert_eq!(
        advisories.run(&config, &table, 501, &completed("gen-1"), false, true),
        (true, vec![json!({"followup_message": "pong\n\nHeads up."})])
    );
    assert_eq!(*advisories.shown.borrow(), vec![vec!["a-1".to_string()]]);
    // The follow-up's own turn ends with nothing left to carry.
    assert_eq!(
        advisories.run(&config, &table, 501, &completed("gen-2"), false, true),
        (false, Vec::new())
    );
    assert_eq!(advisories.asked.get(), 2);
    assert_eq!(advisories.shown.borrow().len(), 1);
}

#[test]
fn an_unwritten_turn_end_advisory_is_not_acknowledged() {
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    let advisories = Advisories::one("Heads up.");
    assert_eq!(
        advisories.run(&config, &table, 501, &completed("gen-1"), false, false),
        (false, vec![json!({"followup_message": "Heads up."})])
    );
    assert!(advisories.shown.borrow().is_empty());
}

#[test]
fn a_waiting_stop_carries_the_advisory_at_once_and_never_while_it_waits() {
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    let prompt = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "conversation_id": SESSION,
        "generation_id": "gen-1",
    });
    assert!(!run_hook(&config, &table, 501, &prompt, None, &mut |_| {
        true
    }));
    let advisories = Advisories::one("Heads up.");
    assert_eq!(
        advisories.run(&config, &table, 501, &completed("gen-1"), true, true),
        (true, vec![json!({"followup_message": "Heads up."})])
    );
    assert_eq!(*advisories.shown.borrow(), vec![vec!["a-1".to_string()]]);
    assert!(!cli_waiting(&config));
    // The next turn's stop waits as before: nothing is pending, the
    // advisory is spent, and the wait runs out without an answer.
    let prompt = json!({
        "hook_event_name": "beforeSubmitPrompt",
        "conversation_id": SESSION,
        "generation_id": "gen-2",
    });
    assert!(!run_hook(&config, &table, 501, &prompt, None, &mut |_| {
        true
    }));
    *advisories.pending.borrow_mut() = None;
    assert_eq!(
        advisories.run(&config, &table, 501, &completed("gen-2"), true, true),
        (false, Vec::new())
    );
    assert_eq!(advisories.shown.borrow().len(), 1);
}

#[test]
fn stopped_removed_or_stale_waits_do_not_take_an_advisory() {
    for (stopping, installed, stale) in [
        (true, true, false),
        (false, false, false),
        (false, true, true),
    ] {
        let (_temp, config, table) = world();
        table.insert(501, shell(400));
        let prompt = json!({"hook_event_name":"beforeSubmitPrompt","conversation_id":SESSION,
            "generation_id":if stale { "gen-2" } else { "gen-1" }});
        run_hook(&config, &table, 501, &prompt, None, &mut |_| true);
        let advisories = Advisories::one("Heads up.");
        assert_eq!(
            advisories.run_guarded(
                &config,
                &table,
                501,
                &completed("gen-1"),
                (true, true),
                (stopping, installed)
            ),
            (false, Vec::new())
        );
        assert_eq!(advisories.asked.get(), 0);
        assert!(advisories.pending.borrow().is_some());
        assert!(advisories.shown.borrow().is_empty());
    }
}

#[test]
fn an_immediate_stale_stop_keeps_the_current_turn_advisory_untaken() {
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    for generation in ["gen-1", "gen-2"] {
        let mut prompt = completed(generation);
        prompt["hook_event_name"] = json!("beforeSubmitPrompt");
        wait::turn_seen(&config, &prompt);
    }
    let advisories = Advisories::one("Heads up.");
    assert_eq!(
        advisories.run(&config, &table, 501, &completed("gen-1"), false, true),
        (false, vec![])
    );
    assert_eq!(advisories.asked.get(), 0);
    assert!(advisories.shown.borrow().is_empty());
    assert!(
        advisories
            .run(&config, &table, 501, &completed("gen-2"), false, true)
            .0
    );
    assert_eq!(advisories.shown.borrow().len(), 1);
}

#[test]
fn an_immediate_completed_stop_without_generation_evidence_still_gets_its_advisory() {
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    let mut prompt = completed("current");
    prompt["hook_event_name"] = json!("beforeSubmitPrompt");
    wait::turn_seen(&config, &prompt);
    let mut payload = completed("unused");
    payload.as_object_mut().unwrap().remove("generation_id");
    let advisories = Advisories::one("Heads up.");
    assert!(
        advisories
            .run(&config, &table, 501, &payload, false, true)
            .0
    );
    assert_eq!(advisories.shown.borrow().len(), 1);
}

#[test]
fn cancellation_during_the_advisory_request_neither_writes_nor_acknowledges_it() {
    use std::cell::Cell;
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    let mut prompt = completed("gen-1");
    prompt["hook_event_name"] = json!("beforeSubmitPrompt");
    wait::turn_seen(&config, &prompt);
    let stopping = Cell::new(false);
    let writes = Cell::new(0);
    let acks = Cell::new(0);
    let take = |_: &str| {
        // Model cancellation arriving during the synchronous socket read.
        stopping.set(true);
        Some(crate::relay::daemon::TurnEndAdvisory {
            text: "Heads up.".into(),
            ids: vec!["a-1".into()],
        })
    };
    let shown = |_: &str, _: &[String]| acks.set(acks.get() + 1);
    let stop = || stopping.get();
    let installed = || true;
    let claiming = |claim: &mut dyn FnMut() -> Option<wait::Ended>| claim();
    let watch = wait::Watch {
        pid: 501,
        until: std::time::Instant::now() + Duration::from_secs(3),
        poll: Duration::from_millis(10),
        stopping: &stop,
        installed: &installed,
        claiming: &claiming,
    };
    assert!(!run_hook_with(
        &config,
        &table,
        501,
        &completed("gen-1"),
        Some(&watch),
        Some(&TurnEnd {
            take: &take,
            shown: &shown
        }),
        &mut |_| {
            writes.set(writes.get() + 1);
            true
        }
    ));
    assert!(stopping.get());
    assert_eq!(writes.get(), 0);
    assert_eq!(acks.get(), 0);
}

#[test]
fn an_immediate_stop_that_becomes_stale_during_take_neither_writes_nor_acknowledges() {
    use std::cell::Cell;
    let (_temp, config, table) = world();
    table.insert(501, shell(400));
    let mut prompt = completed("gen-1");
    prompt["hook_event_name"] = json!("beforeSubmitPrompt");
    wait::turn_seen(&config, &prompt);
    let writes = Cell::new(0);
    let acks = Cell::new(0);
    let take = |_: &str| {
        let mut newer = completed("gen-2");
        newer["hook_event_name"] = json!("beforeSubmitPrompt");
        wait::turn_seen(&config, &newer);
        Some(crate::relay::daemon::TurnEndAdvisory {
            text: "Heads up.".into(),
            ids: vec!["a-1".into()],
        })
    };
    let shown = |_: &str, _: &[String]| acks.set(acks.get() + 1);
    assert!(!run_hook_with(
        &config,
        &table,
        501,
        &completed("gen-1"),
        None,
        Some(&TurnEnd {
            take: &take,
            shown: &shown
        }),
        &mut |_| {
            writes.set(writes.get() + 1);
            true
        }
    ));
    assert_eq!(writes.get(), 0);
    assert_eq!(acks.get(), 0);
}

#[test]
fn unclaim_and_drain_handle_legacy_inbox_migrated_while_claimed() {
    let (_temp, config, table) = world();
    let legacy_inbox = config.inbox().parent().unwrap().join("inbox-dev.d");
    let legacy_config = config.clone().with_inbox(legacy_inbox.clone());
    let stop = completed("gen-1");

    // Stage and claim a message under the legacy `inbox-dev.d` queue.
    assert!(matches!(
        send(
            &legacy_config,
            &table,
            uid(),
            SESSION,
            "m-rollback",
            "retry me"
        ),
        InjectOutcome::Accepted(_)
    ));
    let answer = hook_answer(&legacy_config, &stop).unwrap();
    let name = answer.claimed[0].file_name().unwrap().to_os_string();
    assert!(legacy_inbox.join(inbox::CLAIMED_DIR).join(&name).is_file());

    // Simulate Dev startup migration moving `inbox-dev.d` -> `inbox.d` while
    // the claim is still open, followed by a failed hook write rolling back.
    std::fs::rename(&legacy_inbox, config.inbox()).unwrap();
    unclaim(&legacy_config, &answer.claimed);

    assert!(!legacy_inbox.exists());
    assert!(!config.inbox().join(inbox::CLAIMED_DIR).join(&name).exists());
    assert!(config.inbox().join(&name).is_file());

    // A later hook boundary delivers the restored message from `inbox.d`.
    let redelivered = hook_answer(&config, &stop).unwrap();
    assert_eq!(redelivered.output["followup_message"], "retry me");
    drain(&redelivered.claimed);
    assert_eq!(
        send(&config, &table, uid(), SESSION, "m-rollback", "retry me"),
        InjectOutcome::Delivered
    );

    // Also verify post-migration `drain` tombstones into `inbox.d/drained/`
    // without recreating `inbox-dev.d`.
    std::fs::remove_dir_all(config.inbox()).unwrap();
    assert!(matches!(
        send(
            &legacy_config,
            &table,
            uid(),
            SESSION,
            "m-drain",
            "deliver me"
        ),
        InjectOutcome::Accepted(_)
    ));
    let answer2 = hook_answer(&legacy_config, &stop).unwrap();
    let name2 = answer2.claimed[0].file_name().unwrap().to_os_string();
    std::fs::rename(&legacy_inbox, config.inbox()).unwrap();

    drain(&answer2.claimed);

    assert!(!legacy_inbox.exists());
    assert!(!config
        .inbox()
        .join(inbox::CLAIMED_DIR)
        .join(&name2)
        .exists());
    assert!(config
        .inbox()
        .join(inbox::DRAINED_DIR)
        .join(&name2)
        .is_file());
    assert_eq!(
        send(&config, &table, uid(), SESSION, "m-drain", "deliver me"),
        InjectOutcome::Delivered
    );
}
