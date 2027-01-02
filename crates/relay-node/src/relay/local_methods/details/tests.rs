use crate::relay::contract::agents::{FileChange, FileChangeKind, SessionEdits, SessionUsage};
use crate::relay::daemon::{Config, Core, Plugins};
use crate::relay::delivery::DeliveryTiming;
use crate::relay::local::{LocalConfig, LocalSessions};
use crate::relay::paths::CorePaths;
use crate::relay::process::{FakeProcess, FakeProcesses};
use crate::relay::push::PushTiming;
use crate::relay::session_facts::SessionHistory;
use crate::relay::store::Target;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const ID: &str = "11111111-2222-3333-4444-555555555555";
const PULL: &str = "https://github.com/acme/shop/pull/412";

struct History;
impl SessionHistory for History {
    fn edits(&self, _: &Target) -> Option<SessionEdits> {
        Some(SessionEdits {
            files: vec![FileChange {
                path: "/r/a".into(),
                change: FileChangeKind::Created,
            }],
            complete: false,
        })
    }
    fn usage(&self, _: &Target) -> Option<SessionUsage> {
        None
    }
}

/// A core beside one Claude Code that runs in the git checkout `home`/work.
fn core(home: &Path, history: Option<Arc<dyn SessionHistory>>) -> Arc<Core> {
    let config = LocalConfig::from_env(&|_| None, home);
    let work = home.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let made = std::process::Command::new("git")
        .args(["init", "-q", "-b", "topic"])
        .arg(&work)
        .status();
    assert!(made.unwrap().success());
    std::fs::write(work.join("new.txt"), "x").unwrap();

    let records = config.claude.registry();
    std::fs::create_dir_all(&records).unwrap();
    let record = json!({"sessionId": ID, "pid": 501, "procStart": 42, "kind": "interactive",
        "entrypoint": "cli", "status": "busy", "cwd": work,
        "messagingSocketPath": "/tmp/test.sock"});
    std::fs::write(records.join("501.json"), record.to_string()).unwrap();
    let folder = config.claude.projects().join("work");
    std::fs::create_dir_all(&folder).unwrap();
    let todo = json!({"type": "assistant", "message": {"model": "claude-a", "content": [
        {"type": "tool_use", "id": "t", "name": "TodoWrite", "input": {"todos": [
            {"content": "Plan", "status": "completed"},
            {"content": "Build", "status": "in_progress"}]}}]}});
    let lines = [
        json!({"type": "permission-mode", "permissionMode": "auto"}),
        json!({"type": "user", "cwd": work, "timestamp": "2027-01-01T00:00:00.000Z",
            "message": {"content": "hi"}}),
        json!({"type": "pr-link", "prUrl": PULL}),
        todo,
    ];
    let lines: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(folder.join(format!("{ID}.jsonl")), lines).unwrap();

    let table = Arc::new(FakeProcesses::default());
    table.insert(
        501,
        FakeProcess {
            uid: config.uid,
            start: 42,
            arguments: vec!["claude".into()],
            has_terminal: true,
            cwd: Some(work),
            ..Default::default()
        },
    );
    let path = std::env::var("PATH").unwrap_or_default();
    Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: home.join("app"),
            env: [("PATH".to_string(), path)].into(),
            version: "test".into(),
            host_name: "test".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        },
        Plugins {
            sessions: Arc::new(LocalSessions::new(config, table)),
            history,
            ..Default::default()
        },
    )
    .0
}

async fn ask(core: &Arc<Core>, method: &str, params: Value) -> Value {
    super::super::call(core, method, params)
        .await
        .unwrap()
        .unwrap()
}

/// The listed row once its facts are read.
async fn row(core: &Arc<Core>) -> Value {
    for _ in 0..2000 {
        let list = ask(core, "sessions.list", json!({})).await;
        if let Some(row) = list["sessions"].as_array().unwrap().first() {
            if row.get("links").is_some() {
                return row.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no row with facts");
}

#[tokio::test]
async fn a_row_has_its_facts_and_details_what_was_asked_for() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path().canonicalize().unwrap();
    let core = core(&home, None);
    let watching = tokio::spawn(super::super::watch(core.clone()));
    let row = row(&core).await;
    watching.abort();
    let work = home.join("work");
    assert_eq!(
        row["git"],
        json!({"root": work, "branch": "topic", "worktree": false})
    );
    assert_eq!(row["links"], json!([{"kind": "pull_request", "url": PULL}]));
    assert_eq!(row["model"], "claude-a");
    assert_eq!(row["created_at_ms"], 1_798_761_600_000_i64);
    // This computer has no node, and nobody is known to have started it.
    assert!(row.get("node").is_none() && row.get("started_by").is_none());

    let target = json!({"kind": "claude-terminal", "id": ID});
    let include = json!([
        "edits",
        "uncommitted",
        "tasks",
        "usage",
        "permissions",
        "later"
    ]);
    let all = json!({"target": target, "include": include});
    assert_eq!(
        ask(&core, "sessions.details", all).await,
        json!({
            "uncommitted": [{"path": work.join("new.txt"), "change": "created"}],
            "tasks": [{"title": "Plan", "status": "completed"},
                {"title": "Build", "status": "in_progress"}],
            "permissions": {"approvals": "auto"},
        })
    );
    let one = json!({"target": target, "include": ["permissions"]});
    assert_eq!(
        ask(&core, "sessions.details", one).await,
        json!({"permissions": {"approvals": "auto"}})
    );
    // One that is not listed is not looked up.
    let other = json!({"kind": "claude-terminal", "id": ID.replace('1', "2")});
    let other = json!({"target": other, "include": ["permissions"]});
    assert_eq!(ask(&core, "sessions.details", other).await, json!({}));
}

#[tokio::test]
async fn edits_come_from_the_embedding_apps_history() {
    let home = tempfile::tempdir().unwrap();
    let core = core(home.path(), Some(Arc::new(History)));
    let watching = tokio::spawn(super::super::watch(core.clone()));
    row(&core).await;
    watching.abort();
    let params = json!({"target": {"kind": "claude-terminal", "id": ID},
        "include": ["edits", "usage"]});
    assert_eq!(
        ask(&core, "sessions.details", params).await,
        json!({"edits": {"files": [{"path": "/r/a", "change": "created"}], "complete": false}})
    );
}
