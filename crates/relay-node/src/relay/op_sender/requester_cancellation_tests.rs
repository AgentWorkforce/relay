//! Requester identity cancellation through actual owned HTTP and Core producer.
use super::*;
// Uses the owned scoped TLS fixture from the parent socket_tests module.
// No daemon/provider is started. Exact false saved tuples are explicit fixture
// phase setup; automatic-cancellation-tests separately use actual reserve().
fn requester_store_is_unreserved(core: &Core, expected: &crate::relay::store::Reply) -> bool {
    core.store
        .try_read_current(|s| {
            s.replies.as_ref() == Some(&vec![expected.clone()])
                && expected.claimed != Some(true)
                && s.automatic_reply_attempts.iter().flatten().next().is_none()
                && s.reply_claims.iter().flatten().next().is_none()
        })
        .unwrap_or(false)
}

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
        "raced-body",
        "raced-request-key",
        "raced-full-tuple",
        "raced-invocation",
        "raced-protected",
        "raced-dispatch-witness",
    ] {
        let mut healthy_post_count = None;
        let home = tempfile::tempdir().unwrap();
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
                        }
                        "raced-body" => {
                            s.automatic_reply_attempts.as_mut().unwrap()[0].text =
                                "newer body".into();
                        }
                        "raced-request-key" => {
                            s.automatic_reply_attempts.as_mut().unwrap()[0].request_key =
                                "newer-key".into();
                        }
                        "raced-full-tuple" => {
                            let current = &mut s.automatic_reply_attempts.as_mut().unwrap()[0];
                            current.nonce = "newer-nonce".into();
                            current.text = "newer body".into();
                            current.request_key = "newer-key".into();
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
        assert!(
            !seen.lock().unwrap().iter().any(|r| r.method == "POST"),
            "negative requester phase forbids every POST route, not only DM"
        );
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
            let healthy_start = seen.lock().unwrap().len();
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
            let healthy = seen.lock().unwrap()[healthy_start..].to_vec();
            healthy_post_count = Some(healthy.iter().filter(|r| r.method == "POST").count());
            let requester_get = healthy
                .iter()
                .position(|r| {
                    r.method == "GET"
                        && r.path == "/v1/agents/alice"
                        && r.header("Authorization") == Some("Bearer rk_requester_fixture")
                })
                .expect("healthy retry newly authenticates the actual original requester");
            let posted = healthy
                .iter()
                .position(|r| r.method == "POST" && r.path == "/v1/dm")
                .unwrap();
            assert!(
                requester_get < posted,
                "lookup is before retry POST; mode1 returns original-requester"
            );
            core.store.read(|s| {
                assert!(s.automatic_reply_attempts.is_none());
                assert_eq!(s.replies.as_ref().unwrap()[0].claimed, Some(true));
            });
        } else {
            core.store.read(|s| {
                assert_eq!(s.replies.as_ref(), Some(&vec![row.clone()]),
                    "the complete original claimed reply list survives every raced cancellation: {phase}");
                let kept = &s.automatic_reply_attempts.as_ref().unwrap()[0];
                if phase == "raced-nonce" {
                    let mut newer = attempt.clone();
                    newer.nonce = "newer-nonce".into();
                    assert_eq!(
                        kept, &newer,
                        "only nonce changed; body/key cannot mask the nonce guard"
                    );
                } else if matches!(
                    phase,
                    "raced-body" | "raced-request-key" | "raced-full-tuple"
                ) {
                    let mut current = attempt.clone();
                    if phase != "raced-request-key" {
                        current.text = "newer body".into();
                    }
                    if phase != "raced-body" {
                        current.request_key = "newer-key".into();
                    }
                    if phase == "raced-full-tuple" {
                        current.nonce = "newer-nonce".into();
                    }
                    assert_eq!(
                        kept, &current,
                        "complete newer tuple survives cancellation: {phase}"
                    );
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
        if matches!(
            phase,
            "raced-body" | "raced-request-key" | "raced-full-tuple"
        ) {
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            reopened.read(|store| {
                let mut current = attempt.clone();
                if phase != "raced-request-key" {
                    current.text = "newer body".into();
                }
                if phase != "raced-body" {
                    current.request_key = "newer-key".into();
                }
                if phase == "raced-full-tuple" {
                    current.nonce = "newer-nonce".into();
                }
                assert_eq!(
                    store.automatic_reply_attempts.as_ref().unwrap(),
                    &vec![current],
                    "reopened complete current tuple retained: {phase}"
                );
                assert!(store.automatic_reply_releases.0.is_empty());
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
        if let Some(count) = healthy_post_count {
            assert_eq!(
                count, 1,
                "healthy retry contains only its validated DM POST, across every route"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn n10_actual_requester_gate_wait_rechecks_name_before_reserving_or_posting() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n10_actual_requester_gate_wait_rechecks_name_before_reserving_or_posting"
    )) {
        return;
    }
    use crate::relay::store::{GateEnrolment, SpawnRequester};
    use std::sync::atomic::{AtomicUsize, Ordering};
    for phase in ["reassigned", "unavailable", "unchanged"] {
        let home = tempfile::tempdir().unwrap();
        let mode = Arc::new(AtomicUsize::new(1));
        let active = mode.clone();
        let posted = Arc::new(AtomicUsize::new(0));
        let accepted = posted.clone();
        let inspect_store: Arc<Mutex<Option<(Arc<Core>, crate::relay::store::Reply)>>> =
            Arc::default();
        let inspection = inspect_store.clone();
        let get_count = Arc::new(AtomicUsize::new(0));
        let counted = get_count.clone();
        let no_reservation_at_recheck = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let reservation_witness = no_reservation_at_recheck.clone();
        let fake = support::op_sender_tls::start(Box::new(move |r| {
            if r.method == "GET" && r.path == "/v1/agents/alice" {
                // This registration is Gate-backed. Both real directory
                // lookups use its own saved actor bearer, never the distinct
                // workspace key retained on the registration below.
                assert_eq!(r.header("Authorization"), Some("Bearer at_worker_fixture"));
                assert_ne!(
                    r.header("Authorization"),
                    Some("Bearer rk_requester_fixture"),
                    "Gate requester lookup must not borrow workspace authority"
                );
                if counted.fetch_add(1, Ordering::SeqCst) >= 1 {
                    let location = inspection.lock().unwrap().clone();
                    let unreserved = location.is_some_and(|(core, expected)| {
                        requester_store_is_unreserved(&core, &expected)
                    });
                    reservation_witness.fetch_and(unreserved, Ordering::SeqCst);
                }
                return match active.load(Ordering::SeqCst) {
                    1 => support::op_sender_tls::ok(
                        json!({"id":"original-requester","name":"alice"}),
                    ),
                    3 => support::op_sender_tls::fail(503, "unavailable"),
                    _ => support::op_sender_tls::ok(
                        json!({"id":"replacement-requester","name":"alice"}),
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
                    r.header("Relay-Sender-Proof").is_none()
                        && r.header("Relay-Sender-Incarnation").is_none()
                );
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                assert_eq!(body["to"], "alice");
                assert_eq!(body["text"], "fresh requester answer");
                accepted.fetch_add(1, Ordering::SeqCst);
                return support::op_sender_tls::ok(
                    json!({"id":"900000000000009105","message":{"id":"900000000000009105"}}),
                );
            }
            support::op_sender_tls::fail(404, "unexpected_fixture_route")
        }));
        let seen = fake.seen.clone();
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
        let injector = Arc::new(FakeInjector::default());
        injector.answers.lock().unwrap().insert(
            crate::relay::delivery::policy::MessageRef::of("42"),
            "fresh requester answer".into(),
        );
        let (core, _signals) = Core::with_plugins(
            config,
            Plugins {
                injector,
                ..Plugins::default()
            },
        );
        let mut owner: crate::relay::store::Registration = serde_json::from_value(json!({
            "name":"worker","agentID":"worker-owner","baseURL":fake.url.clone(),
            "target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
            "registeredAt":"2026-12-03T00:00:00Z","workspaceKey":"rk_requester_fixture",
            "replyWithFinalAnswer":true,"spawn":{"nodeID":"node","nodeName":"desk","invocationID":"inv-1","harness":"codex"}
        })).unwrap();
        owner.spawn.as_mut().unwrap().requester = Some(SpawnRequester {
            name: "alice".into(),
            agent_id: "original-requester".into(),
        });
        owner.gate = Some(GateEnrolment {
            recovery: None,
            expires_at: "2099-01-01T00:00:00Z".into(),
            renew_at: "2098-01-01T00:00:00Z".into(),
        });
        let row = crate::relay::spawn::report_back::owed(&owner.agent_id, "42", "alice");
        core.store
            .update_current(|s| {
                s.add(owner.clone(), Secret::new("at_worker_fixture"));
                s.replies = Some(vec![row.clone()]);
            })
            .unwrap();
        let expected_reply = core
            .store
            .try_read_current(|s| {
                s.replies
                    .iter()
                    .flatten()
                    .find(|r| r.agent_id == owner.agent_id && r.message_id == "42")
                    .cloned()
            })
            .unwrap()
            .expect("canonical original reply exists before the Gate wait");
        *inspect_store.lock().unwrap() = Some((core.clone(), expected_reply));
        let gate = core.gate_locks.get("worker");
        let held = gate.lock_owned().await;
        let (_probe, observed) =
            crate::relay::delivery::requester_wait_probe::arm(&core.store.path());
        let actual_wait = async {
            // This current-thread runtime cannot poll this controller between
            // the synchronous observe() and the immediately following held
            // lock_owned().await. Receiving the signal proves that poll yielded
            // at the actual Gate wait after the first successful requester GET.
            let entered = matches!(
                tokio::time::timeout(Duration::from_secs(5), observed).await,
                Ok(Ok(()))
            );
            let first_lookup = requests(&seen, "/v1/agents/alice", None).len() == 1;
            let no_early_post = posted.load(Ordering::SeqCst) == 0;
            let no_reservation = core.store.read(|s| {
                s.automatic_reply_attempts.iter().flatten().next().is_none()
                    && s.reply_claims.iter().flatten().next().is_none()
                    && s.replies.as_ref() == Some(&vec![row.clone()])
            });
            mode.store(
                match phase {
                    "reassigned" => 0,
                    "unavailable" => 3,
                    _ => 1,
                },
                Ordering::SeqCst,
            );
            drop(held); // release on all observations BEFORE assertions
            (entered, first_lookup, no_early_post, no_reservation)
        };
        let checking = tokio::time::timeout(Duration::from_secs(15), core.check_replies());
        let (witness, settled) = tokio::join!(actual_wait, checking);
        let posts_first = requests(&seen, "/v1/dm", None).len();
        let post_wait_calls = seen.lock().unwrap().clone();
        let all_posts_first = post_wait_calls
            .iter()
            .filter(|r| r.method == "POST")
            .count();
        let second_get = post_wait_calls
            .iter()
            .enumerate()
            .filter(|(_, r)| r.method == "GET" && r.path == "/v1/agents/alice")
            .nth(1)
            .map(|(i, _)| i);
        let first_post = post_wait_calls
            .iter()
            .position(|r| r.method == "POST" && r.path == "/v1/dm");
        let persisted = core
            .store
            .try_read_current(|s| {
                let present_owner = s
                    .registrations
                    .iter()
                    .any(|r| r.agent_id == owner.agent_id && r.target == owner.target);
                let no_unfinished = s.automatic_reply_attempts.iter().flatten().next().is_none()
                    && s.reply_claims.iter().flatten().next().is_none();
                let exact_rows: Vec<_> = s
                    .replies
                    .iter()
                    .flatten()
                    .filter(|r| r.agent_id == owner.agent_id && r.message_id == "42")
                    .cloned()
                    .collect();
                let exact_reply_state = match phase {
                    "reassigned" => exact_rows.is_empty(),
                    "unavailable" => {
                        exact_rows == vec![row.clone()] && s.owes_automatic_reply(&owner.agent_id)
                    }
                    "unchanged" => {
                        let mut claimed = row.clone();
                        claimed.claimed = Some(true);
                        exact_rows == vec![claimed]
                    }
                    _ => false,
                };
                present_owner && no_unfinished && exact_reply_state
            })
            .unwrap_or(false);
        let retry_start = seen.lock().unwrap().len();
        let retry = if phase == "unavailable" {
            mode.store(1, Ordering::SeqCst);
            Some(tokio::time::timeout(Duration::from_secs(15), core.check_replies()).await)
        } else {
            None
        };
        let retry_calls = seen.lock().unwrap()[retry_start..].to_vec();
        let all_posts = posted.load(Ordering::SeqCst);
        let answered = core.activity_list(None).iter().any(|a| {
            a.outcome == crate::relay::delivery::DeliveryOutcome::Answered
                && a.preview == "fresh requester answer"
        });
        let healthy =
            tokio::time::timeout(Duration::from_secs(5), core.blocking_writes_stopped()).await;
        core.stop().await;
        assert!(
            witness.0 && witness.1 && witness.2 && witness.3 && settled.is_ok(),
            "actual Gate wait {phase}: {witness:?}"
        );
        assert!(
            second_get.is_some(),
            "requester is rechecked AFTER actual Gate wait"
        );
        assert!(get_count.load(Ordering::SeqCst) >= 2 && no_reservation_at_recheck.load(Ordering::SeqCst),
            "fresh persisted Store is still unreserved DURING the post-Gate requester lookup, not only after cleanup");
        assert!(persisted && matches!(healthy, Ok(true)));
        assert_eq!(
            all_posts_first, posts_first,
            "no unexpected POST route can hide behind the DM counter"
        );
        if phase == "unchanged" {
            assert_eq!(posts_first, 1);
            assert!(second_get.unwrap() < first_post.unwrap());
            assert!(answered);
        } else {
            assert_eq!(
                posts_first, 0,
                "changed/unknown requester has no POST or new reservation"
            );
        }
        if phase == "unavailable" {
            assert!(matches!(retry, Some(Ok(()))) && answered);
            let get = retry_calls
                .iter()
                .position(|r| r.method == "GET" && r.path == "/v1/agents/alice")
                .unwrap();
            let post = retry_calls
                .iter()
                .position(|r| r.method == "POST" && r.path == "/v1/dm")
                .unwrap();
            assert!(get < post);
            assert_eq!(all_posts, 1, "normal separately rechecked retry completes");
            assert_eq!(
                retry_calls.iter().filter(|r| r.method == "POST").count(),
                1,
                "healthy retry contains exactly the one already-validated DM POST"
            );
        } else {
            assert_eq!(all_posts, usize::from(phase == "unchanged"));
        }
    }
}

#[tokio::test]
async fn requester_readonly_witness_rejects_missing_malformed_or_replaced_reply_without_mutating_store(
) {
    for phase in [
        "healthy",
        "missing-file",
        "malformed",
        "missing-row",
        "claimed",
    ] {
        let home = tempfile::tempdir().unwrap();
        let (core, _signals) =
            crate::relay::daemon::lifecycle_probe::core(home.path(), Plugins::default());
        let owner: crate::relay::store::Registration = serde_json::from_value(json!({
            "name":"worker", "agentID":"readonly-owner", "baseURL":"https://unused.invalid",
            "target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
            "registeredAt":"2026-12-04T00:00:00Z", "replyWithFinalAnswer":true
        }))
        .unwrap();
        let row = crate::relay::spawn::report_back::owed(&owner.agent_id, "42", "alice");
        core.store
            .update_current(|s| {
                s.add(owner, Secret::new("fixture-agent-token"));
                s.replies = Some(vec![row]);
            })
            .unwrap();
        let path = core.store.path();
        let baseline = std::fs::read(&path).unwrap();
        let expected = core
            .store
            .try_read_current(|s| s.replies.as_ref().unwrap()[0].clone())
            .unwrap();
        match phase {
            "missing-file" => std::fs::remove_file(&path).unwrap(),
            "malformed" => std::fs::write(&path, b"{broken fixture").unwrap(),
            "missing-row" | "claimed" => {
                let mut changed: crate::relay::store::Store =
                    serde_json::from_slice(&baseline).unwrap();
                if phase == "missing-row" {
                    changed.replies = None;
                } else {
                    changed.replies.as_mut().unwrap()[0].claimed = Some(true);
                }
                std::fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
            }
            _ => {}
        }
        let before = std::fs::read(&path).ok();
        let names = || {
            let mut result: Vec<_> = std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            result.sort();
            result
        };
        let before_names = names();
        let unreserved = requester_store_is_unreserved(&core, &expected);
        let unchanged = before == std::fs::read(&path).ok() && before_names == names();
        // Restore only our intentional test corruption before Core settlement.
        std::fs::write(&path, &baseline).unwrap();
        core.stop().await;
        assert_eq!(
            unreserved,
            phase == "healthy",
            "positive exact-row read required: {phase}"
        );
        assert!(
            unchanged,
            "read-only witness cannot migrate, quarantine or recreate Store: {phase}"
        );
    }
}
