//! Actual automatic first-attempt transport and terminal/requeue controls.
use super::*;
use crate::relay::daemon::lifecycle_probe::{core as fixture_core, within};
use crate::relay::inject::{InjectOutcome, Injector};
use crate::relay::op_sender::{fifo_test_child, http::tests::fake_engine};
use crate::relay::store::{Payload, ReplyRoute, StoreHandle};
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};

struct Extracted {
    text: Mutex<String>,
    calls: AtomicUsize,
}
impl Injector for Extracted {
    fn inject(&self, _: &Target, _: &str, _: &str) -> InjectOutcome {
        InjectOutcome::Waiting("fixture never injects".into())
    }
    fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Some(self.text.lock().unwrap().clone())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n47_automatic_first_server_error_never_retries_into_auth_or_reextracts_terminal_text() {
    let Some(child_home) = fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n47_automatic_first_server_error_never_retries_into_auth_or_reextracts_terminal_text"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    fifo_test_child::loading(&child_home);
    for destination in ["dm", "address", "thread"] {
        for first_auth in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let extracted = Arc::new(Extracted {
                text: Mutex::new("original frozen answer".into()),
                calls: AtomicUsize::new(0),
            });
            let (core, _push) = fixture_core(
                home.path(),
                crate::relay::daemon::Plugins {
                    injector: extracted.clone(),
                    ..Default::default()
                },
            );
            let path = core.store.path();
            let prefix = core.machine_prefix.clone();
            let posts = Arc::new(AtomicUsize::new(0));
            let count = posts.clone();
            let admissions = Arc::new(Mutex::new(Vec::new()));
            let observed = admissions.clone();
            let (base, seen) = fake_engine(Box::new(move |request| {
                if request.method != "POST" {
                    return None;
                }
                let index = count.fetch_add(1, Ordering::SeqCst);
                let current = StoreHandle::open(path.clone(), &prefix).snapshot();
                let admission = current
                    .automatic_reply_attempts
                    .iter()
                    .flatten()
                    .find(|a| {
                        a.agent_id == "automatic-actor" && a.message_id == "500000000000009773"
                    })
                    .cloned();
                observed
                    .lock()
                    .unwrap()
                    .push((admission, current.replies.clone()));
                // With the old SDK loop, false sees503 then401 IN ONE PASS.
                // The new one-attempt owner must never consume that second
                // response or requeue/re-extract a possibly accepted answer.
                let status = if index == 0 {
                    if first_auth {
                        401
                    } else {
                        503
                    }
                } else if !first_auth && index == 1 {
                    401
                } else {
                    200
                };
                Some((status,match status {
                    401=>json!({"ok":false,"error":{"code":"relaygate_unauthenticated","message":"controlled token refusal"}}).to_string(),
                    503=>json!({"ok":false,"error":{"code":"internal_error","message":"response after possible acceptance"}}).to_string(),
                    _=>json!({"ok":true,"data":{"id":"500000000000009774","agent_name":"worker","agent_id":"automatic-actor","text":"renewed answer","blocks":null,"created_at":"2026-12-04T00:00:00Z"}}).to_string(),
                }))
            }));
            let mut registration: Registration = serde_json::from_value(json!({
                "name":"worker","agentID":"automatic-actor","baseURL":base,
                "target":{"kind":"codex","id":"automatic-fixture-session"},
                "registeredAt":"2026-12-04T00:00:00Z","replyWithFinalAnswer":true,
                "machinePrefix":core.machine_prefix
            }))
            .unwrap();
            registration.gate = Some(crate::relay::store::GateEnrolment {
                recovery: None,
                expires_at: "2099-01-01T00:00:00Z".into(),
                renew_at: "2098-01-01T00:00:00Z".into(),
            });
            let reply = Reply {
                agent_id: "automatic-actor".into(),
                message_id: "500000000000009773".into(),
                destination: match destination {
                    "dm" => Destination::Dm(Payload {
                        value: "peer".into(),
                    }),
                    "address" => Destination::Address(Payload {
                        value: "peer@desktop".into(),
                    }),
                    _ => Destination::thread("500000000000009773"),
                },
                claimed: None,
                sender_name: Some("peer".into()),
                sender_address: Some("peer@desktop".into()),
                channel_id: Some("private-auto-fixture".into()),
                routing_version: Some(1),
            };
            core.store
                .update_current(|s| {
                    s.add(registration.clone(), Secret::new("rg_automatic_original"));
                    s.replies = Some(vec![reply.clone()]);
                    s.reply_routes = Some(vec![ReplyRoute {
                        agent_id: reply.agent_id.clone(),
                        message_id: reply.message_id.clone(),
                        peer_name: reply.sender_name.clone(),
                        peer_address: reply.sender_address.clone(),
                        peer_id: Some("peer-actor".into()),
                        channel_id: reply.channel_id.clone(),
                        kind: Some("dm".into()),
                        ..Default::default()
                    }]);
                })
                .unwrap();
            core.check_replies().await;
            let first_posts = posts.load(Ordering::SeqCst);
            let first_calls = extracted.calls.load(Ordering::SeqCst);
            let after_first = StoreHandle::open(core.store.path(), &core.machine_prefix).snapshot();
            let first_activity = core.activity_list(None);
            *extracted.text.lock().unwrap() = "renewed answer".into();
            if first_auth {
                // Actual new credential for the same owner, after a positively
                // rejected FIRST attempt. No implicit renewal or lost-history
                // permission is being manufactured for the uncertain case.
                core.store
                    .update_current(|s| {
                        s.tokens
                            .insert("worker".into(), Secret::new("rg_automatic_renewed"));
                    })
                    .unwrap();
            }
            core.check_replies().await;
            core.check_replies().await;
            let after_later = StoreHandle::open(core.store.path(), &core.machine_prefix).snapshot();
            let later_calls = extracted.calls.load(Ordering::SeqCst);
            let later_activity = core.activity_list(None);
            let drained = within(Duration::from_secs(5), core.blocking_writes_stopped()).await;
            core.stop().await;
            let log = Arc::clone(&*seen);
            drop(seen);
            let requests = log.lock().unwrap().clone();
            let witnessed = admissions.lock().unwrap().clone();
            assert!(matches!(drained, Ok(true)));
            assert_eq!(
                (first_posts, first_calls),
                (1, 1),
                "one actual first request/extraction: {destination}/{first_auth}"
            );
            assert!(after_first.automatic_reply_attempts.is_none());
            assert_eq!(requests.len(), if first_auth { 2 } else { 1 });
            assert_eq!(
                later_calls,
                if first_auth { 2 } else { 1 },
                "terminal uncertainty never re-extracts changed transcript text"
            );
            assert_eq!(witnessed.len(), requests.len());
            for (index, request) in requests.iter().enumerate() {
                assert_eq!(request.method, "POST");
                assert_eq!(
                    request.path,
                    if destination == "thread" {
                        "/v1/messages/500000000000009773/replies"
                    } else {
                        "/v1/dm"
                    }
                );
                assert_eq!(
                    request.header("Idempotency-Key"),
                    Some("desktop-reply-automatic-actor-500000000000009773")
                );
                assert!(request.header("Relay-Sender-Proof").is_none());
                assert_eq!(
                    request.header("Authorization"),
                    Some(if index == 0 {
                        "Bearer rg_automatic_original"
                    } else {
                        "Bearer rg_automatic_renewed"
                    })
                );
                let expected_text = if index == 0 {
                    "original frozen answer"
                } else {
                    "renewed answer"
                };
                assert_eq!(
                    serde_json::from_slice::<Value>(&request.body).unwrap(),
                    match destination {
                        "dm" => json!({"to":"peer","text":expected_text,"mode":"wait"}),
                        "address" => json!({"address":"peer@desktop","text":expected_text}),
                        _ => json!({"text":expected_text}),
                    }
                );
                let (attempt, rows) = &witnessed[index];
                let attempt = attempt
                    .as_ref()
                    .expect("real fresh file before POST carries its exact frozen attempt");
                assert!(attempt.may_have_sent);
                assert_eq!(attempt.text, expected_text);
                assert_eq!(
                    attempt.request_key,
                    request.header("Idempotency-Key").unwrap()
                );
                assert!(rows.iter().flatten().any(|r| r.agent_id == reply.agent_id
                    && r.message_id == reply.message_id
                    && r.claimed == Some(true)));
            }
            if first_auth {
                assert!(after_first
                    .replies
                    .as_ref()
                    .is_some_and(|rows| rows.len() == 1 && rows[0].claimed != Some(true)));
                assert!(first_activity
                    .iter()
                    .all(|a| a.outcome != DeliveryOutcome::Answered));
                assert_eq!(
                    later_activity
                        .iter()
                        .filter(|a| a.outcome == DeliveryOutcome::Answered)
                        .count(),
                    1
                );
            } else {
                assert_eq!(after_later.replies, after_first.replies);
                assert!(after_first
                    .replies
                    .as_ref()
                    .is_some_and(|rows| rows.len() == 1 && rows[0].claimed == Some(true)));
                assert!(first_activity
                    .iter()
                    .any(|a| a.outcome == DeliveryOutcome::InDoubt));
                assert!(later_activity
                    .iter()
                    .all(|a| a.outcome != DeliveryOutcome::Answered));
            }
            assert!(
                after_later.automatic_reply_attempts.is_none()
                    && after_later.reply_claims.is_none()
            );
            assert_eq!(after_later.registrations, after_first.registrations);
        }
    }
    fifo_test_child::complete(&child_home);
}
