//! A registration stranded on a rotated workspace key: removal proves the
//! rotation with the current key and leaves, or leaves this computer when
//! the current workspace holds no such agent.

use super::*;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::store::{CleanupKind, PendingCleanup, Registration};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const OLD: &str = "rk_live_old";
const CURRENT: &str = "rk_live_current";

/// One request as Relaycast saw it: method, path, and the bearer key.
type Seen = (String, String, String);

/// A Relaycast stand-in: every request is recorded and answered by
/// `answer(method, path, key)` with a status and a JSON body.
fn relaycast(
    answer: impl Fn(&str, &str, &str) -> (u16, String) + Send + 'static,
) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            let (mut key, mut length) = (String::new(), 0usize);
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                let lower = header.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("authorization: bearer ") {
                    key = header[header.len() - value.len()..].to_string();
                }
                if let Some(value) = lower.strip_prefix("content-length: ") {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let (status, body) = answer(&method, &path, &key);
            log.lock().unwrap().push((method, path, key));
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (base, seen)
}

fn rejected() -> (u16, String) {
    (
        401,
        r#"{"ok":false,"error":{"code":"unauthorized","message":"Invalid API key"}}"#.into(),
    )
}

fn not_found() -> (u16, String) {
    (
        404,
        r#"{"ok":false,"error":{"code":"agent_not_found","message":"Agent not found"}}"#.into(),
    )
}

fn agent(id: &str, name: &str) -> (u16, String) {
    (
        200,
        format!(
            r#"{{"ok":true,"data":{{"id":"{id}","name":"{name}","type":"agent","status":"offline"}}}}"#
        ),
    )
}

fn registration(name: &str, id: &str, base: &str) -> Registration {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "agentID": format!("agent-{name}"),
        "target": {"kind": "codex", "id": id},
        "baseURL": base,
        "registeredAt": "2026-10-14T00:00:00Z",
        "workspaceKey": OLD,
        "missingSince": "2026-10-20T00:00:00Z",
        // These fixtures model automatic cleanup candidates, not live manual rows.
        "autoActivated": true,
    }))
    .unwrap()
}

fn core(base: &str) -> (Arc<Core>, tempfile::TempDir) {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::relay::daemon::Config {
        paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock")).unwrap(),
        home: temp.path().into(),
        app_data_dir: temp.path().join("app-data"),
        env: std::collections::BTreeMap::new(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: crate::relay::push::PushTiming::default(),
        delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
    };
    let (core, _signals) = Core::new(config);
    *core.workspace.lock().unwrap() = Some(crate::relay::workspace::Workspace {
        key: Secret::new(CURRENT),
        base_url: base.into(),
        workspace_id: None,
        source: crate::relay::workspace::WorkspaceSource::Cloud,
        control_url: None,
        gate_url: None,
    });
    (core, temp)
}

fn stranded(core: &Core, base: &str) {
    core.store
        .update(|store| {
            for (name, id) in [
                ("gone", "01a0c221-6806-7210-af25-97e104b15049"),
                ("kept", "01a0c221-6806-7210-af25-97e104b15050"),
            ] {
                store.registrations.push(registration(name, id, base));
                store
                    .tokens
                    .insert(name.into(), Secret::new(format!("at_{name}")));
            }
            store.add_pending_cleanup(PendingCleanup {
                kind: CleanupKind::Agent,
                name: "old-alias".into(),
                base_url: base.into(),
                workspace_key: Secret::new(OLD),
            });
        })
        .unwrap();
}

fn names(core: &Core) -> Vec<String> {
    core.store
        .read(|s| s.registrations.iter().map(|r| r.name.clone()).collect())
}

#[tokio::test]
async fn a_rotated_key_is_proved_by_agent_id_and_every_saved_copy_moves() {
    let (base, seen) = relaycast(|method, path, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", CURRENT) if path == "/v1/agents/gone" => agent("agent-gone", "gone"),
        ("DELETE", CURRENT) => (204, String::new()),
        _ => not_found(),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);

    core.unregister_archived("gone").await.unwrap();

    assert_eq!(names(&core), ["kept"]);
    let deletes: Vec<Seen> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, _)| method == "DELETE")
        .cloned()
        .collect();
    assert_eq!(
        deletes,
        [
            ("DELETE".into(), "/v1/agents/gone".into(), OLD.into()),
            ("DELETE".into(), "/v1/agents/gone".into(), CURRENT.into()),
        ]
    );
    // The other registration and the pending cleanup on the same rotated
    // key now carry the current one, so their writes stop failing too.
    let kept = core
        .store
        .read(|s| s.registrations[0].workspace_key.clone());
    assert_eq!(kept, Some(Secret::new(CURRENT)));
    let cleanup = core.store.read(|s| s.pending_cleanups.clone().unwrap());
    assert_eq!(cleanup[0].workspace_key, Secret::new(CURRENT));
}

#[tokio::test]
async fn an_agent_the_current_workspace_does_not_hold_leaves_this_computer_only() {
    // The current workspace has a different agent under that name: nothing
    // is deleted with the current key, and the stranded registration stops
    // costing writes here.
    let (base, seen) = relaycast(|method, _, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", CURRENT) => agent("someone-else", "gone"),
        _ => (204, String::new()),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);

    core.unregister_archived("gone").await.unwrap();

    assert_eq!(names(&core), ["kept"]);
    assert!(core.store.read(|s| !s.tokens.contains_key("gone")));
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|(method, _, key)| method == "DELETE" && key == CURRENT),
        "another workspace's agent must never be deleted"
    );
    let kept = core
        .store
        .read(|s| s.registrations[0].workspace_key.clone());
    assert_eq!(kept, Some(Secret::new(OLD)), "nothing proved a rotation");
}

#[tokio::test]
async fn a_rejection_the_current_key_cannot_settle_keeps_the_registration() {
    // The current key is rejected too (the core itself needs to sign in
    // again): nothing is proved, the registration stays for a later pass.
    let (base, _seen) = relaycast(|_, _, _| rejected());
    let (core, _temp) = core(&base);
    stranded(&core, &base);

    let error = core.unregister_archived("gone").await.unwrap_err();

    assert!(error.message.contains("HTTP 401"), "{}", error.message);
    assert_eq!(names(&core), ["gone", "kept"]);
}

#[tokio::test]
async fn a_forbidden_write_is_never_retried_with_another_key() {
    let (base, seen) = relaycast(|_, _, _| {
        (
            403,
            r#"{"ok":false,"error":{"code":"forbidden","message":"no"}}"#.into(),
        )
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);

    assert!(core.unregister_archived("gone").await.is_err());

    assert_eq!(names(&core), ["gone", "kept"]);
    assert!(seen.lock().unwrap().iter().all(|(_, _, key)| key == OLD));
}

#[test]
fn only_an_invalid_key_is_a_rejected_key() {
    let api = |status| relaycast::RelayError::Api {
        code: "x".into(),
        message: "x".into(),
        status,
        request_id: None,
        attempts: 1,
        retry_after_ms: None,
        details: None,
    };
    assert!(rejects_the_key(&api(401)));
    assert!(!rejects_the_key(&api(403)));
    assert!(!rejects_the_key(&api(503)));
}

#[tokio::test]
async fn a_presence_write_on_a_rotated_key_lands_with_the_current_one_and_one_out_of_reach_stops() {
    let (base, seen) = relaycast(|method, path, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", CURRENT) if path == "/v1/agents/gone" => agent("agent-gone", "gone"),
        ("GET", CURRENT) => not_found(),
        _ => agent("agent-gone", "gone"),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    let gone = core.store.read(|s| s.registrations[0].clone());
    let write = |key: Secret| {
        let base = base.clone();
        async move { crate::relay::client::update_agent_status(&base, &key, "gone", "idle").await }
    };

    let (result, unreachable) = core
        .write_with_saved_key(&gone, &Secret::new(OLD), write)
        .await;
    assert!(result.is_ok(), "{result:?}");
    assert!(!unreachable);
    let patched: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, _)| method == "PATCH")
        .map(|(_, _, key)| key.clone())
        .collect();
    assert_eq!(patched, [OLD, CURRENT]);

    // A registration the current workspace does not hold: reported out of
    // reach, so its marker and presence are not retried every pass.
    let mut other = registration("elsewhere", "01a0c221-6806-7210-af25-97e104b15051", &base);
    other.agent_id = "agent-elsewhere".into();
    let (result, unreachable) = core
        .write_with_saved_key(&other, &Secret::new(OLD), write)
        .await;
    assert!(result.is_err());
    assert!(unreachable);
}

#[tokio::test]
async fn a_name_marker_on_a_rotated_key_is_published_with_the_current_one() {
    let (base, seen) = relaycast(|method, path, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", CURRENT) if path == "/v1/agents/gone" => agent("agent-gone", "gone"),
        ("GET", CURRENT) => not_found(),
        _ => agent("agent-gone", "gone"),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    core.store
        .update(|s| s.pending_name_markers = Some(vec!["gone".into()]))
        .unwrap();

    core.retry_name_markers().await;

    let patched: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, _)| method == "PATCH")
        .map(|(_, _, key)| key.clone())
        .collect();
    assert_eq!(patched, [OLD, CURRENT]);
    // The saved key changed under the publish, so the marker is sent once
    // more as the registration now stands, with the current key, and done.
    core.retry_name_markers().await;
    let last = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!((last.0.as_str(), last.2.as_str()), ("PATCH", CURRENT));
    assert!(core.store.read(|s| s.pending_name_markers.is_none()));
}

#[tokio::test]
async fn a_name_marker_out_of_reach_is_not_retried_but_a_transient_failure_is() {
    let (base, _seen) = relaycast(|method, _, key| match (method, key) {
        (_, OLD) => rejected(),
        _ => not_found(),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    core.store
        .update(|s| s.pending_name_markers = Some(vec!["gone".into()]))
        .unwrap();
    core.retry_name_markers().await;
    assert!(core.store.read(|s| s.pending_name_markers.is_none()));

    // With no other key to ask, nothing is proved: the marker waits.
    *core.workspace.lock().unwrap() = None;
    core.store
        .update(|s| s.pending_name_markers = Some(vec!["gone".into()]))
        .unwrap();
    core.retry_name_markers().await;
    assert_eq!(
        core.store.read(|s| s.pending_name_markers.clone()),
        Some(vec!["gone".to_string()])
    );
}

/// The warning activity lines published while `run` goes.
async fn warnings_during(core: &Core, run: impl std::future::Future<Output = ()>) -> Vec<String> {
    let mut events = core.hub.subscribe();
    run.await;
    let mut lines = Vec::new();
    while let Ok(event) = events.try_recv() {
        if event.data["level"] == "warning" {
            lines.push(
                event.data["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            );
        }
    }
    lines
}

#[tokio::test]
async fn an_agent_out_of_reach_leaves_revoking_its_webhook_by_id_and_naming_what_is_left() {
    // Nothing is removed by name with the current key (a channel named like
    // its webhook's there may be someone else's); the webhook is revoked by
    // its id, which only this agent's webhook carries.
    let (base, seen) = relaycast(|method, _, key| match (method, key) {
        (_, OLD) => rejected(),
        ("DELETE", CURRENT) => (204, String::new()),
        _ => not_found(),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    core.store
        .update(|s| {
            let gone = &mut s.registrations[0];
            gone.webhook = serde_json::from_value(serde_json::json!({
                "id": "wh_1", "url": "https://hooks.example/wh_1", "token": "wh_live_secret",
                "channelName": "hook-gone", "channelID": "ch_1",
            }))
            .unwrap();
            gone.integration_channel_name = Some("int-gone".into());
            gone.integrations = serde_json::from_value(serde_json::json!([{
                "id": "int_1", "provider": "github", "resource": "repo",
                "workspaceID": "ws_old",
            }]))
            .unwrap();
        })
        .unwrap();

    let warnings = warnings_during(&core, async {
        core.unregister_archived("gone").await.unwrap();
    })
    .await;

    assert_eq!(names(&core), ["kept"]);
    let current: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _, key)| method == "DELETE" && key == CURRENT)
        .map(|(_, path, _)| path.clone())
        .collect();
    assert_eq!(current.len(), 1, "{current:?}");
    assert!(current[0].contains("wh_1"), "{current:?}");
    let warning = warnings.join("\n");
    for named in ["wh_1", "hook-gone", "int-gone", "integration subscriptions"] {
        assert!(warning.contains(named), "{named} not named: {warning}");
    }
}

#[tokio::test]
async fn a_presence_change_out_of_reach_is_dropped_not_retried() {
    let (base, seen) = relaycast(|method, _, key| match (method, key) {
        (_, OLD) => rejected(),
        _ => not_found(),
    });
    let (core, _temp) = core(&base);
    stranded(&core, &base);
    core.presence_pending
        .lock()
        .unwrap()
        .insert("gone".into(), "idle");
    core.announce_pending_presence().await;
    assert!(core.presence_pending.lock().unwrap().is_empty());
    let before = seen.lock().unwrap().len();
    core.announce_pending_presence().await;
    assert_eq!(seen.lock().unwrap().len(), before, "nothing retried");
}

/// Agent Relay Cloud for these tests: hands out relayfile credentials for
/// the stand-in at `base`, which also answers relayfile's routes.
struct RelayfileCloud {
    base: String,
}

impl crate::relay::cloud_session::CloudAccess for RelayfileCloud {
    fn account(&self) -> Option<crate::relay::cloud_session::CloudAccount> {
        None
    }
    fn agent_owner(&self) -> Option<crate::relay::cloud_session::AgentOwner> {
        None
    }
    fn request(
        &self,
        _: &'static str,
        path: String,
        _: Option<serde_json::Value>,
    ) -> futures_util::future::BoxFuture<
        '_,
        Result<serde_json::Value, crate::relay::cloud_session::CloudError>,
    > {
        Box::pin(async move {
            assert!(path.ends_with("/relayfile/delegated-token"), "{path}");
            Ok(serde_json::json!({
                "relayfileToken": RELAYFILE, "relayfileUrl": self.base, "relayfileWorkspaceId": "ws1",
            }))
        })
    }
}

const RELAYFILE: &str = "rf_token";

fn core_with_relayfile(base: &str) -> (Arc<Core>, tempfile::TempDir) {
    let (plain, temp) = core(base);
    let config = plain.config.clone();
    drop(plain);
    let plugins = crate::relay::daemon::Plugins {
        cloud: Arc::new(RelayfileCloud { base: base.into() }),
        ..Default::default()
    };
    let (core, _signals) = Core::with_plugins(config, plugins);
    *core.workspace.lock().unwrap() = Some(crate::relay::workspace::Workspace {
        key: Secret::new(CURRENT),
        base_url: base.into(),
        workspace_id: None,
        source: crate::relay::workspace::WorkspaceSource::Cloud,
        control_url: None,
        gate_url: None,
    });
    (core, temp)
}

/// `gone` holds integrations for `resources`, with saved workspace key
/// `key` and agent token `at_gone`.
fn integrated(core: &Core, base: &str, key: &str, resources: &[&str]) {
    let integrations: Vec<serde_json::Value> = resources
        .iter()
        .enumerate()
        .map(|(i, resource)| {
            serde_json::json!({
                "id": format!("int_{i}"), "provider": "github", "resource": resource,
                "workspaceID": "ws1", "cloudSubscriptionID": format!("rf_sub_{i}"),
            })
        })
        .collect();
    core.store
        .update(|store| {
            let mut gone = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", base);
            gone.workspace_key = Some(Secret::new(key));
            gone.integration_channel_id = Some("ch_int".into());
            gone.integration_channel_name = Some("agent-events-gone".into());
            gone.integrations =
                serde_json::from_value(serde_json::Value::Array(integrations)).unwrap();
            store.registrations.push(gone);
            store.tokens.insert("gone".into(), Secret::new("at_gone"));
        })
        .unwrap();
}

fn empty_list() -> (u16, String) {
    (200, r#"{"ok":true,"data":[]}"#.into())
}

#[tokio::test]
async fn a_revoked_agent_token_does_not_keep_an_agent_whose_integrations_are_removed() {
    // The workspace key works; only the agent's own token is revoked. The
    // agent is deleted next, so its integration channel is not left with
    // that token, and removal finishes instead of repeating forever.
    let (base, seen) = relaycast(|method, _, key| match (method, key) {
        (_, "at_gone") => rejected(),
        ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
        ("GET", CURRENT) => empty_list(),
        _ => (204, String::new()),
    });
    let (core, _temp) = core_with_relayfile(&base);
    integrated(&core, &base, CURRENT, &["acme/api#1"]);

    core.unregister_archived("gone").await.unwrap();

    assert!(names(&core).is_empty());
    let seen = seen.lock().unwrap();
    assert!(!seen.iter().any(|(_, _, key)| key == "at_gone"), "{seen:?}");
    assert!(seen
        .iter()
        .any(|(method, path, _)| method == "DELETE" && path.ends_with("/webhooks/rf_sub_0")));
}

#[tokio::test]
async fn a_workspace_proved_out_of_reach_lets_every_later_integration_go() {
    // The saved key is rejected and the current workspace holds another
    // agent of that name. The first integration proves the workspace out
    // of reach; the second must not keep the agent for the same rejection.
    let (base, _) = relaycast(|method, path, key| match (method, key) {
        (_, OLD) => rejected(),
        ("GET", RELAYFILE) => (200, r#"{"subscriptions":[]}"#.into()),
        ("GET", CURRENT) if path.starts_with("/v1/agents/") => agent("someone-else", "gone"),
        _ => not_found(),
    });
    let (core, _temp) = core_with_relayfile(&base);
    integrated(&core, &base, OLD, &["acme/api#1", "acme/api#2"]);

    let warnings = warnings_during(&core, async {
        core.unregister_archived("gone").await.unwrap();
    })
    .await;

    assert!(names(&core).is_empty());
    let warning = warnings.join("\n");
    for resource in ["acme/api#1", "acme/api#2"] {
        assert!(
            warning.contains(resource),
            "{resource} not named: {warning}"
        );
    }
}

#[test]
fn a_kept_cleanup_error_keeps_its_kind_and_retry_after() {
    let mut limited = RpcError::new(ErrorKind::RateLimited, "relayfile returned HTTP 429.");
    limited.retry_after_secs = Some(30);
    let kept = super::super::removal::cleanup_kept(limited, "gone", "github");
    assert_eq!(kept.data.kind, ErrorKind::RateLimited);
    assert!(kept.data.retryable);
    assert_eq!(kept.retry_after_secs, Some(30));
    assert!(kept
        .message
        .starts_with("Could not remove @gone's github subscription: relayfile returned HTTP 429."));
}

// UNEXECUTED addition for agents/rejected_keys_tests.rs. Uses existing fake.
#[tokio::test]
async fn cr19_a_late_store_replacement_is_not_deleted_locally_after_remote_cleanup() {
    type Hook = Box<dyn FnOnce() + Send>;
    let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
    let effect = hook.clone();
    let (base, seen) = relaycast(move |method, _path, _key| {
        if method == "DELETE" {
            if let Some(effect) = effect.lock().unwrap().take() {
                effect();
            }
            (204, String::new())
        } else {
            not_found()
        }
    });
    let (core, _home) = core(&base);
    core.store
        .update(|s| {
            let mut r = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
            r.auto_activated = Some(true);
            s.registrations.push(r);
            s.tokens.insert("gone".into(), Secret::new("at_old"));
        })
        .unwrap();
    let other = crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix);
    *hook.lock().unwrap() = Some(Box::new(move || {
        other
            .update_current(|s| {
                let r = &mut s.registrations[0];
                r.agent_id = "new-identity".into();
                r.target.id = "new-target".into();
                r.missing_since = None;
            })
            .unwrap();
    }));
    core.unregister_archived("gone").await.unwrap();
    assert!(
        hook.lock().unwrap().is_none(),
        "actual remote request hit the independent-writer barrier"
    );
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m == "DELETE")
            .count(),
        1,
        "decision-point fencing is not a guarantee against a later remote effect"
    );
    core.store.read(|s| {
        let kept = s.registrations.iter().find(|r| r.name == "gone").unwrap();
        assert_eq!(kept.agent_id, "new-identity");
        assert_eq!(kept.target.id, "new-target");
        assert!(kept.missing_since.is_none());
    });
}

// Uses its existing
// core(), registration(), relaycast(), names() helpers and DELETE capture.
#[tokio::test]
async fn cr19_roster_cleanup_rechecks_current_due_before_any_remote_delete() {
    for live_again in [true, false] {
        let (base, seen) = relaycast(|method, _path, _key| {
            if method == "DELETE" {
                (204, String::new())
            } else {
                not_found()
            }
        });
        let (core, _home) = core(&base);
        core.store
            .update(|s| {
                let mut r = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                r.auto_activated = Some(true);
                s.registrations.push(r);
                s.tokens.insert("gone".into(), Secret::new("at_gone"));
            })
            .unwrap();
        // Old due name was sampled before this independent current write.
        let path = core
            .config
            .app_data_dir
            .join(crate::relay::app_store::STORE_FILE);
        let other = crate::relay::store::StoreHandle::open(path, &core.machine_prefix);
        if live_again {
            other
                .update_current(|s| s.registrations[0].missing_since = None)
                .unwrap();
        }
        core.unregister_archived("gone").await.unwrap();
        let deletes = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m == "DELETE")
            .count();
        if live_again {
            assert_eq!(
                deletes, 0,
                "fresh no-longer-due state must win before network"
            );
            assert_eq!(names(&core), ["gone"]);
            assert!(core
                .store
                .read(|s| s.registrations[0].missing_since.is_none()));
        } else {
            assert_eq!(
                deletes, 1,
                "an unchanged actually due automatic identity still leaves"
            );
            assert!(names(&core).is_empty());
        }
    }
}

#[tokio::test]
async fn cr19_current_due_removal_still_waits_for_actual_pending_refusal() {
    for pending in [true, false] {
        let (base, seen) = relaycast(|method, _, _| {
            if method == "DELETE" {
                (204, String::new())
            } else {
                not_found()
            }
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let r = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                s.add(r, Secret::new("at_fixture"));
                if pending {
                    s.queue_refusal("refused-but-unsettled", "agent-gone");
                }
            })
            .unwrap();
        assert!(
            core.store.read(
                |s| crate::relay::agents::roster_publication::current_removal_due(
                    s,
                    &s.registrations[0],
                    &std::collections::HashSet::new(),
                    chrono::Utc::now()
                )
            ),
            "both branches genuinely satisfy current due criteria"
        );
        assert_eq!(
            core.store
                .read(|s| s.has_pending_refusal_for(&s.registrations[0])),
            pending
        );
        core.unregister_archived("gone").await.unwrap();
        let deletes = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m == "DELETE")
            .count();
        if pending {
            assert_eq!(deletes, 0, "due status must not bypass the refusal fence");
            assert_eq!(names(&core), ["gone"]);
            assert!(core.store.read(|s| s.has_pending_refusal("agent-gone")));
        } else {
            assert_eq!(
                deletes, 1,
                "matched due positive actually reaches remote cleanup"
            );
            assert!(names(&core).is_empty());
        }
        core.stop().await;
    }
}

// EXTERNAL UNEXECUTED AUTHOR DRAFT. Append inside agents/rejected_keys_tests.
// Reuses existing owned ephemeral loopback fake; no real provider/credential.
#[tokio::test]
async fn cr19_alias_cleanup_keeps_pre_effect_exact_and_final_local_pair_progress_safe() {
    use crate::relay::store::{AgentAlias, RetiredAlias, StoreHandle};
    type Hook = Box<dyn FnOnce() + Send>;
    fn alias(name: &str, id: &str) -> AgentAlias {
        AgentAlias {
            name: name.into(),
            agent_id: id.into(),
            token: Secret::new("at_public_test_alias"),
            registered_at: "2026-12-02T00:00:00Z".into(),
            gate: None,
        }
    }
    for phase in [
        "ordinary",
        "added",
        "remapped",
        "swapped-pairs",
        "replacement",
        "partial-failure",
    ] {
        let hook: Arc<Mutex<Option<Hook>>> = Arc::default();
        let effect = hook.clone();
        let (base, seen) = relaycast(move |method, path, _key| {
            if method != "DELETE" {
                return not_found();
            }
            if path == "/v1/agents/alias-now" {
                if let Some(effect) = effect.lock().unwrap().take() {
                    effect();
                }
            }
            if phase == "partial-failure" && path == "/v1/agents/alias-old" {
                return (
                    503,
                    r#"{"ok":false,"error":{"code":"unavailable","message":"test"}}"#.into(),
                );
            }
            (204, String::new())
        });
        let (core, _home) = core(&base);
        core.store
            .update_current(|s| {
                let mut r = registration("gone", "01a0c221-6806-7210-af25-97e104b15049", &base);
                r.auto_activated = Some(true);
                r.alias = Some(alias("alias-now", "id-now"));
                r.retired_aliases = Some(vec![RetiredAlias {
                    alias: alias("alias-old", "id-old"),
                    retired_at: "2026-12-02T00:00:00Z".into(),
                }]);
                s.add(r, Secret::new("at_public_test_canonical"));
            })
            .unwrap();
        assert!(core.store.read(
            |s| crate::relay::agents::roster_publication::current_removal_due(
                s,
                &s.registrations[0],
                &std::collections::HashSet::new(),
                chrono::Utc::now()
            )
        ));
        let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
        if matches!(
            phase,
            "added" | "remapped" | "swapped-pairs" | "replacement"
        ) {
            *hook.lock().unwrap() = Some(Box::new(move || {
                other
                    .update_current(|s| {
                        let r = &mut s.registrations[0];
                        match phase {
                            "added" => r.retired_aliases.as_mut().unwrap().push(RetiredAlias {
                                alias: alias("alias-extra", "id-extra"),
                                retired_at: "2026-12-02T00:00:00Z".into(),
                            }),
                            "remapped" => {
                                r.alias.as_mut().unwrap().agent_id = "new-owner-id".into()
                            }
                            "replacement" => {
                                r.agent_id = "replacement-owner".into();
                                r.target.id = "replacement-target".into();
                            }
                            "swapped-pairs" => {
                                // Names and the SET of IDs remain the same. Only
                                // exact pairs expose this replacement.
                                r.alias.as_mut().unwrap().agent_id = "id-old".into();
                                r.retired_aliases.as_mut().unwrap()[0].alias.agent_id =
                                    "id-now".into();
                            }
                            _ => unreachable!(),
                        }
                    })
                    .unwrap();
            }));
        }
        let result = core.unregister_archived("gone").await;
        let deletes: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _, _)| method == "DELETE")
            .map(|(_, path, _)| path.clone())
            .collect();
        if phase == "partial-failure" {
            assert!(result.is_err());
            assert!(deletes.len() >= 2);
            assert_eq!(
                deletes.first().map(String::as_str),
                Some("/v1/agents/alias-now")
            );
            assert_eq!(
                deletes
                    .iter()
                    .filter(|p| p.as_str() == "/v1/agents/alias-now")
                    .count(),
                1,
                "successful alias deletion is not repeated"
            );
            assert!(deletes.iter().skip(1).all(|p| p == "/v1/agents/alias-old"),
                "SDK retries may repeat only the unavailable alias, never canonical or other cleanup");
            core.store.read(|s| {
                let r = s.registration_named("gone").unwrap();
                assert!(
                    r.alias.is_none(),
                    "own successfully removed alias not resurrected"
                );
                assert_eq!(
                    r.retired_aliases.as_ref().unwrap()[0].alias.name,
                    "alias-old"
                );
                assert_eq!(
                    r.retired_aliases.as_ref().unwrap()[0].alias.agent_id,
                    "id-old"
                );
            });
        } else {
            result.unwrap();
            assert_eq!(
                deletes,
                [
                    "/v1/agents/alias-now",
                    "/v1/agents/alias-old",
                    "/v1/agents/gone"
                ]
            );
            if phase == "ordinary" {
                assert!(
                    names(&core).is_empty(),
                    "own alias+retired cleanup must not strand canonical local registration"
                );
                assert!(core.store.read(|s| !s.tokens.contains_key("gone")));
            } else {
                assert!(
                    hook.lock().unwrap().is_none(),
                    "independent writer ran INSIDE first alias DELETE, before local forget"
                );
                assert_eq!(names(&core), ["gone"]);
                core.store.read(|s| {
                    let r = s.registration_named("gone").unwrap();
                    assert_eq!(
                        r.agent_id,
                        if phase == "replacement" {
                            "replacement-owner"
                        } else {
                            "agent-gone"
                        }
                    );
                    match phase {
                        "added" => {
                            assert!(r.alias.is_none());
                            let aliases = r.retired_aliases.as_ref().unwrap();
                            assert_eq!(aliases.len(), 1);
                            assert_eq!(
                                (&*aliases[0].alias.name, &*aliases[0].alias.agent_id),
                                ("alias-extra", "id-extra")
                            );
                        }
                        "remapped" => {
                            let current = r.alias.as_ref().expect("new same-name ID preserved");
                            assert_eq!(
                                (&*current.name, &*current.agent_id),
                                ("alias-now", "new-owner-id")
                            );
                            assert!(
                                r.retired_aliases.is_none(),
                                "only own old retired pair forgotten"
                            );
                        }
                        "replacement" => {
                            assert_eq!(r.target.id, "replacement-target");
                            assert_eq!(r.alias.as_ref().unwrap().agent_id, "id-now");
                            assert_eq!(
                                r.retired_aliases.as_ref().unwrap()[0].alias.agent_id,
                                "id-old"
                            );
                        }
                        "swapped-pairs" => {
                            let current = r.alias.as_ref().unwrap();
                            let retired = &r.retired_aliases.as_ref().unwrap()[0].alias;
                            assert_eq!(
                                (&*current.name, &*current.agent_id),
                                ("alias-now", "id-old")
                            );
                            assert_eq!(
                                (&*retired.name, &*retired.agent_id),
                                ("alias-old", "id-now")
                            );
                        }
                        _ => unreachable!(),
                    }
                });
            }
        }
        core.stop().await;
    }
}
