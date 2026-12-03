//! Requester identity cancellation through actual owned HTTP and Core producer.
use super::*;
// Uses the owned scoped TLS fixture from the parent socket_tests module.
// No daemon/provider is started. Exact false saved tuples are explicit fixture
// phase setup; automatic-cancellation-tests separately use actual reserve().
#[cfg(unix)]
#[tokio::test]
async fn cr19_real_requester_lookup_cancels_only_permanent_exact_unsent_work() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "cr19_real_requester_lookup_cancels_only_permanent_exact_unsent_work"
    )) {
        return;
    }
    use crate::relay::store::{AutomaticReplyAttempt, ReplyClaim, SpawnRequester, StoreHandle};
    use std::sync::atomic::{AtomicUsize, Ordering};
    for phase in [
        "mismatch",
        "missing",
        "transient",
        "malformed-missing-id",
        "malformed-non-string-id",
        "malformed-empty-id",
        "raced-nonce",
        "raced-invocation",
        "raced-protected",
        "raced-dispatch-witness",
    ] {
        let mode = Arc::new(AtomicUsize::new(match phase {
            "missing" => 2,
            "transient" => 3,
            "malformed-missing-id" => 4,
            "malformed-non-string-id" => 5,
            "malformed-empty-id" => 6,
            _ => 0,
        }));
        let active = mode.clone();
        let get_hook: Arc<Mutex<Option<Box<dyn FnMut() + Send>>>> = Arc::default();
        let hook = get_hook.clone();
        let accepted = Arc::new(AtomicUsize::new(0));
        let posted = accepted.clone();
        let fake = support::op_sender_tls::start(Box::new(move |r| {
            if r.method == "GET" && r.path == "/v1/agents/alice" {
                assert_eq!(
                    r.header("Authorization"),
                    Some("Bearer rk_requester_fixture")
                );
                if let Some(mut effect) = hook.lock().unwrap().take() {
                    effect();
                }
                return match active.load(Ordering::SeqCst) {
                    1 => support::op_sender_tls::ok(
                        json!({"id":"original-requester","name":"alice"}),
                    ),
                    2 => support::op_sender_tls::fail(404, "agent_not_found"),
                    3 => support::op_sender_tls::fail(503, "unavailable"),
                    4 => support::op_sender_tls::ok(json!({"name":"alice"})),
                    5 => support::op_sender_tls::ok(json!({"id":42,"name":"alice"})),
                    6 => support::op_sender_tls::ok(json!({"id":"","name":"alice"})),
                    _ => support::op_sender_tls::ok(
                        json!({"id":"different-requester","name":"alice"}),
                    ),
                };
            }
            if r.method == "POST" && r.path == "/v1/dm" {
                assert_eq!(r.header("Authorization"), Some("Bearer at_worker_fixture"));
                assert_eq!(
                    r.header("Idempotency-Key"),
                    Some("desktop-reply-worker-owner-42")
                );
                assert!(
                    r.header("Relay-Sender-Proof").is_none(),
                    "ordinary automatic send has no OP proof"
                );
                assert!(r.header("Relay-Sender-Incarnation").is_none());
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                assert_eq!(body["to"], "alice");
                assert_eq!(body["text"], "frozen answer");
                posted.fetch_add(1, Ordering::SeqCst);
                return support::op_sender_tls::ok(json!({"id":"900000000000000029",
                    "message":{"id":"900000000000000029"},"conversation_id":"dm_test","to":"alice"}));
            }
            support::op_sender_tls::fail(404, "unexpected_fixture_route")
        }));
        let seen = fake.seen.clone();
        let home = tempfile::tempdir().unwrap();
        let config = Config {
            paths: CorePaths::for_socket(home.path().join("core.sock")).unwrap(),
            home: home.path().into(),
            app_data_dir: home.path().join("app-data"),
            env: BTreeMap::new(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        };
        let (core, _signals) = Core::new(config);
        let mut owner: agent_relay_node::relay::store::Registration =
            serde_json::from_value(json!({
                "name":"worker","agentID":"worker-owner","baseURL":fake.url.clone(),
                "target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
                "registeredAt":"2026-12-02T00:00:00Z","workspaceKey":"rk_requester_fixture",
                "replyWithFinalAnswer":true,"spawn":{"nodeID":"node","nodeName":"desk",
                    "invocationID":"inv-1","harness":"codex"}
            }))
            .unwrap();
        owner.spawn.as_mut().unwrap().requester = Some(SpawnRequester {
            name: "alice".into(),
            agent_id: "original-requester".into(),
        });
        let mut row =
            agent_relay_node::relay::spawn::report_back::owed(&owner.agent_id, "42", "alice");
        row.claimed = Some(true);
        let attempt = AutomaticReplyAttempt {
            agent_id: owner.agent_id.clone(),
            message_id: "42".into(),
            nonce: "known-unsent-original".into(),
            sender_agent_id: owner.agent_id.clone(),
            invocation_id: Some("inv-1".into()),
            base_url: fake.url.clone(),
            target: owner.target.clone(),
            destination: row.destination.clone(),
            text: "frozen answer".into(),
            request_key: "desktop-reply-worker-owner-42".into(),
            may_have_sent: false,
        };
        core.store
            .update_current(|s| {
                s.add(owner.clone(), Secret::new("at_worker_fixture"));
                s.replies = Some(vec![row.clone()]);
                s.automatic_reply_attempts = Some(vec![attempt.clone()]);
            })
            .unwrap();
        if phase.starts_with("raced-") {
            let other = StoreHandle::open(core.store.path(), "test");
            *get_hook.lock().unwrap() = Some(Box::new(move || {
                other
                    .update_current(|s| match phase {
                        "raced-nonce" => {
                            let a = &mut s.automatic_reply_attempts.as_mut().unwrap()[0];
                            a.nonce = "newer-nonce".into();
                            a.text = "newer body".into();
                            a.request_key = "newer-key".into();
                        }
                        "raced-invocation" => {
                            s.registrations[0].spawn.as_mut().unwrap().invocation_id =
                                "inv-2".into()
                        }
                        "raced-dispatch-witness" => {
                            // Only dispatch knowledge changes while the actual
                            // requester GET is pending; the owned tuple stays fixed.
                            s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true;
                        }
                        "raced-protected" => {
                            s.reply_claims = Some(vec![ReplyClaim {
                                agent_id: "worker-owner".into(),
                                message_id: "42".into(),
                                owner: "protected-key".into(),
                                journal_actor_id: Some("protected-actor".into()),
                            }])
                        }
                        _ => unreachable!(),
                    })
                    .unwrap();
            }));
        }
        let mut warnings = core.hub.subscribe();
        tokio::time::timeout(Duration::from_secs(20), core.check_replies())
            .await
            .unwrap();
        assert!(
            get_hook.lock().unwrap().is_none(),
            "actual GET must hit/consume independent writer hook"
        );
        assert!(!requests(&seen, "/v1/agents/alice", None).is_empty());
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
        assert!(requests(&seen, "/v1/dm", None).is_empty());
        let guidance: Vec<_> = std::iter::from_fn(|| warnings.try_recv().ok())
            .filter_map(|event| event.data["message"].as_str().map(str::to_string))
            .filter(|message| message.starts_with("@worker cannot send its final answer:"))
            .collect();
        if phase == "transient" || phase.starts_with("malformed-") {
            assert!(
                guidance.is_empty(),
                "an unavailable or malformed lookup is not a permanent-name rejection"
            );
        } else {
            assert_eq!(
                guidance.len(),
                1,
                "one actual requester rejection warning: {phase}"
            );
            let warning = &guidance[0];
            assert!(warning.contains(if phase == "missing" {
                "no agent named @alice"
            } else {
                "returned a different agent"
            }));
            assert!(
                !warning.contains("current holder"),
                "missing or observed replacement never invents a current route"
            );
            assert_eq!(
                warning.contains("Earlier delivery may remain uncertain"),
                phase == "raced-dispatch-witness"
            );
            assert!(!warning.contains("was not sent"));
        }
        if phase == "mismatch" || phase == "missing" {
            core.store.read(|s| {
                assert!(s.replies.is_none());
                assert!(s.automatic_reply_attempts.is_none());
                assert!(s.automatic_reply_releases.0.is_empty());
                assert!(!s.socket_reply_reserved(
                    &owner.agent_id,
                    &agent_relay_node::relay::links::Endpoint::Name("alice".into()),
                    Some("42")
                ));
            });
        } else if phase == "transient" || phase.starts_with("malformed-") {
            core.store.read(|s| {
                assert_eq!(s.replies.as_ref().unwrap()[0], row);
                assert_eq!(s.automatic_reply_attempts.as_ref().unwrap()[0], attempt);
                assert!(s.automatic_reply_releases.0.is_empty());
            });
            mode.store(1, Ordering::SeqCst);
            tokio::time::timeout(Duration::from_secs(20), core.check_replies())
                .await
                .unwrap();
            assert_eq!(
                accepted.load(Ordering::SeqCst),
                1,
                "healthy lookup preserves the original frozen body/key after unavailable or malformed lookup"
            );
            assert!(
                core.activity_list(None).iter().any(|a| a.outcome
                    == crate::relay::delivery::DeliveryOutcome::Answered
                    && a.preview == "frozen answer"),
                "actual successful SDK completion, not only a POST counter or terminal cleanup"
            );
            assert_eq!(requests(&seen, "/v1/dm", None).len(), 1);
            core.store.read(|s| {
                assert!(s.automatic_reply_attempts.is_none());
                assert_eq!(s.replies.as_ref().unwrap()[0].claimed, Some(true));
            });
        } else {
            core.store.read(|s| {
                assert!(s.replies.is_some());
                let kept = &s.automatic_reply_attempts.as_ref().unwrap()[0];
                if phase == "raced-nonce" {
                    assert_eq!(kept.nonce, "newer-nonce");
                    assert_eq!(kept.text, "newer body");
                    assert_eq!(kept.request_key, "newer-key");
                } else if phase == "raced-dispatch-witness" {
                    let mut possibly_sent = attempt.clone();
                    possibly_sent.may_have_sent = true;
                    assert_eq!(kept, &possibly_sent, "only the dispatch witness changed");
                    assert_eq!(s.replies.as_ref().unwrap()[0], row);
                    assert!(
                        s.reply_claims.is_none(),
                        "no competing claim was introduced"
                    );
                    assert_eq!(
                        s.registrations[0].spawn.as_ref().unwrap().invocation_id,
                        "inv-1"
                    );
                } else {
                    assert_eq!(kept, &attempt);
                }
                if phase == "raced-invocation" {
                    assert_eq!(
                        s.registrations[0].spawn.as_ref().unwrap().invocation_id,
                        "inv-2"
                    );
                }
                if phase == "raced-protected" {
                    assert_eq!(s.reply_claims.as_ref().unwrap()[0].owner, "protected-key");
                }
                assert!(s.automatic_reply_releases.0.is_empty());
            });
        }
        if phase == "raced-dispatch-witness" {
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            reopened.read(|s| {
                let mut possibly_sent = attempt.clone();
                possibly_sent.may_have_sent = true;
                assert_eq!(
                    s.automatic_reply_attempts.as_ref().unwrap()[0],
                    possibly_sent
                );
                assert_eq!(s.replies.as_ref().unwrap()[0], row);
                assert!(s.reply_claims.is_none());
            });
        }
        core.stop().await;
        drop(core);
        drop(fake); // Owned TLS fake joins; origin-specific test trust is removed.
    }
}
