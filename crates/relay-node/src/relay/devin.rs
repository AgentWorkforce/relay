//! Devin CLI sessions on this computer and the route into them.
//!
//! A Devin session runs its agent in a `devin acp` process (or in the
//! `devin` process itself for harnesses without a child), which holds
//! `<data>/cli/session_locks/<session>.lock` open for as long as the
//! session lives. That open descriptor is the kernel's proof that a
//! process is that session: a pid copied out of a stale lock, or one
//! reused by an unrelated process, holds nothing, and neither does a
//! non-Devin binary.
//!
//! - **Discovery** lists the session each live `devin` process's held
//!   lock names.
//! - **Caller identification** ends at the first `devin` ancestor and
//!   names the session whose lock it holds open, so a Devin subprocess
//!   that is not a session never lends an outer session's identity.
//! - **Delivery** writes the session's inbox file under
//!   `<data>/relay/inbox.d/`, atomically renamed into place. The
//!   session's lifecycle hooks drain files named `<session>.*.msg` into
//!   the conversation at the next hook boundary.

#[cfg(test)]
use crate::relay::inject::InjectOutcome;
#[cfg(test)]
use crate::relay::store::{SessionKind, Target};
#[cfg(test)]
use std::path::{Path, PathBuf};

pub(crate) mod activity;
mod delivery;
mod discovery;
pub(crate) mod hook_command;
pub mod inbox;
pub(crate) mod pending;
/// A Devin session id as a lock file names it: lowercase letters, digits
/// and dashes, starting and ending alphanumeric, at most 128 bytes.
mod session_id;
mod settings;

pub use delivery::{
    hook_answer, question_hook_output, send, settle, HOOK_EVENTS, HOOK_SUBCOMMAND, QUESTION_EVENT,
    QUESTION_FLAG, QUESTION_GUARD, QUESTION_TIMEOUT_SECS, QUESTION_TOOL,
};
pub(crate) use delivery::{hook_answer_in, send_with_legacy_dev};
#[cfg(test)]
use delivery::{inject_fd, pipe_prompt, PIPE_PROMPT_MAX};
use delivery::{migrated_legacy_inbox, prune_drained, DRAINED_DIR, QUESTION_MATCHER};
pub use discovery::{
    discover, held, held_session, held_sessions, is_devin_process, session, DevinConfig,
    HeldSession,
};
pub use pending::PendingMessage;
pub use session_id::is_session_id;
use settings::DEVIN;
pub use settings::{DevinSettings, SETTING};

#[cfg(test)]
#[cfg(windows)]
mod windows_tests {
    use super::*;
    use crate::relay::agents::SettingsExtension;

    #[test]
    fn devin_is_not_available_on_windows() {
        let home = tempfile::tempdir().unwrap();
        let config = DevinConfig::from_env(&|_| None, home.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let table = crate::relay::process::FakeProcesses::default();
        assert!(discover(&config, &table, 0).is_empty());
        assert_eq!(
            send(&config, &table, 0, "session", "message", "hi"),
            InjectOutcome::Refused("Devin is not available on Windows.".into())
        );
        let settings = DevinSettings::new(&config, "agent-relay-probe devin-hook".into());
        assert!(settings.get().is_empty());
        assert_eq!(
            settings.set(SETTING, &serde_json::Value::Bool(true)),
            Some(Err("Devin is not available on Windows.".into()))
        );
    }
}

// Devin finds no session on Windows (`held_sessions`), and these tests use
// pipes, `/proc` symlinks and file modes.
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};

    const UID: u32 = 501;

    fn config(home: &Path) -> DevinConfig {
        DevinConfig {
            data_dir: home.join("devin"),
            config_dir: home.join("config").join("devin"),
            home: home.to_path_buf(),
        }
    }

    /// A lock file `<id>.lock` containing `pid`, in the config's lock
    /// directory, returned with its path so a fake process can hold it.
    fn lock(config: &DevinConfig, id: &str, pid: i32) -> PathBuf {
        let dir = config.session_locks();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.lock"));
        std::fs::write(&path, pid.to_string()).unwrap();
        path
    }

    fn devin_process(parent: i32, open_files: Vec<PathBuf>) -> FakeProcess {
        FakeProcess {
            parent,
            uid: UID,
            start: 100,
            executable: Some(PathBuf::from("/opt/devin/bin/devin")),
            open_files,
            ..FakeProcess::default()
        }
    }

    #[test]
    fn session_ids_accept_only_devins_spelling() {
        assert!(is_session_id("real-gallium"));
        assert!(is_session_id("ab"));
        assert!(!is_session_id("a"));
        assert!(!is_session_id("Real-Gallium"));
        assert!(!is_session_id("-real-gallium"));
        assert!(!is_session_id("real-gallium-"));
        assert!(!is_session_id("real_gallium"));
        assert!(!is_session_id("real/gallium"));
        assert!(!is_session_id("a".repeat(129).as_str()));
    }

    #[test]
    fn the_session_is_the_lock_the_process_holds_open() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let lock = lock(&config, "real-gallium", 400);
        let table = FakeProcesses::default();
        table.insert(
            400,
            devin_process(1, vec![lock, PathBuf::from("/tmp/other.log")]),
        );
        assert_eq!(
            held_session(&config, &table, 400).as_deref(),
            Some("real-gallium")
        );
        // A process holding no lock names no session, and a file merely
        // living in the directory does not count either.
        table.insert(401, devin_process(1, Vec::new()));
        assert_eq!(held_session(&config, &table, 401), None);
        table.insert(
            402,
            devin_process(1, vec![config.session_locks().join("not-a-lock")]),
        );
        assert_eq!(held_session(&config, &table, 402), None);
    }

    #[test]
    fn a_replaced_lock_names_no_session() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        // A process opened `real-gallium.lock`, then the file was replaced
        // (new inode, new contents naming the pid). The descriptor still
        // lists the old inode's birth; the directory entry's differs, so
        // the hold proves nothing and no session is named.
        let path = lock(&config, "real-gallium", 400);
        let stale = crate::relay::process::OpenedFile {
            birth_ns: crate::relay::process::file_birth_ns(&path).map(|born| born + 1),
            path: path.clone(),
        };
        table.insert(
            400,
            FakeProcess {
                opened_files: Some(vec![stale]),
                ..devin_process(1, vec![path])
            },
        );
        assert_eq!(held_session(&config, &table, 400), None);
        assert!(held_sessions(&config, &table, UID).is_empty());
    }

    #[test]
    fn discovery_lists_only_locks_a_live_devin_process_proves() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let live = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![live]));
        // A stale lock's recorded pid is dead: nothing.
        lock(&config, "stale-session", 499);
        // A lock whose recorded pid belongs to another user: nothing.
        let foreign = lock(&config, "foreign-session", 410);
        table.insert(
            410,
            FakeProcess {
                uid: 502,
                ..devin_process(1, vec![foreign])
            },
        );
        // A lock whose recorded pid is not a Devin binary at all: nothing.
        let hijacked = lock(&config, "hijacked-session", 420);
        table.insert(
            420,
            FakeProcess {
                uid: UID,
                start: 100,
                executable: Some(PathBuf::from("/usr/bin/python3")),
                open_files: vec![hijacked],
                ..FakeProcess::default()
            },
        );
        // A lock whose recorded pid is Devin but holds nothing open —
        // the file's claim alone never lists a session.
        lock(&config, "unheld-session", 430);
        table.insert(430, devin_process(1, Vec::new()));
        // Malformed contents and an invalid id in the name: skipped.
        let dir = config.session_locks();
        std::fs::write(dir.join("broken-session.lock"), "not-a-pid").unwrap();
        std::fs::write(dir.join("bad_id.lock"), "400").unwrap();
        let listed = held_sessions(&config, &table, UID);
        assert_eq!(
            listed,
            vec![HeldSession {
                session_id: "real-gallium".into(),
                pid: 400
            }]
        );
    }

    #[test]
    fn one_process_holding_many_locks_lists_every_session() {
        // Devin Desktop's one `devin acp` multiplexes every session it
        // runs and holds all their locks; discovery must list each one,
        // not only the first descriptor it happens to enumerate.
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let first = lock(&config, "real-gallium", 400);
        let second = lock(&config, "well-apple", 400);
        let table = FakeProcesses::default();
        table.insert(400, devin_process(1, vec![first, second]));
        let listed = held_sessions(&config, &table, UID);
        assert_eq!(listed.len(), 2);
        assert!(listed
            .iter()
            .any(|held| held.session_id == "real-gallium" && held.pid == 400));
        assert!(listed
            .iter()
            .any(|held| held.session_id == "well-apple" && held.pid == 400));
        // A caller under a multiplexed holder cannot be one session, so
        // it is nobody — never the first lock's wearer.
        assert_eq!(held_session(&config, &table, 400), None);
        // Each named session still proves held for sends.
        for id in ["real-gallium", "well-apple"] {
            assert_eq!(
                self::held(&config, &table, UID, id),
                Some(HeldSession {
                    session_id: id.into(),
                    pid: 400
                })
            );
        }
    }

    #[test]
    fn a_reused_pid_without_the_lock_lists_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        // The lock names a pid a different `devin` process now owns, one
        // holding no file: pid reuse cannot resurrect the ended session.
        lock(&config, "real-gallium", 400);
        let table = FakeProcesses::default();
        table.insert(400, devin_process(1, vec![PathBuf::from("/tmp/unrelated")]));
        assert!(held_sessions(&config, &table, UID).is_empty());
    }

    #[test]
    fn the_database_names_and_places_a_live_session() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let held = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![held]));
        std::fs::create_dir_all(config.cli()).unwrap();
        let database = rusqlite::Connection::open(config.cli().join("sessions.db")).unwrap();
        database
            .execute_batch(
                "create table sessions (id text primary key, working_directory text, \
                 last_activity_at integer, title text)",
            )
            .unwrap();
        database
            .execute(
                "insert into sessions values ('real-gallium', '/work/api', 1700000000, 'Fix it')",
                [],
            )
            .unwrap();
        drop(database);
        let listed = discover(&config, &table, UID);
        assert_eq!(listed.len(), 1);
        let row = &listed[0];
        assert_eq!(row.target, Target::new(SessionKind::Devin, "real-gallium"));
        assert_eq!(row.title, "Fix it");
        assert_eq!(row.directory.as_deref(), Some("/work/api"));
        assert_eq!(row.updated_at_ms, Some(1_700_000_000_000));
        assert!(row.live);
    }

    #[test]
    fn a_missing_database_degrades_to_lock_facts() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let held = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![held]));
        let listed = discover(&config, &table, UID);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].title, "real-gallium");
    }

    #[test]
    fn a_send_places_the_inbox_file_once() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let held = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![held]));
        let outcome = send(&config, &table, UID, "real-gallium", "m-1", "hello");
        assert!(matches!(outcome, InjectOutcome::Accepted(_)));
        let placed = config.inbox().join("real-gallium.m-1.msg");
        assert_eq!(std::fs::read_to_string(&placed).unwrap(), "hello");
        // The staged file is private regardless of the process umask.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&placed).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // The staging file never lingers, and the same message settles a
        // second time without a rewrite.
        assert!(!config.inbox().join(".real-gallium.m-1.msg.tmp").exists());
        let outcome = send(&config, &table, UID, "real-gallium", "m-1", "hello");
        assert!(matches!(outcome, InjectOutcome::Accepted(_)));
        assert_eq!(
            std::fs::read_dir(config.inbox())
                .unwrap()
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "msg"))
                .count(),
            1
        );
    }

    #[test]
    fn a_send_to_nobody_waits_and_a_bad_id_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        assert!(matches!(
            send(&config, &table, UID, "real-gallium", "m-1", "hello"),
            InjectOutcome::Waiting(_)
        ));
        assert!(matches!(
            send(&config, &table, UID, "not/an-id", "m-1", "hello"),
            InjectOutcome::Refused(_)
        ));
        assert!(!config.inbox().exists());
    }

    fn place(config: &DevinConfig, name: &str, text: &str) {
        std::fs::create_dir_all(config.inbox()).unwrap();
        std::fs::write(config.inbox().join(name), text).unwrap();
    }

    fn settings(config: &DevinConfig) -> DevinSettings {
        DevinSettings::new(config, "/opt/relay/agent-relay-probe devin-hook".into())
    }

    /// Stamps `name`'s mtime at `seconds` past the epoch, so arrival order
    /// — not the message id in the name — is what a drain sorts on.
    fn place_at(config: &DevinConfig, name: &str, text: &str, seconds: u64) {
        place(config, name, text);
        let path = config.inbox().join(name);
        let times = std::fs::FileTimes::new()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds));
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(times)
            .unwrap();
    }

    #[test]
    fn the_hook_drains_the_session_inbox_as_context() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        // Later names arrive earlier: ordering is arrival, not message id.
        place_at(&config, "real-gallium.9.msg", "first", 10);
        place_at(&config, "real-gallium.1.msg", "second", 20);
        // Other sessions' files and staging files are never drained.
        place(&config, "other-session.9.msg", "not yours");
        place(&config, ".real-gallium.3.msg.tmp", "partial");
        let (output, consumed) = hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "PostToolUse", "session_id": "real-gallium"}),
        )
        .unwrap();
        let context = output["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("first"));
        assert!(context.find("first").unwrap() < context.find("second").unwrap());
        // The hook owns a durable claim before printing. It is not delivered
        // until the answer is written and `settle` runs, and a racing ACP
        // consumer must not be able to read the original staged file again.
        assert!(!config.inbox().join("real-gallium.9.msg").exists());
        assert!(config.inbox().join("claimed/real-gallium.9.msg").exists());
        settle(&consumed);
        // Consumed files are tombstoned, not deleted: `drained/` proves to
        // a retried `send` that this message id already reached the session.
        let drained = config.inbox().join("drained");
        assert!(drained.join("real-gallium.9.msg").exists());
        assert!(drained.join("real-gallium.1.msg").exists());
        assert!(!config.inbox().join("real-gallium.9.msg").exists());
        assert!(!config.inbox().join("real-gallium.1.msg").exists());
        assert!(config.inbox().join("other-session.9.msg").exists());
        assert!(config.inbox().join(".real-gallium.3.msg.tmp").exists());
        // The next boundary has nothing to say.
        assert!(hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "PostToolUse", "session_id": "real-gallium"}),
        )
        .is_none());
    }

    #[test]
    fn the_hook_blocks_a_stop_but_never_loops() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        place(&config, "real-gallium.1.msg", "ping");
        let (output, _) = hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "Stop", "session_id": "real-gallium"}),
        )
        .unwrap();
        assert_eq!(output["decision"], "block");
        assert!(output["reason"].as_str().unwrap().contains("ping"));
        // stop_hook_active: nothing is said and the file stays queued, so
        // a stop hook cannot call itself and nothing is drained-and-lost.
        place(&config, "real-gallium.2.msg", "again");
        assert!(hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "Stop", "session_id": "real-gallium", "stop_hook_active": true}),
        )
        .is_none());
        assert!(config.inbox().join("real-gallium.2.msg").exists());
        // A non-inject event, a missing payload and a malformed id: quiet.
        for payload in [
            serde_json::json!({"hook_event_name": "SessionEnd", "session_id": "real-gallium"}),
            serde_json::json!({}),
            serde_json::json!({"hook_event_name": "UserPromptSubmit", "session_id": "../etc"}),
        ] {
            assert!(hook_answer(&config, &payload).is_none());
        }
    }

    #[test]
    fn a_retried_handoff_converges_instead_of_staging_twice() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        // The delivery runtime retries an `Accepted` send until the
        // delivery leaves its queue. Between staging and the retry a hook
        // boundary may consume the file — the repeat must prove that, not
        // stage the same DM again.
        place(&config, "real-gallium.m-1.msg", "hello");
        let (_, consumed) = hook_answer(
            &config,
            &serde_json::json!({"hook_event_name": "PostToolUse", "session_id": "real-gallium"}),
        )
        .unwrap();
        settle(&consumed);
        // Drained once: a resend reports `Delivered` — the session did see
        // it — and the inbox gains nothing.
        assert!(matches!(
            send(
                &config,
                &FakeProcesses::default(),
                UID,
                "real-gallium",
                "m-1",
                "hello"
            ),
            InjectOutcome::Delivered
        ));
        assert!(!config.inbox().join("real-gallium.m-1.msg").exists());
        // Still staged but not yet drained: the same handoff, no rewrite.
        place(&config, "real-gallium.m-2.msg", "again");
        assert!(matches!(
            send(
                &config,
                &FakeProcesses::default(),
                UID,
                "real-gallium",
                "m-2",
                "again"
            ),
            InjectOutcome::Accepted(_)
        ));
        assert_eq!(
            std::fs::read_to_string(config.inbox().join("real-gallium.m-2.msg")).unwrap(),
            "again"
        );
    }

    #[test]
    fn sanitised_ids_cannot_share_a_staged_name() {
        // Distinct message ids that sanitise alike must not dedupe
        // together — each stages under its own name.
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let table = FakeProcesses::default();
        let held = lock(&config, "real-gallium", 400);
        table.insert(400, devin_process(1, vec![held]));
        send(&config, &table, UID, "real-gallium", "a/b", "one");
        send(&config, &table, UID, "real-gallium", "a:b", "two");
        let staged: Vec<_> = std::fs::read_dir(config.inbox())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().into_string().unwrap())
            .filter(|name| name.ends_with(".msg"))
            .collect();
        assert_eq!(staged.len(), 2, "{staged:?}");
    }

    /// The question hook: one `ask_user_question` group with a longer
    /// timeout beside the person's own PreToolUse hooks; an install from
    /// before it gains it on reclaim; off takes only ours out.
    #[test]
    fn the_question_hook_comes_with_the_hooks_and_with_an_upgrade() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let theirs = serde_json::json!({"matcher": "exec", "hooks": [{"type": "command",
            "command": "./scripts/check.sh", "timeout": 5}]});
        std::fs::write(
            config.config_file(),
            serde_json::json!({"hooks": {"PreToolUse": [theirs]}}).to_string(),
        )
        .unwrap();
        let settings = settings(&config);
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap()
        };
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        let written = read();
        assert_eq!(
            written["hooks"][QUESTION_EVENT],
            serde_json::json!([theirs, settings.question_entry()])
        );
        assert_eq!(settings.question_entry()["matcher"], "^ask_user_question$");
        assert_eq!(settings.question_entry()["hooks"][0]["timeout"], 30);
        assert!(!settings.missing_question_hook());
        // An install from before the question hook: reclaim adds it and
        // keeps everything else.
        let mut older = written.clone();
        older["hooks"][QUESTION_EVENT] = serde_json::json!([theirs]);
        std::fs::write(config.config_file(), older.to_string()).unwrap();
        assert!(settings.missing_question_hook());
        settings.reclaim();
        let upgraded = read();
        assert_eq!(
            upgraded["hooks"][QUESTION_EVENT],
            written["hooks"][QUESTION_EVENT]
        );
        for event in HOOK_EVENTS {
            assert_eq!(upgraded["hooks"][event], written["hooks"][event], "{event}");
        }
        // Off: the delivery hooks go and the setting reads off, but the
        // question hook stays beside the person's own, and reclaim keeps
        // exactly one.
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        let off = serde_json::json!([theirs, settings.question_entry()]);
        assert_eq!(read()["hooks"][QUESTION_EVENT], off);
        for event in HOOK_EVENTS {
            assert!(read()["hooks"].get(event).is_none(), "{event}");
        }
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
        settings.reclaim();
        assert_eq!(read()["hooks"][QUESTION_EVENT], off);
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
    }

    /// A profile build (`Agent Relay Alpha Helper`) finds its own question
    /// hook: reclaim run again and again keeps exactly one, and a config a
    /// build used to fill with copies is brought back to one, the person's
    /// own groups kept.
    #[test]
    fn a_profile_build_keeps_one_question_hook() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let settings = DevinSettings::new(
            &config,
            "'/Applications/Agent Relay Alpha.app/Contents/Helpers/Agent Relay Alpha Helper' devin-hook"
                .into(),
        );
        let read = || -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(config.config_file()).unwrap()).unwrap()
        };
        for _ in 0..5 {
            settings.reclaim();
        }
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        let theirs = serde_json::json!({"matcher": "Bash", "hooks": [{"type": "command", "command": "echo hi"}]});
        let mut piled = read();
        piled["hooks"][QUESTION_EVENT] = serde_json::json!([
            settings.question_entry(),
            theirs,
            settings.question_entry(),
            settings.question_entry()
        ]);
        std::fs::write(config.config_file(), piled.to_string()).unwrap();
        assert!(settings.missing_question_hook(), "copies are fixed");
        settings.reclaim();
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry(), theirs])
        );
        assert!(!settings.missing_question_hook());
    }

    /// The question hook's command ends in a guard that turns an older
    /// helper's exit 2 (Devin's "block") into 1 (only logged), and stays
    /// ours, so a later build still finds and replaces it.
    #[test]
    fn the_question_hook_cannot_block_devin_after_a_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let settings = settings(&config);
        let entry = settings.question_entry();
        let command = entry["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(
            command,
            format!("/opt/relay/agent-relay-probe devin-hook {QUESTION_FLAG} {QUESTION_GUARD}")
        );
        assert!(settings.is_ours(command));
        assert!(settings.is_a_question_hook(&entry));
        // The unguarded form an earlier build of this change wrote is ours too.
        assert!(settings.is_ours(&format!(
            "/opt/relay/agent-relay-probe devin-hook {QUESTION_FLAG}"
        )));
        // A guard alone does not make a foreign command ours.
        assert!(!settings.is_ours("echo devin-hook || exit 1"));
        #[cfg(unix)]
        {
            // As Devin runs it, through a shell: a helper that exits 2 ends 1.
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("sh -c 'exit 2' {QUESTION_GUARD}"))
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(1));
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("true {QUESTION_GUARD}"))
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(0));
        }
    }

    /// Where Devin has run and its delivery hooks were never turned on,
    /// reclaim puts the question hook alone in its config: the setting still
    /// reads off, and the person's other settings stay.
    #[test]
    fn the_question_hook_goes_in_without_the_delivery_hooks() {
        use crate::relay::agents::SettingsExtension;
        let config_at = config;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let settings = settings(&config);
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap()
        };
        // No config at all.
        assert!(settings.missing_question_hook());
        settings.reclaim();
        assert_eq!(
            read(),
            serde_json::json!({"hooks": {QUESTION_EVENT: [settings.question_entry()]}})
        );
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
        assert!(!settings.missing_question_hook());
        settings.reclaim();
        assert_eq!(read()["hooks"][QUESTION_EVENT].as_array().unwrap().len(), 1);
        // A config with the person's own settings and no hooks.
        std::fs::write(
            config.config_file(),
            serde_json::json!({"devin": {"org_id": "org-1"}}).to_string(),
        )
        .unwrap();
        settings.reclaim();
        assert_eq!(read()["devin"]["org_id"], "org-1");
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        // Turned on, then off: back to the question hook alone.
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(true));
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        assert_eq!(
            read(),
            serde_json::json!({"devin": {"org_id": "org-1"},
                "hooks": {QUESTION_EVENT: [settings.question_entry()]}})
        );
        // Another build's question hook, current or an earlier build's
        // plain `devin-hook` group, counts: reclaim neither joins nor
        // replaces it, so two builds never take turns rewriting the file.
        let other = DevinSettings::new(
            &config,
            DevinSettings::command_for(Path::new("/opt/other/agent-relay-probe")),
        );
        let plain = serde_json::json!({"matcher": QUESTION_MATCHER,
            "hooks": [{"type": "command", "command": other.command, "timeout": 30}]});
        for theirs in [other.question_entry(), plain] {
            let mut file = read();
            file["hooks"][QUESTION_EVENT] = serde_json::json!([theirs]);
            std::fs::write(config.config_file(), file.to_string()).unwrap();
            let before = std::fs::read(config.config_file()).unwrap();
            assert!(!settings.missing_question_hook());
            assert!(!other.missing_question_hook());
            settings.reclaim();
            other.reclaim();
            assert_eq!(std::fs::read(config.config_file()).unwrap(), before);
        }
        // Another Agent Relay holding the config lock holds this one's
        // write back, and the next reclaim, once it is free, still finds one
        // question hook.
        let mut file = read();
        file["hooks"]
            .as_object_mut()
            .unwrap()
            .remove(QUESTION_EVENT);
        std::fs::write(config.config_file(), file.to_string()).unwrap();
        {
            let _other = other.config_lock().unwrap();
            assert!(settings.add_question_hook_to_file().is_err());
            assert!(settings.missing_question_hook());
            other.add_question_hook_to_file().unwrap_err();
        }
        other.add_question_hook_to_file().unwrap();
        settings.add_question_hook_to_file().unwrap();
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([other.question_entry()]),
            "the second write re-read the file under the lock"
        );
        // Turning the delivery hooks on or off is this build's own act: it
        // replaces every Agent Relay hook with its own, as it always has.
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        assert_eq!(
            read()["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        // Where Devin never ran, nothing is written.
        let elsewhere = tempfile::tempdir().unwrap();
        let never = config_at(elsewhere.path());
        self::settings(&never).reclaim();
        assert!(!never.config_file().exists());
    }

    /// A core `relay init` manages writes Devin's config only once Devin is
    /// chosen: `relay init --tools claude` on a computer where Devin has run
    /// leaves `~/.config/devin` as it was. Turned on, the question hook comes
    /// with the delivery hooks and reclaim keeps it there.
    #[test]
    fn a_cli_managed_core_leaves_devin_alone_until_it_is_chosen() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let settings = settings(&config).with_question_hook_unasked(false);
        settings.reclaim();
        assert!(!config.config_file().exists(), "reclaim wrote config.json");
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));

        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap()
        };
        // Another process took the question hook out: reclaim puts it back.
        let mut file = read();
        let groups = file["hooks"][QUESTION_EVENT].as_array_mut().unwrap();
        groups.retain(|group| !settings.is_a_question_hook(group));
        std::fs::write(config.config_file(), file.to_string()).unwrap();
        assert!(settings.missing_question_hook());
        settings.reclaim();
        assert!(!settings.missing_question_hook());
        // Turned off, every hook of this build's goes, the question hook
        // too, and reclaim does not bring it back.
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        settings.reclaim();
        assert!(!std::fs::read_to_string(config.config_file())
            .unwrap()
            .contains(HOOK_SUBCOMMAND));
        // A reclaim that saw delivery on before it was turned off rechecks
        // under the lock and writes nothing.
        settings.add_question_hook_to_file().unwrap();
        assert!(!std::fs::read_to_string(config.config_file())
            .unwrap()
            .contains(HOOK_SUBCOMMAND));
    }

    /// Reclaim adds the question hook in place: the person's own hooks and
    /// this build's keep their order. A PreToolUse value that is one group
    /// is merged into a list that keeps it first; any other value that is
    /// not a list keeps direct delivery working without the question hook.
    #[test]
    fn the_question_hook_is_best_effort_and_keeps_the_order() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let settings = settings(&config);
        let ours = serde_json::json!({"matcher": "", "hooks": [{"type": "command",
            "command": settings.command, "timeout": 10}]});
        let theirs = serde_json::json!({"matcher": "", "hooks": [{"type": "command",
            "command": "/usr/bin/echo hi"}]});
        let before = serde_json::json!({"hooks": {"Stop": [ours, theirs]}});
        std::fs::write(config.config_file(), before.to_string()).unwrap();
        settings.reclaim();
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap();
        assert_eq!(
            after["hooks"]["Stop"], before["hooks"]["Stop"],
            "order kept"
        );
        assert_eq!(
            after["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        let read = || -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap()
        };
        // One group, or null: merged, the person's group kept first.
        let group = serde_json::json!({"matcher": "exec", "hooks": [{"type": "command",
            "command": "./scripts/check.sh"}]});
        for (value, merged) in [
            (
                group.clone(),
                serde_json::json!([group, settings.question_entry()]),
            ),
            (
                serde_json::Value::Null,
                serde_json::json!([settings.question_entry()]),
            ),
        ] {
            std::fs::write(
                config.config_file(),
                serde_json::json!({"hooks": {"PreToolUse": value}}).to_string(),
            )
            .unwrap();
            assert!(settings.missing_question_hook());
            settings.reclaim();
            assert_eq!(read()["hooks"]["PreToolUse"], merged);
            settings
                .set(SETTING, &serde_json::json!(true))
                .unwrap()
                .unwrap();
            assert_eq!(read()["hooks"]["PreToolUse"], merged, "one question hook");
            assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(true));
        }
        // Neither a list nor a group: the hooks still turn on, without the
        // question hook.
        std::fs::write(
            config.config_file(),
            serde_json::json!({"hooks": {"PreToolUse": "odd"}}).to_string(),
        )
        .unwrap();
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        assert_eq!(read()["hooks"]["PreToolUse"], "odd");
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(true));
        assert!(
            !settings.missing_question_hook(),
            "reclaim does not loop on it"
        );
    }

    /// Only a question that went to the inbox blocks the tool, in Devin's
    /// own shape; every other answer lets Devin show it.
    #[test]
    fn only_a_sent_question_blocks_devins_tool() {
        let sent = serde_json::json!({"ok": true, "data": {"escalated": true, "ref": "q1",
            "inbox": "triage", "reason": "Sent to @triage as q1."}});
        assert_eq!(
            question_hook_output(200, sent.to_string().as_bytes()),
            Some(serde_json::json!({"decision": "block", "reason": "Sent to @triage as q1."}))
        );
        for (status, body) in [
            (
                200,
                serde_json::json!({"ok": true, "data": {"escalated": false}}).to_string(),
            ),
            (
                200,
                serde_json::json!({"ok": true, "data": {"escalated": false, "error": "x"}})
                    .to_string(),
            ),
            (
                404,
                serde_json::json!({"ok": false, "error": {"code": "x"}}).to_string(),
            ),
            (400, "not json".to_string()),
        ] {
            assert_eq!(
                question_hook_output(status, body.as_bytes()),
                None,
                "{body}"
            );
        }
    }

    #[test]
    fn the_setting_installs_only_its_own_hooks() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        std::fs::write(
            config.config_file(),
            r#"{"theme_mode":"dark","hooks":{"UserPromptSubmit":[{"matcher":"","hooks":[{"type":"command","command":"/usr/bin/echo hi"},{"type":"command","command":"/usr/bin/echo devin-hook"}]}]}}"#,
        )
        .unwrap();
        let settings = settings(&config);
        // get() reads the file: off before install.
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
        // Offered in Sessions, never turned on silently.
        assert!(settings.default_on().is_empty());
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(true));
        assert!(settings.default_on().is_empty());
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap();
        // Each inject event carries exactly one of our commands, and the
        // user's echo hooks survived on UserPromptSubmit — including the
        // one whose arguments merely spell our subcommand.
        for event in HOOK_EVENTS {
            let commands: Vec<&str> = written["hooks"][event]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|group| group["hooks"].as_array().unwrap().iter())
                .filter_map(|hook| hook["command"].as_str())
                .collect();
            assert_eq!(
                commands
                    .iter()
                    .filter(|command| command.contains("agent-relay-probe"))
                    .count(),
                1,
                "{event}"
            );
        }
        assert!(written["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains("echo devin-hook"));
        assert!(written["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains("echo hi"));
        assert_eq!(written["theme_mode"], "dark");
        // Off keeps the user's hooks, and a second off is a no-op.
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(config.config_file()).unwrap()).unwrap();
        // Off removes our delivery hooks everywhere; the question hook alone
        // stays.
        for event in HOOK_EVENTS {
            assert!(
                !written["hooks"][event]
                    .to_string()
                    .contains("agent-relay-probe"),
                "{event}"
            );
        }
        assert_eq!(
            written["hooks"][QUESTION_EVENT],
            serde_json::json!([settings.question_entry()])
        );
        assert!(written["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains("echo hi"));
        // The user's own `echo devin-hook` is foreign, so it stays.
        assert!(written["hooks"]["UserPromptSubmit"]
            .to_string()
            .contains("echo devin-hook"));
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
    }

    #[test]
    fn bundled_mac_helpers_enable_idempotently_and_can_be_turned_off() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let executable = temp
            .path()
            .join("App.app/Contents/Helpers")
            .join("Agent Relay Helper");
        let settings = DevinSettings::new(&config, DevinSettings::command_for(&executable));
        // Existing installs can already contain duplicate hooks from repeated clicks.
        let mut object = serde_json::Map::new();
        settings.install_into(&mut object).unwrap();
        settings.install_into(&mut object).unwrap();
        object.insert("theme_mode".into(), serde_json::json!("dark"));
        std::fs::create_dir_all(&config.config_dir).unwrap();
        std::fs::write(config.config_file(), serde_json::to_vec(&object).unwrap()).unwrap();
        for _ in 0..2 {
            settings
                .set(SETTING, &serde_json::json!(true))
                .unwrap()
                .unwrap();
            assert_eq!(settings.get()[SETTING], true);
            let object = settings.read_object().unwrap();
            for event in HOOK_EVENTS {
                assert_eq!(
                    object["hooks"][event].as_array().unwrap().len(),
                    1,
                    "{event}"
                );
            }
            assert_eq!(object["theme_mode"], "dark");
        }
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        assert_eq!(settings.get()[SETTING], false);
        assert_eq!(
            settings.read_object().unwrap()["hooks"],
            serde_json::json!({QUESTION_EVENT: [settings.question_entry()]}),
            "off keeps the question hook alone"
        );
    }

    #[test]
    fn the_setting_fails_closed_on_an_unreadable_config() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        std::fs::write(config.config_file(), "{ not json").unwrap();
        let settings = settings(&config);
        let error = settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap_err();
        assert!(error.contains("left unchanged"));
        // The file is untouched, and the read reports the hook as off
        // rather than pretending it was installed.
        assert_eq!(
            std::fs::read_to_string(config.config_file()).unwrap(),
            "{ not json"
        );
        assert_eq!(settings.get()[SETTING], serde_json::Value::Bool(false));
    }

    #[test]
    fn the_setting_ignores_foreign_commands() {
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        let settings = settings(&config);
        assert!(settings.is_ours("/opt/relay/agent-relay-probe devin-hook"));
        assert!(settings.is_ours("'/opt/relay dir/agent-relay-probe' devin-hook"));
        assert!(!settings.is_ours("/home/user/.config/devin/relay-hook.py"));
        // A command whose arguments merely spell the subcommand — an echo,
        // a wrapper script, some other binary — is the user's, never ours.
        assert!(!settings.is_ours("echo devin-hook"));
        assert!(!settings.is_ours("/opt/relay/probe devin-hook"));
        assert!(!settings.is_ours("sh -c 'agent-relay-probe devin-hook'"));
        // The earlier `<executable> relay devin-hook` form is ours, so setup
        // replaces it; a foreign command spelling it is still the user's.
        assert!(settings.is_ours("/opt/relay/agent-relay-probe relay devin-hook"));
        assert!(settings.is_ours(
            "'/Applications/Agent Relay.app/Contents/Helpers/Agent Relay Helper' relay devin-hook"
        ));
        assert!(!settings.is_ours("echo relay devin-hook"));
        // Legacy pre-upgrade `--dev` and `Agent Relay Dev Helper` commands are
        // still recognized so turning hooks off or reinstalling cleans them up.
        assert!(settings.is_ours("/opt/relay/agent-relay-probe devin-hook --dev"));
        assert!(settings.is_ours(
            "'/Applications/Agent Relay Dev.app/Contents/Helpers/Agent Relay Dev Helper' devin-hook --dev"
        ));
        assert!(!settings.is_ours("/opt/probe devin-hook --dev"));
        // The question hook's own command is ours; a build from before it
        // (which matched `devin-hook` alone) does not count it as delivery.
        let question = settings.question_entry()["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(
            question.ends_with(" devin-hook --question || exit 1"),
            "{question}"
        );
        assert!(settings.is_ours(&question));
        assert!(!hook_command::is_ours_running(&question, HOOK_SUBCOMMAND));
        assert!(!settings.is_ours("echo devin-hook --question"));
        assert!(!settings.is_ours("/opt/relay/agent-relay-probe devin-hook--question"));
        assert!(!settings.is_ours("/opt/relay/agent-relay-probe devin-hook --dev --dev"));
    }

    #[test]
    fn turning_off_or_reinstalling_cleans_up_legacy_dev_hooks() {
        use crate::relay::agents::SettingsExtension;
        let temp = tempfile::tempdir().unwrap();
        let config = config(temp.path());
        std::fs::create_dir_all(&config.data_dir).unwrap();
        std::fs::create_dir_all(&config.config_dir).unwrap();
        let legacy = "'/Applications/Agent Relay Dev.app/Contents/Helpers/Agent Relay Dev Helper' devin-hook --dev";
        let mut hooks = serde_json::Map::new();
        for event in HOOK_EVENTS {
            hooks.insert(
                (*event).into(),
                serde_json::json!([{"hooks": [{"type": "command", "command": legacy}]}]),
            );
        }
        std::fs::write(
            config.config_file(),
            serde_json::to_vec(&serde_json::json!({"hooks": hooks, "theme_mode": "dark"})).unwrap(),
        )
        .unwrap();
        let settings = settings(&config);
        assert_eq!(settings.get()[SETTING], true);
        settings
            .set(SETTING, &serde_json::json!(true))
            .unwrap()
            .unwrap();
        let replaced = settings.read_object().unwrap();
        for event in HOOK_EVENTS {
            let entries = replaced["hooks"][event].as_array().unwrap();
            assert_eq!(entries.len(), 1, "{event}");
            assert_eq!(entries[0]["hooks"][0]["command"], settings.command);
        }
        // Turning off removes a legacy entry directly too.
        std::fs::write(
            config.config_file(),
            serde_json::to_vec(&serde_json::json!({"hooks": hooks, "theme_mode": "dark"})).unwrap(),
        )
        .unwrap();
        settings
            .set(SETTING, &serde_json::json!(false))
            .unwrap()
            .unwrap();
        assert_eq!(settings.get()[SETTING], false);
        assert_eq!(
            settings.read_object().unwrap()["hooks"],
            serde_json::json!({QUESTION_EVENT: [settings.question_entry()]}),
            "off keeps the question hook alone"
        );
    }

    /// A symlink whose target is a `pipe:[N]` name, like `/proc/pid/fd`
    /// entries give `readlink` on Linux.
    fn pipe_link(dir: &Path, name: &str, inode: u64) {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(format!("pipe:[{inode}]"), &path).unwrap();
    }

    #[test]
    fn inject_fd_finds_the_parents_write_end_by_pipe_inode() {
        let temp = tempfile::tempdir().unwrap();
        let proc = temp.path().join("proc");
        pipe_link(&proc, "50/fd/0", 1234);
        pipe_link(&proc, "40/fd/7", 1234);
        pipe_link(&proc, "40/fd/9", 9999);
        let table = FakeProcesses::default();
        table.insert(50, devin_process(40, Vec::new()));
        assert_eq!(inject_fd(&proc, &table, 50), Some(proc.join("40/fd/7")));
    }

    #[test]
    fn inject_fd_yields_nothing_without_a_matching_parent_fd() {
        let temp = tempfile::tempdir().unwrap();
        let proc = temp.path().join("proc");
        pipe_link(&proc, "50/fd/0", 1234);
        pipe_link(&proc, "40/fd/7", 9999);
        let table = FakeProcesses::default();
        table.insert(50, devin_process(40, Vec::new()));
        assert_eq!(inject_fd(&proc, &table, 50), None);
        // stdin that is not a pipe, a vanished parent and a parentless acp
        // all take the inbox route.
        std::fs::remove_file(proc.join("50/fd/0")).unwrap();
        std::fs::write(proc.join("50/fd/0"), "x").unwrap();
        assert_eq!(inject_fd(&proc, &table, 50), None);
        table.insert(51, devin_process(0, Vec::new()));
        assert_eq!(inject_fd(&proc, &table, 51), None);
    }

    #[test]
    fn pipe_prompt_writes_one_framed_prompt_under_pipe_buf() {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);
        let path = PathBuf::from(format!("/dev/fd/{write_fd}"));
        pipe_prompt(&path, "tested-cardboard", "msg-1", "wake up").unwrap();
        unsafe { libc::close(write_fd) };
        let mut frame = String::new();
        use std::io::Read;
        use std::os::unix::io::FromRawFd;
        unsafe { std::fs::File::from_raw_fd(read_fd) }
            .read_to_string(&mut frame)
            .unwrap();
        assert!(frame.len() <= PIPE_PROMPT_MAX);
        let value: serde_json::Value = serde_json::from_str(frame.trim_end()).unwrap();
        assert_eq!(value["method"], "session/prompt");
        assert_eq!(value["id"], "relay-msg-1");
        assert_eq!(value["params"]["sessionId"], "tested-cardboard");
        assert_eq!(value["params"]["prompt"][0]["text"], "wake up");

        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let path = PathBuf::from(format!("/dev/fd/{}", fds[1]));
        let long = "x".repeat(PIPE_PROMPT_MAX);
        assert!(pipe_prompt(&path, "s", "m", &long).is_err());
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn settle_handles_legacy_inbox_migrated_to_inbox_d() {
        let home = tempfile::tempdir().unwrap();
        let config = DevinConfig::from_env(&|_| None, home.path());
        let legacy_inbox = config.data_dir.join("relay").join("inbox-dev.d");
        std::fs::create_dir_all(&legacy_inbox).unwrap();
        let session = "tested-cardboard";
        let file_name = format!("{session}.msg-1.msg");
        std::fs::write(legacy_inbox.join(&file_name), "hello from dev").unwrap();

        let payload = serde_json::json!({
            "hook_event_name": "Stop",
            "session_id": session,
        });
        let (output, consumed) = hook_answer_in(&legacy_inbox, &payload).unwrap();
        assert_eq!(output["decision"], "block");
        assert_eq!(
            consumed,
            vec![legacy_inbox.join("claimed").join(&file_name)]
        );

        // Simulate Dev startup migrating `inbox-dev.d` -> `inbox.d` while the
        // hook still holds the pre-migration path to settle.
        let current_inbox = config.inbox();
        std::fs::rename(&legacy_inbox, &current_inbox).unwrap();

        settle(&consumed);

        assert!(!legacy_inbox.exists());
        assert!(!current_inbox.join(&file_name).exists());
        assert!(current_inbox.join(DRAINED_DIR).join(&file_name).is_file());
        assert!(hook_answer(&config, &payload).is_none());
    }
}
