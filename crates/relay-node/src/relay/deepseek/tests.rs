use super::settings::{with_block, without_block, PLUGIN_SOURCE};
use super::*;
use crate::relay::agents::SettingsExtension;
use crate::relay::process::{FakeProcess, FakeProcesses};
use serde_json::{json, Value};

const SESSION: &str = "session-0b9d6f1e-2c3a-4b5d-8e7f-a1b2c3d4e5f6";
const OTHER: &str = "session-1c8e7a2f-3d4b-4c6e-9f80-b2c3d4e5f6a7";
const HOLDER: i32 = 4242;
const HOOK: i32 = 4300;

fn uid() -> u32 {
    crate::relay::peer::current_uid()
}

fn dsh(parent: i32, start: u64) -> FakeProcess {
    FakeProcess {
        parent,
        uid: uid(),
        start,
        executable: Some("/usr/local/bin/node".into()),
        arguments: vec![
            "node".into(),
            "/usr/local/lib/node_modules/@deepseek-ai/dsh/lib/bin.js".into(),
            "tui".into(),
        ],
        ..Default::default()
    }
}

fn hook(parent: i32) -> FakeProcess {
    FakeProcess {
        arguments: vec!["agent-relay-node".into(), HOOK_SUBCOMMAND.into()],
        ..dsh(parent, 90)
    }
}

/// A home with DeepSeek Harness's folder, and a table where `HOLDER` is a
/// running harness and `HOOK` the hook its plugin started.
fn fixture() -> (tempfile::TempDir, DeepSeekConfig, FakeProcesses) {
    let home = tempfile::tempdir().unwrap();
    let config = DeepSeekConfig::from_home(home.path());
    std::fs::create_dir_all(&config.home).unwrap();
    let table = FakeProcesses::default();
    table.insert(HOLDER, dsh(1, 77));
    table.insert(HOOK, hook(HOLDER));
    (home, config, table)
}

fn write_record(config: &DeepSeekConfig, record: &Record) {
    crate::platform::fs::write_private(
        &config
            .sessions()
            .join(format!("{}.json", record.session_id)),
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

fn event(name: &str, session: &str) -> Value {
    json!({"hook_event_name": name, "session_id": session, "cwd": "/work/app", "pid": HOLDER})
}

#[test]
fn dsh_home_is_honoured_only_when_absolute_and_not_blank() {
    let home = Path::new("/home/me");
    let resolve =
        |value: Option<&str>| DeepSeekConfig::resolve(home, value.map(std::ffi::OsStr::new)).home;
    assert_eq!(resolve(None), PathBuf::from("/home/me/.dsh"));
    assert_eq!(resolve(Some("/x/dsh")), PathBuf::from("/x/dsh"));
    assert_eq!(resolve(Some("   ")), PathBuf::from("/home/me/.dsh"));
    assert_eq!(resolve(Some("relative")), PathBuf::from("/home/me/.dsh"));
}

#[test]
fn session_ids_are_what_the_inbox_accepts() {
    assert!(is_session_id(SESSION));
    assert!(is_session_id("session-schedule-ab12"));
    assert!(!is_session_id("Session-1"));
    assert!(!is_session_id("../etc"));
    assert!(Target::new(SessionKind::DeepSeek, SESSION).is_valid());
    assert!(!Target::new(SessionKind::DeepSeek, "a_b").is_valid());
}

#[test]
fn the_launcher_is_recognised_by_its_arguments() {
    let table = FakeProcesses::default();
    table.insert(10, dsh(1, 1));
    table.insert(
        11,
        FakeProcess {
            arguments: vec!["/home/me/.npm/bin/dsh".into(), "web".into()],
            ..dsh(1, 1)
        },
    );
    table.insert(
        12,
        FakeProcess {
            arguments: vec!["node".into(), "server.js".into()],
            ..dsh(1, 1)
        },
    );
    assert!(is_dsh_process(&table, 10));
    assert!(is_dsh_process(&table, 11));
    assert!(!is_dsh_process(&table, 12));
}

#[cfg(unix)]
#[test]
fn the_hook_records_and_ends_the_session_its_parent_holds() {
    let (_home, config, table) = fixture();
    register_from(&config, &table, HOOK, &event(SESSION_START, SESSION));
    assert_eq!(
        session(&config, &table, uid(), SESSION),
        Some(record(SESSION, HOLDER, 77))
    );
    // A second session in the same process is recorded beside it.
    register_from(&config, &table, HOOK, &event(SESSION_START, OTHER));
    assert_eq!(records(&config, &table, uid()).len(), 2);
    register_from(&config, &table, HOOK, &event(SESSION_END, SESSION));
    assert!(session(&config, &table, uid(), SESSION).is_none());
    assert!(session(&config, &table, uid(), OTHER).is_some());
    // Another process's end does not take a record out.
    table.insert(5000, dsh(1, 50));
    table.insert(5001, hook(5000));
    let foreign = json!({"hook_event_name": SESSION_END, "session_id": OTHER, "pid": 5000});
    register_from(&config, &table, 5001, &foreign);
    assert!(session(&config, &table, uid(), OTHER).is_some());
}

#[cfg(unix)]
#[test]
fn a_hook_whose_parent_is_not_the_named_process_records_nothing() {
    let (_home, config, table) = fixture();
    let mut payload = event(SESSION_START, SESSION);
    payload["pid"] = json!(HOLDER + 1);
    register_from(&config, &table, HOOK, &payload);
    payload.as_object_mut().unwrap().remove("pid");
    register_from(&config, &table, HOOK, &payload);
    // A bad session id or event records nothing either.
    register_from(&config, &table, HOOK, &event(SESSION_START, "../etc"));
    register_from(&config, &table, HOOK, &event(DELIVER, SESSION));
    assert!(records(&config, &table, uid()).is_empty());
}

#[cfg(unix)]
#[test]
fn only_a_live_recorded_process_names_a_session() {
    let (_home, config, table) = fixture();
    write_record(&config, &record(SESSION, HOLDER, 77));
    let found = discover(&config, &table, uid());
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].target, Target::new(SessionKind::DeepSeek, SESSION));
    assert_eq!(found[0].directory.as_deref(), Some("/work/app"));
    // A reused pid, another user's process and an ended one: nothing.
    table.insert(HOLDER, dsh(1, 78));
    assert!(discover(&config, &table, uid()).is_empty());
    table.insert(
        HOLDER,
        FakeProcess {
            uid: uid() + 1,
            ..dsh(1, 77)
        },
    );
    assert!(discover(&config, &table, uid()).is_empty());
    table.remove(HOLDER);
    assert!(discover(&config, &table, uid()).is_empty());
}

#[cfg(unix)]
#[test]
fn a_record_filed_under_another_session_names_nothing() {
    let (_home, config, table) = fixture();
    crate::platform::fs::write_private(
        &config.sessions().join(format!("{OTHER}.json")),
        &serde_json::to_vec(&record(SESSION, HOLDER, 77)).unwrap(),
    )
    .unwrap();
    assert!(discover(&config, &table, uid()).is_empty());
    assert!(session(&config, &table, uid(), SESSION).is_none());
    assert!(session(&config, &table, uid(), OTHER).is_none());
}

#[cfg(unix)]
#[test]
fn a_tool_under_dsh_is_its_one_session_or_nobody() {
    let (_home, config, table) = fixture();
    let process = table.process(HOLDER).unwrap();
    // DeepSeek Harness with nothing on the relay: nobody, and the walk stops.
    assert!(matches!(
        caller(&config, &table, uid(), HOLDER, process),
        Some(Err(CallerMiss::Unattributed))
    ));
    write_record(&config, &record(SESSION, HOLDER, 77));
    assert!(matches!(
        caller(&config, &table, uid(), HOLDER, process),
        Some(Ok(target)) if target == Target::new(SessionKind::DeepSeek, SESSION)
    ));
    // Two sessions in one process: it cannot say which.
    write_record(&config, &record(OTHER, HOLDER, 77));
    assert!(matches!(
        caller(&config, &table, uid(), HOLDER, process),
        Some(Err(CallerMiss::Unattributed))
    ));
    // Not DeepSeek Harness: the walk goes on.
    table.insert(
        7,
        FakeProcess {
            arguments: vec!["bash".into()],
            ..dsh(1, 5)
        },
    );
    let shell = table.process(7).unwrap();
    assert!(caller(&config, &table, uid(), 7, shell).is_none());
}

#[cfg(unix)]
#[test]
fn a_message_waits_in_the_inbox_until_the_plugin_takes_it_once() {
    let (_home, config, table) = fixture();
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Waiting(_)
    ));
    write_record(&config, &record(SESSION, HOLDER, 77));
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Accepted(_)
    ));
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Accepted(_)
    ));
    // The staged file is what the plugin watches for.
    let staged: Vec<String> = std::fs::read_dir(config.inbox())
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(&format!("{SESSION}.")) && name.ends_with(".msg"))
        .collect();
    assert_eq!(staged.len(), 1);
    // Only `Deliver` for that session claims it.
    assert!(hook_answer(&config, &event(DELIVER, OTHER)).is_none());
    assert!(hook_answer(&config, &event(SESSION_START, SESSION)).is_none());
    let (output, consumed) = hook_answer(&config, &event(DELIVER, SESSION)).unwrap();
    let text = output["text"].as_str().unwrap();
    assert!(text.starts_with("[via Agent Relay"));
    assert!(text.ends_with("hello"));
    crate::relay::devin::settle(&consumed);
    assert!(hook_answer(&config, &event(DELIVER, SESSION)).is_none());
    assert!(matches!(
        send(&config, &table, uid(), SESSION, "m-1", "hello"),
        InjectOutcome::Delivered
    ));
}

#[test]
fn bad_deliveries_are_refused() {
    let (_home, config, table) = fixture();
    for (session, id, text) in [
        ("No_pe", "m", "hi"),
        (SESSION, "", "hi"),
        (SESSION, "m", "  "),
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

#[test]
fn the_block_goes_into_every_shape_of_patch_list_and_comes_out_cleanly() {
    let block = "# >>> agent-relay sessions (Agent Relay) >>>\n- insert: []\n# <<< agent-relay sessions (Agent Relay) <<<\n";
    // Empty, comments only, an empty list and a list of entries.
    assert_eq!(with_block("", block).unwrap(), block);
    assert_eq!(
        with_block("# mine\n", block).unwrap(),
        format!("# mine\n{block}")
    );
    assert_eq!(with_block("[]\n", block).unwrap(), block);
    assert_eq!(
        with_block("# mine\n[]\n", block).unwrap(),
        format!("# mine\n\n{block}")
    );
    let list = "- insert:\n    - id: other\n      name: x\n";
    let with = with_block(list, block).unwrap();
    assert_eq!(with, format!("{list}\n{block}"));
    // Replacing keeps everything else byte for byte.
    let replaced = with_block(&with, &block.replace("[]", "[ ]")).unwrap();
    assert_eq!(replaced, format!("{list}\n{}", block.replace("[]", "[ ]")));
    // Removing gives the person's file back.
    assert_eq!(without_block(&with), list);
    assert_eq!(without_block(block), "");
    assert_eq!(without_block(&format!("# mine\n\n{block}")), "# mine\n[]\n");
    assert_eq!(without_block(list), list);
    // A file that is not a list is refused.
    assert!(with_block("profiles:\n  web: {}\n", block).is_err());
}

#[test]
fn the_block_keeps_crlf_line_endings() {
    let settings_home = tempfile::tempdir().unwrap();
    let config = DeepSeekConfig::from_home(settings_home.path());
    std::fs::create_dir_all(&config.home).unwrap();
    std::fs::write(config.patch_file(), "- insert:\r\n    - id: other\r\n").unwrap();
    let settings = DeepSeekSettings::new(&config, "/opt/relay/agent-relay-node".into());
    if platform::SUPPORTED {
        settings.set(SETTING, &json!(true)).unwrap().unwrap();
        let text = std::fs::read_to_string(config.patch_file()).unwrap();
        assert!(!text.replace("\r\n", "").contains('\n'));
    }
}

#[cfg(unix)]
#[test]
fn the_setting_installs_the_plugin_and_takes_it_out_leaving_the_persons_patches() {
    let (_home, config, _table) = fixture();
    let own = "# my patches\n- insert:\n    - id: mine\n      name: '@me/plugin'\n";
    std::fs::write(config.patch_file(), own).unwrap();
    let settings = DeepSeekSettings::new(&config, "/opt/Agent Relay/agent-relay-node".into());
    assert_eq!(settings.get()[SETTING], false);
    settings.set(SETTING, &json!(true)).unwrap().unwrap();
    assert_eq!(settings.get()[SETTING], true);
    assert_eq!(
        std::fs::read_to_string(config.plugin_file()).unwrap(),
        PLUGIN_SOURCE
    );
    let text = std::fs::read_to_string(config.patch_file()).unwrap();
    assert!(text.starts_with(own));
    let plugin = config.plugin_file().display().to_string();
    let home = config.home.display().to_string();
    let inbox = config.inbox().display().to_string();
    for line in [
        "    - id: agent-relay-sessions".to_string(),
        format!("      name: '{plugin}'"),
        "        command: '/opt/Agent Relay/agent-relay-node'".to_string(),
        "          - 'deepseek-hook'".to_string(),
        "          - '--home'".to_string(),
        format!("          - '{home}'"),
        format!("        inbox: '{inbox}'"),
    ] {
        assert!(
            text.lines().any(|l| l == line),
            "missing {line:?} in\n{text}"
        );
    }
    // Turning it on again changes nothing.
    settings.set(SETTING, &json!(true)).unwrap().unwrap();
    assert_eq!(std::fs::read_to_string(config.patch_file()).unwrap(), text);
    settings.set(SETTING, &json!(false)).unwrap().unwrap();
    assert_eq!(settings.get()[SETTING], false);
    assert_eq!(std::fs::read_to_string(config.patch_file()).unwrap(), own);
    assert!(!config.plugin_file().exists());
}

#[cfg(unix)]
#[test]
fn refresh_updates_an_older_plugin_and_installs_nothing_when_off() {
    let (_home, config, _table) = fixture();
    let settings = DeepSeekSettings::new(&config, "/opt/relay/agent-relay-node".into());
    settings.refresh().unwrap();
    assert!(!config.plugin_file().exists());
    assert!(!config.patch_file().exists());
    settings.set(SETTING, &json!(true)).unwrap().unwrap();
    std::fs::write(config.plugin_file(), "// older\n").unwrap();
    settings.refresh().unwrap();
    assert_eq!(
        std::fs::read_to_string(config.plugin_file()).unwrap(),
        PLUGIN_SOURCE
    );
}

#[test]
fn the_setting_is_offered_only_where_dsh_has_run() {
    let home = tempfile::tempdir().unwrap();
    let config = DeepSeekConfig::from_home(home.path());
    let settings = DeepSeekSettings::new(&config, "/opt/relay/agent-relay-node".into());
    assert!(settings.get().is_empty());
    assert!(settings.set(SETTING, &json!(true)).unwrap().is_err());
    assert!(settings.set("other", &json!(true)).is_none());
}
