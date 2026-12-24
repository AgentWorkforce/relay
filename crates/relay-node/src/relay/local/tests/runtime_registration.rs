//! Regression: a user chat in the desktop stdio server has no window owner
//! and is absent from the separate managed daemon's loaded-thread list.
use super::*;
use crate::relay::daemon::{Config, Core, Plugins};
use crate::relay::paths::CorePaths;
use crate::relay::process::{
    codex_runtime_proofs, file_birth_ns, FakeProcess, FakeProcesses, OpenedFile, StartClock,
};

#[path = "../../../../tests/support/fake_relaycast.rs"]
mod fake_relaycast;

const OTHER: &str = "550e8400-e29b-41d4-a716-446655440099";
const TURN: &str = "550e8400-e29b-41d4-a716-446655440088";
const THREAD: &str = "019a0000-0000-7000-8000-000000000001";
const UID: u32 = 501;

struct World {
    _temp: tempfile::TempDir,
    sessions: LocalSessions,
    table: Arc<FakeProcesses>,
}

fn codex_exe() -> PathBuf {
    PathBuf::from(if cfg!(windows) {
        "C:/codex/codex.exe"
    } else {
        "/opt/codex/bin/codex"
    })
}

fn process(parent: i32, start: u64) -> FakeProcess {
    FakeProcess {
        parent,
        uid: UID,
        start,
        ..FakeProcess::default()
    }
}

fn world() -> World {
    world_with_clock(StartClock::Ticks)
}

fn world_with_clock(clock: StartClock) -> World {
    let temp = tempfile::tempdir().unwrap();
    let mut config = LocalConfig::from_env(&|_| None, temp.path());
    config.uid = UID;
    config.auto_activate_excluded_dirs = vec!["/tmp".into(), "/var/tmp".into()];
    let table = Arc::new(FakeProcesses {
        clock: Some(clock),
        ..Default::default()
    });
    table.trust(codex_exe());
    World {
        sessions: LocalSessions::new(config, table.clone()),
        table,
        _temp: temp,
    }
}

fn native_user_turn(trigger: &str) -> serde_json::Value {
    serde_json::json!({"type":"event_msg","payload":{
        "type":"task_started","turn_id":TURN,"root_turn_id":TURN,
        "turn_attribution":{"turn_id":TURN,"root_turn_id":TURN,
            "turn_trigger":trigger,"parent_turn_id":null,"initiating_agent_path":null}}})
}

fn append_record(w: &World, id: &str, value: &serde_json::Value) {
    use std::io::Write;
    let path = w
        .sessions
        .config
        .codex
        .home
        .join(format!("rollout-test-{id}.jsonl"));
    writeln!(
        std::fs::OpenOptions::new().append(true).open(path).unwrap(),
        "{value}"
    )
    .unwrap();
}

/// Model a desktop writer holding root rollouts while IPC has no window owner.
fn seed(w: &World, ids: &[&str]) -> rusqlite::Connection {
    let home = &w.sessions.config.codex.home;
    std::fs::create_dir_all(home).unwrap();
    let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
    db.execute_batch("create table threads (id text primary key, title text, cwd text,
        archived integer, source text, updated_at integer, has_user_event integer, thread_source text)").unwrap();
    let mut files = Vec::new();
    let locks = home.join("thread-writer-locks");
    std::fs::create_dir_all(&locks).unwrap();
    for id in ids {
        db.execute("insert into threads values (?1, 'User work', '/code/relay', 0, 'vscode', 1, 1, 'user')", [id]).unwrap();
        let lock = locks.join(format!("{id}.lock"));
        std::fs::write(&lock, "").unwrap();
        let path = home.join(format!("rollout-test-{id}.jsonl"));
        std::fs::write(
            &path,
            format!(
                "{}\n",
                serde_json::json!({"type":"session_meta",
            "payload":{"id":id,"thread_source":"user"}})
            ),
        )
        .unwrap();
        files.extend([lock, path]);
    }
    w.table.insert(
        500,
        FakeProcess {
            executable: Some(codex_exe()),
            arguments: vec!["codex".into(), "app-server".into()],
            open_files: files,
            ..process(1, 52)
        },
    );
    db
}

#[test]
fn trusted_codex_hook_makes_only_proven_runtime_user_chats_reachable() {
    let mut w = world();
    let db = seed(&w, &[THREAD, OTHER]);
    let hook = Arc::new(crate::relay::codex::stop_hook::StopHookInbox::default());
    w.sessions = w.sessions.with_codex_hook(hook.clone());
    let rows = || w.sessions.sessions();
    assert!(rows()
        .iter()
        .filter(|s| s.target.kind == SessionKind::Codex)
        .all(|s| !s.live));
    hook.set_ready(true);
    let candidates = w.sessions.automatic_candidates();
    assert_eq!(candidates.len(), 2);
    assert!(candidates
        .iter()
        .all(|candidate| candidate.runtime.is_some()
            && w.sessions.automatic_candidate_current(candidate)));
    assert!(rows()
        .iter()
        .filter(|s| s.target.kind == SessionKind::Codex)
        .all(|s| s.live));
    let host = w.table.processes.lock().unwrap()[&500].clone();
    w.table.remove(500);
    assert!(candidates
        .iter()
        .all(|candidate| !w.sessions.automatic_candidate_current(candidate)));
    assert!(rows()
        .iter()
        .filter(|s| s.target.kind == SessionKind::Codex)
        .all(|s| !s.live));
    w.table.insert(500, host);
    // An archived sibling and a subagent rollout never inherit reachability.
    db.execute("update threads set archived=1 where id=?1", [OTHER])
        .unwrap();
    assert!(!rows().iter().any(|s| s.target.id == OTHER && s.live));
    let rollout = w
        .sessions
        .config
        .codex
        .home
        .join(format!("rollout-test-{THREAD}.jsonl"));
    std::fs::write(&rollout, format!("{}\n", serde_json::json!({
        "type":"session_meta", "payload": {"id": THREAD, "thread_source":"subagent", "parent_thread_id": OTHER,
        "source":{"subagent":{"thread_spawn":{"parent_thread_id":OTHER}}}}
    }))).unwrap();
    assert!(!rows().iter().any(|s| s.target.id == THREAD && s.live));
    hook.set_ready(false);
    assert!(rows()
        .iter()
        .filter(|s| s.target.kind == SessionKind::Codex)
        .all(|s| !s.live));
}

#[test]
/// History limits and missing delivery routes must not hide loaded user chats.
fn runtime_candidates_are_independent_of_deliverability_and_recent_history() {
    let w = world();
    let db = seed(&w, &[THREAD, OTHER]);
    for n in 0..45 {
        let id = format!("550e8400-e29b-41d4-a716-{n:012}");
        db.execute(
            "insert into threads values (?1, 'History', '/code/relay', 0, 'vscode', 99, 1, 'user')",
            [&id],
        )
        .unwrap();
    }
    assert!(w.sessions.auto_activation_sessions().is_empty());
    let candidates = w.sessions.automatic_candidates();
    assert_eq!(candidates.len(), 2);
    assert!(candidates.iter().all(|c| !c.session.live
        && c.runtime.is_some()
        && w.sessions.automatic_candidate_current(c)));
    let rows = w.sessions.sessions();
    assert!(rows.iter().any(|s| s.target.id == THREAD && !s.live));
    // More than five minutes of idle is not absence: fresh kernel proof,
    // rather than a hook timestamp, keeps both targets present.
    assert!(w
        .sessions
        .present_targets(&rows)
        .contains(&Target::new(SessionKind::Codex, THREAD)));
    w.table.remove(500);
    assert!(candidates
        .iter()
        .all(|c| !w.sessions.automatic_candidate_current(c)));
    assert!(w.sessions.automatic_candidates().is_empty());
}

#[test]
/// Runtime ownership alone cannot admit internal or archived catalog records.
fn internal_archived_exec_and_subagent_rows_cannot_join() {
    for sql in [
        "has_user_event=0",
        "thread_source='internal'",
        "source='exec'",
        "archived=1",
        "source='unknown'",
    ] {
        let w = world();
        let db = seed(&w, &[THREAD]);
        db.execute(&format!("update threads set {sql}"), [])
            .unwrap();
        assert!(w.sessions.automatic_candidates().is_empty(), "{sql}");
    }
    let w = world();
    let _db = seed(&w, &[THREAD]);
    let path = w
        .sessions
        .config
        .codex
        .home
        .join(format!("rollout-test-{THREAD}.jsonl"));
    std::fs::write(
        path,
        format!(
            "{}\n",
            serde_json::json!({"type":"session_meta","payload":{
        "id":THREAD,"thread_source":"subagent","parent_thread_id":OTHER,
        "source":{"subagent":{"thread_spawn":{"parent_thread_id":OTHER}}}}})
        ),
    )
    .unwrap();
    assert!(w.sessions.automatic_candidates().is_empty());
}

#[test]
/// Native user attribution compensates for absent or stale catalog flags.
fn native_remote_and_composer_turns_admit_an_unset_database_user_flag() {
    for trigger in ["remote_android", "composer"] {
        for missing_column in [false, true] {
            let w = world();
            let db = seed(&w, &[THREAD]);
            if missing_column {
                db.execute("alter table threads drop column has_user_event", [])
                    .unwrap();
            } else {
                db.execute("update threads set has_user_event=0", [])
                    .unwrap();
            }
            assert!(w.sessions.automatic_candidates().is_empty());
            append_record(&w, THREAD, &native_user_turn(trigger));
            let candidate = w.sessions.automatic_candidates().pop().unwrap();
            assert!(!candidate.session.live);
            assert!(w.sessions.automatic_candidate_current(&candidate));
            db.execute("update threads set archived=1", []).unwrap();
            assert!(!w.sessions.automatic_candidate_current(&candidate));
        }
    }
}

#[test]
/// Prompt text, incomplete records and agent-triggered turns confer no authority.
fn fallback_user_evidence_rejects_internal_turns_and_prompt_text() {
    for change in [
        "agent",
        "unknown",
        "user_without_terminal",
        "parent",
        "initiator",
        "root",
        "turn",
        "missing",
        "prompt",
        "partial",
    ] {
        let w = world();
        let db = seed(&w, &[THREAD]);
        db.execute("update threads set has_user_event=0", [])
            .unwrap();
        let mut event = native_user_turn("remote_android");
        match change {
            "agent" => {
                event["payload"]["turn_attribution"]["turn_trigger"] =
                    "app_tool_create_thread".into()
            }
            "unknown" => event["payload"]["turn_attribution"]["turn_trigger"] = "unknown".into(),
            "user_without_terminal" => event = native_user_turn("user"),
            "parent" => event["payload"]["turn_attribution"]["parent_turn_id"] = OTHER.into(),
            "initiator" => {
                event["payload"]["turn_attribution"]["initiating_agent_path"] = "/agent".into()
            }
            "root" => event["payload"]["turn_attribution"]["root_turn_id"] = OTHER.into(),
            "turn" => event["payload"]["turn_attribution"]["turn_id"] = OTHER.into(),
            "missing" => {
                event["payload"]["turn_attribution"]
                    .as_object_mut()
                    .unwrap()
                    .remove("parent_turn_id");
            }
            "prompt" => {
                event = serde_json::json!({"type":"response_item","payload":{
                "type":"message","role":"user","content":[{"type":"input_text","text":event.to_string()}]}})
            }
            "partial" => {
                use std::io::Write;
                let path = w
                    .sessions
                    .config
                    .codex
                    .home
                    .join(format!("rollout-test-{THREAD}.jsonl"));
                write!(
                    std::fs::OpenOptions::new().append(true).open(path).unwrap(),
                    "{event}"
                )
                .unwrap();
                assert!(w.sessions.automatic_candidates().is_empty());
                continue;
            }
            _ => unreachable!(),
        }
        append_record(&w, THREAD, &event);
        assert!(w.sessions.automatic_candidates().is_empty(), "{change}");
    }
}

#[test]
/// A proof must fail once its process incarnation or either held file changes.
fn proofs_reject_replaced_inodes_wrong_owner_and_process_reuse() {
    for change in [
        "pid",
        "uid",
        "untrusted",
        "rollout",
        "lock",
        "lock_replaced",
        "held_birth",
    ] {
        let w = world();
        let _db = seed(&w, &[THREAD]);
        let c = w.sessions.automatic_candidates().pop().unwrap();
        let mut host = w.table.processes.lock().unwrap()[&500].clone();
        match change {
            "pid" => host.start += 1,
            "uid" => host.uid += 1,
            "untrusted" => host.executable = Some("/tmp/fake-codex".into()),
            "lock" => host
                .open_files
                .retain(|p| p.extension().and_then(|s| s.to_str()) != Some("lock")),
            "held_birth" => {
                host.opened_files = Some(
                    host.open_files
                        .iter()
                        .map(|p| OpenedFile {
                            path: p.clone(),
                            birth_ns: file_birth_ns(p).map(|n| n + 1),
                        })
                        .collect(),
                );
            }
            _ => {
                let path = host
                    .open_files
                    .iter()
                    .find(|p| {
                        p.extension().and_then(|s| s.to_str())
                            == Some(if change == "lock_replaced" {
                                "lock"
                            } else {
                                "jsonl"
                            })
                    })
                    .unwrap();
                let replacement = path.with_extension("new");
                std::fs::write(&replacement, std::fs::read(path).unwrap()).unwrap();
                std::fs::rename(replacement, path).unwrap();
            }
        }
        w.table.insert(500, host);
        assert!(!w.sessions.automatic_candidate_current(&c), "{change}");
    }
}

#[test]
/// Distinct owners remain ambiguous and directory admission remains enforced.
fn ambiguous_runtime_owners_and_directory_policy_deny_admission() {
    let w = world();
    let db = seed(&w, &[THREAD]);
    let host = w.table.processes.lock().unwrap()[&500].clone();
    w.table.insert(501, FakeProcess { start: 53, ..host });
    assert!(codex_runtime_proofs(&*w.table, UID, &w.sessions.config.codex.home).is_empty());
    w.table.remove(501);
    db.execute("update threads set cwd='/tmp/private'", [])
        .unwrap();
    assert!(w.sessions.automatic_candidates().is_empty());
}

/// Admission, retention and cached presentation must agree across a lifecycle.
async fn assert_stdio_chats_register_and_keep_identity(trigger: &str) {
    let w = world();
    let db = seed(&w, &[THREAD, OTHER]);
    // Real desktop rollouts can record user turns while
    // leaving this catalog flag at zero for the whole conversation.
    db.execute("update threads set has_user_event=0", [])
        .unwrap();
    for id in [THREAD, OTHER] {
        append_record(&w, id, &native_user_turn(trigger));
    }
    let home = w._temp.path();
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let data = home.join("app-data");
    fake_relaycast::sign_in_store(&data, fake_relaycast::WORKSPACE_KEY, &fake.base_url);
    let sessions = Arc::new(w.sessions);
    let (core, _) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: data,
            env: Default::default(),
            version: "test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        },
        Plugins {
            sessions: sessions.clone(),
            ..Default::default()
        },
    );
    core.rediscover_workspace();
    core.store
        .update(|s| s.auto_activate = Some(false))
        .unwrap();
    assert!(core.activate_new_sessions().await.is_empty());
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 0);
    core.store.update(|s| s.auto_activate = Some(true)).unwrap();
    let failures = core.activate_new_sessions().await;
    assert!(
        failures.is_empty(),
        "{failures:?}; requests={:?}; log={:?}",
        fake.calls("POST", "/v1/agents"),
        crate::relay::request_log::snapshot()
    );
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 2);
    assert!(core.activate_new_sessions().await.is_empty());
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 2);
    assert!(core.store.read(|s| {
        s.registrations.iter().all(|r| {
            r.auto_activated == Some(true)
                && r.missing_since.is_none()
                && r.added_by_session != Some(true)
        })
    }));
    assert!(sessions
        .sessions()
        .iter()
        .filter(|s| s.target.kind == SessionKind::Codex)
        .all(|s| !s.live));
    let listed = sessions.sessions();
    *core.session_snapshot.lock().unwrap() = (1, listed);
    let rows = crate::relay::local_methods::sessions_list(&core).await;
    assert!(rows
        .sessions
        .iter()
        .filter(|s| s.target.kind == SessionKind::Codex)
        .all(|s| s.delivery_wait.is_some()));
    // Listing must stay off the provider/SQLite path, even while that
    // provider's database is exclusively locked by its own writer.
    db.execute_batch("begin exclusive").unwrap();
    tokio::time::timeout(
        Duration::from_millis(250),
        crate::relay::local_methods::sessions_list(&core),
    )
    .await
    .expect("cached listing must not wait for the Codex database");
    db.execute_batch("rollback").unwrap();
    core.runtime_presence.lock().unwrap().as_mut().unwrap().0 =
        std::time::Instant::now() - Duration::from_secs(61);
    let rows = crate::relay::local_methods::sessions_list(&core).await;
    assert!(rows.sessions.iter().all(|s| s.delivery_wait.is_none()));
    assert!(core.activate_new_sessions().await.is_empty());
    // Stale proof is denied at the internal registration boundary.
    let c = sessions.automatic_candidates().pop().unwrap();
    db.execute(
        "update threads set archived=1 where id=?1",
        [c.session.target.id.as_str()],
    )
    .unwrap();
    assert!(!sessions.automatic_candidate_current(&c));
    w.table.remove(500);
    core.activate_new_sessions().await;
    let rows = crate::relay::local_methods::sessions_list(&core).await;
    assert!(rows.sessions.iter().all(|s| s.delivery_wait.is_none()));
}

#[tokio::test]
async fn loaded_stdio_chats_register_once_and_keep_identity_without_an_idle_route() {
    assert_stdio_chats_register_and_keep_identity("remote_android").await;
}

#[tokio::test]
async fn composer_stdio_chats_register_once_and_keep_identity_without_an_idle_route() {
    assert_stdio_chats_register_and_keep_identity("composer").await;
}

#[test]
fn duplicate_descriptors_do_not_create_a_second_runtime_owner() {
    let w = world();
    let _db = seed(&w, &[THREAD]);
    let mut host = w.table.processes.lock().unwrap()[&500].clone();
    host.open_files
        .push(host.open_files.last().unwrap().clone());
    w.table.insert(500, host);
    assert_eq!(w.sessions.automatic_candidates().len(), 1);
}

/// Reproduce a copied profile with identical thread identifiers and contents.
fn copied_runtime_files(w: &World, host: &FakeProcess) -> Vec<std::path::PathBuf> {
    let copy = w._temp.path().join("copied-codex-home");
    host.open_files
        .iter()
        .map(|path| {
            let destination = copy.join(path.strip_prefix(&w.sessions.config.codex.home).unwrap());
            std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
            std::fs::copy(path, &destination).unwrap();
            destination
        })
        .collect()
}

#[test]
/// Both held files must belong to the catalog's configured runtime home.
fn copied_or_mixed_profile_files_cannot_authorize_the_configured_catalog() {
    for moved in ["both", "lock", "rollout"] {
        let w = world();
        let _db = seed(&w, &[THREAD]);
        let mut host = w.table.processes.lock().unwrap()[&500].clone();
        let copies = copied_runtime_files(&w, &host);
        for (path, copy) in host.open_files.iter_mut().zip(copies) {
            let lock = path.extension().and_then(|s| s.to_str()) == Some("lock");
            if moved == "both" || (moved == "lock") == lock {
                *path = copy;
            }
        }
        w.table.insert(500, host);
        assert!(w.sessions.automatic_candidates().is_empty(), "{moved}");
        assert!(w.sessions.present_targets(&[]).is_empty(), "{moved}");
    }
}

#[test]
/// A foreign profile cannot suppress a valid owner or replace its authority.
fn another_profiles_same_id_does_not_ambiguate_the_configured_runtime() {
    let mut w = world();
    let _db = seed(&w, &[THREAD]);
    let host = w.table.processes.lock().unwrap()[&500].clone();
    let files = copied_runtime_files(&w, &host);
    w.table.insert(
        501,
        FakeProcess {
            start: 53,
            open_files: files,
            ..host
        },
    );
    let candidate = w.sessions.automatic_candidates().pop().unwrap();
    assert!(w.sessions.automatic_candidate_current(&candidate));
    w.sessions.config.codex.home = w._temp.path().join("copied-codex-home");
    assert!(!w.sessions.automatic_candidate_current(&candidate));
}

#[cfg(unix)]
#[test]
fn a_symlink_to_the_configured_home_preserves_the_same_runtime_authority() {
    let mut w = world();
    let _db = seed(&w, &[THREAD]);
    let alias = w._temp.path().join("codex-home-alias");
    std::os::unix::fs::symlink(&w.sessions.config.codex.home, &alias).unwrap();
    w.sessions.config.codex.home = alias;
    let candidate = w.sessions.automatic_candidates().pop().unwrap();
    assert!(w.sessions.automatic_candidate_current(&candidate));
}

#[test]
fn uppercase_catalog_ids_bind_to_the_normalized_runtime_proof() {
    let w = world();
    let db = seed(&w, &[THREAD]);
    db.execute("update threads set id=upper(id)", []).unwrap();
    let candidate = w.sessions.automatic_candidates().pop().unwrap();
    assert_eq!(candidate.session.target.id, THREAD);
    assert!(w.sessions.automatic_candidate_current(&candidate));
}

#[test]
fn runtime_presence_filters_fleet_ownership_but_keeps_manual_excluded_chats() {
    let w = world();
    let db = seed(&w, &[THREAD]);
    db.execute("update threads set cwd='/tmp/private'", [])
        .unwrap();
    let target = Target::new(SessionKind::Codex, THREAD);
    assert!(w.sessions.automatic_candidates().is_empty());
    assert!(w.sessions.present_targets(&[]).contains(&target));
    w.sessions
        .fleet_owned
        .lock()
        .unwrap()
        .insert(target.clone());
    assert!(!w.sessions.present_targets(&[]).contains(&target));
}

#[test]
/// A hand-registered chat a fleet now owns is not kept present by its lock.
fn registered_presence_skips_fleet_owned_chats() {
    let w = world();
    let db = seed(&w, &[THREAD, OTHER]);
    db.execute("update threads set has_user_event=0", [])
        .unwrap();
    let target = Target::new(SessionKind::Codex, THREAD);
    let other = Target::new(SessionKind::Codex, OTHER);
    let both = [target.clone(), other.clone()];
    assert_eq!(
        w.sessions.registered_present(&both),
        HashSet::from([target.clone(), other.clone()])
    );
    w.sessions
        .fleet_owned
        .lock()
        .unwrap()
        .insert(target.clone());
    assert_eq!(w.sessions.registered_present(&both), HashSet::from([other]));
}

/// A hand-registered stdio app-server chat with no user evidence in the
/// catalog: registration accepted it on its writer lock alone.
///
/// The world's temp directory (its Codex catalog, rollouts and locks) is
/// returned to live until the test ends.
fn hand_registered_core(
    w: World,
    home: &std::path::Path,
) -> (Arc<Core>, Arc<LocalSessions>, tempfile::TempDir) {
    let sessions = Arc::new(w.sessions);
    let (core, _) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app-data"),
            env: Default::default(),
            version: "test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        },
        Plugins {
            sessions: sessions.clone(),
            ..Default::default()
        },
    );
    core.store
        .update(|s| {
            s.registrations.push(
                serde_json::from_value(serde_json::json!({
                    "name": "lead", "agentID": "lead",
                    "target": Target::new(SessionKind::Codex, THREAD),
                    "title": "lead", "baseURL": "https://example.invalid",
                    "registeredAt": "2026-10-28T00:00:00Z"
                }))
                .unwrap(),
            )
        })
        .unwrap();
    (core, sessions, w._temp)
}

fn missing_since(core: &Core) -> Option<String> {
    core.store
        .read(|s| s.registrations[0].missing_since.clone())
}

#[tokio::test]
/// The lock that registration accepted keeps a hand-registered chat present
/// without admitting the unregistered chat beside it.
async fn a_hand_registered_stdio_chat_stays_present_while_its_writer_lock_is_held() {
    let w = world();
    let db = seed(&w, &[THREAD, OTHER]);
    db.execute("update threads set has_user_event=0", [])
        .unwrap();
    let table = w.table.clone();
    let host = table.processes.lock().unwrap()[&500].clone();
    let temp = tempfile::tempdir().unwrap();
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let data = temp.path().join("app-data");
    fake_relaycast::sign_in_store(&data, fake_relaycast::WORKSPACE_KEY, &fake.base_url);
    let (core, sessions, _world_temp) = hand_registered_core(w, temp.path());
    core.rediscover_workspace();
    core.store.update(|s| s.auto_activate = Some(true)).unwrap();
    assert!(sessions.automatic_candidates().is_empty());
    // No Codex chat has a deliverable route or native user evidence yet.
    assert!(sessions
        .present_targets(&sessions.sessions())
        .iter()
        .all(|t| t.kind != SessionKind::Codex));

    for _ in 0..2 {
        let failures = core.activate_new_sessions().await;
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(missing_since(&core), None);
    }
    // The unregistered chat in the same state is still not admitted.
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 0);
    assert_eq!(core.store.read(|s| s.registrations.len()), 1);

    // The writer drops this thread's lock.
    let mut dropped = host.clone();
    dropped
        .open_files
        .retain(|p| !p.ends_with(format!("{THREAD}.lock")));
    table.insert(500, dropped);
    core.activate_new_sessions().await;
    assert!(missing_since(&core).is_some());

    table.insert(500, host);
    core.activate_new_sessions().await;
    assert_eq!(missing_since(&core), None);

    // The writer exits.
    table.remove(500);
    core.activate_new_sessions().await;
    assert!(missing_since(&core).is_some());
}

#[test]
/// Only a trusted Codex of this user holding this thread's own lock counts.
fn registered_presence_needs_this_threads_lock_held_by_a_trusted_codex() {
    let target = Target::new(SessionKind::Codex, THREAD);
    let w = world();
    let db = seed(&w, &[THREAD]);
    db.execute("update threads set has_user_event=0", [])
        .unwrap();
    assert!(w
        .sessions
        .registered_present(std::slice::from_ref(&target))
        .contains(&target));
    let host = w.table.processes.lock().unwrap()[&500].clone();
    for untrusted in [
        FakeProcess {
            executable: Some("/tmp/fake-codex".into()),
            ..host.clone()
        },
        FakeProcess {
            uid: UID + 1,
            ..host.clone()
        },
    ] {
        w.table.insert(500, untrusted);
        assert!(w
            .sessions
            .registered_present(std::slice::from_ref(&target))
            .is_empty());
    }
    // Another thread's lock never stands in for this one.
    let w = world();
    let db = seed(&w, &[OTHER]);
    db.execute("update threads set has_user_event=0", [])
        .unwrap();
    assert!(w.sessions.registered_present(&[target]).is_empty());
}

/// Orca gives each terminal an embedded Codex. Its TUI holds the writer lock
/// itself and consumes queued messages even without a trusted turn hook.
fn orca_terminal(w: &World) -> rusqlite::Connection {
    let db = seed(w, &[THREAD]);
    db.execute("update threads set source='cli'", []).unwrap();
    let mut processes = w.table.processes.lock().unwrap();
    let host = processes.get_mut(&500).unwrap();
    host.has_terminal = true;
    host.arguments = vec![
        "codex".into(),
        "--no-daemon".into(),
        "-c".into(),
        "shell_environment_policy.set.ORCA_TERMINAL_HANDLE='tab-1'".into(),
    ];
    host.environment.insert(
        "CODEX_HOME".into(),
        w.sessions.config.codex.home.display().to_string(),
    );
    db
}

#[test]
fn orca_terminal_stays_live_outside_the_recent_page_without_a_hook() {
    let w = world();
    let db = orca_terminal(&w);
    db.execute("update threads set has_user_event=0", [])
        .unwrap();
    for n in 0..=codex::DISCOVERY_LIMIT {
        let id = format!("550e8400-e29b-41d4-a716-{n:012}");
        db.execute(
            "insert into threads values (?1, 'History', '/code/relay', 0, 'cli', 99, 1, 'user')",
            [&id],
        )
        .unwrap();
    }
    let target = Target::new(SessionKind::Codex, THREAD);
    assert!(w.sessions.find_session(&target).is_none());
    append_record(&w, THREAD, &native_user_turn("user"));
    assert!(w.sessions.find_session(&target).is_some_and(|s| s.live));
    let candidate = w
        .sessions
        .automatic_candidates()
        .into_iter()
        .find(|candidate| candidate.session.target == target)
        .unwrap();
    assert!(candidate.runtime.is_some());
    assert!(w.sessions.automatic_candidate_current(&candidate));
    let mut host = w.table.processes.lock().unwrap()[&500].clone();
    host.arguments = vec!["codex".into(), "exec".into()];
    w.table.insert(500, host);
    assert!(w.sessions.find_session(&target).is_none());
    assert!(!w.sessions.automatic_candidate_current(&candidate));
    w.table.remove(500);
    assert!(w.sessions.find_session(&target).is_none());
}

#[test]
fn orca_terminal_can_supply_the_queue_binary_missing_from_relays_path() {
    use codex::runner::{tests::FakeRunner, RunOutcome};
    use codex::CodexRoutes;
    let w = world();
    let _db = orca_terminal(&w);
    let mut config = w.sessions.config.codex.clone();
    config.executable = None;
    let ok = || RunOutcome::Exited {
        code: 0,
        stdout: format!("Queued message q1 for thread {THREAD}.\n"),
        stderr: String::new(),
    };
    let runner = Arc::new(FakeRunner::answering([ok(), ok()]));
    let routes =
        SystemCodexRoutes::with_runner(config.clone(), w.table.clone(), UID, runner.clone());
    assert_eq!(routes.queue_send(THREAD, "hello"), Ok(()));
    let runs = runner.runs.lock().unwrap().clone();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|run| run.0 == codex_exe()));
    assert_eq!(runs[0].1, ["queue", "--help"]);
    assert_eq!(runs[1].1, ["queue", "--thread", THREAD, "--message=hello"]);
    assert_eq!(*runner.run_homes.lock().unwrap(), vec![config.home; 2]);
    assert_eq!(
        *runner.run_sqlite_homes.lock().unwrap(),
        vec![config.sqlite_home; 2]
    );
}

#[test]
fn orca_windows_terminal_uses_userprofile_when_home_is_missing_or_different() {
    use codex::runner::{tests::FakeRunner, RunOutcome};
    use codex::CodexRoutes;
    let w = world_with_clock(StartClock::Windows);
    let _db = orca_terminal(&w);
    let mut config = w.sessions.config.codex.clone();
    config.executable = None;
    let mut host = w.table.processes.lock().unwrap()[&500].clone();
    host.environment.remove("CODEX_HOME");
    host.environment.insert(
        "USERPROFILE".into(),
        config.home.parent().unwrap().display().to_string(),
    );
    let runner = Arc::new(FakeRunner::answering((0..3).map(|_| RunOutcome::Exited {
        code: 0,
        stdout: format!("Queued message q1 for thread {THREAD}.\n"),
        stderr: String::new(),
    })));
    let routes = SystemCodexRoutes::with_runner(config, w.table.clone(), UID, runner.clone());
    w.table.insert(500, host.clone());
    assert_eq!(routes.queue_send(THREAD, "hello"), Ok(()));

    let shell_home = w._temp.path().join("shell");
    std::fs::create_dir_all(shell_home.join(".codex")).unwrap();
    host.environment
        .insert("HOME".into(), shell_home.display().to_string());
    w.table.insert(500, host);
    assert_eq!(routes.queue_send(THREAD, "hello"), Ok(()));
    assert_eq!(runner.runs.lock().unwrap().len(), 3);
}

#[test]
fn orca_windows_terminal_uses_home_with_or_without_userprofile() {
    use codex::runner::{tests::FakeRunner, RunOutcome};
    use codex::CodexRoutes;
    let w = world_with_clock(StartClock::Windows);
    let _db = orca_terminal(&w);
    let mut config = w.sessions.config.codex.clone();
    config.executable = None;
    let mut host = w.table.process_record(500).unwrap();
    host.environment.remove("CODEX_HOME");
    host.environment.insert(
        "HOME".into(),
        config.home.parent().unwrap().display().to_string(),
    );
    let runner = Arc::new(FakeRunner::answering((0..3).map(|_| RunOutcome::Exited {
        code: 0,
        stdout: format!("Queued message q1 for thread {THREAD}.\n"),
        stderr: String::new(),
    })));
    let routes = SystemCodexRoutes::with_runner(config, w.table.clone(), UID, runner.clone());
    w.table.insert(500, host.clone());
    assert_eq!(routes.queue_send(THREAD, "hello"), Ok(()));

    let other_profile = w._temp.path().join("other-profile");
    std::fs::create_dir_all(other_profile.join(".codex")).unwrap();
    host.environment
        .insert("USERPROFILE".into(), other_profile.display().to_string());
    w.table.insert(500, host.clone());
    assert_eq!(routes.queue_send(THREAD, "hello"), Ok(()));

    host.environment.insert(
        "CODEX_HOME".into(),
        other_profile.join(".codex").display().to_string(),
    );
    w.table.insert(500, host);
    assert_eq!(
        routes.queue_send(THREAD, "hello"),
        Err(codex::QueueError::NotInstalled)
    );
    assert_eq!(runner.runs.lock().unwrap().len(), 3);
}

#[test]
fn orca_windows_terminal_uses_system_home_when_home_and_userprofile_are_missing() {
    use codex::stop_hook::trust::live::terminal_home_matches;

    let w = world_with_clock(StartClock::Windows);
    let _db = orca_terminal(&w);
    let mut host = w.table.process_record(500).unwrap();
    host.environment.remove("CODEX_HOME");
    w.table.insert(500, host);
    let codex_home = w.sessions.config.codex.home.canonicalize().unwrap();
    let system_home = codex_home.parent();

    assert!(terminal_home_matches(
        &*w.table,
        500,
        &codex_home,
        system_home
    ));
    assert!(!terminal_home_matches(&*w.table, 500, &codex_home, None));
    w.table.unreadable_environment.lock().unwrap().insert(500);
    assert!(!terminal_home_matches(
        &*w.table,
        500,
        &codex_home,
        system_home
    ));
}

#[test]
fn orca_queue_uses_the_configured_cli_first_and_falls_back_when_it_lacks_queue() {
    use codex::runner::{tests::FakeRunner, RunOutcome};
    use codex::CodexRoutes;
    let w = world();
    let _db = orca_terminal(&w);
    let mut config = w.sessions.config.codex.clone();
    let configured = w._temp.path().join("configured-codex");
    config.executable = Some(configured.clone());
    for supported in [true, false] {
        let exit = |code| RunOutcome::Exited {
            code,
            stdout: format!("Queued message q1 for thread {THREAD}.\n"),
            stderr: String::new(),
        };
        let runner = Arc::new(FakeRunner::answering([
            exit(if supported { 0 } else { 2 }),
            exit(0),
            exit(0),
        ]));
        let routes =
            SystemCodexRoutes::with_runner(config.clone(), w.table.clone(), UID, runner.clone());
        assert_eq!(routes.queue_send(THREAD, "hello"), Ok(()));
        let runs = runner.runs.lock().unwrap();
        assert_eq!(runs[0].0, configured);
        if supported {
            assert_eq!(runs.len(), 2);
            assert_eq!(runs[1].0, configured);
        } else {
            assert_eq!(runs.len(), 3);
            assert_eq!(runs[1].0, codex_exe());
            assert_eq!(runs[2].0, codex_exe());
        }
    }
}

#[test]
fn orca_queue_fallback_requires_the_exact_terminal_and_account() {
    use codex::runner::tests::FakeRunner;
    use codex::{CodexRoutes, QueueError};
    let w = world();
    let _db = orca_terminal(&w);
    let mut config = w.sessions.config.codex.clone();
    config.executable = None;
    let runner = Arc::new(FakeRunner::default());
    let routes = SystemCodexRoutes::with_runner(config, w.table.clone(), UID, runner.clone());
    let original = w.table.processes.lock().unwrap()[&500].clone();
    assert_eq!(
        routes.queue_send(OTHER, "hello"),
        Err(QueueError::NotInstalled)
    );
    for change in [
        "foreign",
        "home",
        "sqlite",
        "no_tty",
        "exec",
        "untrusted",
        "ambiguous",
        "resume",
    ] {
        let mut host = original.clone();
        match change {
            "foreign" => host.open_files = copied_runtime_files(&w, &host),
            "home" => {
                host.environment
                    .insert("CODEX_HOME".into(), w._temp.path().display().to_string());
            }
            "sqlite" => {
                host.environment.insert(
                    "CODEX_SQLITE_HOME".into(),
                    w._temp.path().display().to_string(),
                );
            }
            "no_tty" => host.has_terminal = false,
            "exec" => host.arguments.push("exec".into()),
            "untrusted" => host.executable = Some(w._temp.path().join("codex")),
            "ambiguous" => w.table.insert(501, host.clone()),
            "resume" => {
                host.arguments.extend(["resume".into(), THREAD.into()]);
                host.open_files.clear();
            }
            _ => unreachable!(),
        }
        w.table.insert(500, host);
        assert_eq!(
            routes.queue_send(THREAD, "hello"),
            Err(QueueError::NotInstalled),
            "{change}"
        );
        w.table.remove(501);
        assert!(runner.runs.lock().unwrap().is_empty(), "{change}");
    }
}

#[test]
fn late_source_veto_rejects_previously_admitted_runtime_candidate() {
    use crate::relay::session_sources::{RemoteSessions, RemoteSources};
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Source(AtomicBool);
    impl RemoteSessions for Source {
        fn sessions(&self, _: &LocalConfig, _: SessionKind) -> Vec<DiscoveredSession> {
            Vec::new()
        }
        fn may_join(&self, _: &DiscoveredSession) -> Option<bool> {
            self.0.load(Ordering::SeqCst).then_some(false)
        }
    }
    let mut w = world();
    let _db = seed(&w, &[THREAD]);
    let target = Target::new(SessionKind::Codex, THREAD);
    let source = Arc::new(Source(AtomicBool::new(false)));
    w.sessions.config.sources.remote = RemoteSources(vec![source.clone()]);
    let candidate = w
        .sessions
        .automatic_candidates()
        .into_iter()
        .find(|c| c.session.target == target)
        .unwrap();
    assert!(!candidate.source_admitted);
    assert_eq!(candidate.runtime.is_some(), true);
    assert!(w.sessions.automatic_candidate_current(&candidate));
    source.0.store(true, Ordering::SeqCst);
    assert!(!w.sessions.automatic_candidate_current(&candidate));
    source.0.store(false, Ordering::SeqCst);
    assert!(w.sessions.automatic_candidate_current(&candidate));
}
