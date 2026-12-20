use super::*;
use crate::relay::agents::SettingsExtension;
use crate::relay::process::{FakeProcess, FakeProcesses};
use serde_json::{json, Value};

const SESSION: &str = "0b9d6f1e-2c3a-4b5d-8e7f-a1b2c3d4e5f6";
const OTHER: &str = "1c8e7a2f-3d4b-4c6e-9f80-b2c3d4e5f6a7";
const HOLDER: i32 = 4242;

fn uid() -> u32 {
    crate::relay::peer::current_uid()
}

fn command_code(parent: i32, start: u64) -> FakeProcess {
    FakeProcess {
        parent,
        uid: uid(),
        start,
        executable: Some("/usr/local/bin/node".into()),
        arguments: vec!["command-code".into()],
        ..Default::default()
    }
}

/// A home with Command Code's folder, and a table where `HOLDER` is a
/// running `command-code` process.
fn fixture() -> (tempfile::TempDir, CommandCodeConfig, FakeProcesses) {
    let home = tempfile::tempdir().unwrap();
    let config = CommandCodeConfig::from_home(home.path());
    std::fs::create_dir_all(&config.home).unwrap();
    let table = FakeProcesses::default();
    table.insert(HOLDER, command_code(1, 77));
    (home, config, table)
}

fn write_record(config: &CommandCodeConfig, record: &Record) {
    crate::platform::fs::write_private(
        &config.sessions().join(format!("{}.json", record.pid)),
        &serde_json::to_vec(record).unwrap(),
    )
    .unwrap();
}

fn record(session: &str, pid: i32, start: u64) -> Record {
    Record {
        session_id: session.into(),
        pid,
        start,
        directory: Some("/work/app".into()),
    }
}

#[test]
fn session_ids_are_lowercase_uuids() {
    assert!(is_session_id(SESSION));
    assert!(!is_session_id(&SESSION.to_uppercase()));
    assert!(!is_session_id("not-a-session"));
    assert!(Target::new(SessionKind::CommandCode, SESSION).is_valid());
    assert!(!Target::new(SessionKind::CommandCode, "ses_abc").is_valid());
}

#[cfg(unix)]
#[test]
fn only_the_recorded_live_command_code_process_names_a_session() {
    let (_home, config, table) = fixture();
    write_record(&config, &record(SESSION, HOLDER, 77));
    let found = discover(&config, &table, uid());
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].target,
        Target::new(SessionKind::CommandCode, SESSION)
    );
    assert_eq!(found[0].directory.as_deref(), Some("/work/app"));
    assert!(session(&config, &table, uid(), SESSION).is_some());

    // A pid reused by another process, a process that is not Command Code,
    // another user's, and an ended one: nothing.
    table.insert(HOLDER, command_code(1, 78));
    assert!(discover(&config, &table, uid()).is_empty());
    table.insert(
        HOLDER,
        FakeProcess {
            arguments: vec!["node".into(), "server.js".into()],
            ..command_code(1, 77)
        },
    );
    assert!(discover(&config, &table, uid()).is_empty());
    table.insert(
        HOLDER,
        FakeProcess {
            uid: uid() + 1,
            ..command_code(1, 77)
        },
    );
    assert!(discover(&config, &table, uid()).is_empty());
    table.remove(HOLDER);
    assert!(discover(&config, &table, uid()).is_empty());
}

#[cfg(unix)]
#[test]
fn a_record_filed_under_another_pid_names_nothing() {
    let (_home, config, table) = fixture();
    let forged = record(SESSION, HOLDER, 77);
    crate::platform::fs::write_private(
        &config.sessions().join("999.json"),
        &serde_json::to_vec(&forged).unwrap(),
    )
    .unwrap();
    assert!(discover(&config, &table, uid()).is_empty());
}

#[cfg(unix)]
#[test]
fn a_tool_under_command_code_is_its_session_or_nobody() {
    let (_home, config, table) = fixture();
    let process = table.process(HOLDER).unwrap();
    assert!(matches!(
        caller(&config, &table, uid(), HOLDER, process),
        Some(Err(CallerMiss::Unattributed))
    ));
    write_record(&config, &record(SESSION, HOLDER, 77));
    assert!(matches!(
        caller(&config, &table, uid(), HOLDER, process),
        Some(Ok(target)) if target == Target::new(SessionKind::CommandCode, SESSION)
    ));
    // Not Command Code: the walk goes on.
    table.insert(
        7,
        FakeProcess {
            arguments: vec!["bash".into()],
            ..command_code(1, 5)
        },
    );
    let shell = table.process(7).unwrap();
    assert!(caller(&config, &table, uid(), 7, shell).is_none());
}

#[cfg(unix)]
#[test]
fn the_hook_records_the_session_of_the_command_code_process_above_it() {
    let (_home, config, table) = fixture();
    let own = std::process::id() as i32;
    // hook <- sh <- command-code
    table.insert(
        own,
        FakeProcess {
            arguments: vec!["agent-relay-node".into()],
            ..command_code(4300, 90)
        },
    );
    table.insert(
        4300,
        FakeProcess {
            arguments: vec!["/bin/sh".into(), "-c".into()],
            ..command_code(HOLDER, 80)
        },
    );
    let payload = json!({
        "session_id": SESSION,
        "hook_event_name": "SessionStart",
        "cwd": "/work/app",
    });
    register(&config, &table, &payload);
    assert_eq!(
        session(&config, &table, uid(), SESSION),
        Some(record(SESSION, HOLDER, 77))
    );
    // Resuming another session in the same process replaces the record.
    register(
        &config,
        &table,
        &json!({"session_id": OTHER, "hook_event_name": "SessionStart"}),
    );
    assert!(session(&config, &table, uid(), SESSION).is_none());
    assert_eq!(
        session(&config, &table, uid(), OTHER).map(|r| r.pid),
        Some(HOLDER)
    );
    // An invalid session id records nothing.
    register(&config, &table, &json!({"session_id": "../etc"}));
    assert!(session(&config, &table, uid(), OTHER).is_some());
}

#[cfg(unix)]
#[test]
fn a_hook_not_under_command_code_records_nothing() {
    let (_home, config, table) = fixture();
    let own = std::process::id() as i32;
    table.insert(
        own,
        FakeProcess {
            arguments: vec!["agent-relay-node".into()],
            ..command_code(1, 90)
        },
    );
    register(
        &config,
        &table,
        &json!({"session_id": SESSION, "hook_event_name": "SessionStart"}),
    );
    assert!(!config.sessions().exists());
}

#[cfg(unix)]
#[test]
fn a_message_waits_in_the_inbox_until_a_hook_shows_it_once() {
    let (_home, config, table) = fixture();
    // Not running yet: nothing is staged.
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Waiting(_)
    ));
    write_record(&config, &record(SESSION, HOLDER, 77));
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Accepted(_)
    ));
    // A retry of the same delivery converges on the staged file.
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Accepted(_)
    ));
    // Another session's hook sees nothing of it.
    let other = json!({"session_id": OTHER, "hook_event_name": "PostToolUse"});
    assert!(hook_answer(&config, &other).is_none());
    let tool = json!({"session_id": SESSION, "hook_event_name": "PostToolUse"});
    let (output, consumed) = hook_answer(&config, &tool).unwrap();
    assert_eq!(output["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    assert!(output["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .ends_with("hello"));
    crate::relay::devin::settle(&consumed);
    assert!(hook_answer(&config, &tool).is_none());
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Delivered
    ));
}

#[cfg(unix)]
#[test]
fn a_stop_blocks_with_the_message_but_never_twice_in_a_row() {
    let (_home, config, table) = fixture();
    write_record(&config, &record(SESSION, HOLDER, 77));
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-2", "turn over"),
        InjectOutcome::Accepted(_)
    ));
    let continuing = json!({"session_id": SESSION, "hook_event_name": "Stop",
        "stop_hook_active": true});
    assert!(hook_answer(&config, &continuing).is_none());
    let stop = json!({"session_id": SESSION, "hook_event_name": "Stop",
        "stop_hook_active": false});
    let (output, _) = hook_answer(&config, &stop).unwrap();
    assert_eq!(output["decision"], "block");
    assert!(output["reason"].as_str().unwrap().ends_with("turn over"));
}

#[test]
fn bad_deliveries_are_refused() {
    let (_home, config, table) = fixture();
    for (session, id, text) in [
        ("nope", "m", "hi"),
        (SESSION, "", "hi"),
        (SESSION, "m", "   "),
    ] {
        assert!(
            matches!(
                send(&config, &table, uid(), session, id, text),
                InjectOutcome::Refused(_)
            ),
            "{session} {id} {text:?}"
        );
    }
}

fn settings(config: &CommandCodeConfig) -> CommandCodeSettings {
    CommandCodeSettings::new(
        config,
        CommandCodeSettings::command_for(Path::new("/opt/Agent Relay/agent-relay-node")),
    )
}

#[cfg(unix)]
#[test]
fn hooks_go_in_without_matchers_and_come_out_leaving_the_persons_own() {
    let (_home, config, _table) = fixture();
    let own = json!({"hooks": [{"type": "command", "command": "notify-send done"}]});
    std::fs::write(
        config.settings_file(),
        serde_json::to_vec(&json!({"theme": "dark", "hooks": {"Stop": [own]}})).unwrap(),
    )
    .unwrap();
    let settings = settings(&config);
    assert_eq!(settings.get()[SETTING], false);
    settings.set(SETTING, &json!(true)).unwrap().unwrap();
    assert_eq!(settings.get()[SETTING], true);
    let written: Value =
        serde_json::from_slice(&std::fs::read(config.settings_file()).unwrap()).unwrap();
    assert_eq!(written["theme"], "dark");
    for event in HOOK_EVENTS {
        let groups = written["hooks"][event].as_array().unwrap();
        let ours: Vec<_> = groups
            .iter()
            .filter(|group| {
                group["hooks"][0]["command"]
                    .as_str()
                    .is_some_and(|command| command.ends_with(" command-code-hook"))
            })
            .collect();
        assert_eq!(ours.len(), 1, "{event}");
        assert!(ours[0].get("matcher").is_none(), "{event}");
    }
    // Turning it on again keeps one copy per event.
    settings.set(SETTING, &json!(true)).unwrap().unwrap();
    let again: Value =
        serde_json::from_slice(&std::fs::read(config.settings_file()).unwrap()).unwrap();
    assert_eq!(again, written);
    settings.set(SETTING, &json!(false)).unwrap().unwrap();
    let removed: Value =
        serde_json::from_slice(&std::fs::read(config.settings_file()).unwrap()).unwrap();
    assert_eq!(removed, json!({"theme": "dark", "hooks": {"Stop": [own]}}));
}

#[cfg(unix)]
#[test]
fn the_setting_is_offered_only_where_command_code_has_run() {
    let home = tempfile::tempdir().unwrap();
    let config = CommandCodeConfig::from_home(home.path());
    let settings = settings(&config);
    assert!(settings.get().is_empty());
    assert!(settings.refuse(SETTING, &json!(true)).is_some());
    std::fs::create_dir_all(&config.home).unwrap();
    std::fs::write(config.settings_file(), b"[1]").unwrap();
    assert!(settings.set(SETTING, &json!(true)).unwrap().is_err());
    assert_eq!(std::fs::read(config.settings_file()).unwrap(), b"[1]");
}
