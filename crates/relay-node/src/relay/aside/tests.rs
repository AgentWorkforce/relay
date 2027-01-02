//! A fake `aside`, a fake process table and a database of Aside's shape:
//! nothing here starts or reads the real browser.
use super::*;
use crate::relay::process::{FakeProcess, FakeProcesses};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::time::Instant;

const UID: u32 = 501;
const DAEMON: i32 = 40;
const CHAT: &str = "yowN_0123-abcdeF";
const MESSAGE: &str = "msg-1";
const PROFILE: &str = "0f0e0d0c-0b0a-4908-8706-050403020100";

struct World {
    _home: tempfile::TempDir,
    config: AsideConfig,
    table: FakeProcesses,
    db: Connection,
    log: PathBuf,
}

fn text() -> String {
    let reference = MessageRef::of(MESSAGE);
    format!(
        "[via Agent Relay — from @a · message {MESSAGE} · ref {reference}]\nhello $(touch x)\n\
         [end of Agent Relay message · ref {reference}]"
    )
}

fn world() -> World {
    world_on(Platform::MacOs)
}

fn world_on(platform: Platform) -> World {
    let home = tempfile::tempdir().unwrap();
    let mut config = AsideConfig::on(platform, &|_| None, home.path());
    config.journal = Some(home.path().join("journal"));
    config.cli_files = vec![home.path().join("bin/aside")];
    config.timeout = Duration::from_secs(10);
    let account = config.state.join("u/0");
    std::fs::create_dir_all(&account).unwrap();
    std::fs::create_dir_all(home.path().join("bin")).unwrap();
    let db = Connection::open(account.join("state.db")).unwrap();
    db.execute_batch(super::program_tests::SCHEMA).unwrap();
    let world = World {
        table: FakeProcesses::default(),
        log: home.path().join("log"),
        config,
        db,
        _home: home,
    };
    world.chat(CHAT, "new-tab");
    world
        .db
        .execute(
            "UPDATE sessions SET browser_binding = ?1",
            [json!({"profileId": PROFILE}).to_string()],
        )
        .unwrap();
    world.cli("exit 0");
    world.open_aside();
    world
}

impl World {
    fn chat(&self, id: &str, source: &str) {
        self.db
            .execute(
                "INSERT INTO sessions (id, title, trigger) VALUES (?1, 'Plan a trip', ?2)",
                [id, &json!({"type": "user", "source": source}).to_string()],
            )
            .unwrap();
    }

    /// A fake `aside` that logs its arguments and then does `body`.
    fn cli(&self, body: &str) {
        let program = &self.config.cli_files[0];
        let script = format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{log}'; done\n\
             echo -- >> '{log}.runs'\n{body}\n",
            log = self.log.display()
        );
        std::fs::write(program, script).unwrap();
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn runs(&self) -> usize {
        std::fs::read_to_string(format!("{}.runs", self.log.display()))
            .map_or(0, |log| log.lines().count())
    }

    fn daemon_path(&self) -> PathBuf {
        match self.config.platform {
            // Its name and place there are not known for sure.
            Platform::Windows => "/Users/me/AppData/Local/Aside/somewhere/daemon.exe".into(),
            _ => self
                .config
                .daemons
                .join("mac-arm64/1/Aside Daemon.app/Contents/MacOS/aside-daemon"),
        }
    }

    fn open_aside(&self) {
        let executable = self.daemon_path();
        self.table
            .trusted_aside
            .lock()
            .unwrap()
            .insert(executable.clone());
        self.table.insert(
            DAEMON,
            FakeProcess {
                parent: 1,
                uid: UID,
                start: 7,
                executable: Some(executable),
                tcp_listeners: vec![(HOST.into(), PORT)],
                ..Default::default()
            },
        );
    }

    /// The person allows a message for `CHAT` to open Aside.
    fn may_open(&self) {
        self.config.opener.allow(Arc::new(|id| id == CHAT));
    }

    /// Waits for a start of Aside to end, and answers how many were made.
    fn opened(&self) -> usize {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.config.opener.opening() {
            assert!(Instant::now() < deadline, "the start never ended");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .matches("account\nlist\n--json\n")
            .count()
    }

    fn send(&self) -> InjectOutcome {
        send(&self.config, &self.table, UID, CHAT, MESSAGE, &text())
    }

    fn queued(&self, text: &str) {
        self.db
            .execute(
                "UPDATE sessions SET queued_messages = ?1",
                [json!([{"role": "user", "content": text}]).to_string()],
            )
            .unwrap();
    }

    fn turn(&self, user: Value, assistant: Value, finished: bool, aborted: bool) {
        let now = chrono::Utc::now().timestamp();
        self.db
            .execute(
                "INSERT INTO session_turns (session_id, user_message, final_assistant_message, \
                 started_at, finished_at, aborted_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    CHAT,
                    user.to_string(),
                    assistant.to_string(),
                    now,
                    finished.then_some(now),
                    aborted.then_some(now)
                ],
            )
            .unwrap();
    }

    fn present(&self, id: &str) -> bool {
        present(&self.config, &self.table, UID, &[id]).contains(id)
    }

    fn in_turn(&self, id: &str) -> Option<bool> {
        in_turn(&self.config, &self.table, UID, &[id])
            .get(id)
            .copied()
    }

    fn archived(&self, id: &str) -> bool {
        archived(&self.config, &[id]).contains(id)
    }

    /// Makes `change` right after the next look at whether Aside's daemon
    /// runs.
    fn after_look(&self, change: impl FnOnce(&FakeProcesses) + Send + 'static) {
        *self.table.after_aside_check.lock().unwrap() = Some(Box::new(change));
    }

    fn answer(&self) -> Option<String> {
        final_answer(&self.config, CHAT, &MessageRef::of(MESSAGE))
    }

    fn discovered(&self) -> Option<Vec<String>> {
        Some(
            discover(&self.config, &self.table, UID)?
                .into_iter()
                .map(|row| row.target.id)
                .collect(),
        )
    }
}

fn user(text: &str) -> Value {
    json!([{"role": "system-message", "content": "context"},
           {"role": "user", "content": [{"type": "text", "text": text}]}])
}

fn assistant(text: &str) -> Value {
    json!([{"role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": text}]}])
}

#[test]
fn only_chats_the_person_started_are_listed_and_only_while_aside_runs() {
    let world = world();
    world.chat("sidepanel-chat", "sidepanel");
    world.chat("cli-run", "cli");
    world.chat("unknown-source", "someday");
    for (id, change) in [
        ("child-chat", "parent_id = 'other'"),
        ("private-chat", "incognito = 1"),
        ("throwaway", "ephemeral = 1"),
        ("archived-chat", "archived_at = 1"),
        (
            "routine-chat",
            "trigger = '{\"type\":\"routine\",\"source\":\"new-tab\"}'",
        ),
        ("no-trigger", "trigger = NULL"),
    ] {
        world.chat(id, "new-tab");
        world
            .db
            .execute(&format!("UPDATE sessions SET {change} WHERE id = ?1"), [id])
            .unwrap();
        assert!(
            session(&world.config, &world.table, UID, id).is_none(),
            "{id}"
        );
    }
    let mut found = world.discovered().unwrap();
    found.sort();
    assert_eq!(found, ["sidepanel-chat", CHAT]);
    let row = session(&world.config, &world.table, UID, CHAT).unwrap();
    assert!(row.live);
    assert_eq!(row.title, "Plan a trip");
    assert!(row.target.is_valid());
    assert!(world.archived("archived-chat"));
    assert!(!world.archived(CHAT));

    let on_relay = |id: &str| world.present(id);
    assert!(on_relay(CHAT));
    assert!(!on_relay("archived-chat") && !on_relay("gone-chat"));
    world.table.remove(DAEMON);
    assert!(!world.present(CHAT));
    assert_eq!(world.discovered(), Some(Vec::new()));
    assert_eq!(world.runs(), 0, "listing runs nothing");
}

#[test]
fn background_chats_never_crowd_out_the_persons_own() {
    let world = world();
    for n in 0..=MAX_LISTED {
        let id = format!("background-{n}");
        world.chat(&id, "cli");
        world
            .db
            .execute(
                "UPDATE sessions SET updated_at = 1897978840 WHERE id = ?1",
                [&id],
            )
            .unwrap();
    }
    assert_eq!(world.discovered(), Some(vec![CHAT.to_string()]));
}

#[test]
fn accounts_that_cannot_be_read_make_a_message_wait() {
    let world = world();
    let accounts = world.config.state.join("u");
    let mode = |mode| {
        std::fs::set_permissions(&accounts, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o000);
    let readable = std::fs::read_dir(&accounts).is_ok(); // As root.
    let (found, sent) = (world.discovered(), world.send());
    mode(0o755);
    if !readable {
        assert_eq!(found, None);
        assert!(matches!(sent, InjectOutcome::Waiting(_)), "{sent:?}");
        assert_eq!(world.runs(), 0);
    }
}

#[test]
fn a_changed_schema_is_unknown_rather_than_empty() {
    let world = world();
    world
        .db
        .execute_batch("ALTER TABLE sessions RENAME COLUMN incognito TO private")
        .unwrap();
    assert_eq!(world.discovered(), None);
    assert!(
        world.present(CHAT),
        "a chat on the relay does not end because it cannot be read"
    );
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert_eq!(world.runs(), 0);
}

#[test]
fn only_this_users_signed_daemon_in_its_own_place_counts_as_aside() {
    let world = world();
    let daemon = world.table.process_record(DAEMON).unwrap();
    let elsewhere = PathBuf::from("/tmp/aside-daemon");
    world
        .table
        .trusted_aside
        .lock()
        .unwrap()
        .insert(elsewhere.clone());
    for impostor in [
        FakeProcess {
            uid: UID + 1,
            ..daemon.clone()
        },
        FakeProcess {
            zombie: true,
            ..daemon.clone()
        },
        FakeProcess {
            executable: Some(elsewhere),
            ..daemon.clone()
        },
        // In the right place, not Aside's signature.
        FakeProcess {
            executable: Some(world.config.daemons.join("x/2/aside-daemon")),
            ..daemon.clone()
        },
        // Only its argv says so.
        FakeProcess {
            executable: Some("/usr/bin/python3".into()),
            arguments: vec!["Aside Daemon".into()],
            ..daemon.clone()
        },
    ] {
        world.table.insert(DAEMON, impostor);
        assert_eq!(world.discovered(), Some(Vec::new()));
        assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    }
    assert_eq!(world.runs(), 0, "nothing may open Aside");
}

#[test]
fn an_idle_chat_takes_the_message_as_a_turn_once() {
    let world = world();
    world.turn(user(&text()), Value::Null, false, false);
    assert_eq!(world.send(), InjectOutcome::Delivered);
    assert_eq!(world.send(), InjectOutcome::Delivered);
    assert_eq!(world.runs(), 1);
    // One argument each: the message's own text is never a shell's or an
    // option.
    assert_eq!(
        std::fs::read_to_string(&world.log).unwrap(),
        format!(
            "session\nqueue\n--host\nlocal\n--account\nu0:{PROFILE}\n--json\n--\n{CHAT}\n{}\n",
            text()
        )
    );
    let receipt = std::fs::read_dir(world.config.journal.as_ref().unwrap())
        .unwrap()
        .flatten()
        .next()
        .unwrap();
    assert_eq!(
        receipt.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!std::fs::read_to_string(receipt.path())
        .unwrap()
        .contains("hello"));
}

#[test]
fn a_busy_chat_keeps_the_message_queued_until_its_turn() {
    let world = world();
    world.queued(&text());
    assert!(matches!(world.send(), InjectOutcome::WaitingForTurn(_)));
    // Aside closing meanwhile changes nothing: it is only looked for.
    world.table.remove(DAEMON);
    assert!(matches!(world.send(), InjectOutcome::WaitingForTurn(_)));
    world.queued("something else");
    assert!(matches!(world.send(), InjectOutcome::Accepted(_)));
    world.turn(user(&text()), Value::Null, false, false);
    assert_eq!(world.send(), InjectOutcome::Delivered);
    assert_eq!(world.runs(), 1);
}

#[test]
fn a_message_taken_out_of_the_queue_is_never_sent_again() {
    let world = world();
    assert!(matches!(world.send(), InjectOutcome::Accepted(_)));
    let path = std::fs::read_dir(world.config.journal.as_ref().unwrap())
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    let mut entry: journal::Entry = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    entry.at -= 1_000;
    std::fs::write(&path, serde_json::to_vec(&entry).unwrap()).unwrap();
    assert!(matches!(world.send(), InjectOutcome::InDoubt(_)));
    assert_eq!(world.runs(), 1);
}

#[test]
fn an_unclear_end_is_settled_by_looking_and_otherwise_in_doubt() {
    // It failed after the daemon had the message.
    let taken = world();
    taken.cli("echo 'Error: connection lost' >&2; exit 1");
    taken.queued(&text());
    assert!(matches!(taken.send(), InjectOutcome::WaitingForTurn(_)));
    assert_eq!(taken.runs(), 1);

    // It never came back.
    let mut hung = world();
    // Long enough for the program to start and log its run on a busy machine.
    hung.config.timeout = Duration::from_secs(3);
    hung.cli("sleep 60");
    assert!(matches!(hung.send(), InjectOutcome::InDoubt(_)));
    assert!(matches!(hung.send(), InjectOutcome::InDoubt(_)));
    assert_eq!(hung.runs(), 1);
    // Seen later, it was delivered after all.
    hung.turn(user(&text()), Value::Null, false, false);
    assert_eq!(hung.send(), InjectOutcome::Delivered);
    assert_eq!(hung.runs(), 1);
}

#[test]
fn a_receipt_that_cannot_be_read_never_sends() {
    let world = world();
    assert!(matches!(world.send(), InjectOutcome::Accepted(_)));
    let path = std::fs::read_dir(world.config.journal.as_ref().unwrap())
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    for body in ["{", ""] {
        std::fs::write(&path, body).unwrap();
        assert!(
            matches!(world.send(), InjectOutcome::InDoubt(_)),
            "{body:?}"
        );
    }
    assert_eq!(world.runs(), 1);
}

#[test]
fn a_command_that_certainly_sent_nothing_may_run_again() {
    let world = world();
    for (said, refused) in [
        ("Error: Aside isn't running on this machine", false),
        ("Aside didn't finish starting within 60s", false),
        ("Error: Session not found", false),
        ("Error: Unknown command 'queue'", true),
    ] {
        world.cli(&format!("echo \"{said}\" >&2; exit 1"));
        let outcome = world.send();
        match refused {
            true => assert!(matches!(outcome, InjectOutcome::Refused(_)), "{outcome:?}"),
            false => assert!(matches!(outcome, InjectOutcome::Waiting(_)), "{outcome:?}"),
        }
    }
    assert_eq!(world.runs(), 4);
    world.cli("exit 0");
    world.queued(&text());
    assert!(matches!(world.send(), InjectOutcome::WaitingForTurn(_)));
}

#[test]
fn a_message_waits_for_aside_and_its_command_line_tool() {
    let world = world();
    std::fs::remove_file(&world.config.cli_files[0]).unwrap();
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    world.cli("exit 0");
    world.table.remove(DAEMON);
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert_eq!(world.runs(), 0);
    world.open_aside();
    world.queued(&text());
    assert!(matches!(world.send(), InjectOutcome::WaitingForTurn(_)));
}

#[test]
fn chats_that_are_not_the_persons_are_refused() {
    for change in [
        "incognito = 1",
        "ephemeral = 1",
        "parent_id = 'x'",
        "archived_at = 1",
        "id = 'gone'",
    ] {
        let world = world();
        world
            .db
            .execute(&format!("UPDATE sessions SET {change}"), [])
            .unwrap();
        assert!(
            matches!(world.send(), InjectOutcome::Refused(_)),
            "{change}"
        );
        assert_eq!(world.runs(), 0);
    }
}

#[test]
fn linux_says_aside_has_no_browser_there_and_never_runs_it() {
    let world = world_on(Platform::Linux);
    world.may_open();
    let InjectOutcome::Refused(reason) = world.send() else {
        panic!("not refused");
    };
    assert!(reason.contains("no browser for Linux"), "{reason}");
    assert_eq!(world.discovered(), Some(Vec::new()));
    assert!(!world.present(CHAT));
    assert_eq!(world.runs(), 0);
}

#[test]
fn windows_knows_the_daemon_by_its_signature_and_the_address_it_holds() {
    let world = world_on(Platform::Windows);
    assert_eq!(world.discovered(), Some(vec![CHAT.to_string()]));
    world.queued(&text());
    assert!(matches!(world.send(), InjectOutcome::WaitingForTurn(_)));
    // A bridge is proved against that same daemon.
    world.turn(user("do it"), Value::Null, false, false);
    world
        .db
        .execute("UPDATE sessions SET status = 'running'", [])
        .unwrap();
    world.table.insert(BRIDGE, child_of(DAEMON));
    assert!(world.claims(BRIDGE, CHAT));
    assert!(Platform::Windows.looks_like_daemon(&world.table, DAEMON));

    let daemon = world.table.process_record(DAEMON).unwrap();
    for impostor in [
        // Another program Aside signs, its command-line tool say.
        FakeProcess {
            tcp_listeners: Vec::new(),
            ..daemon.clone()
        },
        // Something else on that address, whatever its name.
        FakeProcess {
            executable: Some("/tmp/aside-daemon.exe".into()),
            ..daemon.clone()
        },
        FakeProcess {
            uid: UID + 1,
            ..daemon.clone()
        },
    ] {
        world.table.insert(DAEMON, impostor);
        assert_eq!(world.discovered(), Some(Vec::new()));
        assert!(!world.claims(BRIDGE, CHAT));
    }
}

#[test]
fn a_message_never_opens_aside_unless_the_person_allows_it_for_that_chat() {
    let world = world();
    world.table.remove(DAEMON);
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert!(!world.present(CHAT));
    // Allowed, but not for this chat: it is not on the relay.
    world
        .config
        .opener
        .allow(Arc::new(|id| id == "another-chat"));
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert!(!world.present(CHAT));
    assert_eq!((world.opened(), world.runs()), (0, 0));
}

#[test]
fn an_allowed_message_opens_aside_once_and_is_then_handed_over() {
    let world = world();
    world.table.remove(DAEMON);
    world.may_open();
    // Its messages are read while Aside is closed; looking opens nothing.
    assert!(world.present(CHAT));
    assert_eq!(world.discovered(), Some(Vec::new()));
    assert!(session(&world.config, &world.table, UID, CHAT).is_none());
    assert_eq!((world.opened(), world.runs()), (0, 0));

    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert_eq!((world.opened(), world.runs()), (1, 1));
    assert!(
        !world.config.journal.as_ref().unwrap().exists(),
        "opening is no hand-over"
    );
    world.open_aside();
    world.queued(&text());
    assert!(matches!(world.send(), InjectOutcome::WaitingForTurn(_)));
    assert_eq!((world.opened(), world.runs()), (1, 2));
}

#[test]
fn an_aside_that_does_not_come_up_is_not_opened_for_every_message() {
    let world = world();
    world.table.remove(DAEMON);
    world.may_open();
    world.cli("echo \"Aside didn't finish starting within 60s\" >&2; exit 1");
    let send = |message: &str| send(&world.config, &world.table, UID, CHAT, message, &text());
    let minutes = |n: u64| world.config.opener.skip(Duration::from_secs(n * 60));
    for message in ["one", "two", "three", "one"] {
        assert!(matches!(send(message), InjectOutcome::Waiting(_)));
        assert_eq!(world.opened(), 1);
    }
    // Each further try waits longer: 15 minutes, 1 hour, 4 hours, 4 hours.
    for (pause, tries) in [(15, 2), (60, 3), (240, 4), (240, 5)] {
        minutes(pause - 1);
        send("one");
        assert_eq!(world.opened(), tries - 1);
        minutes(1);
        send("one");
        send("two");
        assert_eq!(world.opened(), tries);
    }
    // Aside ran and was quit: the next start is a first one again, but not
    // straight away.
    world.open_aside();
    world.cli("exit 0");
    world.queued(&text());
    assert!(matches!(send("one"), InjectOutcome::WaitingForTurn(_)));
    world.table.remove(DAEMON);
    send("two");
    assert_eq!(world.opened(), 5);
    minutes(15);
    send("two");
    assert_eq!(world.opened(), 6);
}

#[test]
fn a_start_that_hangs_is_ended_and_leaves_the_message_waiting() {
    let mut world = world();
    world.table.remove(DAEMON);
    world.may_open();
    // Long enough for the program to start and log its run on a busy machine.
    world.config.timeout = Duration::from_secs(3);
    world.cli("sleep 60");
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert_eq!(world.opened(), 1);
    // Unlike a hand-over that hangs, nothing is in doubt.
    world.open_aside();
    world.cli("exit 0");
    world.queued(&text());
    assert!(matches!(world.send(), InjectOutcome::WaitingForTurn(_)));
}

#[test]
fn a_message_that_would_not_be_taken_opens_nothing() {
    for change in ["archived_at = 1", "incognito = 1", "id = 'gone'"] {
        let world = world();
        world.table.remove(DAEMON);
        world.may_open();
        world
            .db
            .execute(&format!("UPDATE sessions SET {change}"), [])
            .unwrap();
        assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
        assert!(!world.present(CHAT), "{change}");
        assert_eq!((world.opened(), world.runs()), (0, 0), "{change}");
    }
    // Nor does an automated notice, which is nobody's message.
    let world = world();
    world.table.remove(DAEMON);
    world.may_open();
    let notice = crate::relay::local_notices::provider_key("budget-1").unwrap();
    let outcome = send(&world.config, &world.table, UID, CHAT, &notice, &text());
    assert!(matches!(outcome, InjectOutcome::Waiting(_)));
    assert_eq!(world.opened(), 0);
}

#[test]
fn a_daemon_that_is_not_answering_yet_is_left_to_start() {
    let world = world();
    let daemon = world.table.process_record(DAEMON).unwrap();
    world.table.insert(
        DAEMON,
        FakeProcess {
            tcp_listeners: Vec::new(),
            ..daemon
        },
    );
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert_eq!(world.runs(), 0);
}

#[test]
fn a_command_that_went_on_after_opening_aside_may_have_sent() {
    let world = world();
    world.cli(
        "echo \"Aside isn't running. Opening it in the background...\" >&2\n\
         echo 'Error: connection lost' >&2; exit 1",
    );
    assert!(matches!(world.send(), InjectOutcome::InDoubt(_)));
    assert!(matches!(world.send(), InjectOutcome::InDoubt(_)));
    assert_eq!(world.runs(), 1);
}

#[test]
fn ids_that_could_be_options_or_paths_are_not_ids() {
    assert!(is_session_id(CHAT));
    for id in ["", "abc", "-host-local", "a/../b", "a b c d", "ab%cd"] {
        assert!(!is_session_id(id), "{id}");
    }
}

#[test]
fn the_answer_is_the_finished_turn_that_carried_the_message() {
    let world = world();
    world.turn(
        user("an earlier question"),
        assistant("not this"),
        true,
        false,
    );
    assert_eq!(world.answer(), None);
    world.turn(user(&text()), assistant("  The answer  "), true, false);
    world.turn(user("a later question"), assistant("nor this"), true, false);
    assert_eq!(world.answer().as_deref(), Some("The answer"));
}

#[test]
fn no_answer_from_a_turn_that_is_open_stopped_shared_or_unfamiliar() {
    let two = json!([{"role": "user", "content": text()}, {"role": "user", "content": "and me"}]);
    let quoted = user(&format!("look at this: {}", text()));
    let unfinished = json!([{"role": "assistant", "stopReason": "toolUse",
        "content": [{"type": "text", "text": "let me look"}]}]);
    let odd = json!([{"role": "assistant", "stopReason": "stop",
        "content": [{"type": "hologram", "text": "x"}]}]);
    for (name, user, assistant, finished, aborted) in [
        ("open", user(&text()), assistant("partial"), false, false),
        ("stopped", user(&text()), assistant("partial"), true, true),
        ("two messages", two, assistant("mixed"), true, false),
        ("quoted", quoted, assistant("other"), true, false),
        ("tool call", user(&text()), unfinished, true, false),
        ("new block", user(&text()), odd, true, false),
        ("nothing", user(&text()), Value::Null, true, false),
        ("empty", user(&text()), assistant("  "), true, false),
    ] {
        let world = world();
        world.turn(user, assistant, finished, aborted);
        assert_eq!(world.answer(), None, "{name}");
    }
    let steered = world();
    steered.turn(user(&text()), assistant("steered"), true, false);
    steered
        .db
        .execute("UPDATE session_turns SET steering_messages = '[{}]'", [])
        .unwrap();
    assert_eq!(steered.answer(), None);
}

const BRIDGE: i32 = 50;

/// The chat has a turn running, and the daemon started a bridge.
fn bridged() -> World {
    let world = world();
    world.turn(user("do it"), Value::Null, false, false);
    world
        .db
        .execute("UPDATE sessions SET status = 'running'", [])
        .unwrap();
    world.table.insert(BRIDGE, child_of(DAEMON));
    world
}

fn child_of(parent: i32) -> FakeProcess {
    FakeProcess {
        parent,
        uid: UID,
        start: 9,
        executable: Some("/opt/agent-relay-probe".into()),
        ..Default::default()
    }
}

impl World {
    fn claims(&self, pid: i32, id: &str) -> bool {
        bridge_session(&self.config, &self.table, UID, pid, id).is_some()
    }
}

#[test]
fn a_bridge_the_daemon_started_speaks_for_a_chat_mid_turn() {
    let world = bridged();
    let row = bridge_session(&world.config, &world.table, UID, BRIDGE, CHAT).unwrap();
    assert_eq!(row.target, Target::new(SessionKind::Aside, CHAT));
}

#[test]
fn a_bridge_not_started_by_the_daemon_itself_is_refused() {
    let world = bridged();
    // Under the daemon, but not its own child: a chat's shell's command.
    world.table.insert(51, child_of(BRIDGE));
    assert!(!world.claims(51, CHAT));
    // Outside it, another user's, or gone.
    world.table.insert(52, child_of(1));
    assert!(!world.claims(52, CHAT));
    world.table.insert(
        53,
        FakeProcess {
            uid: UID + 1,
            ..child_of(DAEMON)
        },
    );
    assert!(!world.claims(53, CHAT));
    assert!(!world.claims(54, CHAT));
    // The daemon itself, or one Aside did not sign.
    assert!(!world.claims(DAEMON, CHAT));
    world.table.trusted_aside.lock().unwrap().clear();
    assert!(!world.claims(BRIDGE, CHAT));
}

#[test]
fn a_claim_on_a_chat_that_is_not_mid_turn_or_not_the_persons_is_refused() {
    for change in [
        "UPDATE sessions SET status = 'idle'",
        "UPDATE sessions SET status = 'suspended'",
        "UPDATE session_turns SET finished_at = 1",
        "UPDATE session_turns SET aborted_at = 1",
        "DELETE FROM session_turns",
        "UPDATE sessions SET incognito = 1",
        "UPDATE sessions SET archived_at = 1",
        "ALTER TABLE sessions RENAME COLUMN status TO state",
    ] {
        let world = bridged();
        assert!(world.claims(BRIDGE, CHAT));
        world.db.execute_batch(change).unwrap();
        assert!(!world.claims(BRIDGE, CHAT), "{change}");
    }
    let world = bridged();
    for id in ["another-chat", "", "' OR 1=1 --"] {
        assert!(!world.claims(BRIDGE, id), "{id}");
    }
}

#[test]
fn work_is_the_newest_turn_and_unknown_while_aside_cannot_say() {
    let work = |world: &World| world.in_turn(CHAT);
    // No turn yet is idle; an open one is work.
    assert_eq!(work(&world()), Some(false));
    assert_eq!(work(&bridged()), Some(true));
    for (change, expected) in [
        ("UPDATE sessions SET status = 'idle'", Some(false)),
        ("UPDATE session_turns SET finished_at = 1", Some(false)),
        ("UPDATE session_turns SET aborted_at = 1", Some(false)),
        ("UPDATE sessions SET incognito = 1", None),
        ("UPDATE sessions SET archived_at = 1", None),
        ("ALTER TABLE sessions RENAME COLUMN status TO state", None),
    ] {
        let world = bridged();
        world.db.execute_batch(change).unwrap();
        assert_eq!(work(&world), expected, "{change}");
    }
    // A closed Aside leaves its last status behind: that is not evidence.
    let world = bridged();
    world.table.trusted_aside.lock().unwrap().clear();
    assert_eq!(work(&world), None);
    world.open_aside();
    assert_eq!(world.in_turn("another-chat"), None);
}

#[test]
fn a_claim_is_refused_when_either_process_changes_while_it_is_checked() {
    type Change = fn(&FakeProcesses);
    let changes: [(&str, Change); 5] = [
        ("the caller's id is another process's", |table| {
            let caller = child_of(DAEMON);
            table.insert(
                BRIDGE,
                FakeProcess {
                    start: 10,
                    ..caller
                },
            );
        }),
        ("the caller is gone", |table| table.remove(BRIDGE)),
        ("the daemon was started again", |table| {
            let daemon = table.process_record(DAEMON).unwrap();
            table.insert(DAEMON, FakeProcess { start: 8, ..daemon });
        }),
        ("the daemon is gone", |table| table.remove(DAEMON)),
        ("the daemon is no longer Aside's", |table| {
            table.trusted_aside.lock().unwrap().clear();
        }),
    ];
    for (name, change) in changes {
        let world = bridged();
        assert!(world.claims(BRIDGE, CHAT));
        world.after_look(change);
        assert!(!world.claims(BRIDGE, CHAT), "{name}");
    }
}

#[test]
fn work_read_while_the_daemon_goes_away_is_unknown() {
    let world = bridged();
    world.after_look(|table| table.remove(DAEMON));
    assert_eq!(world.in_turn(CHAT), None);
}

#[test]
fn a_message_another_delivery_began_meanwhile_is_not_sent_twice() {
    let world = world();
    let journal = world.config.journal.clone().unwrap();
    let receipt = journal::Receipt::new(&journal, CHAT, MESSAGE);
    world.after_look(move |_| {
        assert!(receipt.begin().unwrap().is_some());
        assert!(receipt.begin().unwrap().is_none(), "one hand-over has it");
    });
    let InjectOutcome::Waiting(why) = world.send() else {
        panic!("the other delivery has the message");
    };
    assert_eq!(why, "This message is already being handed to Aside.");
    assert_eq!(world.runs(), 0);
}

#[test]
fn a_program_the_start_leaves_running_does_not_hold_messages_up() {
    let world = world();
    world.table.remove(DAEMON);
    world.may_open();
    // It keeps the command's output open, as a browser it started may.
    world.cli("sleep 20 & exit 0");
    let began = Instant::now();
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    assert_eq!(world.opened(), 1);
    assert!(began.elapsed() < Duration::from_secs(8));
    world.open_aside();
    world.cli("exit 0");
    world.queued(&text());
    assert!(matches!(world.send(), InjectOutcome::WaitingForTurn(_)));
}

#[test]
fn nothing_is_handed_over_while_the_start_is_under_way() {
    let world = world();
    world.table.remove(DAEMON);
    world.may_open();
    let done = world.log.with_extension("done");
    world.cli(&format!(
        "while [ ! -e '{}' ]; do sleep 0.05; done",
        done.display()
    ));
    assert!(matches!(world.send(), InjectOutcome::Waiting(_)));
    // Aside is up and answers, but the command has not ended.
    world.open_aside();
    let InjectOutcome::Waiting(why) = world.send() else {
        panic!("Aside is still starting");
    };
    assert_eq!(why, "Waiting for Aside to finish starting.");
    std::fs::write(done, "").unwrap();
    assert_eq!(world.opened(), 1);
    assert!(!std::fs::read_to_string(&world.log)
        .unwrap()
        .contains("queue"));
    assert!(matches!(world.send(), InjectOutcome::Accepted(_)));
}

#[test]
fn a_queued_message_opens_a_closed_aside_and_is_never_sent_again() {
    let world = world();
    world.queued(&text());
    let sent = || {
        std::fs::read_to_string(&world.log)
            .unwrap_or_default()
            .matches("session\nqueue\n")
            .count()
    };
    assert!(matches!(world.send(), InjectOutcome::WaitingForTurn(_)));
    assert_eq!(sent(), 1);
    world.table.remove(DAEMON);
    let waits = |expected: &str| {
        let InjectOutcome::WaitingForTurn(why) = world.send() else {
            panic!("it is still in the queue");
        };
        assert_eq!(why, format!("Queued in Aside. {expected}"));
    };
    // Not unless the person allows it.
    waits("Waiting for Aside to be opened.");
    assert_eq!(world.opened(), 0);
    world.may_open();
    waits("Opening Aside to deliver this message.");
    assert_eq!(world.opened(), 1);
    // The same pause as for any other message.
    world.send();
    assert_eq!(world.opened(), 1);
    world.config.opener.skip(Duration::from_secs(16 * 60));
    world.send();
    assert_eq!(world.opened(), 2);
    // An archived chat's message opens nothing.
    world.config.opener.skip(Duration::from_secs(5 * 60 * 60));
    world
        .db
        .execute("UPDATE sessions SET archived_at = 1", [])
        .unwrap();
    waits("Waiting for Aside to be opened.");
    assert_eq!((world.opened(), sent()), (2, 1));
}

#[test]
fn one_pass_looks_for_aside_and_opens_its_state_once_for_every_chat() {
    let world = bridged();
    let ids = [CHAT, "chat-two", "chat-three", "chat-four"];
    for id in &ids[1..] {
        world.chat(id, "new-tab");
    }
    let cost = |pass: &dyn Fn()| {
        let checks = || {
            world
                .table
                .aside_checks
                .load(std::sync::atomic::Ordering::SeqCst)
        };
        let before = (checks(), chats::OPENED.get());
        pass();
        (checks() - before.0, chats::OPENED.get() - before.1)
    };
    let (config, table) = (&world.config, &world.table);
    assert_eq!(
        cost(&|| assert_eq!(present(config, table, UID, &ids).len(), 4)),
        (1, 1)
    );
    // Once before the reads and once after them.
    assert_eq!(
        cost(&|| assert_eq!(in_turn(config, table, UID, &ids).len(), 4)),
        (2, 1)
    );
    assert_eq!(cost(&|| assert!(archived(config, &ids).is_empty())), (0, 1));
    assert_eq!(
        cost(&|| {
            assert!(present(config, table, UID, &[]).is_empty());
            assert!(in_turn(config, table, UID, &[]).is_empty());
            assert!(archived(config, &[]).is_empty());
        }),
        (0, 0)
    );
}

#[test]
fn a_chat_was_shown_a_message_only_once_a_turn_carries_it() {
    let world = bridged();
    let shown = |parent: &str| was_shown(&world.config, CHAT, parent);
    world.queued(&text());
    assert!(!shown(MESSAGE), "it waits in the queue");
    world.turn(user(&text()), Value::Null, false, false);
    assert!(shown(MESSAGE));
    // A channel thread is told by its id.
    assert!(!shown("thread-7"));
    let post = "[reply: in #swarm with post_relay_channel thread_id=\"thread-7\"]";
    world.turn(user(post), Value::Null, false, false);
    assert!(shown("thread-7"));
    assert!(!shown("") && !shown("msg%"));
    assert!(!was_shown(&world.config, "another-chat", MESSAGE));
}
