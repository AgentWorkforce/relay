//! Actual session-socket regressions for the new31 production repairs.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test]
async fn present_corrupt_sender_state_never_becomes_an_unsigned_socket_send() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "present_corrupt_sender_state_never_becomes_an_unsigned_socket_send"
    )) {
        return;
    }
    for damage in ["dangling-link", "directory", "malformed"] {
        let (h, _model, private, seen, agent, _fake) = gate_over_https().await;
        let path = private
            .join("op-sender-state")
            .join(format!("{agent}.json"));
        let saved = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        match damage {
            "dangling-link" => {
                std::os::unix::fs::symlink(path.with_extension("missing"), &path).unwrap()
            }
            "directory" => std::fs::create_dir(&path).unwrap(),
            _ => std::fs::write(&path, b"not JSON").unwrap(),
        }
        h.sessions.call_from(
            std::process::id() as i32,
            session(
                SessionKind::Codex,
                CODEX,
                "/Users/me/Projects/Relay Desktop",
            ),
        );
        let before = op_requests(&seen);
        let old_origin_posts = h.fake.calls("POST", "/v1/dm").len();
        let posts = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "POST" && r.path == "/v1/dm")
            .count();
        let body = json!({"to":"alice", "text":"must stay protected"}).to_string();
        let request = format!("POST /send HTTP/1.1\r\nHost: relay\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let (status, answer) = http(&h.relay_socket, request.as_bytes()).await;
        assert_eq!(
            (status, answer["error"]["code"].as_str()),
            (503, Some("save_failed")),
            "{damage}: {answer}"
        );
        assert_eq!(
            op_requests(&seen),
            before,
            "no enroll, renewal or protected dispatch"
        );
        assert_eq!(
            seen.lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/v1/dm")
                .count(),
            posts,
            "no protected or unsigned DM at the current registration origin under any key"
        );
        assert_eq!(
            h.fake.calls("POST", "/v1/dm").len(),
            old_origin_posts,
            "no unsigned DM at the original fake origin either"
        );
        if damage == "directory" {
            std::fs::remove_dir(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::write(&path, saved).unwrap();
        socket_send(
            &h,
            json!({"to":"alice", "text":"regular state restored"}),
            "state-restored",
        )
        .await
        .unwrap();
        h.stop().await;
    }
}

#[tokio::test]
async fn a_binding_401_cannot_downgrade_this_protected_send_after_operator_opt_out() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_binding_401_cannot_downgrade_this_protected_send_after_operator_opt_out"
    )) {
        return;
    }
    struct DefiniteRefusal;
    impl super::super::EnrollmentTransport for DefiniteRefusal {
        fn challenge(
            &self,
            _: &super::super::ChallengeRequest,
        ) -> Result<super::super::Challenge, super::super::TransportError> {
            Err(super::super::TransportError::Refused(
                super::super::Refusal::Invalid,
            ))
        }
        fn enroll(
            &self,
            _: &super::super::EnrollRequest,
        ) -> Result<super::super::Incarnation, super::super::TransportError> {
            Err(super::super::TransportError::Refused(
                super::super::Refusal::Invalid,
            ))
        }
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    let ordinary_token = gate_token_of(&h);
    let unbound = "rg_codex-api_optout";
    swap_in_unbound_token(&h, &model, unbound);
    let cleared = Arc::new(AtomicBool::new(false));
    {
        let mut gate = model.state.lock().unwrap();
        gate.refuse_binding.insert(unbound.into());
        let dir = private.clone();
        let actor = agent.clone();
        let witness = cleared.clone();
        gate.on_register = Some(Box::new(move || {
            let states = super::super::SenderStates::new(&dir);
            // A refused bearer alone is not terminal. Model the operator's
            // separate retry receiving a definitive enrollment refusal first.
            assert!(matches!(
                super::super::run(
                    &states,
                    &super::super::KeyStore::new(&dir),
                    &actor,
                    super::super::Operation::Renew,
                    &DefiniteRefusal
                ),
                Err(super::super::EnrollError::Transport(
                    super::super::TransportError::Refused(super::super::Refusal::Invalid)
                ))
            ));
            assert!(
                states
                    .load(&actor)
                    .unwrap()
                    .pending
                    .as_ref()
                    .unwrap()
                    .terminal
            );
            assert_eq!(
                states.abandon_pending(&actor).unwrap(),
                Some(super::super::Operation::Renew)
            );
            states.set_approved_ref(&actor, None).unwrap();
            witness.store(true, Ordering::SeqCst);
        }));
    }
    let dm_before = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/v1/dm")
        .count();
    let other_origin_dm_before = h.fake.calls("POST", "/v1/dm").len();
    let result = socket_send(
        &h,
        json!({"to":"alice", "text":"protected request"}),
        "optout-during-renew",
    )
    .await;
    assert_eq!(code(result), (504, "send_in_doubt".into()));
    assert!(
        cleared.load(Ordering::SeqCst),
        "operator really cleared terminal renewal and opted out"
    );
    assert!(
        requests(&seen, "/v1/dm", Some("optout-during-renew")).is_empty(),
        "same request must never POST unsigned"
    );
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "POST" && r.path == "/v1/dm")
            .count(),
        dm_before,
        "no same-origin DM under any key or proof mode before the ordinary control"
    );
    assert_eq!(
        h.fake.calls("POST", "/v1/dm").len(),
        other_origin_dm_before,
        "no accidental DM to the original separate fixture before explicit retargeting"
    );
    model.state.lock().unwrap().on_register = None;
    // A distinct ordinary request uses the original fake server and its
    // still-valid original bearer. This is a mode control, not same-origin Gate qualification.
    h.core
        .store
        .update_current(|s| {
            let row = s
                .registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap();
            row.base_url = h.fake.base_url.clone();
            s.tokens.insert(
                "codex-api".into(),
                crate::relay::workspace::Secret::new(ordinary_token.clone()),
            );
        })
        .unwrap();
    h.call(
        IN_CODEX,
        "POST",
        "/send",
        json!({"to":"alice", "text":"separate ordinary operation"}),
    )
    .await
    .unwrap();
    h.stop().await;
}

#[tokio::test]
async fn each_renewed_attempt_uses_its_own_verified_route_in_the_final_callback() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "each_renewed_attempt_uses_its_own_verified_route_in_the_final_callback"
    )) {
        return;
    }
    for phase in ["binding401", "send401"] {
        for restore_old in [false, true] {
            let (h, model, _private, seen, agent, _fake) = gate_over_https().await;
            let parent = "4820";
            let key = "route-metadata";
            h.core
                .store
                .update_current(|s| record_private_dm_route(s, &agent, parent))
                .unwrap();
            seed_unclaimed(&h, &agent, parent);
            if phase == "binding401" {
                swap_in_unbound_token(&h, &model, "rg_metadata_unbound");
                model
                    .state
                    .lock()
                    .unwrap()
                    .refuse_binding
                    .insert("rg_metadata_unbound".into());
            } else {
                model
                    .state
                    .lock()
                    .unwrap()
                    .refuse_send_once
                    .insert(key.into());
            }
            let augmented = Arc::new(AtomicBool::new(false));
            let restored = Arc::new(AtomicBool::new(false));
            {
                let mut gate = model.state.lock().unwrap();
                let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
                let owner = agent.clone();
                let witness = augmented.clone();
                gate.on_register = Some(Box::new(move || {
                    other
                        .update_current(|s| {
                            let route = s
                                .reply_routes
                                .as_mut()
                                .unwrap()
                                .iter_mut()
                                .find(|r| r.agent_id == owner && r.message_id == parent)
                                .unwrap();
                            assert!(route.peer_address.is_none());
                            route.peer_address = Some("alice@laptop".into());
                        })
                        .unwrap();
                    witness.store(true, Ordering::SeqCst);
                }));
                if restore_old {
                    let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
                    let owner = agent.clone();
                    let witness = restored.clone();
                    gate.on_next_binding = Some(Box::new(move || {
                        other
                            .update_current(|s| {
                                let route = s
                                    .reply_routes
                                    .as_mut()
                                    .unwrap()
                                    .iter_mut()
                                    .find(|r| r.agent_id == owner && r.message_id == parent)
                                    .unwrap();
                                assert_eq!(route.peer_address.as_deref(), Some("alice@laptop"));
                                route.peer_address = None;
                            })
                            .unwrap();
                        witness.store(true, Ordering::SeqCst);
                    }));
                }
            }
            let result = socket_send(
                &h,
                json!({"to":"alice", "reply_to":parent, "text":"route metadata"}),
                key,
            )
            .await;
            assert!(
                augmented.load(Ordering::SeqCst),
                "B was installed during renewal"
            );
            let posts = requests(&seen, "/v1/messages/4820/replies", Some(key));
            let first_posts = usize::from(phase == "send401");
            if restore_old {
                assert!(
                    restored.load(Ordering::SeqCst),
                    "A restored after B verification, during binding"
                );
                assert_eq!(code(result), (504, "send_in_doubt".into()));
                assert_eq!(
                    posts.len(),
                    first_posts,
                    "old A cannot satisfy B's admitted callback"
                );
                assert!(!model.state.lock().unwrap().accepted.contains_key(key));
            } else {
                let receipt = result.unwrap();
                assert_eq!(
                    posts.len(),
                    first_posts + 1,
                    "stable B admits one successful protected POST"
                );
                assert_eq!(receipt["reply"]["recipient_checked"], true);
                assert!(model.state.lock().unwrap().accepted.contains_key(key));
            }
            model.state.lock().unwrap().on_register = None;
            h.stop().await;
        }
    }
}

#[tokio::test]
async fn a_final_callback_route_refusal_stays_outcome_only_through_401_and_restore() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_final_callback_route_refusal_stays_outcome_only_through_401_and_restore"
    )) {
        return;
    }
    let (h, model, _private, seen, agent, _fake) = gate_over_https().await;
    let parent = "4821";
    let key = "callback-recovery-latch";
    h.core
        .store
        .update_current(|s| record_private_dm_route(s, &agent, parent))
        .unwrap();
    seed_unclaimed(&h, &agent, parent);
    swap_in_unbound_token(&h, &model, "rg_callback_fence");
    let pruned = Arc::new(AtomicBool::new(false));
    let restored = Arc::new(AtomicBool::new(false));
    {
        let mut gate = model.state.lock().unwrap();
        let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
        let owner = agent.clone();
        let witness = pruned.clone();
        gate.on_next_binding = Some(Box::new(move || {
            other
                .update_current(|s| {
                    s.reply_routes
                        .as_mut()
                        .unwrap()
                        .retain(|r| !(r.agent_id == owner && r.message_id == parent))
                })
                .unwrap();
            witness.store(true, Ordering::SeqCst);
        }));
        gate.refuse_outcome_once = true;
        let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
        let owner = agent.clone();
        let witness = restored.clone();
        gate.on_register = Some(Box::new(move || {
            other
                .update_current(|s| record_private_dm_route(s, &owner, parent))
                .unwrap();
            witness.store(true, Ordering::SeqCst);
        }));
    }
    let body = json!({"to":"alice", "reply_to":parent, "text":"stay recovery-only"});
    let result = socket_send(&h, body.clone(), key).await;
    assert!(pruned.load(Ordering::SeqCst) && restored.load(Ordering::SeqCst));
    assert_eq!(code(result), (504, "send_in_doubt".into()));
    assert!(
        requests(&seen, "/v1/messages/4821/replies", Some(key)).is_empty(),
        "no same-request reupgrade after callback route loss"
    );
    assert_eq!(model.state.lock().unwrap().registers, 1);
    {
        let renewed = format!("Bearer {}", gate_token_of(&h));
        let calls = seen.lock().unwrap();
        let registration = calls
            .iter()
            .rposition(|r| r.method == "POST" && r.path == "/v1/register")
            .expect("actual renewal registration");
        let original_lookup = calls[..registration]
            .iter()
            .find(|r| {
                r.path == "/v1/agent/sender-incarnation/outcome"
                    && serde_json::from_slice::<Value>(&r.body)
                        .ok()
                        .is_some_and(|b| b["request_key"] == key)
            })
            .expect("original lookup before renewal");
        let recovered = calls[registration + 1..]
            .iter()
            .find(|r| {
                r.method == "POST"
                    && r.path == "/v1/agent/sender-incarnation/outcome"
                    && serde_json::from_slice::<Value>(&r.body)
                        .ok()
                        .is_some_and(|b| b["request_key"] == key)
            })
            .expect("renewed bearer must query the exact original after registration");
        assert!(
            recovered.header("Authorization") == Some(renewed.as_str()),
            "outcome uses current renewed bearer"
        );
        assert!(
            recovered.body == original_lookup.body,
            "renewal preserves exact original lookup body"
        );
        let lookup: Value = serde_json::from_slice(&recovered.body).unwrap();
        assert_eq!(lookup.as_object().unwrap().len(), 3);
        assert_eq!(lookup["original_proof_sha256"].as_str().unwrap().len(), 64);
    }
    let queries = requests(&seen, "/v1/dm/conversations", None);
    assert_eq!(
        queries.len(),
        1,
        "no redundant privacy read after recovery decision"
    );
    assert_eq!(
        requests(&seen, "/v1/agent", None)
            .iter()
            .filter(|r| r.method == "GET")
            .count(),
        1,
        "recovery decision also suppresses redundant authenticated self lookup"
    );
    model.state.lock().unwrap().on_register = None;
    socket_send(&h, body, key).await.unwrap();
    assert_eq!(
        requests(&seen, "/v1/messages/4821/replies", Some(key)).len(),
        1,
        "a separate caller retry rechecks and may send"
    );
    h.stop().await;
}

#[tokio::test]
async fn only_explicit_policy_off_retires_a_known_unsent_attempt_without_credentials() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "only_explicit_policy_off_retires_a_known_unsent_attempt_without_credentials"
    )) {
        return;
    }
    use crate::relay::store::AutomaticReplyAttempt;
    for (policy_off, may_have_sent) in [(false, false), (true, false), (true, true)] {
        let (h, _model, _private, seen, agent, _fake) =
            gate_over_https_with_reply_driver(true).await;
        seed_unclaimed(&h, &agent, "4822");
        h.core
            .store
            .update_current(|s| {
                let owner = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.agent_id == agent)
                    .unwrap();
                owner.reply_with_final_answer = Some(!policy_off);
                let target = owner.target.clone();
                let base_url = owner.base_url.clone();
                s.tokens.remove("codex-api");
                let row = s
                    .replies
                    .as_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|r| r.message_id == "4822")
                    .unwrap();
                row.claimed = Some(true);
                s.automatic_reply_attempts = Some(vec![AutomaticReplyAttempt {
                    agent_id: agent.clone(),
                    sender_agent_id: agent.clone(),
                    message_id: "4822".into(),
                    nonce: "known-attempt".into(),
                    invocation_id: None,
                    base_url,
                    target,
                    destination: row.destination.clone(),
                    text: "must not extract or replay".into(),
                    request_key: format!("desktop-reply-{agent}-4822"),
                    may_have_sent,
                }]);
            })
            .unwrap();
        let reads = h.injector.answer_reads.lock().unwrap().len();
        let before = op_requests(&seen);
        h.core.check_replies().await;
        let retired = policy_off && !may_have_sent;
        assert_eq!(
            h.core.store.read(|s| s.automatic_reply_attempts.is_none()),
            retired
        );
        assert_eq!(
            h.core.store.read(|s| s
                .replies
                .iter()
                .flatten()
                .find(|r| r.message_id == "4822")
                .map(|r| r.claimed)),
            if retired { None } else { Some(Some(true)) },
            "policy-off cancellation is pruned, while unknown/possible HTTP remains claimed"
        );
        assert_eq!(
            op_requests(&seen),
            before,
            "no HTTP authority inferred from cancellation or missing credentials"
        );
        assert_eq!(h.injector.answer_reads.lock().unwrap().len(), reads);
        h.stop().await;
    }
}

#[tokio::test]
async fn a_reply_pass_adopts_another_handles_unsent_witness_before_selecting_rows() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_reply_pass_adopts_another_handles_unsent_witness_before_selecting_rows"
    )) {
        return;
    }
    use crate::relay::store::AutomaticReplyAttempt;
    use support::op_sender_tls as tls;
    let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = posts.clone();
    let (h, agent, _, _, _fake) = opted_in_with_reply_driver(false, Box::new(move |r| {
        if r.path == "/v1/messages/4823/replies" {
            count.fetch_add(1, Ordering::SeqCst);
            return tls::ok(json!({"id":"500000000000000123", "agent_id":"fixture", "agent_name":"codex-api", "text":"frozen resumed answer", "blocks":null, "created_at":"2026-12-02T00:00:00Z"}));
        }
        tls::enrollment(r)
    }), Some(("4823", "frozen resumed answer")), true).await;
    seed_unclaimed(&h, &agent, "4823");
    h.core
        .store
        .update_current(|s| {
            let owner = s
                .registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap();
            owner.reply_with_final_answer = Some(true);
            let row = s
                .replies
                .as_mut()
                .unwrap()
                .iter_mut()
                .find(|r| r.message_id == "4823")
                .unwrap();
            row.claimed = Some(true);
            s.automatic_reply_attempts = Some(vec![AutomaticReplyAttempt {
                agent_id: agent.clone(),
                sender_agent_id: agent.clone(),
                message_id: "4823".into(),
                nonce: "adopt-unsent".into(),
                invocation_id: None,
                base_url: owner.base_url.clone(),
                target: owner.target.clone(),
                destination: row.destination.clone(),
                text: "frozen resumed answer".into(),
                request_key: format!("desktop-reply-{agent}-4823"),
                may_have_sent: true,
            }]);
        })
        .unwrap();
    let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
    other
        .update_current(|s| s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = false)
        .unwrap();
    assert!(
        h.core
            .store
            .read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].may_have_sent),
        "first handle is genuinely stale before the pass"
    );
    let reads = h.injector.answer_reads.lock().unwrap().len();
    h.core.check_replies().await;
    assert_eq!(
        posts.load(Ordering::SeqCst),
        1,
        "next standalone pass finds the independently restored witness"
    );
    assert!(h.core.store.read(|s| s.automatic_reply_attempts.is_none()));
    assert_eq!(
        h.injector.answer_reads.lock().unwrap().len(),
        reads,
        "resume the frozen body without re-extraction"
    );
    assert!(
        h.core.activity_list(None).iter().any(|a| {
            a.outcome == crate::relay::delivery::DeliveryOutcome::Answered
                && a.preview == "frozen resumed answer"
        }),
        "actual parsed receipt must publish Answered for the frozen body"
    );
    h.stop().await;
}

#[tokio::test]
async fn terminal_cleanup_recovers_without_reopening_or_replaying_finished_automatic_work() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "terminal_cleanup_recovers_without_reopening_or_replaying_finished_automatic_work"
    )) {
        return;
    }
    use crate::relay::delivery::{claim_save_failures, policy::MessageRef};
    use crate::relay::store::ReplyClaim;
    use support::op_sender_tls as tls;
    for (phase, status, replace_nonce) in [
        ("write", 201, false),
        ("write", 503, false),
        ("settle", 201, false),
        ("write", 201, true),
    ] {
        let holder: Arc<Mutex<Option<std::sync::Weak<crate::relay::daemon::Core>>>> =
            Arc::default();
        let fault = holder.clone();
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = posts.clone();
        let frozen_key = Arc::new(Mutex::new(None::<String>));
        let seen_key = frozen_key.clone();
        let (h, agent, _, _, _fake) = opted_in_with_reply_driver(false, Box::new(move |r| {
            if r.path == "/v1/messages/4824/replies" {
                let key = r.headers.iter().find(|(name,_)| name.eq_ignore_ascii_case("idempotency-key")).map(|(_,value)| value.clone()).expect("each actual POST carries its frozen key");
                let mut frozen = seen_key.lock().unwrap();
                if let Some(original) = frozen.as_ref() { assert_eq!(&key, original); }
                else { assert!(!key.is_empty()); *frozen = Some(key); }
                assert_eq!(serde_json::from_slice::<Value>(&r.body).unwrap(), json!({"text":"terminal answer"}));
                count.fetch_add(1, Ordering::SeqCst);
                let core = fault.lock().unwrap().as_ref().unwrap().upgrade().unwrap();
                if phase == "write" { core.store.fail_writes(true); }
                else { claim_save_failures::arm_settle(&core.store.path(), true); }
                return if status == 201 {
                    tls::ok(json!({"id":"500000000000000124", "agent_id":"fixture", "agent_name":"codex-api", "text":"terminal answer", "blocks":null, "created_at":"2026-12-02T00:00:00Z"}))
                } else { tls::fail(503, "unavailable") };
            }
            tls::enrollment(r)
        }), Some(("4824", "terminal answer")), true).await;
        *holder.lock().unwrap() = Some(Arc::downgrade(&h.core));
        h.core
            .store
            .update_current(|s| {
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == agent)
                    .unwrap()
                    .reply_with_final_answer = Some(true)
            })
            .unwrap();
        seed_unclaimed(&h, &agent, "4824");
        let (activity_agent, reply_ref) = h.core.store.read(|s| {
            let registration = s
                .registrations
                .iter()
                .find(|r| r.agent_id == agent)
                .unwrap();
            let reply = s
                .replies
                .as_ref()
                .unwrap()
                .iter()
                .find(|r| r.agent_id == agent && r.message_id == "4824")
                .unwrap();
            (registration.name.clone(), reply.message_ref())
        });
        h.injector
            .answers
            .lock()
            .unwrap()
            .insert(MessageRef::of("4824"), "terminal answer".into());
        h.core.check_replies().await;
        let expected_outcome = if status == 201 {
            crate::relay::delivery::DeliveryOutcome::Answered
        } else {
            crate::relay::delivery::DeliveryOutcome::InDoubt
        };
        let expected_preview = if status == 201 {
            "terminal answer".to_string()
        } else {
            format!("Reply ref {reply_ref}")
        };
        let expected_detail = if status == 201 {
            "Final answer sent"
        } else {
            "Reply may have arrived; not resent."
        };
        assert!(h.core.activity_list(None).iter().any(|activity| {
            activity.agent == activity_agent
                && activity.outcome == expected_outcome
                && activity.preview == expected_preview
                && activity.detail.as_deref() == Some(expected_detail)
        }), "{phase}/{status}: require the matching owner and actual Answered or privacy-safe InDoubt reference, never absence or generic failure");
        assert_eq!(
            h.core
                .activity_list(None)
                .iter()
                .any(|activity| activity.agent == activity_agent
                    && activity.outcome == crate::relay::delivery::DeliveryOutcome::Answered
                    && activity.preview == "terminal answer"),
            status == 201,
            "preserve the original no-Answered assertion for the503 branch"
        );
        let dispatched_posts = posts.load(Ordering::SeqCst);
        assert_eq!(h.core.store.read(|s| s.automatic_reply_releases.0.len()), 1);
        assert_eq!(
            h.core
                .store
                .read(|s| s.automatic_reply_releases.0[0].visible),
            phase == "settle"
        );
        let reads = h.injector.answer_reads.lock().unwrap().len();
        h.core.check_replies().await;
        assert_eq!(posts.load(Ordering::SeqCst), dispatched_posts);
        assert_eq!(h.injector.answer_reads.lock().unwrap().len(), reads);
        h.core.store.fail_writes(false);
        let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
        other
            .update_current(|s| {
                if replace_nonce {
                    s.automatic_reply_attempts.as_mut().unwrap()[0].nonce =
                        "foreign-producer".into();
                }
                s.reply_claims = Some(vec![ReplyClaim {
                    agent_id: agent.clone(),
                    message_id: "4824".into(),
                    owner: "protected-foreign".into(),
                    journal_actor_id: Some(agent.clone()),
                }]);
                // Cleanup knows this execution finished even if sender authority
                // subsequently disappears; it may remove only its exact attempt.
                s.tokens.remove("codex-api");
            })
            .unwrap();
        claim_save_failures::arm_settle(&h.core.store.path(), false);
        h.core.check_replies().await;
        assert!(h
            .core
            .store
            .read(|s| s.automatic_reply_releases.0.is_empty()));
        assert_eq!(
            h.core.store.read(|s| s.automatic_reply_attempts.is_some()),
            replace_nonce
        );
        assert_eq!(
            h.core
                .store
                .read(|s| s.reply_claims.as_ref().unwrap()[0].owner.clone()),
            "protected-foreign"
        );
        assert_eq!(
            h.core.store.read(|s| s
                .replies
                .as_ref()
                .unwrap()
                .iter()
                .find(|r| r.message_id == "4824")
                .unwrap()
                .claimed),
            Some(true)
        );
        h.core.check_replies().await;
        assert_eq!(
            posts.load(Ordering::SeqCst),
            dispatched_posts,
            "no terminal replay or fresh extraction"
        );
        assert_eq!(h.injector.answer_reads.lock().unwrap().len(), reads);
        let injector = h.injector.clone();
        h.stop().await;
        drop(_fake); // actual TLS listener worker joins before changed assertions
        assert_eq!(dispatched_posts, 1,
            "{phase}/{status}: automatic frozen answers use one HTTP attempt; a503 must not hide behind a later refusal");
        assert_eq!(
            posts.load(Ordering::SeqCst),
            1,
            "{phase}/{status}: later passes and owned cleanup never add another POST"
        );
        assert_eq!(
            injector.answer_reads.lock().unwrap().len(),
            reads,
            "{phase}/{status}: cleanup never re-extracts terminal work"
        );
        let expected_key = format!("desktop-reply-{agent}-4824");
        assert!(frozen_key.lock().unwrap().as_deref() == Some(expected_key.as_str()),
            "{phase}/{status}: the sole actual request carries its exact frozen automatic-operation key");
    }
}

#[tokio::test]
async fn ordinary_unanswered_rows_do_not_each_reload_the_whole_store() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "ordinary_unanswered_rows_do_not_each_reload_the_whole_store"
    )) {
        return;
    }
    let (h, _, _, _, agent, _fake) = gate_over_https_with_reply_driver(true).await;
    h.core.sync_push(Vec::new()).await;
    h.core
        .store
        .update_current(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap()
                .reply_with_final_answer = Some(true)
        })
        .unwrap();
    for n in 0..50 {
        seed_unclaimed(&h, &agent, &format!("unanswered-{n}"));
    }
    let probe = crate::relay::store::StoreReadProbe::new(&h.core.store.path());
    probe.observe(h.core.check_replies()).await;
    assert_eq!(
        h.injector.answer_reads.lock().unwrap().len(),
        50,
        "the pass visited all fifty ordinary candidates"
    );
    assert_eq!(
        probe.count(),
        1,
        "one merged adoption; unchanged prune is a no-op, with no per-row obsolete-attempt reload"
    );
    h.stop().await;
}

#[tokio::test]
async fn a_frozen_plain_dm_answer_is_not_blocked_by_a_newer_automatic_reservation() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_frozen_plain_dm_answer_is_not_blocked_by_a_newer_automatic_reservation"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    use crate::relay::store::AutomaticReplyAttempt;
    let (h, _model, private, seen, agent, _fake) = gate_over_https_with_reply_driver(true).await;
    seed_unclaimed(&h, &agent, "4825");
    let body = json!({"to":"alice", "text":"the answer frozen for A"});
    claim_save_failures::arm(&h.core.store.path(), true);
    let failed = socket_send(&h, body.clone(), "frozen-A").await;
    claim_save_failures::arm(&h.core.store.path(), false);
    assert_eq!(code(failed), (503, "save_failed".into()));
    let pending = super::super::journal::Outbox::new(&private)
        .pending_plan(&agent, "frozen-A")
        .unwrap()
        .unwrap();
    assert_eq!(pending.3.target.as_deref(), Some("4825"));
    assert_eq!(pending.4, Some(false));
    assert!(requests(&seen, "/v1/dm", Some("frozen-A")).is_empty());
    // Retain the actual producer guard while the explicitly driven fixture
    // makes the two manual sends arbitrate against B's durable reservation.
    let _automatic_owner = h.core.automatic_owner_lock(&agent).unwrap();
    seed_unclaimed(&h, &agent, "4826");
    h.core
        .store
        .update_current(|s| {
            let owner = s
                .registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap();
            owner.reply_with_final_answer = Some(true);
            let row = s
                .replies
                .as_mut()
                .unwrap()
                .iter_mut()
                .find(|r| r.message_id == "4826")
                .unwrap();
            row.claimed = Some(true);
            s.automatic_reply_attempts = Some(vec![AutomaticReplyAttempt {
                agent_id: agent.clone(),
                sender_agent_id: agent.clone(),
                message_id: "4826".into(),
                nonce: "newer-B-reservation".into(),
                invocation_id: None,
                base_url: owner.base_url.clone(),
                target: owner.target.clone(),
                destination: row.destination.clone(),
                text: "newer automatic answer".into(),
                request_key: format!("desktop-reply-{agent}-4826"),
                may_have_sent: false,
            }]);
        })
        .unwrap();
    h.core
        .store
        .update_current(|s| {
            let endpoint = crate::relay::links::Endpoint::Name("alice".into());
            assert_eq!(
                s.socket_reply_parent(&agent, &endpoint, None).as_deref(),
                Some("4826")
            );
            assert!(s.socket_reply_reserved(&agent, &endpoint, None));
        })
        .unwrap();
    let before_b = h.core.store.read(|s| s.automatic_reply_attempts.clone());
    // New requests must respect B's ownership; this is not a global bypass.
    assert_eq!(
        code(
            socket_send(
                &h,
                json!({"to":"alice", "text":"new competing request"}),
                "fresh-B"
            )
            .await
        ),
        (409, "reply_answer_pending".into())
    );
    socket_send(&h, body, "frozen-A").await.unwrap();
    assert_eq!(requests(&seen, "/v1/dm", Some("frozen-A")).len(), 1);
    assert!(requests(&seen, "/v1/dm", Some("fresh-B")).is_empty());
    assert_eq!(claim_of(&h, "4825"), Some(true));
    assert!(h.core.store.read(|s| s
        .reply_claims
        .iter()
        .flatten()
        .any(|c| c.message_id == "4825"
            && c.owner == "frozen-A"
            && c.journal_actor_id.as_deref() == Some(agent.as_str()))));
    assert_eq!(
        h.core.store.read(|s| s.automatic_reply_attempts.clone()),
        before_b,
        "B reservation bytes and ownership unchanged"
    );
    assert!(!h.core.store.read(|s| s
        .reply_claims
        .iter()
        .flatten()
        .any(|c| c.message_id == "4826")));
    h.stop().await;
}

#[tokio::test]
async fn frozen_none_checks_new_automatic_reservations_without_claiming_new_answers() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "frozen_none_checks_new_automatic_reservations_without_claiming_new_answers"
    )) {
        return;
    }
    use crate::relay::store::{AutomaticReplyAttempt, StoreHandle};
    for phase in ["none", "unsent", "possible"] {
        let (h, model, private, seen, agent, _fake) = gate_over_https_with_reply_driver(true).await;
        let _automatic_owner = h.core.automatic_owner_lock(&agent).unwrap();
        let key = "none-reservation-fence";
        let body = json!({"to":"alice", "text":"frozen without an answer"});
        // Public real preparation creates Pending under its actor lock, but
        // dropping this operation does not dispatch. A fresh Gate binding is
        // earlier than first journaling, so do not pretend its callback can
        // witness a journal that the fresh-key path has not created yet.
        let (url, bearer) = h.core.store.read(|s| {
            let (registration, token) = s.credential_named("codex-api").unwrap();
            (registration.base_url, token)
        });
        let mut admission = super::super::hook::admit(&private, &agent, Some(key)).unwrap();
        let answer = h
            .core
            .socket_reply_target(
                "codex-api",
                &crate::relay::links::Endpoint::Name("alice".into()),
                None,
                key,
                admission.actor_lock().unwrap(),
            )
            .unwrap();
        assert!(answer.target.is_none() && !answer.pre_queue);
        // Use the real Core selection, as the socket does: absent AnswerPlan
        // is not the explicit frozen Some(AnswerPlan { target: None, .. }).
        admission.answer = Some(answer);
        let pending = super::super::hook::prepare(
            admission,
            &url,
            bearer.expose(),
            &super::super::hook::Target::Name("alice"),
            "frozen without an answer",
            key,
            true,
        )
        .unwrap();
        drop(pending);
        assert!(
            requests(&seen, "/v1/dm", Some(key)).is_empty(),
            "public prepare did not dispatch"
        );
        swap_in_unbound_token(&h, &model, "rg_none_reservation_fixture");
        let other = StoreHandle::open(h.core.store.path(), "test");
        let actor = agent.clone();
        let journal = private.join("op-sender-outbox");
        let hit = Arc::new(AtomicBool::new(false));
        let observed = hit.clone();
        let reserved: Arc<Mutex<Option<AutomaticReplyAttempt>>> = Arc::default();
        let expected = reserved.clone();
        model.state.lock().unwrap().on_next_binding = Some(Box::new(move || {
            // The real preparation preceded this actual binding HTTP callback.
            let entries: Vec<Value> = std::fs::read_dir(&journal)
                .unwrap()
                .map(|entry| {
                    serde_json::from_slice::<Value>(&std::fs::read(entry.unwrap().path()).unwrap())
                        .unwrap()
                })
                .filter(|entry| entry["intent"]["request_key"] == key)
                .collect();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0]["status"], "pending");
            assert!(
                entries[0]
                    .get("answer")
                    .and_then(Value::as_object)
                    .is_some_and(|plan| plan.get("target") == Some(&Value::Null)),
                "actual journal froze no answer target"
            );
            other
                .update_current(|s| {
                    assert!(s.replies.iter().flatten().all(|r| r.agent_id != actor));
                    if phase != "none" {
                        let owner = s
                            .registrations
                            .iter_mut()
                            .find(|r| r.agent_id == actor)
                            .unwrap();
                        owner.reply_with_final_answer = Some(true);
                        let mut row =
                            crate::relay::spawn::report_back::owed(&actor, "4842", "alice");
                        row.claimed = Some(true);
                        let attempt = AutomaticReplyAttempt {
                            agent_id: actor.clone(),
                            sender_agent_id: actor.clone(),
                            message_id: "4842".into(),
                            nonce: "appeared-during-binding".into(),
                            invocation_id: None,
                            base_url: owner.base_url.clone(),
                            target: owner.target.clone(),
                            destination: row.destination.clone(),
                            text: "owned automatic answer".into(),
                            request_key: format!("desktop-reply-{actor}-4842"),
                            may_have_sent: phase == "possible",
                        };
                        s.replies = Some(vec![row]);
                        s.automatic_reply_attempts = Some(vec![attempt.clone()]);
                        *expected.lock().unwrap() = Some(attempt);
                    }
                })
                .unwrap();
            observed.store(true, Ordering::SeqCst);
        }));
        let result = socket_send(&h, body, key).await;
        assert!(
            hit.load(Ordering::SeqCst),
            "actual binding callback must see frozen None before row arrival"
        );
        assert!(model.state.lock().unwrap().on_next_binding.is_none());
        if phase == "none" {
            result.unwrap();
            assert_eq!(
                requests(&seen, "/v1/dm", Some(key)).len(),
                1,
                "unchanged no-reservation positive"
            );
        } else {
            assert_eq!(
                code(result),
                (504, "send_in_doubt".into()),
                "an already journaled operation retains uncertainty on final reservation refusal"
            );
            assert!(
                requests(&seen, "/v1/dm", Some(key)).is_empty(),
                "no protected POST competes with the appeared automatic owner"
            );
            let reopened = StoreHandle::open(h.core.store.path(), "test");
            reopened.read(|s| {
                assert_eq!(
                    s.automatic_reply_attempts.as_ref().unwrap(),
                    &vec![reserved.lock().unwrap().clone().unwrap()]
                );
                assert_eq!(s.replies.as_ref().unwrap()[0].claimed, Some(true));
                assert!(
                    s.reply_claims.is_none(),
                    "frozen None must not claim the new answer"
                );
            });
        }
        h.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_claim_wait_cancels_admission_before_store_unlock() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "ordinary_claim_wait_cancels_admission_before_store_unlock"
    )) {
        return;
    }
    use fs2::FileExt;
    let parent = "n10-fallback-parent";
    let fallback = "automatic answer survives cancelled manual admission";
    let (mut h, private, seen, actor, _fake) = n10_ordinary_fixture(Box::new(move |r| {
        if r.method == "POST" && r.path == "/v1/messages/n10-fallback-parent/replies" {
            return support::op_sender_tls::ok(json!({"id":"500000000000009101",
                "agent_id":"fixture", "agent_name":"codex-api", "text":fallback,
                "blocks":null, "created_at":"2026-12-03T00:00:00Z"}));
        }
        None
    }))
    .await;
    seed_unclaimed(&h, &actor, parent);
    h.core
        .store
        .update_current(|s| {
            record_private_dm_route(s, &actor, parent);
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == actor)
                .unwrap()
                .reply_with_final_answer = Some(true);
        })
        .unwrap();
    h.injector.answers.lock().unwrap().insert(
        crate::relay::delivery::policy::MessageRef::of(parent),
        fallback.into(),
    );
    let original = h.core.store.read(|s| s.replies.as_ref().unwrap().clone());
    let original_route = h.core.store.read(|s| s.reply_route(&actor, parent));
    // Keep actual fixture state if any unexpected setup/assertion unwinds
    // before its owned daemon has demonstrably settled.
    h._temp.disable_cleanup(true);
    struct Shutdown(Arc<crate::relay::daemon::Core>);
    impl Drop for Shutdown {
        fn drop(&mut self) {
            self.0.request_shutdown();
        }
    }
    let _shutdown = Shutdown(h.core.clone());
    let path = h.core.store.path();
    let gate = h.core.gate_locks.get("codex-api");
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    struct Resume(Option<std::sync::mpsc::Sender<()>>);
    impl Drop for Resume {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    let resume = Resume(Some(resume_tx));
    let _probe = crate::relay::outbound::ordinary_claim_probe::arm(&path, move || {
        let _ = entered_tx.send(());
        resume_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("actual claim released by controller");
    });
    let key = "ordinary-claim-owned-deadline";
    crate::relay::outbound::send_trace::set_test_deadline(key, Duration::from_secs(2));
    let before = requests(&seen, "/v1/dm", None).len();
    let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // The actual file lock MUST have a release owner independent of Tokio:
    // background Store readers can synchronously block runtime workers behind
    // this deliberately held lock. Their starvation must fail the hard answer
    // witness finitely, never prevent the test from releasing its own lock.
    type Witness = (bool, bool, bool, bool, bool, bool, bool);
    struct Controller(Option<std::thread::JoinHandle<Witness>>);
    impl Drop for Controller {
        fn drop(&mut self) {
            if let Some(thread) = self.0.take() {
                let _ = thread.join(); // owned finite wall-clock release/cleanup
            }
        }
    }
    let order = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let response_order = Arc::new(Mutex::new(None::<(usize, std::time::Instant)>));
    let claim_wait_order = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Serialize the observable release boundary with the response stamp;
    // neither side may be descheduled between the event and its ordinal.
    let release_stamp = Arc::new(Mutex::new(()));
    let wait_order = order.clone();
    let wait_stamp = release_stamp.clone();
    let wait_seen = claim_wait_order.clone();
    let wait_had_actual_guards = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wait_guards = wait_had_actual_guards.clone();
    let wait_gate = gate.clone();
    let wait_private = private.clone();
    let wait_actor = actor.clone();
    let _wait_probe =
        crate::relay::outbound::ordinary_claim_probe::arm_store_wait(&path, move || {
            wait_guards.store(
                wait_gate.try_lock().is_err()
                    && matches!(
                        super::super::SenderStates::new(&wait_private).lock(&wait_actor),
                        Err(super::super::EnrollError::Busy)
                    ),
                std::sync::atomic::Ordering::SeqCst,
            );
            let _stamp = wait_stamp.lock().unwrap();
            wait_seen.store(
                wait_order.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1,
                std::sync::atomic::Ordering::SeqCst,
            );
        });
    let controller_claim_wait_order = claim_wait_order.clone();
    let controller_release_stamp = release_stamp.clone();
    let controller_order = order.clone();
    let controller_response_order = response_order.clone();
    let controller_answered = answered.clone();
    let controller_gate = gate.clone();
    let controller_private = private.clone();
    let controller_actor = actor.clone();
    let controller_seen = seen.clone();
    let mut controller = Controller(Some(std::thread::spawn(move || {
        let entered = entered_rx.recv_timeout(Duration::from_secs(5)).is_ok();
        let mut lock_path = path.into_os_string();
        lock_path.push(".lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(std::path::PathBuf::from(lock_path))
            .ok();
        let lock_owned = if let Some(lock) = lock.as_ref() {
            let until = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                match lock.try_lock_exclusive() {
                    Ok(()) => break true,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            && std::time::Instant::now() < until =>
                    {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break false,
                }
            }
        } else {
            false
        };
        let acquired_order = if lock_owned {
            controller_order.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
        } else {
            0
        };
        let released_probe_order = {
            let _stamp = controller_release_stamp.lock().unwrap();
            drop(resume);
            controller_order.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
        };
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while !controller_answered.load(std::sync::atomic::Ordering::SeqCst)
            && std::time::Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        // Every observation occurs BEFORE releasing the real Store flock.
        // Expiry is only a failure/cleanup boundary, never an answer witness.
        let response = *controller_response_order.lock().unwrap();
        let answered_while_held = controller_answered.load(std::sync::atomic::Ordering::SeqCst)
            && response.is_some_and(|(_, observed)| observed < until);
        let completed_order = response.map_or(0, |(ordinal, _)| ordinal);
        let actual_wait_order =
            controller_claim_wait_order.load(std::sync::atomic::Ordering::SeqCst);
        let ordered = acquired_order > 0
            && acquired_order < released_probe_order
            && released_probe_order < actual_wait_order
            && actual_wait_order < completed_order;
        let release_until = std::time::Instant::now() + Duration::from_secs(2);
        let (renewal_released, actor_released) = loop {
            let renewal_released = controller_gate.try_lock().is_ok();
            let actor_released = super::super::SenderStates::new(&controller_private)
                .lock(&controller_actor)
                .is_ok();
            if (renewal_released && actor_released) || std::time::Instant::now() >= release_until {
                break (renewal_released, actor_released);
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let no_post = requests(&controller_seen, "/v1/dm", None).len() == before;
        drop(lock);
        (
            entered,
            renewal_released,
            actor_released,
            no_post,
            answered_while_held,
            lock_owned,
            ordered,
        )
    })));
    let answer = tokio::time::timeout(
        Duration::from_secs(8),
        socket_send(&h, json!({"to":"alice","text":"ordinary Store wait"}), key),
    )
    .await;
    // Only an actual socket response counts. A client watchdog timeout must
    // not masquerade as the observed response under the held-lock boundary.
    if answer.is_ok() {
        let _stamp = release_stamp.lock().unwrap();
        *response_order.lock().unwrap() = Some((
            order.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1,
            std::time::Instant::now(),
        ));
    }
    answered.store(answer.is_ok(), std::sync::atomic::Ordering::SeqCst);
    let witness = controller.0.take().expect("owned controller").join();
    let writer_health =
        tokio::time::timeout(Duration::from_secs(5), h.core.blocking_writes_stopped()).await;
    let after = requests(&seen, "/v1/dm", None).len();
    let release_until = std::time::Instant::now() + Duration::from_secs(5);
    let guard_released = loop {
        let released = gate.try_lock().is_ok()
            && super::super::SenderStates::new(&private)
                .lock(&actor)
                .is_ok();
        if released || std::time::Instant::now() >= release_until {
            break released;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    let reopened =
        crate::relay::store::StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
    let untouched = reopened.read(|s| {
        s.replies.as_ref() == Some(&original)
            && original_route.is_some()
            && s.reply_route(&actor, parent).as_ref() == original_route.as_ref()
            && s.owes_automatic_reply(&actor)
            && s.automatic_reply_attempts
                .iter()
                .flatten()
                .all(|a| a.message_id != parent)
            && s.reply_claims
                .iter()
                .flatten()
                .all(|a| a.message_id != parent)
    });
    let fallback_pass = tokio::time::timeout(Duration::from_secs(8), h.core.check_replies()).await;
    let fallback_posts = requests(&seen, "/v1/messages/n10-fallback-parent/replies", None);
    let answered_fallback = h.core.activity_list(None).iter().any(|a| {
        a.outcome == crate::relay::delivery::DeliveryOutcome::Answered && a.preview == fallback
    });
    let final_health =
        tokio::time::timeout(Duration::from_secs(5), h.core.blocking_writes_stopped()).await;
    h.stop().await;
    let witness = witness.expect("owned wall-clock controller did not panic");
    assert!(
        wait_had_actual_guards.load(std::sync::atomic::Ordering::SeqCst),
        "actual lock contention started with both sender guards held"
    );
    assert!(
        matches!(writer_health, Ok(true)),
        "actual claim writers settled healthy: {writer_health:?}"
    );
    assert!(
        witness.0 && witness.1 && witness.2 && witness.3 && witness.4 && witness.5 && witness.6,
        "owned queued claim {witness:?}"
    );
    let refusal = answer
        .expect("real socket deadline yielded while Store was held")
        .expect_err("keyed uncertainty");
    assert_eq!(
        (refusal.status, refusal.code.as_str()),
        (504, "send_in_doubt")
    );
    assert_eq!(
        after, before,
        "timed-out claim completion never starts a later POST"
    );
    assert!(
        guard_released,
        "cancelled queued admission releases real guards before Store unlock"
    );
    assert!(
        untouched,
        "cancelled admission must leave the complete durable opportunity unchanged/owed"
    );
    assert!(
        fallback_pass.is_ok() && matches!(final_health, Ok(true)),
        "fallback/drain completed"
    );
    assert_eq!(
        fallback_posts.len(),
        1,
        "actual automatic fallback posts exactly once"
    );
    assert!(
        answered_fallback,
        "normal actual automatic pass settles Answered"
    );
    assert!(fallback_posts
        .iter()
        .all(|r| r.header("Relay-Sender-Proof").is_none()
            && r.header("Relay-Sender-Incarnation").is_none()));
}

#[tokio::test]
async fn n6_channel_facts_never_route_during_retarget_and_veto_again_after_reopen() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n6_channel_facts_never_route_during_retarget_and_veto_again_after_reopen"
    )) {
        return;
    }
    use crate::relay::delivery::{policy::MessageRef, DeliveryOutcome};
    use crate::relay::store::{Destination, Reply, StoreHandle};
    use support::op_sender_tls as tls;
    let parent = "4938";
    let answer = "integration veto answer control";
    for phase in ["history", "sole-integration", "ordinary"] {
        let(h,agent,_private,seen,_fake)=opted_in_with_reply_driver(false,Box::new(move |request| {
            if request.method=="POST" && request.path=="/v1/messages/4938/replies" {
                return tls::ok(json!({"id":"500000000000000438","agent_id":"fixture","agent_name":"codex-api",
                    "text":"integration veto answer control","blocks":null,"created_at":"2026-12-03T00:00:00Z"}));
            } tls::enrollment(request)
        }),Some((parent,answer)),true).await;
        let primary = Reply {
            agent_id: agent.clone(),
            message_id: parent.into(),
            destination: Destination::thread(parent),
            claimed: None,
            sender_name: Some("alice".into()),
            sender_address: None,
            channel_id: None,
            routing_version: Some(1),
        };
        h.core
            .store
            .update_current(|s| {
                let owner = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.agent_id == agent)
                    .unwrap();
                owner.reply_with_final_answer = Some(true);
                owner.integration_channel_id = Some("C".into());
                let mut positive = primary.clone();
                positive.channel_id = Some("C".into());
                positive.sender_name = Some("secondary-not-routable".into());
                s.replies = Some(match phase {
                    "history" => vec![primary.clone(), positive],
                    "sole-integration" => vec![positive],
                    _ => vec![primary.clone()],
                });
            })
            .unwrap();
        h.injector
            .answers
            .lock()
            .unwrap()
            .insert(MessageRef::of(parent), answer.into());
        let path = format!("/v1/messages/{parent}/replies");
        assert!(requests(&seen, &path, None).is_empty());
        for _ in 0..2 {
            h.core.check_replies().await;
        }
        if phase == "ordinary" {
            assert_eq!(requests(&seen, &path, None).len(), 1);
            assert!(h
                .core
                .activity_list(None)
                .iter()
                .any(|a| a.outcome == DeliveryOutcome::Answered && a.preview == answer));
        } else if phase == "sole-integration" {
            assert!(requests(&seen, &path, None).is_empty());
            assert!(!h.core.store.read(|s| s
                .replies
                .iter()
                .flatten()
                .any(|r| r.agent_id == agent && r.message_id == parent)));
        } else {
            assert!(requests(&seen, &path, None).is_empty());
            let check = || {
                let reopened = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
                reopened.read(|s| {
                    assert_eq!(s.replies.as_ref().unwrap(), &vec![primary.clone()]);
                    assert!(s
                        .reply_channel_evidence
                        .iter()
                        .flatten()
                        .any(|e| e.agent_id == agent
                            && e.message_id == parent
                            && e.channel_id == "C"));
                    assert!(!s.owes_automatic_reply(&agent));
                    assert!(!s
                        .automatic_reply_attempts
                        .iter()
                        .flatten()
                        .any(|a| a.agent_id == agent && a.message_id == parent));
                });
            };
            check();
            let reads = h.injector.answer_reads.lock().unwrap().len();
            // No answer keeps the primary live while D is current; each pass
            // must consult exactly the primary, never a historical C route.
            h.injector
                .answers
                .lock()
                .unwrap()
                .remove(&MessageRef::of(parent));
            let other = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
            other
                .update_current(|s| {
                    s.registrations
                        .iter_mut()
                        .find(|r| r.agent_id == agent)
                        .unwrap()
                        .integration_channel_id = Some("D".into())
                })
                .unwrap();
            for pass in 1..=2 {
                h.core.check_replies().await;
                assert_eq!(h.injector.answer_reads.lock().unwrap().len(), reads + pass);
            }
            let reopened = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
            reopened.read(|s| {
                assert_eq!(s.replies.as_ref().unwrap(), &vec![primary.clone()]);
                assert!(s.owes_automatic_reply(&agent));
            });
            other
                .update_current(|s| {
                    s.registrations
                        .iter_mut()
                        .find(|r| r.agent_id == agent)
                        .unwrap()
                        .integration_channel_id = Some("C".into())
                })
                .unwrap();
            h.injector
                .answers
                .lock()
                .unwrap()
                .insert(MessageRef::of(parent), answer.into());
            let before = h.injector.answer_reads.lock().unwrap().len();
            for _ in 0..2 {
                h.core.check_replies().await;
                check();
            }
            assert_eq!(
                h.injector.answer_reads.lock().unwrap().len(),
                before,
                "historical fact vetoes before extraction again"
            );
            assert!(requests(&seen, &path, None).is_empty());
            h.core
                .store
                .update_current(|s| {
                    s.replies = None;
                    s.prune_replies();
                })
                .unwrap();
            h.core.check_replies().await;
            let reopened = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
            reopened.read(|s| assert!(s.replies.is_none() && s.reply_channel_evidence.is_none()));
        }
        h.stop().await;
    }
}

/// Actual session /send + Gate renewal guard + ordinary actor admission. Only
/// the local HTTPS backend is fake; manual automatic passes are real Core code.
async fn n10_ordinary_fixture(
    responder: support::op_sender_tls::Responder,
) -> (
    Harness,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    String,
    support::op_sender_tls::Fake,
) {
    n10_ordinary_fixture_retry_after(responder, None).await
}
async fn n10_ordinary_fixture_retry_after(
    responder: support::op_sender_tls::Responder,
    retry_after: Option<u64>,
) -> (
    Harness,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    String,
    support::op_sender_tls::Fake,
) {
    use support::op_sender_tls as tls;
    let h = Harness::start_inner_using(
        true,
        false,
        true,
        true,
        true,
        daemon::run_with_manual_replies,
    )
    .await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let actor = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()
    });
    let me = actor.clone();
    let responder: tls::Responder = Box::new(move |r| {
        if let Some(answer) = responder(r) {
            return Some(answer);
        }
        match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/v1/agent") => tls::ok(json!({"id":me})),
            ("GET", "/v1/dm/conversations") => tls::ok(json!([{
                "id":format!("dm_{PRIVATE_PAIR}"), "type":"1:1", "unread_count":0,
                "participants":[{"agent_id":me,"agent_name":"codex-api"},
                    {"agent_id":ALICE_ID,"agent_name":"alice"}]}])),
            _ => None,
        }
    });
    let fake = match retry_after {
        Some(seconds) => tls::start_with_retry_after(responder, seconds),
        None => tls::start(responder),
    };
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    h.core
        .store
        .update_current(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.name == "codex-api")
                .unwrap()
                .base_url = fake.url.clone()
        })
        .unwrap();
    h.sessions.call_from(
        std::process::id() as i32,
        session(
            SessionKind::Codex,
            CODEX,
            "/Users/me/Projects/Relay Desktop",
        ),
    );
    let seen = fake.seen.clone();
    (h, private, seen, actor, fake)
}

// The prequeue isolation control opts into real startup settlement only.
async fn n19_settled_ordinary_fixture(
    responder: support::op_sender_tls::Responder,
    model: Arc<support::op_sender_tls::GateModel>,
) -> (
    Harness,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    String,
    support::op_sender_tls::Fake,
) {
    use support::op_sender_tls as tls;
    let h = Harness::start_inner_using(
        true,
        false,
        true,
        true,
        true,
        daemon::run_with_manual_replies,
    )
    .await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let actor = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()
    });
    // Keep startup on the original, fully serving fake. A queue read can
    // legitimately satisfy REST presence, so require the actual cohort's
    // settlement rather than forcing an extra heartbeat POST.
    let original = h
        .core
        .store
        .read(|s| s.credential_named("codex-api").unwrap());
    let original_identity = original.0.agent_id == actor && original.0.base_url == h.fake.base_url;
    let initial_poll = crate::relay::daemon::lifecycle_probe::within(
        Duration::from_secs(5),
        Box::pin(h.core.poll_once()),
    )
    .await
    .is_ok();
    let expected_auth = format!("Bearer {}", original.1.expose());
    let expected_node = format!("node_direct_{actor}");
    let push_ready = crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), async {
        loop {
            let minted = h
                .fake
                .calls("POST", "/v1/agent/node-token")
                .iter()
                .any(|r| {
                    r.authorization.as_deref() == Some(expected_auth.as_str())
                        && r.body == json!({})
                });
            let registered =
                h.fake.frames().iter().any(|frame| {
                    frame["type"] == "node.register" && frame["node_id"] == expected_node
                });
            let live = h.core.status().push.get("codex-api")
                == Some(&agent_relay_node::relay::push::PushState::Live);
            if minted && registered && live {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let queues_drained = matches!(
        crate::relay::daemon::lifecycle_probe::within(
            Duration::from_secs(5),
            h.core.deliveries_stopped(),
        )
        .await,
        Ok(true)
    );
    if !(original_identity && initial_poll && push_ready && queues_drained) {
        h.stop().await;
        assert!(original_identity && initial_poll && push_ready && queues_drained,
            "n19 real initial setup must settle before retargeting: original_identity={original_identity}, initial_poll={initial_poll}, push_ready={push_ready}, queues_drained={queues_drained}");
        unreachable!("failed setup never prepares a protected operation");
    }
    // This is the same actual saved identity/credential the n19 body already
    // authenticates. Publish it before the origin cutover, never via a broad
    // POST exception or a fabricated node/heartbeat success at the TLS fake.
    {
        let mut gate = model.state.lock().unwrap();
        gate.agent_id = actor.clone();
        gate.valid.insert("at_enroll".into());
        gate.valid.insert(original.1.expose().to_string());
    }
    let me = actor.clone();
    let responder: tls::Responder = Box::new(move |r| {
        if let Some(answer) = responder(r) {
            return Some(answer);
        }
        match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/v1/agent") => tls::ok(json!({"id":me})),
            ("GET", "/v1/dm/conversations") => tls::ok(json!([{
                "id":format!("dm_{PRIVATE_PAIR}"), "type":"1:1", "unread_count":0,
                "participants":[{"agent_id":me,"agent_name":"codex-api"},
                    {"agent_id":ALICE_ID,"agent_name":"alice"}]}])),
            _ => None,
        }
    });
    let fake = tls::start(responder);
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    h.core
        .store
        .update_current(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.name == "codex-api")
                .unwrap()
                .base_url = fake.url.clone()
        })
        .unwrap();
    h.sessions.call_from(
        std::process::id() as i32,
        session(
            SessionKind::Codex,
            CODEX,
            "/Users/me/Projects/Relay Desktop",
        ),
    );
    let seen = fake.seen.clone();
    (h, private, seen, actor, fake)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n10_admitted_ordinary_handoff_retains_initial_send_but_no_cancelled_retry() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n10_admitted_ordinary_handoff_retains_initial_send_but_no_cancelled_retry"
    )) {
        return;
    }
    use std::sync::atomic::{AtomicBool, Ordering};
    for outcome in ["accepted", "server-error", "unauthenticated"] {
        let accepted = outcome == "accepted";
        let backend_accepted = Arc::new(AtomicBool::new(false));
        let observed_acceptance = backend_accepted.clone();
        let key = match outcome {
            "accepted" => "n10-admitted-success",
            "server-error" => "n10-admitted-server-error",
            _ => "n10-admitted-unauthenticated",
        };
        let (mut h, private, seen, actor, _fake) = n10_ordinary_fixture(Box::new(move |r| {
            if r.method != "POST" || r.path != "/v1/dm" {
                return None;
            }
            if accepted {
                observed_acceptance.store(true, Ordering::SeqCst);
                support::op_sender_tls::ok(json!({"id":"500000000000009102"}))
            } else if outcome == "unauthenticated" {
                support::op_sender_tls::fail(401, "relaygate_unauthenticated")
            } else {
                support::op_sender_tls::fail(503, "server_unavailable")
            }
        }))
        .await;
        h._temp.disable_cleanup(true);
        struct Shutdown(Arc<crate::relay::daemon::Core>);
        impl Drop for Shutdown {
            fn drop(&mut self) {
                self.0.request_shutdown();
            }
        }
        let _shutdown = Shutdown(h.core.clone());
        let parent = "n10-admitted-parent";
        seed_unclaimed(&h, &actor, parent);
        let gate = h.core.gate_locks.get("codex-api");
        let before_renewals = h.fake.calls("POST", "/v1/register").len();
        let path = h.core.store.path();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        struct Release(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for Release {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let release = Release(Some(release_tx));
        let _probe =
            crate::relay::outbound::ordinary_claim_probe::arm_after_claim(&path, move || {
                let _ = entered_tx.send(());
                release_rx
                    .recv_timeout(Duration::from_secs(8))
                    .expect("owned handoff release");
            });
        crate::relay::outbound::send_trace::set_test_deadline(key, Duration::from_secs(2));
        let answered = Arc::new(AtomicBool::new(false));
        let response_seen = answered.clone();
        let seen_at_handoff = seen.clone();
        let gate_at_handoff = gate.clone();
        let state_dir = private.clone();
        let actor_at_handoff = actor.clone();
        let store_prefix = h.core.machine_prefix.clone();
        type Witness = (bool, bool, bool, bool, bool, bool);
        struct Controller(Option<std::thread::JoinHandle<Witness>>);
        impl Drop for Controller {
            fn drop(&mut self) {
                if let Some(thread) = self.0.take() {
                    let _ = thread.join();
                }
            }
        }
        let mut controller = Controller(Some(std::thread::spawn(move || {
            let entered = entered_rx.recv_timeout(Duration::from_secs(5)).is_ok();
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while !response_seen.load(Ordering::SeqCst) && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            let answered = response_seen.load(Ordering::SeqCst);
            let gate_owned = gate_at_handoff.try_lock().is_err();
            let actor_owned = matches!(
                super::super::SenderStates::new(&state_dir).lock(&actor_at_handoff),
                Err(super::super::EnrollError::Busy)
            );
            let no_http = requests(&seen_at_handoff, "/v1/dm", Some(key)).is_empty();
            let reopened = crate::relay::store::StoreHandle::open(path, &store_prefix);
            let claimed = reopened.read(|s| {
                s.replies.iter().flatten().any(|r| {
                    r.agent_id == actor_at_handoff
                        && r.message_id == parent
                        && r.claimed == Some(true)
                })
            });
            drop(release);
            (entered, answered, gate_owned, actor_owned, no_http, claimed)
        })));
        let response = tokio::time::timeout(
            Duration::from_secs(7),
            socket_send(
                &h,
                json!({"to":"alice","text":"admitted initial send"}),
                key,
            ),
        )
        .await;
        answered.store(response.is_ok(), Ordering::SeqCst);
        let witness = controller.0.take().unwrap().join();
        let health =
            tokio::time::timeout(Duration::from_secs(5), h.core.blocking_writes_stopped()).await;
        let posts = requests(&seen, "/v1/dm", Some(key));
        let all_posts = requests(&seen, "/v1/dm", None);
        let release_until = std::time::Instant::now() + Duration::from_secs(5);
        let owner_released = loop {
            let released = gate.try_lock().is_ok()
                && super::super::SenderStates::new(&private)
                    .lock(&actor)
                    .is_ok();
            if released || std::time::Instant::now() >= release_until {
                break released;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        let claimed = claim_of(&h, parent);
        let renewal_count = h.fake.calls("POST", "/v1/register").len() - before_renewals
            + requests(&seen, "/v1/register", None)
                .iter()
                .filter(|r| r.method == "POST")
                .count();
        h.stop().await;
        let witness = witness.expect("owned controller completed");
        assert!(
            witness.0 && witness.1 && witness.2 && witness.3 && witness.4 && witness.5,
            "actual committed-claim handoff before release: {witness:?}"
        );
        let error = response
            .expect("actual response before handoff release")
            .expect_err("retained uncertainty");
        assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
        assert!(error
            .message
            .contains("admitted while the request was live"));
        assert!(
            matches!(health, Ok(true)) && owner_released,
            "actual initial send/drain completes"
        );
        assert_eq!(
            posts.len(),
            1,
            "one owned initial attempt after admitted handoff"
        );
        assert_eq!(all_posts.len(), 1, "no hidden retry under another key");
        assert_eq!(renewal_count, 0, "retained owner never renews");
        assert_eq!(backend_accepted.load(Ordering::SeqCst), accepted);
        assert_eq!(claimed, Some(true), "possible HTTP is never unclaimed");
        assert!(posts
            .iter()
            .all(|r| r.header("Relay-Sender-Proof").is_none()
                && r.header("Relay-Sender-Incarnation").is_none()
                && serde_json::from_slice::<Value>(&r.body).unwrap()
                    == json!({"to":"alice","text":"admitted initial send","mode":"wait"})));
    }
}

#[tokio::test]
async fn n10_live_ordinary_keyed_send_retains_three_attempt_server_error_budget() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n10_live_ordinary_keyed_send_retains_three_attempt_server_error_budget"
    )) {
        return;
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    for eventually_succeeds in [true, false] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let called = attempts.clone();
        let (h, _private, seen, _actor, _fake) = n10_ordinary_fixture(Box::new(move |r| {
            if r.method != "POST" || r.path != "/v1/dm" {
                return None;
            }
            if called.fetch_add(1, Ordering::SeqCst) < 2 || !eventually_succeeds {
                support::op_sender_tls::fail(503, "retryable_server_error")
            } else {
                support::op_sender_tls::ok(json!({"id":"500000000000009103"}))
            }
        }))
        .await;
        let key = if eventually_succeeds {
            "n10-live-three-attempts"
        } else {
            "n10-terminal-three-attempts"
        };
        let result = socket_send(&h, json!({"to":"alice","text":"same ordinary bytes"}), key).await;
        let posts = requests(&seen, "/v1/dm", Some(key));
        let all_posts = requests(&seen, "/v1/dm", None);
        h.stop().await;
        if eventually_succeeds {
            assert_eq!(result.unwrap()["message_id"], "500000000000009103");
        } else {
            let error = result.unwrap_err();
            assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
            assert!(
                error.message.contains("same Idempotency-Key")
                    && error.message.contains("recipient, parent and text")
                    && error.message.contains("may have been accepted")
                    && !error.message.contains("nothing was sent"),
                "continued503 retains possible acceptance and exact-key retry guidance"
            );
        }
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            3,
            "continued503 cannot introduce a fourth attempt"
        );
        assert_eq!(posts.len(), 3);
        assert_eq!(all_posts.len(), 3, "no hidden additional key or attempt");
        assert!(posts.windows(2).all(|pair| pair[0].body == pair[1].body));
        assert!(posts
            .iter()
            .all(|r| r.header("Idempotency-Key") == Some(key)));
    }
}

#[tokio::test]
async fn n10_ordinary_reply_keeps_typed_receipt_contract_after_actual_post() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n10_ordinary_reply_keeps_typed_receipt_contract_after_actual_post"
    )) {
        return;
    }
    for receipt in ["empty", "id-only", "canonical"] {
        let (h, _private, seen, actor, _fake) = n10_ordinary_fixture(Box::new(move |r| {
            if r.method != "POST" || r.path != "/v1/messages/n10-typed-parent/replies" { return None; }
            let data = match receipt {
                "empty" => json!({}),
                "id-only" => json!({"id":"500000000000009104"}),
                _ => json!({"id":"500000000000009104", "agent_id":"fixture", "agent_name":"codex-api",
                    "text":"typed ordinary reply", "blocks":null, "created_at":"2026-12-03T00:00:00Z"}),
            };
            support::op_sender_tls::ok(data)
        })).await;
        let parent = "n10-typed-parent";
        seed_unclaimed(&h, &actor, parent);
        h.core
            .store
            .update_current(|s| record_private_dm_route(s, &actor, parent))
            .unwrap();
        let key = format!("n10-typed-{receipt}");
        let result = socket_send(
            &h,
            json!({"to":"alice","reply_to":parent,"text":"typed ordinary reply"}),
            &key,
        )
        .await;
        let posts = requests(&seen, "/v1/messages/n10-typed-parent/replies", Some(&key));
        let claimed = claim_of(&h, parent);
        h.stop().await;
        if receipt == "canonical" {
            assert_eq!(result.unwrap()["message_id"], "500000000000009104");
        } else {
            let error = result.expect_err("malformed actual2xx cannot prove nonacceptance");
            assert_eq!(
                (error.status, error.code.as_str()),
                (504, "send_in_doubt"),
                "{receipt}"
            );
            assert!(
                error.message.contains("same Idempotency-Key")
                    && error.message.contains("recipient, parent and text")
            );
        }
        assert_eq!(posts.len(), 1, "one initial POST, no JSON-error retry");
        assert_eq!(
            serde_json::from_slice::<Value>(&posts[0].body).unwrap(),
            json!({"text":"typed ordinary reply"})
        );
        assert_eq!(
            claimed,
            Some(true),
            "possible HTTP is never unclaimed even for unreadable receipt"
        );
    }
}

#[tokio::test]
async fn n10_live_unkeyed_known_admission_denials_retry_but_generic_5xx_does_not() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n10_live_unkeyed_known_admission_denials_retry_but_generic_5xx_does_not"
    )) {
        return;
    }
    use std::sync::atomic::{AtomicUsize, Ordering};
    for (code, eventually_succeeds) in [
        ("workspace_busy", true),
        ("workspace_busy", false),
        ("workspace_admission_unavailable", true),
        ("workspace_admission_unavailable", false),
        ("generic_error", false),
    ] {
        let attempts = Arc::new(AtomicUsize::new(0));
        let calls = attempts.clone();
        let (h, _private, seen, _actor, _fake) = n10_ordinary_fixture(Box::new(move |r| {
            if r.method != "POST" || r.path != "/v1/dm" {
                return None;
            }
            if calls.fetch_add(1, Ordering::SeqCst) < 2 || !eventually_succeeds {
                support::op_sender_tls::fail(503, code)
            } else {
                support::op_sender_tls::ok(json!({"id":"500000000000009105"}))
            }
        }))
        .await;
        let body = json!({"to":"alice","text":"unkeyed admission control"}).to_string();
        let raw = format!("POST /send HTTP/1.1\r\nHost: relay\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let (status, result) = http(&h.relay_socket, raw.as_bytes()).await;
        let posts = requests(&seen, "/v1/dm", None);
        h.stop().await;
        if eventually_succeeds {
            assert_eq!(status, 200, "{code}: {result}");
        } else {
            assert_ne!(
                status, 200,
                "continued denial cannot become success: {code}"
            );
        }
        let expected = if code == "generic_error" { 1 } else { 3 };
        assert_eq!(
            posts.len(),
            expected,
            "exact terminal budget under continued {code}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), expected);
        assert!(posts.iter().all(|r| r.header("Idempotency-Key").is_none()));
        assert!(posts.windows(2).all(|pair| pair[0].body == pair[1].body));
    }
}

#[tokio::test]
async fn n10_once_transport_preserves_retry_headers_for_untrusted_error_bodies() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n10_once_transport_preserves_retry_headers_for_untrusted_error_bodies"
    )) {
        return;
    }
    use crate::relay::{client, links::Endpoint};
    for (body, header_handoff) in [
        ("non-json", true),
        ("oversized", true),
        ("non-json", false),
        ("oversized", false),
    ] {
        let (h, _private, seen, _actor, _fake) = n10_ordinary_fixture_retry_after(
            Box::new(move |r| {
                if r.method != "POST" || r.path != "/v1/dm" {
                    return None;
                }
                Some((
                    503,
                    if body == "oversized" {
                        "x".repeat(131072)
                    } else {
                        "not-json".into()
                    },
                ))
            }),
            Some(120),
        )
        .await;
        let (registration, token) = h.core.agent_credential("codex-api").unwrap();
        let error = client::send_ordinary_once(
            &registration.base_url,
            &token,
            &Endpoint::Name("alice".into()),
            None,
            "bounded error evidence",
            &[],
            None,
            Some("n10-header-only".into()),
            header_handoff,
        )
        .await
        .expect_err("actual503 is not success");
        let posts = requests(&seen, "/v1/dm", Some("n10-header-only"));
        h.stop().await;
        match error {
            relaycast::RelayError::Api {
                status,
                retry_after_ms,
                attempts,
                code,
                ..
            } => {
                assert_eq!(status, 503);
                assert_eq!(
                    retry_after_ms,
                    Some(120000),
                    "terminal metadata remains authoritative; only sleep clamps"
                );
                assert_eq!(attempts, 1);
                if header_handoff {
                    assert_eq!(code, "retryable_server_error");
                } else if body == "oversized" {
                    assert_eq!(code, "response_too_large");
                } else {
                    assert_eq!(code, "invalid_response_body");
                }
            }
            other => panic!("status/header evidence must survive bounded body errors: {other:?}"),
        }
        assert_eq!(
            posts.len(),
            1,
            "one-attempt helper never retries even with keyed503"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&posts[0].body).unwrap(),
            json!({"to":"alice","text":"bounded error evidence","mode":"wait"})
        );
    }
}

#[tokio::test]
async fn n19_ordinary_long_receipts_preserve_acceptance_and_bound_oversized_success() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n19_ordinary_long_receipts_preserve_acceptance_and_bound_oversized_success"
    )) {
        return;
    }
    let text = "\"\\".repeat(16_384); //32,768 caller bytes; JSON escapes double the wire text.
    assert_eq!(text.len(), 32_768);
    for reply in [false, true] {
        for oversized in [false, true] {
            let response_text = if oversized {
                "x".repeat(1_000_001)
            } else {
                text.clone()
            };
            let message = json!({
                "id":"500000000000009119", "agent_id":"fixture", "agent_name":"codex-api",
                "text":response_text, "blocks":null, "created_at":"2026-12-03T00:00:00Z"
            });
            let receipt = if reply {
                json!({"ok":true,"data":message})
            } else {
                json!({"ok":true,"data":{"message":message,
                    "conversation_id":"900000000000009119","to":"alice"}})
            }
            .to_string();
            assert!(receipt.len() > 65_536);
            assert_eq!(receipt.len() > 1_000_000, oversized);
            let mut input = json!({"to":"alice","text":text.clone()});
            if reply {
                input["reply_to"] = json!("500000000000009118");
            }
            assert!(
                input.to_string().len() <= crate::relay::outbound::MAX_BODY_BYTES,
                "the serialized socket request must fit before testing the response receipt bound"
            );
            let expected_path = if reply {
                "/v1/messages/500000000000009118/replies"
            } else {
                "/v1/dm"
            };
            let (h, _private, seen, actor, _fake) = n10_ordinary_fixture(Box::new(move |r| {
                (r.method == "POST" && r.path == expected_path).then(|| (200, receipt.clone()))
            }))
            .await;
            if reply {
                seed_unclaimed(&h, &actor, "500000000000009118");
                h.core
                    .store
                    .update_current(|s| record_private_dm_route(s, &actor, "500000000000009118"))
                    .unwrap();
            }
            let key = format!("n19-long-{reply}-{oversized}");
            let result = socket_send(&h, input, &key).await;
            let posts = requests(&seen, expected_path, Some(&key));
            let all_posts = requests(&seen, expected_path, None);
            h.stop().await;
            assert_eq!(
                posts.len(),
                1,
                "one actual initial POST, never a receipt-size retry"
            );
            assert_eq!(all_posts.len(), 1, "no second POST under another key");
            let body: Value = serde_json::from_slice(&posts[0].body).unwrap();
            assert_eq!(body["text"].as_str(), Some(text.as_str()));
            assert_eq!(posts[0].header("Idempotency-Key"), Some(key.as_str()));
            if oversized {
                let error =
                    result.expect_err("receipt above established1m bound remains unconfirmed");
                assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
                assert!(
                    error.message.contains("same Idempotency-Key")
                        && error.message.contains("recipient, parent and text"),
                    "oversized keyed receipt keeps exact retry identity: {error:?}"
                );
                assert!(!error.message.contains("No idempotency key was supplied"));
            } else {
                let result = result.unwrap();
                assert_eq!(result["message_id"], "500000000000009119");
                if !reply {
                    assert_eq!(result["conversation_id"], "900000000000009119");
                }
            }
        }
    }
}

/// A real protected prequeue prepare, followed by an opt-out and a competing
/// ordinary session /send. No Reply row is synthesized for the reservation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n19_ordinary_socket_respects_live_protected_prequeue_and_only_releases_obsolete_intents() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n19_ordinary_socket_respects_live_protected_prequeue_and_only_releases_obsolete_intents"
    )) {
        return;
    }
    use crate::relay::links::Endpoint;
    use crate::relay::op_sender::{self, hook, http, KeyStore, Operation, SenderStates};
    use crate::relay::store::StoreHandle;
    use support::op_sender_tls as tls;
    for phase in ["pending", "missing", "corrupt", "foreign-busy"] {
        let model = Arc::new(tls::GateModel::default());
        let backend = model.clone();
        let (mut h, private, seen, actor, _fake) = n19_settled_ordinary_fixture(
            Box::new(move |r| {
                if r.method == "POST"
                    && r.path == "/v1/messages/500000000000019000/replies"
                    && r.header("Relay-Sender-Proof").is_none()
                    && r.header("Relay-Sender-Incarnation").is_none()
                {
                    let g = backend.state.lock().unwrap();
                    let token = r
                        .header("Authorization")
                        .and_then(|v| v.strip_prefix("Bearer "));
                    if !token.is_some_and(|v| g.valid.contains(v)) {
                        return tls::fail(401, "relaygate_unauthenticated");
                    }
                    if r.header("Idempotency-Key") != Some("n19-ordinary-competitor")
                        || serde_json::from_slice::<Value>(&r.body).ok()
                            != Some(json!({"text":"ordinary competitor"}))
                    {
                        return tls::fail(400, "unexpected_test_request");
                    }
                    return tls::ok(json!({"id":"500000000000019001", "agent_id":g.agent_id,
                    "agent_name":"codex-api", "text":"ordinary competitor", "blocks":null,
                    "created_at":"2026-12-03T00:00:00Z"}));
                }
                // The owning fixture supplies the actual ordinary identity and
                // conversation GETs. The model verifies only lifecycle requests.
                if r.method == "GET" {
                    return None;
                }
                backend.answer(r)
            }),
            model.clone(),
        )
        .await;
        h._temp.disable_cleanup(true);
        struct Shutdown(Arc<crate::relay::daemon::Core>);
        impl Drop for Shutdown {
            fn drop(&mut self) {
                self.0.request_shutdown();
            }
        }
        let _shutdown = Shutdown(h.core.clone());
        let parent = "500000000000019000";
        h.core
            .store
            .update_current(|s| {
                s.registrations
                    .iter_mut()
                    .find(|r| r.name == "codex-api")
                    .unwrap()
                    .reply_with_final_answer = Some(true);
                record_private_dm_route(s, &actor, parent);
                assert!(s
                    .replies
                    .iter()
                    .flatten()
                    .all(|r| r.agent_id != actor || r.message_id != parent));
            })
            .unwrap();
        let (url, bearer) = h.core.store.read(|s| {
            let (r, t) = s.credential_named("codex-api").unwrap();
            (r.base_url, t.expose().to_string())
        });
        {
            let mut g = model.state.lock().unwrap();
            g.agent_id = actor.clone();
            g.valid.insert("at_enroll".into());
            g.valid.insert(bearer.clone());
        }
        let owner_core = h.core.clone();
        let prepared_private = private.clone();
        let prepared_actor = actor.clone();
        tokio::task::spawn_blocking(move || {
            let states = SenderStates::new(&prepared_private);
            states
                .set_approved_ref(&prepared_actor, Some("n19-approved-test-ref"))
                .unwrap();
            let client = http::Client::new(&url, "at_enroll").unwrap();
            op_sender::run(
                &states,
                &KeyStore::new(&prepared_private),
                &prepared_actor,
                Operation::Enroll,
                &client,
            )
            .unwrap();
            let mut admission = hook::admit(
                &prepared_private,
                &prepared_actor,
                Some("n19-protected-owner"),
            )
            .unwrap();
            let plan = owner_core
                .socket_reply_target(
                    "codex-api",
                    &Endpoint::Name("alice".into()),
                    Some(parent),
                    "n19-protected-owner",
                    admission.actor_lock().unwrap(),
                )
                .unwrap();
            assert_eq!(plan.target.as_deref(), Some(parent));
            assert!(
                plan.pre_queue,
                "real Core creates the prequeue intent before a Reply row exists"
            );
            admission.answer = Some(plan);
            let prepared = hook::prepare(
                admission,
                &url,
                &bearer,
                &hook::Target::Reply(parent),
                "protected owner",
                "n19-protected-owner",
                true,
            )
            .unwrap();
            drop(prepared); // no protected dispatch, no synthesized acceptance
            states.set_approved_ref(&prepared_actor, None).unwrap();
        })
        .await
        .unwrap();
        let journal = std::fs::read_dir(private.join("op-sender-outbox"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|path| {
                std::fs::read(path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .is_some_and(|v| v["intent"]["request_key"] == "n19-protected-owner")
            })
            .expect("real protected journal");
        let protected_bytes = std::fs::read(&journal).unwrap();
        match phase {
            "missing" => std::fs::remove_file(&journal).unwrap(),
            "corrupt" => std::fs::write(&journal, b"damaged protected journal").unwrap(),
            "foreign-busy" => h
                .core
                .store
                .update_current(|s| {
                    let intent = s
                        .pre_queue_intents
                        .as_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|r| r.message_id == parent)
                        .unwrap();
                    intent.journal_actor_id = Some("n19-foreign-actor".into());
                })
                .unwrap(),
            _ => {}
        }
        let states = SenderStates::new(&private);
        let foreign_guard =
            (phase == "foreign-busy").then(|| states.lock_shared("n19-foreign-actor").unwrap());
        // A genuine but foreign admission cannot authorize this caller's
        // fresh claim or cause its callback to run.
        let wrong = hook::admit(&private, "n19-wrong-actor", None).unwrap();
        let invoked = std::cell::Cell::new(false);
        let wrong_result = h.core.claim_socket_reply_if_with_admission(
            "codex-api",
            &Endpoint::Name("alice".into()),
            Some(parent),
            Some(&wrong),
            || {
                invoked.set(true);
                true
            },
        );
        let wrong_error = wrong_result.expect_err("foreign admission is not caller authority");
        assert!(wrong_error
            .message
            .contains("This attempt did not start a send"));
        assert!(wrong_error
            .message
            .contains("If an earlier attempt used an Idempotency-Key"));
        assert!(wrong_error
            .message
            .contains("same key, recipient, parent and text"));
        assert!(!wrong_error.message.contains("nothing was sent"));
        assert!(!invoked.get());
        drop(wrong);
        let before = h.core.store.read(|s| {
            (
                s.pre_queue_intents.clone(),
                s.reply_claims.clone(),
                s.replies.clone(),
            )
        });
        let before_http = seen.lock().unwrap().len();
        let original_reply_path = format!("/v1/messages/{parent}/replies");
        let old_origin_posts =
            h.fake.calls("POST", "/v1/dm").len() + h.fake.calls("POST", &original_reply_path).len();
        let result = socket_send(
            &h,
            json!({"to":"alice", "reply_to":parent,
            "text":"ordinary competitor"}),
            "n19-ordinary-competitor",
        )
        .await;
        let writer_health =
            tokio::time::timeout(Duration::from_secs(5), h.core.blocking_writes_stopped()).await;
        let after = h.core.store.read(|s| {
            (
                s.pre_queue_intents.clone(),
                s.reply_claims.clone(),
                s.replies.clone(),
            )
        });
        let reopened = StoreHandle::open(h.core.store.path(), "test");
        let disk = reopened.read(|s| {
            (
                s.pre_queue_intents.clone(),
                s.reply_claims.clone(),
                s.replies.clone(),
            )
        });
        let requests_after = seen.lock().unwrap()[before_http..].to_vec();
        let old_after =
            h.fake.calls("POST", "/v1/dm").len() + h.fake.calls("POST", &original_reply_path).len();
        let journal_after = std::fs::read(&journal).ok();
        drop(foreign_guard);
        h.stop().await;
        assert!(
            matches!(writer_health, Ok(true)),
            "real retained ordinary owner settled: {phase}"
        );
        assert_eq!(disk, after, "fresh persisted result: {phase}");
        let posts: Vec<_> = requests_after
            .iter()
            .filter(|r| r.method == "POST")
            .collect();
        // Failure-only diagnostics after Core settlement. Every value below
        // is a closed label, count, Boolean or digest: never a raw path,
        // authorization value, idempotency key, proof or message text.
        use sha2::Digest as _;
        let post_samples: Vec<_> = posts.iter().take(16).map(|request| {
            let route = if request.path == original_reply_path {
                "expected-reply"
            } else {
                match request.path.as_str() {
                    "/v1/dm" => "dm",
                    "/v1/agents/heartbeat" => "agent-heartbeat",
                    "/v1/agent/node-token" => "node-token",
                    "/v1/register" => "gate-register",
                    "/v1/agent/sender-incarnation/challenge" => "sender-challenge",
                    "/v1/agent/sender-incarnation/enroll" => "sender-enroll",
                    "/v1/agent/sender-incarnation/outcome" => "sender-outcome",
                    _ if request.path.starts_with("/v1/messages/") && request.path.ends_with("/replies") => "other-reply",
                    _ => "other",
                }
            };
            let parsed = serde_json::from_slice::<Value>(&request.body).ok();
            json!({
                "method":"POST", "route":route,
                "path_sha256":format!("{:x}", sha2::Sha256::digest(request.path.as_bytes())),
                "key_present":request.header("Idempotency-Key").is_some(),
                "key_is_competitor":request.header("Idempotency-Key") == Some("n19-ordinary-competitor"),
                "sender_proof_present":request.header("Relay-Sender-Proof").is_some(),
                "sender_incarnation_present":request.header("Relay-Sender-Incarnation").is_some(),
                "authorization_present":request.header("Authorization").is_some(),
                "body_is_empty_object":parsed == Some(json!({})),
                "body_is_competitor":parsed == Some(json!({"text":"ordinary competitor"})),
                "body_sha256":format!("{:x}", sha2::Sha256::digest(&request.body)),
            })
        }).collect();
        let post_diagnostic = json!({
            "phase":phase, "captured_requests":requests_after.len(),
            "post_count":posts.len(), "samples_truncated":posts.len() > post_samples.len(),
            "relay_cli_feature":cfg!(feature = "relay-cli"),
            "production_binaries_feature":cfg!(feature = "production-binaries"),
            "post_samples":post_samples,
        });
        if phase == "missing" {
            assert_eq!(result.unwrap()["message_id"], "500000000000019001");
            assert_eq!(
                posts.len(),
                1,
                "only an obsolete journal permits the actual ordinary effect; classified_wire={post_diagnostic}"
            );
            assert_eq!(posts[0].path, "/v1/messages/500000000000019000/replies");
            assert_eq!(
                posts[0].header("Idempotency-Key"),
                Some("n19-ordinary-competitor")
            );
            assert!(posts[0].header("Relay-Sender-Proof").is_none());
            assert!(journal_after.is_none());
            assert!(
                !disk
                    .0
                    .iter()
                    .flatten()
                    .any(|intent| intent.agent_id == actor
                        && intent.message_id == parent
                        && intent.owner == "n19-protected-owner"),
                "the reopened Store must release this exact obsolete protected intent"
            );
        } else {
            let refusal = result.expect_err("a current protected reservation vetoes this attempt");
            assert_eq!(
                (refusal.status, refusal.code.as_str()),
                (504, "send_in_doubt"),
                "{phase}"
            );
            assert!(
                refusal
                    .message
                    .contains("This attempt did not start a send"),
                "{phase}: {}",
                refusal.message
            );
            assert!(refusal.message.contains("reply admission was refused"));
            assert!(refusal
                .message
                .contains("Earlier use of this Idempotency-Key may have delivered"));
            assert!(refusal
                .message
                .contains("exact same key, recipient, parent and text"));
            assert!(refusal
                .message
                .contains("earlier delivery remains uncertain"));
            assert!(!refusal.message.contains("nothing was sent"));
            assert!(!refusal.message.contains("recover it"));
            assert!(
                posts.is_empty(),
                "no DM, reply, lifecycle binding or renewal under any key: {phase}; classified_wire={post_diagnostic}"
            );
            assert_eq!(
                after, before,
                "no answer claim/reservation mutation: {phase}"
            );
            assert_eq!(
                journal_after.as_deref(),
                Some(if phase == "corrupt" {
                    b"damaged protected journal".as_slice()
                } else {
                    protected_bytes.as_slice()
                })
            );
        }
        assert_eq!(
            old_after, old_origin_posts,
            "no fallback at the old origin: {phase}"
        );
    }
}

/// Source-backed stale-hint controls: explicit captured hints, actual Core
/// decision/Store CAS/HTTP, then an ordinary fresh selection pass. This does
/// not claim to reproduce a scheduler interleaving between two real tasks.
#[tokio::test]
async fn n19_captured_integration_hints_veto_wrong_effects_and_fresh_pass_uses_current_scope() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n19_captured_integration_hints_veto_wrong_effects_and_fresh_pass_uses_current_scope"
    )) {
        return;
    }
    use crate::relay::delivery::{policy::MessageRef, DeliveryOutcome};
    use crate::relay::store::{Destination, Reply, StoreHandle};
    use support::op_sender_tls as tls;
    let parent = "n19-hint-parent";
    let text = "fresh classification answer";
    for phase in [
        "ordinary-to-integration",
        "integration-to-ordinary",
        "routing-entry-replaced",
        "owner-replaced",
    ] {
        let (mut h, actor, _private, seen, _fake) = opted_in_with_reply_driver(
            false,
            Box::new(|r| {
                if r.method == "POST" && r.path == "/v1/messages/n19-hint-parent/replies" {
                    return tls::ok(json!({"id":"500000000000019002", "agent_id":"fixture",
                    "agent_name":"codex-api", "text":"fresh classification answer",
                    "blocks":null, "created_at":"2026-12-03T00:00:00Z"}));
                }
                tls::enrollment(r)
            }),
            Some((parent, text)),
            true,
        )
        .await;
        h._temp.disable_cleanup(true);
        struct Shutdown(Arc<crate::relay::daemon::Core>);
        impl Drop for Shutdown {
            fn drop(&mut self) {
                self.0.request_shutdown();
            }
        }
        let _shutdown = Shutdown(h.core.clone());
        let captured = Reply {
            agent_id: actor.clone(),
            message_id: parent.into(),
            destination: Destination::thread(parent),
            claimed: None,
            sender_name: Some("alice".into()),
            sender_address: None,
            channel_id: Some("integration-C".into()),
            routing_version: Some(1),
        };
        h.core
            .store
            .update_current(|s| {
                let reg = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.agent_id == actor)
                    .unwrap();
                reg.reply_with_final_answer = Some(true);
                reg.integration_channel_id = Some(
                    if phase == "ordinary-to-integration" {
                        "integration-D"
                    } else {
                        "integration-C"
                    }
                    .into(),
                );
                s.replies = Some(vec![captured.clone()]);
            })
            .unwrap();
        let captured_hint = h.core.store.read(|s| {
            captured.targets_integration(
                s.registrations
                    .iter()
                    .find(|r| r.agent_id == actor)
                    .unwrap(),
            )
        });
        assert_eq!(captured_hint, phase != "ordinary-to-integration");
        h.injector
            .answers
            .lock()
            .unwrap()
            .insert(MessageRef::of(parent), text.into());
        let other = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
        other
            .update_current(|s| match phase {
                "ordinary-to-integration" => {
                    s.registrations
                        .iter_mut()
                        .find(|r| r.agent_id == actor)
                        .unwrap()
                        .integration_channel_id = Some("integration-C".into())
                }
                "integration-to-ordinary" => {
                    s.registrations
                        .iter_mut()
                        .find(|r| r.agent_id == actor)
                        .unwrap()
                        .integration_channel_id = Some("integration-D".into())
                }
                "routing-entry-replaced" => {
                    s.replies.as_mut().unwrap()[0].channel_id = Some("integration-D".into())
                }
                "owner-replaced" => {
                    s.registrations
                        .iter_mut()
                        .find(|r| r.agent_id == actor)
                        .unwrap()
                        .agent_id = "n19-replacement-actor".into()
                }
                _ => unreachable!(),
            })
            .unwrap();
        other.update_current(|_| ()).unwrap();
        let snapshot = |s: &crate::relay::store::Store| {
            (
                s.registrations.clone(),
                s.replies.clone(),
                s.reply_claims.clone(),
                s.automatic_reply_attempts.clone(),
            )
        };
        let before = other.read(snapshot);
        let path = format!("/v1/messages/{parent}/replies");
        let initial_http = seen.lock().unwrap().len();
        h.core
            .check_reply_with_captured_hint_for_test(&captured, false, captured_hint)
            .await;
        let after_captured_http = seen.lock().unwrap().len();
        let wrong_posts = seen.lock().unwrap()[initial_http..after_captured_http]
            .iter()
            .filter(|r| r.method == "POST")
            .count();
        let reopened = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
        let preserved = reopened.read(snapshot);
        let historical_veto = if phase == "routing-entry-replaced" {
            // Replacing the primary row's channel does not erase the known
            // integration-C fact for this exact live owner/parent. A real fresh
            // pass must still veto while the owner points at that channel.
            let before_veto_http = seen.lock().unwrap().len();
            h.core.check_replies().await;
            let after_veto_http = seen.lock().unwrap().len();
            let veto_posts = seen.lock().unwrap()[before_veto_http..after_veto_http]
                .iter()
                .filter(|r| r.method == "POST")
                .count();
            let vetoed = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
            let veto_snapshot = vetoed.read(snapshot);
            let (still_vetoed, facts) = vetoed.read(|s| {
                let owner = s
                    .registrations
                    .iter()
                    .find(|r| r.agent_id == actor)
                    .unwrap();
                (
                    s.reply_parent_targets_integration(owner, parent),
                    s.reply_channel_evidence.clone(),
                )
            });
            // A genuine same-owner settings change makes both retained channel
            // facts ordinary. Keep the facts and routing row; do not fabricate
            // send authority by deleting the veto evidence.
            other
                .update_current(|s| {
                    s.registrations
                        .iter_mut()
                        .find(|r| r.agent_id == actor)
                        .unwrap()
                        .integration_channel_id = Some("integration-E".into());
                })
                .unwrap();
            let (ordinary, retained_facts) = other.read(|s| {
                let owner = s
                    .registrations
                    .iter()
                    .find(|r| r.agent_id == actor)
                    .unwrap();
                (
                    !s.reply_parent_targets_integration(owner, parent),
                    s.reply_channel_evidence.clone(),
                )
            });
            Some((
                veto_posts,
                veto_snapshot,
                still_vetoed,
                facts,
                ordinary,
                retained_facts,
            ))
        } else {
            None
        };
        // Real next selection recomputes the O(N) index from current state.
        h.core.check_replies().await;
        let fresh_posts = requests(&seen, &path, None);
        let final_store = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
        let final_rows = final_store.read(|s| s.replies.clone());
        let answered = h
            .core
            .activity_list(None)
            .iter()
            .any(|a| a.outcome == DeliveryOutcome::Answered && a.preview == text);
        h.stop().await;
        assert_eq!(
            wrong_posts, 0,
            "captured hint cannot authorize a stale HTTP effect: {phase}"
        );
        assert_eq!(
            preserved, before,
            "no stale cleanup/claim/owner overwrite: {phase}"
        );
        if let Some((veto_posts, veto_snapshot, still_vetoed, facts, ordinary, retained_facts)) =
            historical_veto
        {
            assert_eq!(
                veto_posts, 0,
                "retained integration fact still vetoes a fresh pass"
            );
            assert_eq!(
                veto_snapshot, before,
                "veto preserves the full work/owner state"
            );
            assert!(
                still_vetoed,
                "fresh primary channel D cannot erase historical C"
            );
            for channel in ["integration-C", "integration-D"] {
                assert!(facts.iter().flatten().any(|fact| fact.agent_id == actor
                    && fact.message_id == parent
                    && fact.channel_id == channel));
            }
            assert!(
                ordinary,
                "current settings, not erased facts, permit ordinary progress"
            );
            assert_eq!(
                retained_facts, facts,
                "reclassification keeps exact channel evidence"
            );
        }
        if phase == "integration-to-ordinary" || phase == "routing-entry-replaced" {
            assert_eq!(
                fresh_posts.len(),
                1,
                "one-pass deferral then current ordinary progress: {phase}"
            );
            assert_eq!(
                fresh_posts[0].header("Idempotency-Key"),
                Some(format!("desktop-reply-{actor}-{parent}").as_str())
            );
            assert!(answered, "fresh real pass settles Answered: {phase}");
        } else {
            assert!(
                fresh_posts.is_empty(),
                "no route borrowed from a changed owner/integration: {phase}"
            );
            if phase == "ordinary-to-integration" {
                assert!(
                    !final_rows
                        .iter()
                        .flatten()
                        .any(|r| r.agent_id == actor && r.message_id == parent),
                    "fresh exact integration row may retire without HTTP"
                );
            } else {
                assert!(
                    !final_rows
                        .iter()
                        .flatten()
                        .any(|r| r.agent_id == actor && r.message_id == parent),
                    "fresh prune_replies may retire the now-ownerless old opportunity without HTTP"
                );
            }
        }
    }
}

#[tokio::test]
async fn generated_fallback_errors_return_the_exact_key_for_committed_outcome_recovery() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "generated_fallback_errors_return_the_exact_key_for_committed_outcome_recovery"
    )) {
        return;
    }
    use crate::relay::outbound::ordinary_claim_probe;
    use socket2::{Domain, Protocol, Socket, Type};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // A request is classified before any DM retry ordinal or effect witness.
    // The last flag identifies only this control's separately seeded token;
    // no credential or raw header is retained in diagnostic output.
    type FixtureRequest = (String, Option<String>, Value, bool, bool, Vec<u8>);
    async fn fixture_request(
        stream: &mut tokio::net::TcpStream,
        controlled_authorization: &str,
    ) -> Result<FixtureRequest, String> {
        let mut bytes = Vec::new();
        let (head, body_at, length) = loop {
            if bytes.len() > 65_536 {
                return Err("oversized fixture request".into());
            }
            if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8(bytes[..end].to_vec()).map_err(|e| e.to_string())?;
                let method = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_ascii_whitespace().next())
                    .unwrap_or("");
                let lengths: Vec<_> = head
                    .lines()
                    .skip(1)
                    .filter_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim())
                    })
                    .collect();
                if lengths.len() > 1 {
                    return Err("duplicate fixture Content-Length".into());
                }
                let declared = lengths.first().copied();
                let transfer_encoded = head.lines().skip(1).any(|line| {
                    line.split_once(':')
                        .is_some_and(|(name, _)| name.eq_ignore_ascii_case("transfer-encoding"))
                });
                if method != "POST" {
                    if !matches!(method, "GET" | "HEAD")
                        || transfer_encoded
                        || declared.is_some_and(|value| value != "0")
                    {
                        return Err("unexpected non-POST fixture framing".into());
                    }
                    break (head, end + 4, 0);
                }
                let length = declared.ok_or_else(|| format!("POST fixture requires Content-Length (transfer_encoded={transfer_encoded})"))?;
                if transfer_encoded
                    || length.is_empty()
                    || !length.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err("invalid POST fixture framing".into());
                }
                let length = length
                    .parse::<usize>()
                    .map_err(|_| "invalid POST fixture length")?;
                if length > 65_536 {
                    return Err("oversized fixture body".into());
                }
                break (head, end + 4, length);
            }
            let mut part = [0u8; 4096];
            let count = stream.read(&mut part).await.map_err(|e| e.to_string())?;
            if count == 0 {
                return Err("incomplete fixture header".into());
            }
            bytes.extend_from_slice(&part[..count]);
        };
        while bytes.len() < body_at + length {
            let mut part = [0u8; 4096];
            let count = stream.read(&mut part).await.map_err(|e| e.to_string())?;
            if count == 0 {
                return Err("incomplete fixture body".into());
            }
            bytes.extend_from_slice(&part[..count]);
        }
        let method_path = head.lines().next().unwrap_or_default().to_string();
        let key = head.lines().skip(1).find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("idempotency-key")
                .then(|| value.trim().to_string())
        });
        let proof = head
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("relay-sender-proof:"));
        let authorization: Vec<_> = head
            .lines()
            .skip(1)
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim())
            })
            .collect();
        let controlled = authorization.as_slice() == [controlled_authorization];
        let body = if method_path.starts_with("POST ") {
            serde_json::from_slice(&bytes[body_at..body_at + length]).map_err(|e| e.to_string())?
        } else {
            Value::Null
        };
        Ok((
            method_path,
            key,
            body,
            proof,
            controlled,
            bytes[body_at..body_at + length].to_vec(),
        ))
    }
    // None is the exact DM mutation. Some(false) is an already-supported
    // bodyless read; Some(true) is only the exact unkeyed/unproved heartbeat.
    fn fixture_background(request: &FixtureRequest) -> Result<Option<bool>, String> {
        if request.0.starts_with("GET ") || request.0.starts_with("HEAD ") {
            return Ok(Some(false));
        }
        if request.0 == "POST /v1/dm HTTP/1.1" {
            return Ok(None);
        }
        if request.0 == "POST /v1/agents/heartbeat HTTP/1.1" {
            if request.1.is_some() || request.3 || request.2 != json!({}) {
                return Err("heartbeat must be exact JSON{} without key or protected proof".into());
            }
            return Ok(Some(true));
        }
        use sha2::Digest as _;
        let known = if request.0 == "POST /v1/agent/node-token HTTP/1.1" {
            "node-token"
        } else {
            "other"
        };
        Err(format!("unsupported POST fixture route: known={known}, key_present={}, protected_proof={}, request_line_sha256={:x}",
            request.1.is_some(), request.3, sha2::Sha256::digest(request.0.as_bytes())))
    }
    async fn fixture_background_response(
        stream: &mut tokio::net::TcpStream,
        request: &FixtureRequest,
        heartbeat: bool,
    ) -> Result<(), String> {
        let wire = if heartbeat {
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        } else {
            let response = r#"{"ok":true,"data":[]}"#;
            let body = if request.0.starts_with("HEAD ") {
                ""
            } else {
                response
            };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                response.len()
            )
        };
        stream
            .write_all(wire.as_bytes())
            .await
            .map_err(|e| e.to_string())
    }

    // Real loopback parser probes happen before any Core/server fixture is
    // started. Both futures are directly owned and dropped on the finite bound.
    for (fields, valid) in [
        ("Content-Length: 2\r\n", true),
        ("Content-Length: 2\r\ncontent-length: 3\r\n", false),
        ("Content-Length: 2\r\nContent-Length: 2\r\n", false),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let receive = async {
            let (mut stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
            fixture_request(&mut stream, "Bearer controlled-parser-fixture").await
        };
        let transmit = async {
            let mut stream = tokio::net::TcpStream::connect(address).await?;
            stream
                .write_all(
                    format!("POST /v1/dm HTTP/1.1\r\nHost: localhost\r\n{fields}\r\n{{}}")
                        .as_bytes(),
                )
                .await?;
            stream.shutdown().await
        };
        let (sent, parsed) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(transmit, receive)
        })
        .await
        .unwrap();
        assert!(sent.is_ok());
        assert_eq!(parsed.is_ok(), valid);
        if let Ok(parsed) = parsed {
            assert_eq!(parsed.2, json!({}));
            assert!(parsed.5 == b"{}");
        }
    }

    for mode in [
        "all-server",
        "mcp-all-server",
        "server-then-auth",
        "all-server-then-opt-in",
        "later-current-refused",
        "healthy",
        "marker-save-failed",
        "history-capacity",
    ] {
        eprintln!("[generated-fallback] mode={mode} stage=start");
        let h = Harness::start_inner_using(
            true,
            false,
            true,
            false,
            true,
            daemon::run_with_manual_replies,
        )
        .await;
        h.register(IN_CODEX, json!({"name":"codex-api"})).await;
        if mode == "mcp-all-server" {
            // Real session HTTP derives the kernel caller PID. Attribute that
            // actual process to the SAME registered Codex session, using the
            // existing fixture SessionDirectory contract, never a header.
            h.sessions.call_from(
                std::process::id() as i32,
                session(
                    SessionKind::Codex,
                    CODEX,
                    "/Users/me/Projects/Relay Desktop",
                ),
            );
        }
        // Invariant/fallible setup precedes ownership of the backend task.
        let private = h.core.store.path().parent().unwrap().to_path_buf();
        let actor = h.core.store.read(|s| {
            s.registrations
                .iter()
                .find(|r| r.name == "codex-api")
                .unwrap()
                .agent_id
                .clone()
        });

        // Reserve the physical port without listening. The initial real TCP
        // connection is refused; only that actual production branch enables
        // listen. No sleep or released-port race decides which attempt failed.
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        socket
            .bind(
                &"127.0.0.1:0"
                    .parse::<std::net::SocketAddr>()
                    .unwrap()
                    .into(),
            )
            .unwrap();
        let address = socket.local_addr().unwrap().as_socket().unwrap();
        let base = format!("http://{address}");
        h.core
            .store
            .update_current(|s| {
                s.registrations
                    .iter_mut()
                    .find(|r| r.name == "codex-api")
                    .unwrap()
                    .base_url = base;
            })
            .unwrap();
        // Fill with valid prior keys before the initial request. The generated
        // fallback key does not exist; only the actual post-refusal history
        // admission decides capacity, with the real backend ready to observe
        // any unintended fallback HTTP.
        let capacity_baseline = if mode == "history-capacity" {
            use crate::relay::store::ordinary_fallbacks::{History, Scope};
            let mut history = History::default();
            history
                .begin(
                    Scope::for_send(
                        &actor,
                        "https://capacity.invalid",
                        "unrelated-capacity-fixture-key",
                        &json!({"text":"older operation"}),
                    )
                    .unwrap(),
                    false,
                )
                .unwrap()
                .expect("one actual seed Start");
            let mut value = serde_json::to_value(&history).unwrap();
            let entries = value["records"]
                .as_object_mut()
                .unwrap()
                .values_mut()
                .next()
                .unwrap()
                .as_array_mut()
                .unwrap();
            let first = entries[0].clone();
            for n in 1..4096 {
                let mut event = first.clone();
                event["generation"] = json!(format!("fallback-capacity-generation-{n}"));
                entries.push(event);
            }
            let full: History = serde_json::from_value(value).unwrap();
            h.core
                .store
                .update_current(|s| {
                    s.ordinary_fallback_history = Some(full.clone());
                })
                .unwrap();
            Some(full)
        } else {
            None
        };
        // This real client control has a separately seeded valid fake token.
        // It cannot be mistaken for a naturally scheduled Core heartbeat.
        let heartbeat_agent = h
            .fake
            .seed_agent("controlled-heartbeat", "agent", json!({}));
        let heartbeat_token = crate::relay::workspace::Secret::new(heartbeat_agent.token);
        let controlled_authorization = format!("Bearer {}", heartbeat_token.expose());
        let heartbeat_base = format!("http://{address}");
        let (heartbeat_go, heartbeat_ready) = tokio::sync::oneshot::channel::<()>();
        let (listening, ready) = tokio::sync::oneshot::channel::<std::net::TcpListener>();
        let (stop, mut stopping) = tokio::sync::oneshot::channel::<()>();
        let hit = Arc::new(AtomicBool::new(false));
        let observed = hit.clone();
        let marker_core = h.core.clone();
        let fail_marker = mode == "marker-save-failed";
        let probe =
            ordinary_claim_probe::arm_after_connect_refusal(&h.core.store.path(), move || {
                socket.listen(8).unwrap();
                socket.set_nonblocking(true).unwrap();
                observed.store(true, Ordering::SeqCst);
                if fail_marker {
                    marker_core.store.fail_writes(true);
                }
                let _ = listening.send(socket.into());
            });
        let received_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let received = received_count.clone();
        let mut server = tokio::spawn(async move {
            let listener = tokio::select! {
                _ = &mut stopping => return Ok::<_, String>((Vec::new(), Vec::<String>::new(), 0usize, 0usize, false)),
                value = ready => tokio::net::TcpListener::from_std(value.map_err(|_| "refusal branch did not enable listener")?).map_err(|e| e.to_string())?,
            };
            let mut seen = Vec::new();
            let mut committed = std::collections::HashMap::<String, (Value, Value)>::new();
            let mut created_effects = Vec::new();
            let mut cache_hits = 0usize;
            let mut heartbeat_go = Some(heartbeat_go);
            let mut heartbeat_count = 0usize;
            let mut controlled_before_receipt = false;
            loop {
                let (mut stream, _) = tokio::select! {
                    _ = &mut stopping => break,
                    value = listener.accept() => value.map_err(|e| e.to_string())?,
                };
                let request = tokio::time::timeout(Duration::from_secs(2), async {
                    let request = fixture_request(&mut stream, &controlled_authorization).await?;
                    if let Some(heartbeat) = fixture_background(&request)? {
                        fixture_background_response(&mut stream, &request, heartbeat).await?;
                        heartbeat_count += usize::from(heartbeat);
                        return Ok::<_, String>(());
                    }
                    let (method_path, key, body, proof, _, raw_body) = request;
                    let attempt = seen.len();
                    let operation_key = key.as_ref().ok_or("DM requires its generated idempotency key")?;
                    let outcome = match committed.entry(operation_key.clone()) {
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            // The actual fake message effect is created once,
                            // before its first receipt is deliberately lost.
                            let id = (500_000_000_000_009_991u64 + created_effects.len() as u64).to_string();
                            let outcome = json!({"id":id,"conversation_id":"dm_fallback"});
                            created_effects.push(id);
                            entry.insert((body.clone(), outcome.clone()));
                            outcome
                        }
                        std::collections::hash_map::Entry::Occupied(entry) => {
                            if entry.get().0 != body { return Err("same-key DM semantic body conflict".into()); }
                            cache_hits += 1;
                            entry.get().1.clone()
                        }
                    };
                    seen.push((method_path, key, body, proof, raw_body));
                    received.store(seen.len(),Ordering::SeqCst);
                    if attempt == 0 {
                        heartbeat_go.take().ok_or("control was armed exactly once")?
                            .send(()).map_err(|_| "controlled heartbeat owner was dropped")?;
                        // The first DM response stays held: its SDK cannot
                        // start a retry until the actual production heartbeat
                        // request is classified and its response is written.
                        // The join-owned client completion is checked later.
                        // This remains inside the original absolute2s I/O bound.
                        loop {
                            let (mut background, _) = listener.accept().await.map_err(|e| e.to_string())?;
                            let request = fixture_request(&mut background, &controlled_authorization).await?;
                            let heartbeat = fixture_background(&request)?
                                .ok_or("a DM cannot overtake its held first receipt")?;
                            fixture_background_response(&mut background, &request, heartbeat).await?;
                            heartbeat_count += usize::from(heartbeat);
                            if heartbeat && request.4 {
                                controlled_before_receipt = true;
                                break;
                            }
                        }
                    }
                    let status = match (mode, attempt) {
                        ("all-server" | "mcp-all-server" | "all-server-then-opt-in" | "later-current-refused", 0..=2) | ("server-then-auth", 0) => 503,
                        ("server-then-auth", 1) => 401,
                        ("later-current-refused", 3) => 404,
                        _ => 200,
                    };
                    // The fake commits the exact keyed mutation before losing
                    // its receipt, then answers the later same-key recovery.
                    let response = if status == 200 {
                        json!({"ok":true,"data":outcome})
                    } else {
                        json!({"ok":false,"error":{"code":if status == 401 {"unauthorized"} else if status == 404 {"recipient_not_found"} else {"internal_error"},"message":"fixture response lost after commit"}})
                    }.to_string();
                    let wire = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len());
                    stream.write_all(wire.as_bytes()).await.map_err(|e| e.to_string())?;
                    Ok::<_, String>(())
                }).await.map_err(|_| "fixture I/O exceeded finite bound".to_string())?;
                request?;
            }
            Ok((
                seen,
                created_effects,
                cache_hits,
                heartbeat_count,
                controlled_before_receipt,
            ))
        });
        let payload = json!({"to":"alice","text":"exact generated fallback bytes"});
        // Both branches belong to this scope. Each synchronous MCP caller
        // is directly awaited with its existing finite socket I/O timeout;
        // no extra persistent task or fabricated Core response is used.
        // Start the control's I/O budget at its actual ready event, not at
        // earlier Core admission. A send that ends before that event cancels
        // the wait, so an early error cannot leave join! waiting forever.
        let (send_completed, send_completion) = tokio::sync::oneshot::channel::<()>();
        eprintln!("[generated-fallback] mode={mode} stage=first-request");
        let ((first, first_mcp), controlled_heartbeat) = tokio::join!(
            async {
                let result = if mode == "mcp-all-server" {
                    // Actual MCP dispatcher -> authenticated session socket ->
                    // Core refused-first fallback -> real keyed backend.
                    // No fabricated Core envelope, generated key or receipt.
                    let arguments = payload.clone();
                    let socket = h.relay_socket.clone();
                    // Directly await this owned finite socket caller. Unlike
                    // block_in_place in join!, this lets the sibling actual
                    // heartbeat future run while the first receipt is held.
                    let value = tokio::task::spawn_blocking(move || {
                        crate::relay::harness::relay_mcp::test_send_message_on_socket(
                            &arguments, &socket,
                        )
                    })
                    .await;
                    (None, Some(value))
                } else {
                    (
                        Some(h.call(IN_CODEX, "POST", "/send", payload.clone()).await),
                        None,
                    )
                };
                let _ = send_completed.send(());
                result
            },
            async {
                tokio::select! {
                    ready = heartbeat_ready => {
                        ready.map_err(|_| "first DM did not release the heartbeat control")?;
                        tokio::time::timeout(Duration::from_secs(3),
                            crate::relay::client::heartbeat(&heartbeat_base, &heartbeat_token))
                            .await.map_err(|_| "controlled heartbeat exceeded its finite bound")?
                            .map_err(|_| "actual production heartbeat did not complete")
                    }
                    _ = send_completion => Err("send ended before its controlled heartbeat"),
                }
            }
        );
        eprintln!("[generated-fallback] mode={mode} stage=first-complete");
        let initial_sdk_cohort = received_count.load(Ordering::SeqCst);
        // Restore the real per-Store failure seam before fixture settlement.
        // Keep the result until all owned server/Core work has stopped.
        let marker_reset = if fail_marker {
            h.core.store.fail_writes(false);
            Some(h.core.store.update_current(|_| ()))
        } else {
            None
        };
        let first_message = if let Some(response) = &first_mcp {
            response
                .as_ref()
                .ok()
                .and_then(|response| response["result"]["content"][0]["text"].as_str())
        } else {
            first
                .as_ref()
                .and_then(|result| result.as_ref().err())
                .map(|error| error.message.as_str())
        };
        let recovery_key = first_message.and_then(|message| {
            message
                .split("Idempotency-Key: ")
                .nth(1)
                .and_then(|tail| tail.split_whitespace().next())
                .map(str::to_string)
        });
        let opt_in = if mode == "all-server-then-opt-in" {
            // Record setup failure; the actual backend and Core must settle
            // before it is asserted. No post-spawn setup unwrap can detach it.
            Some(
                super::super::SenderStates::new(&private)
                    .set_approved_ref(&actor, Some("fixture-approved-after-fallback")),
            )
        } else {
            None
        };
        let recovery_mcp = if mode == "mcp-all-server" {
            if let Some(key) = &recovery_key {
                let mut arguments = payload.clone();
                arguments["idempotency_key"] = json!(key);
                let socket = h.relay_socket.clone();
                Some(
                    tokio::task::spawn_blocking(move || {
                        crate::relay::harness::relay_mcp::test_send_message_on_socket(
                            &arguments, &socket,
                        )
                    })
                    .await,
                )
            } else {
                None
            }
        } else {
            None
        };
        let recovery = if mode != "mcp-all-server" {
            if let Some(key) = &recovery_key {
                Some(
                    h.call_with_key(IN_CODEX, "POST", "/send", payload.clone(), key)
                        .await,
                )
            } else {
                None
            }
        } else {
            None
        };
        eprintln!("[generated-fallback] mode={mode} stage=recovery-complete");
        let _ = stop.send(());
        let (server_on_time, server_result) = crate::relay::daemon::lifecycle_probe::joined_within(
            Duration::from_secs(3),
            &mut server,
        )
        .await;
        // Always settle the actual server before assertions and fixture cleanup.
        let server_result = match server_result {
            Ok(result) => result,
            Err(_) => {
                server.abort();
                server.await
            }
        };
        drop(probe);
        let journal_entries = match std::fs::read_dir(private.join("op-sender-outbox")) {
            Ok(entries) => entries
                .collect::<Result<Vec<_>, _>>()
                .map(|entries| entries.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(error),
        };
        // Read actual saved state while this harness still owns its home.
        // stop consumes the harness and may remove that storage; only assert
        // the latched disk result after all actual owned work has settled.
        let persisted_history = {
            let reopened =
                crate::relay::store::StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
            reopened.read(|store| store.ordinary_fallback_history.clone())
        };
        eprintln!("[generated-fallback] mode={mode} stage=core-stop");
        h.stop().await;
        eprintln!("[generated-fallback] mode={mode} stage=core-stopped");

        if let Some(result) = opt_in {
            result.expect("actual operator opt-in setup succeeded after owned cleanup");
        }
        if let Some(result) = marker_reset {
            result.expect("marker failure seam was reset before owned fixture settlement");
        }
        assert!(
            hit.load(Ordering::SeqCst),
            "{mode}: actual initial connect refusal reached the fallback"
        );
        assert!(server_on_time, "{mode}: owned server settled normally");
        let (seen, created_effects, cache_hits, heartbeat_count, controlled_before_receipt) =
            server_result
                .expect("owned server joined")
                .unwrap_or_else(|error| panic!("{mode}: real HTTP fixture completed: {error}"));
        if mode == "history-capacity" {
            assert!(seen.is_empty() && created_effects.is_empty() && cache_hits == 0,
                "fresh capacity refusal makes no fallback DM or effect, despite actual listener readiness");
            assert!(
                !controlled_before_receipt && controlled_heartbeat.is_err(),
                "no fallback DM means no manufactured heartbeat readiness"
            );
            assert!(
                recovery_key.is_none() && recovery.is_none(),
                "a nonexistent fresh operation does not get conflicting-key recovery advice"
            );
            assert_eq!(journal_entries.unwrap(), 0);
            let error = first.expect("actual direct Core fixture mode").unwrap_err();
            assert_eq!(
                (error.status, error.code.as_str()),
                (503, "ordinary_history_full")
            );
            assert!(
                error.message.contains("fallback did not start")
                    && error.message.contains("nothing was sent by this attempt")
                    && !error.message.contains("scope is unavailable or different")
                    && !error.message.contains("Inspect the original conversation")
            );
            assert!(
                persisted_history == capacity_baseline,
                "fresh disk retains every older generation and has no new Start"
            );
            continue;
        }
        if fail_marker {
            assert!(
                seen.is_empty() && created_effects.is_empty() && cache_hits == 0,
                "failed durable marker suppresses every fallback DM/effect"
            );
            assert!(
                !controlled_before_receipt && controlled_heartbeat.is_err(),
                "no first DM means no manufactured heartbeat readiness"
            );
            assert!(recovery_key.is_none() && recovery.is_none());
            assert_eq!(journal_entries.unwrap(), 0);
            let error = first.expect("actual direct Core fixture mode").unwrap_err();
            assert_eq!((error.status, error.code.as_str()), (503, "save_failed"));
            assert!(
                error.message.contains("fallback did not start")
                    && error.message.contains("nothing was sent by this attempt")
                    && !error.message.contains("may have been accepted")
            );
            assert!(
                persisted_history.is_none(),
                "actual reopened disk has no invented generated history"
            );
            continue;
        }
        assert!(
            controlled_heartbeat.is_ok(),
            "{mode}: actual owned heartbeat completed: {controlled_heartbeat:?}"
        );
        assert!(controlled_before_receipt && heartbeat_count >= 1,
            "{mode}: exact heartbeat request classified/response written before first DM response, outside DM ordinal/effects");
        let expected = if matches!(
            mode,
            "all-server" | "mcp-all-server" | "later-current-refused"
        ) {
            4
        } else if mode == "server-then-auth" || mode == "all-server-then-opt-in" {
            3
        } else {
            1
        };
        assert_eq!(
            seen.len(),
            expected,
            "{mode}: finite SDK fallback plus one explicit recovery only"
        );
        assert_eq!(
            created_effects.len(),
            1,
            "{mode}: one actual fake message creation, even when its first receipt was lost"
        );
        assert_eq!(created_effects[0], "500000000000009991");
        assert_eq!(
            cache_hits,
            seen.len() - 1,
            "{mode}: every duplicate key validates the original body and reuses its stored outcome"
        );
        assert_eq!(
            journal_entries.unwrap(),
            0,
            "{mode}: ordinary fallback/recovery never prepares a protected journal"
        );
        let key = seen[0].1.as_deref().expect("generated HTTP key");
        assert!(key.starts_with("probe-send-v1-"), "{mode}");
        assert_eq!(persisted_history.as_ref().expect("actual reopened generated history")
            .prior(&actor, key), Ok(crate::relay::store::ordinary_fallbacks::Prior::PossiblySent),
            "actual generated operation stays durably recorded after errors/acceptance/recovery: {mode}");
        // Inspect only settled, owned requests. Every value below is a
        // boolean, count, fixed classification or digest: never a raw key,
        // request target/header, credential or message body. Keep the exact
        // wire/key/proof predicate unchanged while identifying its failing part.
        use sha2::Digest as _;
        let digest = |value: &[u8]| format!("{:x}", sha2::Sha256::digest(value));
        let safe_wire: Vec<Value> = seen.iter().enumerate().map(|(index, request)| {
            let fields: Vec<_> = request.0.split_ascii_whitespace().collect();
            let body = &request.4;
            let version = match fields.get(2).copied() {
                Some("HTTP/1.0") => "HTTP/1.0",
                Some("HTTP/1.1") => "HTTP/1.1",
                Some("HTTP/2.0") => "HTTP/2.0",
                _ => "other-or-missing",
            };
            json!({
                "index":index,
                "request_line_exact":request.0 == "POST /v1/dm HTTP/1.1",
                "request_line_bytes":request.0.len(),
                "request_line_sha256":digest(request.0.as_bytes()),
                "request_line_fields":fields.len(),
                "method_is_post":fields.first().copied() == Some("POST"),
                "target_is_dm":fields.get(1).copied() == Some("/v1/dm"),
                "known_route":match fields.get(1).copied() {
                    Some("/v1/dm") => "dm",
                    Some("/v1/agent/node-token") => "node-token",
                    Some("/v1/agents/heartbeat") => "agent-heartbeat",
                    _ => "other-or-missing",
                },
                "target_is_absolute":fields.get(1).is_some_and(|value| value.starts_with("http://") || value.starts_with("https://")),
                "version":version,
                "key_present":request.1.is_some(),
                "key_equal_first":request.1.as_deref() == Some(key),
                "key_reserved_prefix":request.1.as_deref().is_some_and(|value| value.starts_with("probe-send-v1-")),
                "key_bytes":request.1.as_ref().map(String::len),
                "key_sha256":request.1.as_ref().map(|value| digest(value.as_bytes())),
                "protected_proof_present":request.3,
                "body_equal_first":request.2 == seen[0].2,
                "body_equal_requested":request.2 == json!({"to":"alice","text":"exact generated fallback bytes","mode":"wait"}),
                "body_bytes":body.len(),
                "body_sha256":digest(&body)
            })
        }).collect();
        assert!(
            seen.iter()
                .all(|r| r.0 == "POST /v1/dm HTTP/1.1" && r.1.as_deref() == Some(key) && !r.3),
            "{mode}: exact ordinary route/key and no protected proof; safe_wire={safe_wire:?}"
        );
        assert!(
            seen.windows(2).all(|rows| rows[0].2 == rows[1].2),
            "{mode}: original and recorded recovery preserve the complete semantic payload"
        );
        // Engine ordinary idempotency fingerprints typed fields after JSON
        // parsing. Initial SDK and recorded Core retry have different JSON
        // encoders; raw order/whitespace across them is not that contract.
        assert!(initial_sdk_cohort <= seen.len());
        assert!(
            seen[..initial_sdk_cohort]
                .windows(2)
                .all(|rows| rows[0].4 == rows[1].4),
            "{mode}: actual same-encoder SDK attempt bytes remain exact"
        );
        assert!(
            seen.iter()
                .all(|row| serde_json::from_slice::<Value>(&row.4).ok() == Some(row.2.clone())),
            "raw received observations parse to each asserted semantic payload"
        );
        assert_eq!(
            seen[0].2,
            json!({"to":"alice","text":"exact generated fallback bytes","mode":"wait"})
        );
        if mode == "mcp-all-server" {
            let first = first_mcp
                .expect("actual initial MCP response")
                .expect("owned initial MCP caller joined");
            let message = first["result"]["content"][0]["text"]
                .as_str()
                .expect("MCP text");
            assert_eq!(first["result"]["isError"], true);
            assert_eq!(
                recovery_key.as_deref(),
                Some(key),
                "MCP preserves the actual generated HTTP key"
            );
            assert!(
                message.contains("delivery is unknown")
                    && !message.contains("could not send this message")
                    && message.contains("recipient, parent and text")
                    && message.contains("same ordinary route/mode")
                    && message.contains("do not start a new unkeyed send")
                    && !message.contains("No idempotency key was supplied")
                    && !message.contains("nothing was sent")
                    && !message.contains("exact generated fallback bytes")
            );
            let recovered = recovery_mcp
                .expect("same-key actual MCP recovery")
                .expect("owned recovery MCP caller joined");
            assert!(recovered["result"].get("isError").is_none());
            let receipt: Value = serde_json::from_str(
                recovered["result"]["content"][0]["text"]
                    .as_str()
                    .expect("MCP receipt text"),
            )
            .unwrap();
            assert_eq!(receipt["accepted"], true);
            assert_eq!(receipt["message_id"], "500000000000009991");
            assert_eq!(receipt["to"], "alice");
            assert!(receipt["from"]
                .as_str()
                .is_some_and(|from| !from.is_empty()));
            assert!(
                recovery.is_none(),
                "no extra direct Core recovery was issued"
            );
            continue;
        }
        let first = first.expect("actual direct Core fixture mode");
        if mode == "healthy" {
            assert_eq!(first.unwrap()["message_id"], "500000000000009991");
            assert!(recovery.is_none());
        } else {
            let error = first.unwrap_err();
            assert_eq!(
                (error.status, error.code.as_str()),
                (504, "send_in_doubt"),
                "{mode}"
            );
            assert_eq!(
                recovery_key.as_deref(),
                Some(key),
                "{mode}: caller gets exact raw recovery key, not its diagnostic hash"
            );
            assert!(
                error.message.contains("recipient, parent and text")
                    && !error.message.contains("exact generated fallback bytes")
            );
            if mode == "all-server-then-opt-in" {
                let refused = recovery.unwrap().unwrap_err();
                assert_eq!(
                    (refused.status, refused.code.as_str()),
                    (504, "send_in_doubt")
                );
                assert!(
                    refused.message.contains("sender is now protected")
                        && refused
                            .message
                            .contains("no new protected operation was prepared")
                );
            } else if mode == "later-current-refused" {
                // The first request committed before three lost receipts. The
                // next logical request receives a real definite 404, but this
                // says nothing about the older operation's possible outcome.
                let refused = recovery.unwrap().unwrap_err();
                assert_eq!(
                    (refused.status, refused.code.as_str()),
                    (504, "send_in_doubt")
                );
                assert!(
                    refused
                        .message
                        .contains("recorded ordinary keyed operation")
                        && refused.message.contains(&format!("Idempotency-Key: {key}"))
                        && refused.message.contains("same ordinary route/mode")
                        && !refused.message.contains("nothing was sent"),
                    "older recorded possibility survives a later real current-attempt refusal"
                );
            } else {
                assert_eq!(
                    recovery.unwrap().unwrap()["message_id"],
                    "500000000000009991",
                    "{mode}: same-key retry recovers the already committed result"
                );
            }
        }
    }
}

#[tokio::test]
async fn an_existing_protected_generated_prefix_journal_keeps_exact_outcome_recovery() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_existing_protected_generated_prefix_journal_keeps_exact_outcome_recovery"
    )) {
        return;
    }
    use super::super::{hook, journal::Outbox};
    let (h, _model, private, seen, actor, _fake) = gate_over_https_with_reply_driver(true).await;
    let key = "probe-send-v1-preexisting-protected-journal";
    let text = "preexisting protected outcome";
    let (url, bearer) = h.core.store.read(|s| {
        let (registration, token) = s.credential_named("codex-api").unwrap();
        (registration.base_url, token.expose().to_string())
    });
    let before = requests(&seen, "/v1/dm", Some(key)).len();
    let prepared_private = private.clone();
    let prepared_actor = actor.clone();
    // A legitimate public hook creates and dispatches an older protected
    // operation; no JSON journal fabrication or unsigned-outcome inference.
    let original = h
        .core
        .spawn_blocking_write(move || {
            let admission = hook::admit(&prepared_private, &prepared_actor, Some(key))?;
            hook::prepare(
                admission,
                &url,
                &bearer,
                &hook::Target::Name("alice"),
                text,
                key,
                true,
            )?
            .dispatch()
        })
        .await;
    let after_original = requests(&seen, "/v1/dm", Some(key));
    let retained = Outbox::new(&private).has_entry(&actor, key);
    let recovered = socket_send(&h, json!({"to":"alice","text":text}), key).await;
    let after_recovery = requests(&seen, "/v1/dm", Some(key));
    h.stop().await;
    let original = original
        .expect("tracked preparation joined")
        .expect("actual protected dispatch accepted");
    assert_eq!(
        retained.unwrap(),
        true,
        "real public preparation durably journaled the operation"
    );
    assert_eq!(
        after_original.len(),
        before + 1,
        "one actual older protected POST"
    );
    assert!(after_original
        .last()
        .unwrap()
        .header("Relay-Sender-Proof")
        .is_some());
    assert_eq!(recovered.unwrap()["message_id"], original.message_id);
    assert_eq!(
        after_recovery.len(),
        after_original.len(),
        "existing exact journal answers without a new send despite its generated-looking caller prefix"
    );
}

// Genuine workspace-key registration: this response contract matrix must not
// trigger Gate bearer renewal and thereby replace the attempt under test.
async fn ordinary_response_workspace_fixture(
    responder: support::op_sender_tls::Responder,
) -> (
    Harness,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    String,
    support::op_sender_tls::Fake,
) {
    use support::op_sender_tls as tls;
    let h = Harness::start_inner_using(
        true,
        false,
        true,
        false,
        true,
        daemon::run_with_manual_replies,
    )
    .await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    let actor = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()
    });
    let me = actor.clone();
    let fake = tls::start(Box::new(move |r| {
        if let Some(answer) = responder(r) {
            return Some(answer);
        }
        match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/v1/agent") => tls::ok(json!({"id":me})),
            ("GET", "/v1/dm/conversations") => tls::ok(json!([{
                "id":format!("dm_{PRIVATE_PAIR}"),"type":"1:1","unread_count":0,
                "participants":[{"agent_id":me,"agent_name":"codex-api"},{"agent_id":ALICE_ID,"agent_name":"alice"}]}])),
            _ => None,
        }
    }));
    h.core
        .store
        .update_current(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.name == "codex-api")
                .unwrap()
                .base_url = fake.url.clone()
        })
        .unwrap();
    h.sessions.call_from(
        std::process::id() as i32,
        session(
            SessionKind::Codex,
            CODEX,
            "/Users/me/Projects/Relay Desktop",
        ),
    );
    let seen = fake.seen.clone();
    (h, seen, actor, fake)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_unreadable_receipts_are_unknown_through_real_mcp_core_and_provider() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "ordinary_unreadable_receipts_are_unknown_through_real_mcp_core_and_provider"
    )) {
        return;
    }
    use std::sync::atomic::AtomicUsize;
    use support::op_sender_tls as tls;
    for mode in [
        "non-json",
        "missing-data",
        "reply-empty",
        "auth-refused",
        "invalid-text",
        "healthy",
    ] {
        for keyed in [false, true] {
            let effects = Arc::new(Mutex::new(std::collections::HashSet::<String>::new()));
            let recorded_effects = effects.clone();
            let attempts = Arc::new(AtomicUsize::new(0));
            let called = attempts.clone();
            let path = if mode == "reply-empty" {
                "/v1/messages/500000000000009993/replies"
            } else {
                "/v1/dm"
            };
            let (h, seen, actor, fake) = ordinary_response_workspace_fixture(Box::new(move |r| {
                if r.method != "POST" || r.path != path { return None; }
                let index = called.fetch_add(1, Ordering::SeqCst);
                if mode == "auth-refused" { return tls::fail(401, "unauthorized"); }
                let operation = r.header("Idempotency-Key").map(str::to_string).unwrap_or_else(|| format!("unkeyed-{index}"));
                recorded_effects.lock().unwrap().insert(operation);
                // A real received mutation is committed in the fake before
                // its response loses the usable receipt. The later exact-key
                // request recovers that same effect, never a second message.
                if index == 0 {
                    match mode {
                        "non-json" => return Some((200, "not-json private-provider-detail".into())),
                        "missing-data" => return Some((200, r#"{"ok":true}"#.into())),
                        "reply-empty" => return tls::ok(json!({"id":"500000000000009994"})),
                        _ => {}
                    }
                }
                tls::ok(json!({"id":"500000000000009994","agent_id":"fixture","agent_name":"codex-api",
                    "text":"ordinary unreadable fixture","blocks":null,"created_at":"2026-12-04T00:00:00Z"}))
            })).await;
            if mode == "reply-empty" {
                seed_unclaimed(&h, &actor, "500000000000009993");
                h.core
                    .store
                    .update_current(|s| record_private_dm_route(s, &actor, "500000000000009993"))
                    .unwrap();
            }
            let mut arguments = json!({"to":"alice","text":"ordinary unreadable fixture"});
            if keyed {
                arguments["idempotency_key"] = json!("ordinary-unreadable-fixed");
            }
            if mode == "reply-empty" {
                arguments["reply_to"] = json!("500000000000009993");
            }
            if mode == "invalid-text" {
                arguments["text"] = json!("");
            }
            // The synchronous MCP client runs with a Tokio blocking handoff;
            // its real socket request and the provider run on other workers.
            // No new client task/JoinHandle can detach during fixture unwind.
            let first = tokio::task::block_in_place(|| {
                crate::relay::harness::relay_mcp::test_send_message_on_socket(
                    &arguments,
                    &h.relay_socket,
                )
            });
            let ambiguous = matches!(mode, "non-json" | "missing-data" | "reply-empty");
            let recovered = if keyed && ambiguous {
                Some(tokio::task::block_in_place(|| {
                    crate::relay::harness::relay_mcp::test_send_message_on_socket(
                        &arguments,
                        &h.relay_socket,
                    )
                }))
            } else {
                None
            };
            let posts = requests(&seen, path, None);
            let count = effects.lock().unwrap().len();
            let claimed = (mode == "reply-empty").then(|| claim_of(&h, "500000000000009993"));
            h.stop().await;
            drop(fake);

            let expected = if mode == "invalid-text" {
                0
            } else if keyed && ambiguous {
                2
            } else {
                1
            };
            assert_eq!(
                posts.len(),
                expected,
                "{mode}/{keyed}: no hidden send or new key"
            );
            assert_eq!(attempts.load(Ordering::SeqCst), expected, "{mode}/{keyed}");
            assert_eq!(
                count,
                usize::from(mode != "auth-refused" && mode != "invalid-text"),
                "{mode}/{keyed}: actual effect count"
            );
            assert!(
                posts
                    .iter()
                    .all(|r| r.header("Relay-Sender-Proof").is_none()),
                "ordinary mode never switches protocol"
            );
            if let Some(first_post) = posts.first() {
                let body = if mode == "reply-empty" {
                    json!({"text":"ordinary unreadable fixture"})
                } else {
                    json!({"to":"alice","text":"ordinary unreadable fixture","mode":"wait"})
                };
                assert_eq!(
                    serde_json::from_slice::<Value>(&first_post.body).unwrap(),
                    body
                );
                assert_eq!(
                    first_post.header("Idempotency-Key"),
                    keyed.then_some("ordinary-unreadable-fixed")
                );
            }
            assert!(
                posts.windows(2).all(|rows| rows[0].body == rows[1].body
                    && rows[0].header("Idempotency-Key") == rows[1].header("Idempotency-Key")),
                "{mode}/{keyed}: exact recovery wire"
            );
            let reason = first["result"]["content"][0]["text"].as_str().unwrap();
            if ambiguous {
                assert_eq!(first["result"]["isError"], true);
                assert!(
                    reason.contains("delivery is unknown")
                        && !reason.contains("could not send this message"),
                    "{mode}/{keyed}: {reason}"
                );
                assert!(
                    !reason.contains("private-provider-detail") && !reason.contains("not-json")
                );
                if keyed {
                    assert!(
                        reason.contains("same idempotency_key")
                            && reason.contains("recipient, parent and text")
                    );
                    let recovered = recovered.unwrap();
                    assert!(recovered["result"].get("isError").is_none());
                    assert!(recovered["result"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("500000000000009994"));
                } else {
                    assert!(
                        reason.contains("No idempotency key was supplied")
                            && reason.contains("inspect the conversation")
                    );
                    assert!(!reason.contains("reuse the same"));
                }
                if let Some(claimed) = claimed {
                    assert_eq!(claimed, Some(true), "possibly sent reply remains claimed");
                }
            } else if mode == "healthy" {
                assert!(first["result"].get("isError").is_none());
                assert!(reason.contains("500000000000009994"));
            } else {
                assert_eq!(first["result"]["isError"], true);
                assert!(
                    !reason.contains("delivery is unknown"),
                    "{mode}/{keyed}: known refusal stays distinct"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_keyed_sdk_channel_retry_cannot_hide_acceptance_behind_later_auth_refusal() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_keyed_sdk_channel_retry_cannot_hide_acceptance_behind_later_auth_refusal"
    )) {
        return;
    }
    use std::sync::atomic::AtomicUsize;
    use support::op_sender_tls as tls;
    let calls = Arc::new(AtomicUsize::new(0));
    let called = calls.clone();
    let effects = Arc::new(AtomicUsize::new(0));
    let created = effects.clone();
    let cache_hits = Arc::new(AtomicUsize::new(0));
    let cached = cache_hits.clone();
    let accepted = Arc::new(Mutex::new(std::collections::HashMap::<
        String,
        (Value, Value),
    >::new()));
    let saved = accepted.clone();
    let (h, seen, _actor, fake) = ordinary_response_workspace_fixture(Box::new(move |r| {
        if r.method != "POST" || r.path != "/v1/channels/general/messages" {
            return None;
        }
        let index = called.fetch_add(1, Ordering::SeqCst);
        let Some(key) = r.header("Idempotency-Key") else {
            return tls::fail(400, "fixture_missing_key");
        };
        let Ok(body) = serde_json::from_slice::<Value>(&r.body) else {
            return tls::fail(400, "fixture_bad_body");
        };
        let outcome = match saved.lock().unwrap().entry(key.to_string()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                let id = (500_000_000_000_009_995u64
                    + created.fetch_add(1, Ordering::SeqCst) as u64)
                    .to_string();
                let outcome = json!({"id":id,"agent_id":"fixture","agent_name":"codex-api",
                    "text":"same channel bytes","blocks":null,"created_at":"2026-12-04T00:00:00Z"});
                entry.insert((body, outcome.clone()));
                outcome
            }
            std::collections::hash_map::Entry::Occupied(entry) => {
                if entry.get().0 != body {
                    return tls::fail(409, "fixture_idempotency_conflict");
                }
                cached.fetch_add(1, Ordering::SeqCst);
                entry.get().1.clone()
            }
        };
        match index {
            0 => tls::fail(503, "internal_error"),
            1 => tls::fail(401, "unauthorized"),
            _ => tls::ok(outcome),
        }
    }))
    .await;
    let body = json!({"channel":"general","text":"same channel bytes"});
    let first = socket_send(&h, body.clone(), "ordinary-sdk-history").await;
    let recovered = socket_send(&h, body, "ordinary-sdk-history").await;
    let posts = requests(&seen, "/v1/channels/general/messages", None);
    h.stop().await;
    drop(fake);
    let error = first.unwrap_err();
    assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
    assert!(
        error.message.contains("same Idempotency-Key")
            && error.message.contains("recipient, parent and text")
    );
    assert_eq!(recovered.unwrap()["message_id"], "500000000000009995");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "two bounded SDK attempts plus one explicit exact retry"
    );
    assert_eq!(posts.len(), 3);
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "only the first POST creates a fake message"
    );
    assert_eq!(
        cache_hits.load(Ordering::SeqCst),
        2,
        "later exact-key/body requests recover the saved operation"
    );
    assert_eq!(accepted.lock().unwrap().len(), 1);
    assert!(posts.iter().all(
        |r| r.header("Idempotency-Key") == Some("ordinary-sdk-history")
            && r.header("Relay-Sender-Proof").is_none()
    ));
    assert!(posts.windows(2).all(|rows| rows[0].body == rows[1].body));
    assert_eq!(
        serde_json::from_slice::<Value>(&posts[0].body).unwrap(),
        json!({"text":"same channel bytes","mode":"wait"})
    );
}

#[tokio::test]
async fn a_fresh_protected_caller_key_with_generated_spelling_has_no_invented_ordinary_history() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_fresh_protected_caller_key_with_generated_spelling_has_no_invented_ordinary_history"
    )) {
        return;
    }
    use crate::relay::store::ordinary_fallbacks::{History, Prior, Scope};
    for foreign in [false, true] {
        let (h, _model, private, seen, actor, _fake) = gate_over_https().await;
        let key = "probe-send-v1-fresh-caller-key";
        if foreign {
            // Passive history from a different historical actor can survive
            // its registration. It must not become this caller's provenance.
            h.core
                .store
                .update_current(|store| {
                    store
                        .ordinary_fallback_history
                        .get_or_insert_with(History::default)
                        .begin(
                            Scope::for_send(
                                "foreign-historical-actor",
                                "https://old.invalid",
                                key,
                                &json!({"to":"other","text":"other operation"}),
                            )
                            .unwrap(),
                            false,
                        )
                        .unwrap();
                })
                .unwrap();
        }
        let before = seen.lock().unwrap().len();
        let sent = socket_send(&h, json!({"to":"alice","text":"fresh caller key"}), key).await;
        let posts: Vec<_> = seen.lock().unwrap()[before..]
            .iter()
            .filter(|request| request.method == "POST" && request.path == "/v1/dm")
            .cloned()
            .collect();
        let caller_prior = h.core.store.read(|store| {
            store
                .ordinary_fallback_history
                .as_ref()
                .map_or(Ok(Prior::Untracked), |history| history.prior(&actor, key))
        });
        let foreign_prior = foreign.then(|| {
            h.core.store.read(|store| {
                store
                    .ordinary_fallback_history
                    .as_ref()
                    .unwrap()
                    .prior("foreign-historical-actor", key)
            })
        });
        let journaled =
            crate::relay::op_sender::journal::Outbox::new(&private).has_entry(&actor, key);
        h.stop().await;
        assert!(
            sent.is_ok(),
            "caller key spelling cannot invent a prior ordinary operation"
        );
        assert_eq!(posts.len(), 1, "one actual fresh protected POST");
        assert!(
            posts[0].header("Idempotency-Key") == Some(key)
                && posts[0].header("Relay-Sender-Proof").is_some()
                && posts[0].header("Relay-Sender-Incarnation").is_some()
        );
        assert_eq!(caller_prior, Ok(Prior::Untracked));
        assert_eq!(foreign_prior, foreign.then_some(Ok(Prior::PossiblySent)));
        assert_eq!(journaled, Ok(true));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_history_refusal_preserves_the_answer_and_success_copersists_before_http() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "ordinary_history_refusal_preserves_the_answer_and_success_copersists_before_http"
    )) {
        return;
    }
    use crate::relay::outbound::ordinary_claim_probe;
    use crate::relay::store::ordinary_fallbacks::{History, Prior, Scope};
    use std::sync::atomic::{AtomicUsize, Ordering};
    const KEY: &str = "recorded-ordinary-atomic-claim";
    const PARENT: &str = "ordinary-atomic-answer-parent";
    const TEXT: &str = "atomic ordinary history claim";
    for phase in [
        "conflicting-history",
        "capacity-history",
        "before-write-fault",
        "cancelled-admission",
        "healthy-tracked",
        "healthy-closed-tracked",
        "healthy-untracked",
    ] {
        let (h, private, seen, actor, fake) = n10_ordinary_fixture(Box::new(|r| {
            if r.method == "POST" && r.path == "/v1/dm" {
                return support::op_sender_tls::ok(json!({"id":"500000000000009711"}));
            }
            None
        }))
        .await;
        seed_unclaimed(&h, &actor, PARENT);
        // Build the exact captured ordinary operation from the same fixture
        // registration and explicit no-parent/no-attachment request inputs.
        // This is passive history setup, not an assertion of an earlier HTTP.
        let registration = h.core.store.read(|s| {
            s.registrations
                .iter()
                .find(|r| r.name == "codex-api")
                .unwrap()
                .clone()
        });
        let operation = json!({"sender_target":registration.target, "channel":null,
            "endpoint":{"name":"alice"}, "parent":null, "verified_reply_route":null,
            "text":TEXT, "attachments":[], "owner_approval":null});
        let current_scope =
            Scope::for_send(&actor, &registration.base_url, KEY, &operation).unwrap();
        let staged_scope = current_scope.clone();
        h.core
            .store
            .update_current(|s| {
                record_private_dm_route(s, &actor, PARENT);
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == actor)
                    .unwrap()
                    .reply_with_final_answer = Some(true);
                if phase != "healthy-untracked" {
                    let mut recorded = operation.clone();
                    if phase == "conflicting-history" {
                        recorded["text"] = json!("older frozen text");
                    }
                    let recorded_attempt = s
                        .ordinary_fallback_history
                        .get_or_insert_with(History::default)
                        .begin(
                            Scope::for_send(&actor, &registration.base_url, KEY, &recorded)
                                .unwrap(),
                            false,
                        )
                        .unwrap()
                        .expect("fixture has one tracked generation");
                    if phase == "healthy-closed-tracked" {
                        s.ordinary_fallback_history
                            .as_mut()
                            .unwrap()
                            .not_written(&recorded_attempt)
                            .unwrap();
                    }
                    if phase == "capacity-history" {
                        // Seed valid immutable observations directly; the
                        // actual socket call must hit the real production cap.
                        let mut value =
                            serde_json::to_value(s.ordinary_fallback_history.as_ref().unwrap())
                                .unwrap();
                        let entries = value["records"]
                            .as_object_mut()
                            .unwrap()
                            .values_mut()
                            .next()
                            .unwrap()
                            .as_array_mut()
                            .unwrap();
                        let first = entries[0].clone();
                        for n in 1..4096 {
                            let mut event = first.clone();
                            event["generation"] = json!(format!("actual-capacity-generation-{n}"));
                            entries.push(event);
                        }
                        s.ordinary_fallback_history = Some(serde_json::from_value(value).unwrap());
                    }
                }
            })
            .unwrap();
        // Canonical persisted baseline, including normal decode projections.
        let baseline =
            crate::relay::store::StoreHandle::open(h.core.store.path(), &h.core.machine_prefix)
                .snapshot();
        let before_posts = requests(&seen, "/v1/dm", None).len();
        let entered = Arc::new(AtomicUsize::new(0));
        let entered_claim = entered.clone();
        let marker_core = h.core.clone();
        let fail_before_write = phase == "before-write-fault";
        let preclaim = ordinary_claim_probe::arm(&h.core.store.path(), move || {
            entered_claim.fetch_add(1, Ordering::SeqCst);
            if fail_before_write {
                marker_core.store.fail_writes(true);
            }
        });
        let paired_observation = Arc::new(Mutex::new(None));
        let observed = paired_observation.clone();
        let observed_path = h.core.store.path();
        let observed_prefix = h.core.machine_prefix.clone();
        let observed_actor = actor.clone();
        let observed_history = baseline.ordinary_fallback_history.clone();
        let observed_seen = seen.clone();
        let gate = h.core.gate_locks.get("codex-api");
        let observed_private = private.clone();
        let postclaim = ordinary_claim_probe::arm_after_claim(&h.core.store.path(), move || {
            // The actual hook is after the fresh transaction returns and
            // before send_ordinary_once. It opens disk, never cached state.
            let disk = crate::relay::store::StoreHandle::open(observed_path, &observed_prefix);
            let (claimed, history_changed, tracked) = disk.read(|s| {
                (
                    s.replies
                        .iter()
                        .flatten()
                        .find(|r| r.agent_id == observed_actor && r.message_id == PARENT)
                        .is_some_and(|r| r.claimed == Some(true)),
                    s.ordinary_fallback_history != observed_history,
                    s.ordinary_fallback_history.as_ref().is_some_and(|history| {
                        history.prior(&observed_actor, KEY) == Ok(Prior::PossiblySent)
                    }),
                )
            });
            let no_post = requests(&observed_seen, "/v1/dm", None).len() == before_posts;
            let guards_owned = gate.try_lock().is_err()
                && matches!(
                    super::super::SenderStates::new(&observed_private).lock(&observed_actor),
                    Err(super::super::EnrollError::Busy)
                );
            *observed.lock().unwrap() =
                Some((claimed, history_changed, tracked, no_post, guards_owned));
        });
        let admissions = AtomicUsize::new(0);
        let cancelled = if phase == "cancelled-admission" {
            // Exercise the actual fresh Core decision with a staged matching
            // generation; false admission must discard that private clone.
            Some(h.core.claim_socket_reply_with_history_for_waiting_request(
                &registration,
                &crate::relay::links::Endpoint::Name("alice".into()),
                None,
                None,
                || true,
                || {
                    admissions.fetch_add(1, Ordering::SeqCst);
                    false
                },
                Some(staged_scope),
            ))
        } else {
            None
        };
        let sent = if cancelled.is_none() {
            Some(socket_send(&h, json!({"to":"alice","text":TEXT}), KEY).await)
        } else {
            None
        };
        // Reset only the per-handle injected BEFORE-write fault. Never undo
        // an answer or a marker after any possibly dispatched operation.
        h.core.store.fail_writes(false);
        let reset = h.core.store.update_current(|_| ());
        let disk =
            crate::relay::store::StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
        let after = disk.snapshot();
        let cached = h.core.store.snapshot();
        let posts = requests(&seen, "/v1/dm", None);
        let witness = *paired_observation.lock().unwrap();
        let observed_entries = entered.load(Ordering::SeqCst);
        drop(preclaim);
        drop(postclaim);
        h.stop().await;
        drop(fake);

        assert!(reset.is_ok(), "{phase}: owned seam reset before cleanup");
        assert!(
            baseline.owes_automatic_reply(&actor),
            "{phase}: real live automatic opportunity"
        );
        let unchanged = |s: &crate::relay::store::Store| {
            s.replies == baseline.replies
                && s.reply_routes == baseline.reply_routes
                && s.reply_claims == baseline.reply_claims
                && s.automatic_reply_attempts == baseline.automatic_reply_attempts
                && s.ordinary_fallback_history == baseline.ordinary_fallback_history
        };
        if phase == "conflicting-history"
            || phase == "capacity-history"
            || phase == "before-write-fault"
            || phase == "cancelled-admission"
        {
            assert_eq!(
                posts.len(),
                before_posts,
                "{phase}: zero new actual send POSTs"
            );
            assert!(unchanged(&after) && unchanged(&cached),
                "{phase}: complete answer/route/claim/attempt/history state survives refusal on disk and current handle");
            assert!(
                after.owes_automatic_reply(&actor),
                "{phase}: refusal does not consume the answer"
            );
            assert!(
                witness.is_none(),
                "{phase}: no successful saved admission callback"
            );
            if let Some(cancelled) = cancelled {
                assert!(matches!(cancelled, Ok((false, None))));
                assert_eq!(
                    admissions.load(Ordering::SeqCst),
                    1,
                    "staged history reached actual false admission"
                );
                assert_eq!(
                    observed_entries, 0,
                    "direct Core transaction, not a socket-worker witness"
                );
            } else {
                let error = sent.unwrap().unwrap_err();
                assert_eq!(
                    observed_entries, 1,
                    "{phase}: actual socket worker reached claim"
                );
                if phase == "conflicting-history" || phase == "capacity-history" {
                    assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
                    assert!(
                        error.message.contains("This attempt did not start a send")
                            && error
                                .message
                                .contains("same key, recipient, parent and text")
                    );
                } else {
                    assert_eq!((error.status, error.code.as_str()), (500, "save_failed"));
                }
            }
        } else {
            assert_eq!(
                sent.unwrap().unwrap()["message_id"],
                "500000000000009711",
                "{phase}"
            );
            assert_eq!(
                posts.len(),
                before_posts + 1,
                "{phase}: one healthy initial send, no hidden retry"
            );
            let request = posts.last().unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&request.body).unwrap(),
                json!({"to":"alice","text":TEXT,"mode":"wait"})
            );
            assert_eq!(request.header("Idempotency-Key"), Some(KEY));
            assert!(request.header("Relay-Sender-Proof").is_none());
            let tracked = phase != "healthy-untracked";
            assert_eq!(witness, Some((!tracked, tracked, tracked, true, true)),
                "{phase}: fresh sends claim; recorded retries persist only their own Start before HTTP with actual guards held");
            assert_eq!(observed_entries, 1);
            let expected_claim = if tracked {
                baseline
                    .replies
                    .iter()
                    .flatten()
                    .find(|r| r.agent_id == actor && r.message_id == PARENT)
                    .filter(|r| r.claimed != Some(true))
                    .expect("tracked retry began with this exact unclaimed baseline row")
                    .claimed
            } else {
                Some(true)
            };
            assert!(after
                .replies
                .iter()
                .flatten()
                .find(|r| r.agent_id == actor && r.message_id == PARENT)
                .is_some_and(|r| r.claimed == expected_claim));
            if tracked {
                assert!(
                    after.owes_automatic_reply(&actor),
                    "retry cannot consume the newer opportunity"
                );
                assert_eq!(after.replies, baseline.replies);
                assert_eq!(after.reply_routes, baseline.reply_routes);
                assert_eq!(after.reply_claims, baseline.reply_claims);
                assert_eq!(
                    after.automatic_reply_attempts,
                    baseline.automatic_reply_attempts
                );
                assert!(after.ordinary_fallback_history != baseline.ordinary_fallback_history);
                assert_eq!(
                    after
                        .ordinary_fallback_history
                        .as_ref()
                        .unwrap()
                        .prior(&actor, KEY),
                    Ok(Prior::PossiblySent)
                );
            } else {
                assert!(after.ordinary_fallback_history.is_none());
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n40_ordinary_pruned_reply_keeps_prior_key_uncertainty_without_a_journal() {
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    *h.injector.hint.lock().unwrap() = Some("[reply: curl relay]".into());
    let (delivery, parent) =
        h.fake
            .send_private_dm("alice", "codex-api", "ordinary route recovery control");
    let delivered = tokio::time::timeout(Duration::from_secs(5), async {
        while !h.core.reply_parents("codex-api").contains(&parent)
            || h.fake.delivery_state(&delivery).map(|d| d.state).as_deref() != Some("acked")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    let actor = h
        .core
        .store
        .read(|s| s.credential_named("codex-api").unwrap().0.agent_id);
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    let key = "ordinary-pruned-reply-fixture-key";
    let payload = json!({"to":"alice","reply_to":parent,"text":"same ordinary reply bytes"});
    // A genuinely accepted ordinary operation supplies the earlier possible
    // effect. The client may lose that receipt; no journal or outcome is seeded.
    let first = if delivered {
        Some(socket_send(&h, payload.clone(), key).await)
    } else {
        None
    };
    let retry = if matches!(first, Some(Ok(_))) {
        h.core
            .store
            .update_current(|s| s.forget_reply_route(&actor, &parent))
            .unwrap();
        Some(socket_send(&h, payload, key).await)
    } else {
        None
    };
    let state = crate::relay::op_sender::SenderStates::new(&private).load(&actor);
    let journal = crate::relay::op_sender::journal::Outbox::new(&private).has_entry(&actor, key);
    let recorded = h.fake.call_recorder();
    h.stop().await;
    assert!(
        delivered && matches!(first, Some(Ok(_))),
        "real delivered parent and accepted ordinary first reply: delivered={delivered}, first_status_code={:?}",
        first.as_ref().map(|result| result.as_ref().map(|_| ()).map_err(|e| (e.status, e.code.as_str())))
    );
    let state = state.unwrap();
    assert!(
        state.approved_enrollment_ref.is_none()
            && state.incarnation.is_none()
            && state.pending.is_none(),
        "ordinary sender was never enrolled"
    );
    assert_eq!(
        journal,
        Ok(false),
        "no protected operation was invented for recovery"
    );
    let error = retry.unwrap().unwrap_err();
    assert_eq!(
        (error.status, error.code.as_str()),
        (403, "reply_target_not_allowed")
    );
    assert!(error
        .message
        .contains("Earlier delivery with this Idempotency-Key remains uncertain"));
    assert!(error
        .message
        .contains("same key and exact recipient, parent and text"));
    assert!(!error.message.contains("nothing was sent"));
    let posts = recorded("POST", &format!("/v1/messages/{parent}/replies"));
    assert_eq!(
        posts.len(),
        1,
        "pruned retry never dispatches a second reply"
    );
    assert_eq!(posts[0].idempotency_key.as_deref(), Some(key));
    assert_eq!(posts[0].body, json!({"text":"same ordinary reply bytes"}));
    assert!(
        recorded("POST", "/v1/dm").is_empty(),
        "no replacement DM or new key"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n42_ordinary_captured_sender_refuses_replacement_and_keeps_saved_alias_lineage() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n42_ordinary_captured_sender_refuses_replacement_and_keeps_saved_alias_lineage"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    use crate::relay::outbound::ordinary_claim_probe;
    use crate::relay::store::{AgentAlias, RetiredAlias, StoreHandle};
    use crate::relay::workspace::Secret;
    const PARENT: &str = "captured-ordinary-parent";
    const KEY: &str = "captured-ordinary-key";
    for phase in [
        "same",
        "metadata",
        "workspace-renewal",
        "replacement",
        "token-change",
        "route-change",
        "retired-alias",
    ] {
        let (h, _private, seen, actor, fake) = n10_ordinary_fixture(Box::new(|r| {
            if r.method == "POST" && r.path == "/v1/dm" {
                return support::op_sender_tls::ok(json!({"id":"500000000000009742"}));
            }
            None
        }))
        .await;
        seed_unclaimed(&h, &actor, PARENT);
        h.core
            .store
            .update_current(|s| {
                record_private_dm_route(s, &actor, PARENT);
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == actor)
                    .unwrap()
                    .reply_with_final_answer = Some(true);
            })
            .unwrap();
        let captured = h
            .core
            .store
            .read(|s| s.credential_named("codex-api").unwrap());
        let original_token = captured.1.clone();
        let mutation = Arc::new(Mutex::new(None));
        let saved = mutation.clone();
        let path = h.core.store.path();
        let prefix = h.core.machine_prefix.clone();
        let captured_registration = captured.0.clone();
        // This is the real ordinary worker boundary after it captured sender
        // and token but before its fresh Store lock/read/claim. Only an actual
        // independent Store writer changes the canonical row.
        let preclaim = ordinary_claim_probe::arm(&path.clone(), move || {
            let other = StoreHandle::open(path, &prefix);
            let changed = other.update_current(|s| {
                let row = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.agent_id == captured_registration.agent_id)
                    .unwrap();
                match phase {
                    "metadata" => {
                        row.title = "harmless updated title".into();
                        row.missing_since = Some("2099-01-01T00:00:00Z".into());
                    }
                    "workspace-renewal" => {
                        row.workspace_key = Some(Secret::new("rk_live_updated_metadata"))
                    }
                    "replacement" | "retired-alias" => {
                        let old_name = row.name.clone();
                        if phase == "retired-alias" {
                            row.retired_aliases = Some(vec![RetiredAlias {
                                alias: AgentAlias {
                                    name: old_name.clone(),
                                    agent_id: row.agent_id.clone(),
                                    token: original_token.clone(),
                                    registered_at: row.registered_at.clone(),
                                    gate: None,
                                },
                                retired_at: crate::relay::store::iso8601_now(),
                            }]);
                        }
                        row.name = "renamed-ordinary".into();
                        row.agent_id = "renamed-ordinary-actor".into();
                        s.tokens.remove(&old_name);
                        s.tokens
                            .insert("renamed-ordinary".into(), Secret::new("at_fixture_renamed"));
                        for reply in s.replies.iter_mut().flatten() {
                            if reply.agent_id == captured_registration.agent_id {
                                reply.agent_id = "renamed-ordinary-actor".into();
                            }
                        }
                        for route in s.reply_routes.iter_mut().flatten() {
                            if route.agent_id == captured_registration.agent_id {
                                route.agent_id = "renamed-ordinary-actor".into();
                            }
                        }
                    }
                    "token-change" => {
                        s.tokens
                            .insert(row.name.clone(), Secret::new("at_fixture_replaced"));
                    }
                    "route-change" => row.route_binding = Some("replacement-route-binding".into()),
                    _ => {}
                }
            });
            let snapshot = other.snapshot();
            *saved.lock().unwrap() = Some((changed.is_ok(), snapshot));
        });
        let before = requests(&seen, "/v1/dm", None).len();
        let result = socket_send(
            &h,
            json!({"to":"alice","text":"captured ordinary sender"}),
            KEY,
        )
        .await;
        let actual = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
        let changed = mutation.lock().unwrap().clone();
        let posts = requests(&seen, "/v1/dm", None);
        let old_origin = h.fake.calls("POST", "/v1/dm").len();
        drop(preclaim);
        h.stop().await;
        drop(fake);
        let (saved_ok, baseline) = changed.expect("real preclaim boundary observed");
        assert!(saved_ok, "{phase}: independent fresh mutation saved");
        let refused = matches!(phase, "replacement" | "token-change" | "route-change");
        assert_eq!(
            old_origin, 0,
            "{phase}: no escape to original fixture origin"
        );
        if refused {
            assert!(
                matches!(result,Err(ref e) if e.status==504 && e.code=="send_in_doubt"),
                "{phase}: captured keyed sender refused before dispatch"
            );
            assert_eq!(
                posts.len(),
                before,
                "{phase}: zero actual DM POSTs under every key"
            );
            assert_eq!(actual.replies, baseline.replies);
            assert_eq!(actual.reply_routes, baseline.reply_routes);
            assert_eq!(actual.reply_claims, baseline.reply_claims);
            assert_eq!(
                actual.automatic_reply_attempts,
                baseline.automatic_reply_attempts
            );
            assert!(
                actual.ordinary_fallback_history == baseline.ordinary_fallback_history,
                "refused sender preserves the complete passive history"
            );
            assert_eq!(actual.registrations, baseline.registrations);
            assert_eq!(actual.tokens, baseline.tokens);
        } else {
            assert_eq!(
                result.unwrap()["message_id"],
                "500000000000009742",
                "{phase}"
            );
            assert_eq!(
                posts.len(),
                before + 1,
                "{phase}: exactly one actual ordinary attempt"
            );
            let post = posts.last().unwrap();
            assert_eq!(
                post.header("Authorization"),
                Some(format!("Bearer {}", captured.1.expose()).as_str())
            );
            assert_eq!(post.header("Idempotency-Key"), Some(KEY));
            assert!(post.header("Relay-Sender-Proof").is_none());
            assert_eq!(
                serde_json::from_slice::<Value>(&post.body).unwrap(),
                json!({"to":"alice","text":"captured ordinary sender","mode":"wait"})
            );
            let answer_owner = if phase == "retired-alias" {
                "renamed-ordinary-actor"
            } else {
                actor.as_str()
            };
            assert!(
                actual
                    .replies
                    .iter()
                    .flatten()
                    .find(|r| r.agent_id == answer_owner && r.message_id == PARENT)
                    .is_some_and(|r| r.claimed == Some(true)),
                "{phase}: correct canonical owner claimed"
            );
            assert!(
                actual.ordinary_fallback_history.is_none(),
                "untracked caller key stays unknown"
            );
        }
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n43_recorded_attachment_retry_reuses_original_ids_and_exact_backend_body() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n43_recorded_attachment_retry_reuses_original_ids_and_exact_backend_body"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    use crate::relay::store::ordinary_fallbacks::{History, Scope, Uploaded};
    use crate::relay::store::StoreHandle;
    use sha2::{Digest, Sha256};
    const KEY: &str = "probe-send-v1-recorded-attachments";
    const TEXT: &str = "same uploaded operation";
    let upload_targets = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let targets = upload_targets.clone();
    let upload_index = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let uploaded = upload_index.clone();
    let recovering = Arc::new(AtomicBool::new(false));
    let recovery = recovering.clone();
    // The fake has a real key/body-bound result cache. Its initial POST creates
    // one effect but returns 503; subsequent exact requests retain that same
    // effect and eventually return the original receipt. Different wire bodies
    // under that key are refused, never silently accepted as a cached send.
    let cache = Arc::new(Mutex::new(
        std::collections::BTreeMap::<String, Vec<u8>>::new(),
    ));
    let effects = cache.clone();
    let (h, _private, seen, actor, fake) = n10_ordinary_fixture(Box::new(move |r| {
        if r.method == "POST" && r.path == "/v1/files/upload" {
            let n = uploaded.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return targets.lock().unwrap().get(n).map(|(id, url)| {
                support::op_sender_tls::ok(json!({"file_id":id,"upload_url":url})).unwrap()
            });
        }
        if r.method == "POST" && r.path.starts_with("/v1/files/") && r.path.ends_with("/complete") {
            return support::op_sender_tls::ok(json!({}));
        }
        if r.method == "POST" && r.path == "/v1/dm" {
            let key = r.header("Idempotency-Key").unwrap_or_default().to_owned();
            let body = &r.body;
            let mut cache = effects.lock().unwrap();
            if let Some(original) = cache.get(&key) {
                if original != body {
                    return Some((409, json!({"error":"idempotency_key_reused"}).to_string()));
                }
            } else {
                cache.insert(key.clone(), body.clone());
            }
            if key == KEY && !recovery.load(std::sync::atomic::Ordering::SeqCst) {
                return Some((503, json!({"error":"unavailable"}).to_string()));
            }
            return support::op_sender_tls::ok(json!({"id":"500000000000009743"}));
        }
        None
    }))
    .await;
    // Upload bytes go through the existing actual controlled upload-URL
    // fake, not a synthesized local upload outcome. This fixture does not
    // authenticate a URL signature. Each fresh upload is assigned a
    // distinct remote ID, so an accidental re-upload is observable.
    for n in 0..8 {
        let id = h
            .fake
            .seed_file(&format!("upload-{n}.txt"), "text/plain", b"");
        upload_targets
            .lock()
            .unwrap()
            .push((id.clone(), format!("{}/blob/{id}", h.fake.base_url)));
    }
    let dir = sendable_dir();
    let one = dir.path().join("first.txt");
    let two = dir.path().join("second.txt");
    std::fs::write(&one, b"first bytes").unwrap();
    std::fs::write(&two, b"second bytes").unwrap();
    let request =
        json!({"to":"alice","text":TEXT,"files":[one.to_str().unwrap(),two.to_str().unwrap()]});
    let first = socket_send(&h, request.clone(), KEY).await;
    let first_posts = requests(&seen, "/v1/dm", Some(KEY));
    let first_wire = first_posts
        .first()
        .and_then(|r| serde_json::from_slice::<Value>(&r.body).ok());
    let first_raw = first_posts.first().map(|r| r.body.clone());
    let ids = first_wire
        .as_ref()
        .and_then(|wire| wire["attachments"].as_array())
        .map(|ids| {
            ids.iter()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let registration = h
        .core
        .store
        .read(|s| s.registration_named("codex-api").unwrap().clone());
    let fingerprint = |name: &str, bytes: &[u8]| {
        let bytes_sha256 = format!("{:x}", Sha256::digest(bytes));
        let metadata = json!([name, "text/plain", bytes.len(), bytes_sha256]);
        format!("{:x}", Sha256::digest(metadata.to_string().as_bytes()))
    };
    let fingerprints = vec![
        fingerprint("first.txt", b"first bytes"),
        fingerprint("second.txt", b"second bytes"),
    ];
    let operation = json!({"sender_target":registration.target,"channel":null,
        "endpoint":{"name":"alice"},"parent":null,"verified_reply_route":null,
        "text":TEXT,"attachments":ids,"owner_approval":null});
    // Explicit passive evidence setup: the backend acceptance above is real,
    // but this is not a literal refused-connect/generated-key creation journey.
    // A separate actual generated helper regression covers co-persistence.
    let recorded = h.core.store.update_current(|s| {
        s.ordinary_fallback_history
            .get_or_insert_with(History::default)
            .begin_with_uploaded(
                Scope::for_send(&actor, &registration.base_url, KEY, &operation).unwrap(),
                false,
                Some(Uploaded {
                    fingerprints: fingerprints.clone(),
                    file_ids: ids.clone(),
                }),
            )
    });
    recovering.store(true, std::sync::atomic::Ordering::SeqCst);
    let retried = socket_send(&h, request.clone(), KEY).await;
    let after_retry_uploads = upload_index.load(std::sync::atomic::Ordering::SeqCst);
    let retry_posts = requests(&seen, "/v1/dm", Some(KEY));
    let before_negative = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "POST")
        .count();
    let before_state = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
    std::fs::write(&one, b"other bytes").unwrap();
    let changed = socket_send(&h, request.clone(), KEY).await;
    std::fs::write(&one, b"first bytes").unwrap();
    let reordered = socket_send(
        &h,
        json!({"to":"alice","text":TEXT,"files":[two.to_str().unwrap(),one.to_str().unwrap()]}),
        KEY,
    )
    .await;
    let stripped = socket_send(&h, json!({"to":"alice","text":TEXT}), KEY).await;
    let after_negative = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "POST")
        .count();
    let after_state = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
    let fresh = socket_send(&h, request, "fresh-attachment-key").await;
    let all_uploads = upload_index.load(std::sync::atomic::Ordering::SeqCst);
    let fresh_posts = requests(&seen, "/v1/dm", Some("fresh-attachment-key"));
    let effect_count = cache.lock().unwrap().len();
    let file_bytes: Vec<_> = ids
        .iter()
        .map(|id| h.fake.file(id).and_then(|f| f.bytes))
        .collect();
    let history = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix)
        .read(|s| s.ordinary_fallback_history.clone());
    let recorder = h.fake.call_recorder();
    h.stop().await;
    drop(fake);
    assert!(
        matches!(first,Err(ref e) if e.status==504&&e.code=="send_in_doubt"),
        "actual keyed 503 remains uncertain"
    );
    assert!(matches!(recorded, Ok(Ok(Some(_)))));
    assert_eq!(ids.len(), 2);
    assert_eq!(first_posts.len(), 3, "existing exact ordinary retry cap");
    assert_eq!(retried.unwrap()["message_id"], "500000000000009743");
    assert_eq!(after_retry_uploads, 2, "no re-upload of either exact file");
    assert_eq!(
        retry_posts.len(),
        4,
        "same exact key reaches cached original result"
    );
    assert!(
        retry_posts
            .iter()
            .all(|r| r.header("Idempotency-Key") == Some(KEY)
                && r.header("Relay-Sender-Proof").is_none()
                && serde_json::from_slice::<Value>(&r.body).ok() == first_wire
                && Some(&r.body) == first_raw.as_ref()),
        "full backend wire body/key/mode stays identical"
    );
    assert_eq!(
        file_bytes,
        vec![
            Some(b"first bytes".to_vec()),
            Some(b"second bytes".to_vec())
        ],
        "actual PUT bytes at original IDs"
    );
    for error in [changed, reordered, stripped] {
        assert!(
            matches!(error,Err(ref e) if e.status==504&&e.code=="send_in_doubt"),
            "changed operation never reuses open key"
        );
    }
    assert_eq!(
        after_negative, before_negative,
        "all-route POST count unchanged by changed/reordered/stripped retries"
    );
    assert!(
        after_state.ordinary_fallback_history == before_state.ordinary_fallback_history,
        "entire immutable history unchanged across each refused-file request slice"
    );
    assert_eq!(after_state.replies, before_state.replies);
    assert_eq!(after_state.reply_routes, before_state.reply_routes);
    assert_eq!(after_state.reply_claims, before_state.reply_claims);
    assert_eq!(
        after_state.automatic_reply_attempts,
        before_state.automatic_reply_attempts
    );
    assert_eq!(fresh.unwrap()["message_id"], "500000000000009743");
    assert_eq!(
        all_uploads, 4,
        "fresh untracked key still uploads its own new IDs"
    );
    assert_eq!(fresh_posts.len(), 1);
    let fresh_wire = serde_json::from_slice::<Value>(&fresh_posts[0].body).unwrap();
    assert_ne!(
        fresh_wire["attachments"],
        first_wire.as_ref().unwrap()["attachments"],
        "fresh key actually carries distinct newly allocated file IDs"
    );
    assert_eq!(
        effect_count, 2,
        "one original effect for old key plus one fresh operation"
    );
    assert!(
        recorder("POST", "/v1/dm").is_empty(),
        "no message escape to old fixture origin after owned cleanup"
    );
    assert_eq!(
        history
            .unwrap()
            .uploaded_for(&actor, &registration.base_url, KEY, &fingerprints),
        Ok(Some(ids))
    );
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n45_ordinary_dispatch_keeps_the_captured_agent_bearer_in_both_registration_modes() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n45_ordinary_dispatch_keeps_the_captured_agent_bearer_in_both_registration_modes"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    use crate::relay::outbound::ordinary_claim_probe;
    use crate::relay::store::{GateEnrolment, StoreHandle};
    use crate::relay::workspace::Secret;
    for gate in [false, true] {
        for rotated in [false, true] {
            let (h, _private, seen, actor, fake) = n10_ordinary_fixture(Box::new(|r| {
                if r.method == "POST" && r.path == "/v1/dm" {
                    return support::op_sender_tls::ok(json!({"id":"500000000000009751"}));
                }
                None
            }))
            .await;
            let bearer = Secret::new(if gate {
                "rg_fixture_captured_sender"
            } else {
                "at_fixture_captured_sender"
            });
            let workspace = Secret::new("rk_live_distinct_workspace_credential");
            h.core
                .store
                .update_current(|s| {
                    let owner = s
                        .registrations
                        .iter_mut()
                        .find(|r| r.agent_id == actor)
                        .unwrap();
                    owner.workspace_key = (!gate).then_some(workspace.clone());
                    owner.gate = gate.then_some(GateEnrolment {
                        recovery: Some(Secret::new("captured-gate-recovery")),
                        expires_at: "2099-01-01T00:00:00Z".into(),
                        renew_at: "2099-01-01T00:00:00Z".into(),
                    });
                    s.tokens.insert(owner.name.clone(), bearer.clone());
                })
                .unwrap();
            const PARENT: &str = "new-captured-credential-parent";
            seed_unclaimed(&h, &actor, PARENT);
            h.core
                .store
                .update_current(|s| {
                    record_private_dm_route(s, &actor, PARENT);
                    s.registrations
                        .iter_mut()
                        .find(|r| r.agent_id == actor)
                        .unwrap()
                        .reply_with_final_answer = Some(true);
                })
                .unwrap();
            let initial = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
            let path = h.core.store.path();
            let prefix = h.core.machine_prefix.clone();
            let captured_actor = actor.clone();
            let boundary = Arc::new(Mutex::new(None));
            let observed = boundary.clone();
            let preclaim = ordinary_claim_probe::arm(&path.clone(), move || {
                let other = StoreHandle::open(path, &prefix);
                let result = other.update_current(|s| {
                    if rotated {
                        s.tokens.insert(
                            "codex-api".into(),
                            Secret::new(if gate {
                                "rg_fixture_replaced_sender"
                            } else {
                                "at_fixture_replaced_sender"
                            }),
                        );
                    }
                });
                *observed.lock().unwrap() =
                    Some((result.is_ok(), other.snapshot(), captured_actor));
            });
            let result = socket_send(
                &h,
                json!({"to":"alice","text":"agent credential remains exact"}),
                "agent-credential-identity",
            )
            .await;
            let after = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
            let recorded = boundary.lock().unwrap().clone();
            let recorder = h.fake.call_recorder();
            drop(preclaim);
            h.stop().await;
            drop(fake);
            let posts = requests(&seen, "/v1/dm", None);
            let (saved, baseline, observed_actor) =
                recorded.expect("actual retained ordinary preclaim callback");
            assert!(saved);
            assert_eq!(observed_actor, actor);
            assert!(initial.owes_automatic_reply(&actor));
            if !gate {
                assert!(
                    initial
                        .registrations
                        .iter()
                        .find(|r| r.agent_id == actor)
                        .unwrap()
                        .workspace_key
                        .as_ref()
                        == Some(&workspace)
                );
                assert!(
                    bearer != workspace,
                    "agent bearer is deliberately distinct from saved workspace key"
                );
            }
            if rotated {
                assert!(matches!(result,Err(ref e) if e.status==504&&e.code=="send_in_doubt"));
                assert!(
                    posts.is_empty(),
                    "both Gate and nonGate stale bearer refuse actual dispatch"
                );
                assert_eq!(after.replies, baseline.replies);
                assert_eq!(after.reply_routes, baseline.reply_routes);
                assert_eq!(after.reply_claims, baseline.reply_claims);
                assert_eq!(
                    after.automatic_reply_attempts,
                    baseline.automatic_reply_attempts
                );
                assert!(after.ordinary_fallback_history == baseline.ordinary_fallback_history);
                assert_eq!(after.registrations, baseline.registrations);
                assert!(after.tokens == baseline.tokens);
                assert!(after.owes_automatic_reply(&actor));
            } else {
                assert_eq!(result.unwrap()["message_id"], "500000000000009751");
                assert_eq!(posts.len(), 1);
                assert!(
                    posts[0].header("Authorization")
                        == Some(format!("Bearer {}", bearer.expose()).as_str())
                );
                assert!(
                    posts[0].header("Authorization")
                        != Some(format!("Bearer {}", workspace.expose()).as_str())
                );
                assert_eq!(
                    posts[0].header("Idempotency-Key"),
                    Some("agent-credential-identity")
                );
                assert!(posts[0].header("Relay-Sender-Proof").is_none());
                assert_eq!(
                    serde_json::from_slice::<Value>(&posts[0].body).unwrap(),
                    json!({"to":"alice","text":"agent credential remains exact","mode":"wait"})
                );
                assert!(after
                    .replies
                    .iter()
                    .flatten()
                    .find(|r| r.agent_id == actor && r.message_id == PARENT)
                    .is_some_and(|r| r.claimed == Some(true)));
                assert!(
                    after.ordinary_fallback_history.is_none(),
                    "unknown caller key never receives generated-key history"
                );
            }
            assert!(
                recorder("POST", "/v1/dm").is_empty(),
                "no old-origin message escape after owned cleanup"
            );
        }
    }
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n45_protected_files_stay_unsupported_and_plain_cached_receipts_need_no_upload() {
    let Some(child_home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n45_protected_files_stay_unsupported_and_plain_cached_receipts_need_no_upload"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&child_home);
    let (h, model, private, seen, actor, fake) = gate_over_https_with_reply_driver(true).await;
    const KEY: &str = "protected-cached-without-files";
    let body = json!({"to":"alice","text":"the exact protected original"});
    let first = socket_send(&h, body.clone(), KEY).await;
    seed_unclaimed(&h, &actor, "newer-protected-opportunity");
    h.core
        .store
        .update_current(|s| {
            record_private_dm_route(s, &actor, "newer-protected-opportunity");
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == actor)
                .unwrap()
                .reply_with_final_answer = Some(true);
        })
        .unwrap();
    let snapshot = || {
        std::fs::read_dir(private.join("op-sender-outbox"))
            .unwrap()
            .map(|entry| {
                let p = entry.unwrap().path();
                (
                    p.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read(p).unwrap(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let journal_before = snapshot();
    let before = h.core.store.snapshot();
    let relevant = || {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| {
                r.path == "/v1/dm"
                    || r.path.starts_with("/v1/messages/")
                    || r.path.starts_with("/v1/files/")
                    || r.path.contains("sender-incarnation")
                    || r.path == "/v1/register"
            })
            .map(|r| (r.method.clone(), r.path.clone()))
            .collect::<Vec<_>>()
    };
    let before_http = relevant();
    let files = sendable_dir();
    let existing = files.path().join("exists.txt");
    std::fs::write(&existing, b"must never upload").unwrap();
    let missing = files.path().join("missing.txt");
    let mut refused = Vec::new();
    for (key, path) in [
        (KEY, missing.clone()),
        (KEY, existing),
        ("new-unsupported-files", missing),
    ] {
        refused.push(socket_send(&h,json!({"to":"alice","text":"the exact protected original","files":[path.to_str().unwrap()]}),key).await);
    }
    let cached = socket_send(&h, body, KEY).await;
    let journal_after = snapshot();
    let after = h.core.store.snapshot();
    let accepted = model.state.lock().unwrap().accepted.len();
    let recorder = h.fake.call_recorder();
    h.stop().await;
    drop(fake);
    for result in refused {
        assert!(
            matches!(result,Err(ref e) if e.status==409&&e.code=="sender_proof_unsupported"),
            "unsupported files are rejected before local file reading, including cached keys"
        );
    }
    assert_eq!(cached.unwrap()["message_id"], first.unwrap()["message_id"]);
    assert_eq!(journal_after,journal_before,"unsupported additions never alter original text-only journal; cached plain recovery writes no new operation");
    assert_eq!(relevant(),before_http,"no added send/file/enrollment/outcome HTTP for unsupported requests or exact cached recovery");
    assert_eq!(
        accepted, 2,
        "one warmup and one original protected effect only"
    );
    assert_eq!(after.replies, before.replies);
    assert_eq!(after.reply_routes, before.reply_routes);
    assert_eq!(after.reply_claims, before.reply_claims);
    assert_eq!(
        after.automatic_reply_attempts,
        before.automatic_reply_attempts
    );
    assert!(after.owes_automatic_reply(&actor));
    assert!(
        recorder("POST", "/v1/files/upload").is_empty() && recorder("POST", "/v1/dm").is_empty()
    );
    crate::relay::op_sender::fifo_test_child::complete(&child_home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n45_channel_history_waits_for_authorized_route_and_closes_only_its_own_prewrite() {
    use crate::relay::outbound::{
        channels::{prewrite_test_hold, thread_route},
        send_trace::control_test_expiry,
    };
    use crate::relay::store::{
        ordinary_fallbacks::{History, Prior, Scope},
        StoreHandle,
    };
    let Some(home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n45_channel_history_waits_for_authorized_route_and_closes_only_its_own_prewrite"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&home);
    const KEY: &str = "channel-exact-history";
    const PARENT: &str = "500000000000009753";
    const TEXT: &str = "owned channel prewrite";
    for phase in [
        "initial-denied",
        "pruned-closed",
        "pruned-older-possible",
        "cancelled-closed",
        "cancelled-older-possible",
        "healthy",
        "unknown-caller-key",
    ] {
        let (h, _private, seen, actor, fake) = n10_ordinary_fixture(Box::new(|r| {
            if r.method == "POST" && r.path == "/v1/messages/500000000000009753/replies" {
                return support::op_sender_tls::ok(json!({"id":"500000000000009754",
                    "agent_name":"codex-api","agent_id":"typed-channel-fixture","text":TEXT,
                    "blocks":null,"created_at":"2026-12-04T00:00:00Z"}));
            }
            None
        }))
        .await;
        let base = h.core.store.read(|s| {
            s.registrations
                .iter()
                .find(|r| r.agent_id == actor)
                .unwrap()
                .base_url
                .clone()
        });
        let route = thread_route("swarm", PARENT);
        let operation =
            json!({"channel_thread_reply":{"channel":"swarm","thread":PARENT,"text":TEXT}});
        let older_possible = phase.contains("older-possible");
        let tracked = phase != "unknown-caller-key";
        seed_unclaimed(&h, &actor, "new-live-answer-during-channel-retry");
        h.core
            .store
            .update_current(|s| {
                record_private_dm_route(s, &actor, "new-live-answer-during-channel-retry");
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == actor)
                    .unwrap()
                    .reply_with_final_answer = Some(true);
                if phase != "initial-denied" {
                    s.record_reply_route(&actor, &route);
                }
                if tracked {
                    let history = s
                        .ordinary_fallback_history
                        .get_or_insert_with(History::default);
                    let older = history
                        .begin(
                            Scope::for_send(&actor, &base, KEY, &operation).unwrap(),
                            false,
                        )
                        .unwrap()
                        .unwrap();
                    if !older_possible {
                        history.not_written(&older).unwrap();
                    }
                }
            })
            .unwrap();
        let baseline = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
        let expiry = control_test_expiry(KEY);
        let mut reached = false;
        let mut during = None;
        let mut error_before_release = None;
        let mut timely_cancel = false;
        let result = if phase == "initial-denied" {
            socket_send(
                &h,
                json!({"channel":"swarm","thread_id":PARENT,"text":TEXT}),
                KEY,
            )
            .await
        } else {
            let (hold, entered) = prewrite_test_hold::arm(&h.core.store.path());
            let mut hold = Some(hold);
            let mut sent = Box::pin(socket_send(
                &h,
                json!({"channel":"swarm","thread_id":PARENT,"text":TEXT}),
                KEY,
            ));
            let mut early = None;
            reached=crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5),async {
                tokio::select! {entered=entered=>entered.is_ok(),result=&mut sent=>{early=Some(result);false}}
            }).await.unwrap_or(false);
            if reached {
                during =
                    Some(StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot());
                if phase.starts_with("pruned") {
                    let other = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix);
                    other
                        .update_current(|s| {
                            if let Some(routes) = s.reply_routes.as_mut() {
                                routes.retain(|r| !(r.agent_id == actor && r.message_id == route));
                            }
                        })
                        .unwrap();
                }
                if phase.starts_with("cancelled") {
                    expiry.expire();
                    error_before_release = Some(
                        crate::relay::daemon::lifecycle_probe::within(
                            Duration::from_secs(5),
                            &mut sent,
                        )
                        .await,
                    );
                    timely_cancel =
                        matches!(&error_before_release,Some(Ok(Err(error))) if error.status==504);
                }
            }
            drop(hold.take());
            if let Some(early) = early {
                early
            } else if let Some(Ok(result)) = error_before_release.take() {
                result
            } else {
                crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), &mut sent)
                    .await
                    .unwrap_or_else(|_| {
                        Err(OutboundError::new(
                            500,
                            "fixture_pending",
                            "channel owner did not answer",
                        ))
                    })
            }
        };
        drop(expiry);
        let settled = crate::relay::daemon::lifecycle_probe::within(
            Duration::from_secs(5),
            h.core.blocking_writes_stopped(),
        )
        .await;
        let after = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
        let original = h.fake.call_recorder();
        h.stop().await;
        drop(fake);
        let posts = requests(&seen, "/v1/messages/500000000000009753/replies", None);
        assert!(
            matches!(settled, Ok(true)),
            "{phase}: retained owner settled before fixture teardown"
        );
        assert!(original("POST", "/v1/messages/500000000000009753/replies").is_empty());
        assert_eq!(after.replies, baseline.replies);
        assert_eq!(after.reply_claims, baseline.reply_claims);
        assert_eq!(
            after.automatic_reply_attempts,
            baseline.automatic_reply_attempts
        );
        assert!(
            after.owes_automatic_reply(&actor),
            "{phase}: channel retry cannot consume a newer automatic answer"
        );
        if phase == "initial-denied" {
            assert!(
                matches!(result,Err(ref e) if e.status==403&&e.code=="reply_target_not_allowed"&&e.message.contains("Earlier delivery"))
            );
            assert!(after.ordinary_fallback_history == baseline.ordinary_fallback_history);
            assert_eq!(after.reply_routes, baseline.reply_routes);
            assert!(posts.is_empty());
        } else {
            assert!(
                reached,
                "{phase}: actual post-Start prewrite boundary reached"
            );
            let during = during.unwrap();
            if tracked {
                assert!(during.ordinary_fallback_history != baseline.ordinary_fallback_history);
                assert_eq!(
                    during
                        .ordinary_fallback_history
                        .as_ref()
                        .unwrap()
                        .prior(&actor, KEY),
                    Ok(Prior::PossiblySent)
                );
                let old =
                    serde_json::to_value(baseline.ordinary_fallback_history.as_ref().unwrap())
                        .unwrap();
                let final_value =
                    serde_json::to_value(after.ordinary_fallback_history.as_ref().unwrap())
                        .unwrap();
                for (key, events) in old["records"].as_object().unwrap() {
                    for event in events.as_array().unwrap() {
                        assert!(
                            final_value["records"][key]
                                .as_array()
                                .unwrap()
                                .contains(event),
                            "{phase}: every earlier immutable observation retained"
                        );
                    }
                }
            } else {
                assert!(
                    during.ordinary_fallback_history.is_none()
                        && after.ordinary_fallback_history.is_none()
                );
            }
            if phase.starts_with("pruned") || phase.starts_with("cancelled") {
                let error = result.unwrap_err();
                assert_eq!(
                    error.status,
                    if phase.starts_with("pruned") {
                        403
                    } else {
                        504
                    }
                );
                assert!(
                    posts.is_empty(),
                    "{phase}: zero POSTs including after owned drain"
                );
                assert_eq!(
                    after
                        .ordinary_fallback_history
                        .as_ref()
                        .unwrap()
                        .prior(&actor, KEY),
                    Ok(if older_possible {
                        Prior::PossiblySent
                    } else {
                        Prior::KnownUnsent
                    })
                );
                if phase.starts_with("pruned") {
                    assert!(!after.reply_routes_for(&actor).contains(&route));
                }
                if phase.starts_with("cancelled") {
                    assert!(
                        timely_cancel,
                        "caller answered while its saved-Start owner remained held"
                    );
                }
            } else {
                assert_eq!(result.unwrap()["message_id"], "500000000000009754");
                assert_eq!(posts.len(), 1);
                assert_eq!(posts[0].header("Idempotency-Key"), Some(KEY));
                assert!(posts[0].header("Relay-Sender-Proof").is_none());
                assert_eq!(
                    serde_json::from_slice::<Value>(&posts[0].body).unwrap(),
                    json!({"text":TEXT})
                );
                if tracked {
                    assert_eq!(
                        after
                            .ordinary_fallback_history
                            .as_ref()
                            .unwrap()
                            .prior(&actor, KEY),
                        Ok(Prior::PossiblySent)
                    );
                }
            }
        }
    }
    crate::relay::op_sender::fifo_test_child::complete(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n45_direct_ordinary_retry_refuses_unconfirmed_or_replaced_history_before_http() {
    use crate::relay::outbound::ordinary_claim_probe;
    use crate::relay::store::{
        ordinary_fallbacks::{History, Prior, Scope},
        StoreHandle,
    };
    let Some(home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n45_direct_ordinary_retry_refuses_unconfirmed_or_replaced_history_before_http"
        ),
        Duration::from_secs(90),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&home);
    const KEY: &str = "recorded-strict-ordinary-retry";
    const TEXT: &str = "strict original operation";
    const PARENT: &str = "new-answer-during-strict-retry";
    for phase in [
        "directory-sync-failed",
        "missing",
        "omitted",
        "closed",
        "different-scope",
        "healthy",
    ] {
        let (h, _private, seen, actor, fake) = n10_ordinary_fixture(Box::new(|r| {
            if r.method == "POST" && r.path == "/v1/dm" {
                support::op_sender_tls::ok(json!({"id":"500000000000009755"}))
            } else {
                None
            }
        }))
        .await;
        seed_unclaimed(&h, &actor, PARENT);
        let owner = h.core.store.read(|s| {
            s.registrations
                .iter()
                .find(|r| r.agent_id == actor)
                .unwrap()
                .clone()
        });
        let operation = json!({"sender_target":owner.target,"channel":null,"endpoint":{"name":"alice"},"parent":null,
            "verified_reply_route":null,"text":TEXT,"attachments":[],"owner_approval":null});
        h.core
            .store
            .update_current(|s| {
                record_private_dm_route(s, &actor, PARENT);
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == actor)
                    .unwrap()
                    .reply_with_final_answer = Some(true);
                s.ordinary_fallback_history
                    .get_or_insert_with(History::default)
                    .begin(
                        Scope::for_send(&actor, &owner.base_url, KEY, &operation).unwrap(),
                        false,
                    )
                    .unwrap();
            })
            .unwrap();
        let baseline = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
        let path = h.core.store.path();
        let actor_saved = actor.clone();
        let base = owner.base_url.clone();
        let changed = Arc::new(Mutex::new(None));
        let observed = changed.clone();
        let marker_core = h.core.clone();
        let prefix = h.core.machine_prefix.clone();
        let hold = ordinary_claim_probe::arm_after_claim(&path.clone(), move || {
            let original = std::fs::read(&path).unwrap();
            let mut value: Value = serde_json::from_slice(&original).unwrap();
            match phase {
                "directory-sync-failed" => marker_core.store.fail_ordinary_history_settlement(true),
                "missing" => std::fs::remove_file(&path).unwrap(),
                "omitted" => {
                    value
                        .as_object_mut()
                        .unwrap()
                        .remove("ordinaryFallbackHistory");
                    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
                }
                "closed" => {
                    let arrays = value["ordinaryFallbackHistory"]["records"]
                        .as_object_mut()
                        .unwrap();
                    for events in arrays.values_mut() {
                        let events = events.as_array_mut().unwrap();
                        let mut terminal = events.last().unwrap().clone();
                        terminal["notWritten"] = json!(true);
                        events.push(terminal);
                    }
                    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
                }
                "different-scope" => {
                    let mut history = History::default();
                    history
                        .begin(
                            Scope::for_send(&actor_saved, &base, KEY, &json!({"text":"other"}))
                                .unwrap(),
                            false,
                        )
                        .unwrap();
                    value["ordinaryFallbackHistory"] = serde_json::to_value(history).unwrap();
                    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
                }
                _ => {}
            }
            *observed.lock().unwrap() = Some((
                original,
                std::fs::read(&path).ok(),
                StoreHandle::open(path, &prefix).snapshot(),
            ));
        });
        let result = socket_send(&h, json!({"to":"alice","text":TEXT}), KEY).await;
        h.core.store.fail_ordinary_history_settlement(false);
        drop(hold);
        let observed = changed.lock().unwrap().take();
        let unchanged = observed
            .as_ref()
            .is_some_and(|(_, bytes, _)| std::fs::read(h.core.store.path()).ok() == *bytes);
        let cached = h.core.store.snapshot();
        // Restore only the conditional external-file fault before normal owned
        // teardown. No production path restores/undoes an admitted operation.
        if let Some((original, _, _)) = &observed {
            if phase != "healthy" && phase != "directory-sync-failed" {
                std::fs::write(h.core.store.path(), original).unwrap();
            }
        }
        let drained = crate::relay::daemon::lifecycle_probe::within(
            Duration::from_secs(5),
            h.core.blocking_writes_stopped(),
        )
        .await;
        let old_origin = h.fake.call_recorder();
        h.stop().await;
        drop(fake);
        let posts = requests(&seen, "/v1/dm", None);
        assert!(
            matches!(drained, Ok(true)) && unchanged,
            "{phase}: settled without restoring or changing unknown publication"
        );
        let (_original, _bytes, current) =
            observed.expect("actual saved direct-admission boundary");
        assert!(old_origin("POST", "/v1/dm").is_empty());
        if phase == "missing" {
            assert!(
                current.registrations.is_empty()
                    && current.replies.is_none()
                    && current.ordinary_fallback_history.is_none(),
                "actual missing file remains absent, no cached reconstruction"
            );
        } else {
            assert_eq!(current.replies, baseline.replies);
            assert_eq!(current.reply_claims, baseline.reply_claims);
            assert_eq!(current.reply_routes, baseline.reply_routes);
            assert_eq!(
                current.automatic_reply_attempts,
                baseline.automatic_reply_attempts
            );
        }
        assert_eq!(cached.replies, baseline.replies);
        assert_eq!(cached.reply_claims, baseline.reply_claims);
        assert_eq!(cached.reply_routes, baseline.reply_routes);
        assert_eq!(
            cached.automatic_reply_attempts,
            baseline.automatic_reply_attempts
        );
        assert!(cached.owes_automatic_reply(&actor));
        if phase == "healthy" {
            assert_eq!(result.unwrap()["message_id"], "500000000000009755");
            assert_eq!(posts.len(), 1);
        } else {
            assert!(
                matches!(result,Err(ref e) if e.status==500&&e.code=="save_failed"&&e.message.contains("Earlier delivery remains uncertain"))
            );
            assert!(posts.is_empty());
        }
        if phase == "directory-sync-failed" {
            assert_eq!(
                current
                    .ordinary_fallback_history
                    .as_ref()
                    .unwrap()
                    .prior(&actor, KEY),
                Ok(Prior::PossiblySent)
            );
        }
    }
    crate::relay::op_sender::fifo_test_child::complete(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n47_channel_expiry_without_caller_poll_closes_only_owned_start_and_never_posts_late() {
    use crate::relay::{
        outbound::{
            channels::{prewrite_test_hold, thread_route},
            send_trace::control_test_expiry,
        },
        store::{
            ordinary_fallbacks::{History, Prior, Scope},
            StoreHandle,
        },
    };
    use fs2::FileExt as _;
    let Some(home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n47_channel_expiry_without_caller_poll_closes_only_owned_start_and_never_posts_late"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&home);
    for blocked in [false, true] {
        for older_possible in [false, true] {
            const KEY: &str = "channel-absolute-expiry-fixture";
            const PARENT: &str = "500000000000009801";
            const TEXT: &str = "exact expired channel reply";
            let (h,_private,seen,actor,fake)=n10_ordinary_fixture(Box::new(|r| {
            if r.method=="POST"&&r.path=="/v1/messages/500000000000009801/replies" {
                return support::op_sender_tls::ok(json!({"id":"500000000000009802","agent_name":"codex-api",
                    "agent_id":"channel-deadline-fixture","text":TEXT,"created_at":"2026-12-04T00:00:00Z","blocks":null}));
            } None
        })).await;
            let owner = h.core.store.read(|s| {
                s.registrations
                    .iter()
                    .find(|r| r.agent_id == actor)
                    .unwrap()
                    .clone()
            });
            let route = thread_route("swarm", PARENT);
            let operation =
                json!({"channel_thread_reply":{"channel":"swarm","thread":PARENT,"text":TEXT}});
            seed_unclaimed(&h, &actor, "fresh-answer-during-expired-channel");
            h.core
                .store
                .update_current(|s| {
                    s.record_reply_route(&actor, &route);
                    record_private_dm_route(s, &actor, "fresh-answer-during-expired-channel");
                    s.registrations
                        .iter_mut()
                        .find(|r| r.agent_id == actor)
                        .unwrap()
                        .reply_with_final_answer = Some(true);
                    let history = s
                        .ordinary_fallback_history
                        .get_or_insert_with(History::default);
                    let old = history
                        .begin(
                            Scope::for_send(&actor, &owner.base_url, KEY, &operation).unwrap(),
                            false,
                        )
                        .unwrap()
                        .unwrap();
                    if !older_possible {
                        history.not_written(&old).unwrap();
                    }
                })
                .unwrap();
            let baseline =
                StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
            let old_events =
                serde_json::to_value(baseline.ordinary_fallback_history.as_ref().unwrap()).unwrap();
            let expiry = control_test_expiry(KEY);
            let (hold, entered) = prewrite_test_hold::arm(&h.core.store.path());
            let payload = json!({"channel":"swarm","thread_id":PARENT,"text":TEXT});
            // Direct actual Outbound.handle caller, with the same authenticated
            // Harness session mapping. Unlike socket client polling, leaving this
            // future unpolled also leaves its Trace/ChannelPrewrite guard alive.
            let mut sent =
                Box::pin(h.call_with_key(IN_CODEX, "POST", "/send", payload.clone(), KEY));
            let mut early = None;
            let reached = tokio::select! {
                answer=&mut sent=>{early=Some(answer);false},
                entered=tokio::time::timeout(Duration::from_secs(5),entered)=>matches!(entered,Ok(Ok(()))),
            };
            let mut locker = None;
            let mut release = None;
            let held = Arc::new(AtomicBool::new(false));
            if blocked {
                let mut lock_path = h.core.store.path().into_os_string();
                lock_path.push(".lock");
                let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let active = held.clone();
                release = Some(release_tx);
                locker = Some(std::thread::spawn(move || {
                    let file = std::fs::OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(std::path::PathBuf::from(lock_path))
                        .unwrap();
                    file.lock_exclusive().unwrap();
                    active.store(true, Ordering::Release);
                    let _ = ready_tx.send(());
                    let released = release_rx.recv_timeout(Duration::from_secs(5)).is_ok();
                    fs2::FileExt::unlock(&file).unwrap();
                    active.store(false, Ordering::Release);
                    released
                }));
                let _ = tokio::time::timeout(Duration::from_secs(2), ready_rx).await;
            }
            expiry.expire();
            drop(hold);
            // Deliberately DO NOT poll sent again while its independently owned
            // prewrite owner sees expiry and either closes now or waits to close
            // its exact Start under the still-held Store lock.
            let first_drain = tokio::time::timeout(
                if blocked {
                    Duration::from_millis(100)
                } else {
                    Duration::from_secs(2)
                },
                h.core.blocking_writes_stopped(),
            )
            .await;
            let held_before_release = held.load(Ordering::Acquire);
            if let Some(release) = release {
                let _ = release.send(());
            }
            let locker_done = locker.map(|thread| thread.join());
            let drained =
                tokio::time::timeout(Duration::from_secs(5), h.core.blocking_writes_stopped())
                    .await;
            let result = if let Some(answer) = early {
                drop(sent);
                answer
            } else {
                sent.await
            };
            drop(expiry);
            let after = StoreHandle::open(h.core.store.path(), &h.core.machine_prefix).snapshot();
            let expired_posts =
                requests(&seen, &format!("/v1/messages/{PARENT}/replies"), Some(KEY));
            let after_events =
                serde_json::to_value(after.ordinary_fallback_history.as_ref().unwrap()).unwrap();
            let older_kept =
                old_events["records"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .all(|(key, events)| {
                        events.as_array().unwrap().iter().all(|event| {
                            after_events["records"][key]
                                .as_array()
                                .unwrap()
                                .contains(event)
                        })
                    });
            let retry = h
                .call_with_key(IN_CODEX, "POST", "/send", payload, KEY)
                .await;
            let recorder = h.fake.call_recorder();
            h.stop().await;
            drop(fake);
            let all_posts = requests(&seen, &format!("/v1/messages/{PARENT}/replies"), Some(KEY));
            assert!(
                reached,
                "actual authorized own Start reached held prewrite boundary"
            );
            assert!(matches!(result,Err(ref e)if e.status==504&&e.code=="send_in_doubt"));
            assert!(
                expired_posts.is_empty(),
                "unpolled caller cannot permit a late channel POST"
            );
            assert!(matches!(drained, Ok(true)));
            if blocked {
                assert!(
                    held_before_release
                        && first_drain.is_err()
                        && matches!(locker_done, Some(Ok(true))),
                    "exact NoWrite save remains owned until actual lock release"
                );
            } else {
                assert!(
                    matches!(first_drain, Ok(true)),
                    "free Store prewrite owner settles before caller is repolled"
                );
            }
            assert!(older_kept);
            assert_eq!(
                after
                    .ordinary_fallback_history
                    .as_ref()
                    .unwrap()
                    .prior(&actor, KEY),
                Ok(if older_possible {
                    Prior::PossiblySent
                } else {
                    Prior::KnownUnsent
                })
            );
            assert_eq!(after.replies, baseline.replies);
            assert_eq!(after.reply_claims, baseline.reply_claims);
            assert_eq!(
                after.automatic_reply_attempts,
                baseline.automatic_reply_attempts
            );
            assert_eq!(after.reply_routes, baseline.reply_routes);
            assert_eq!(after.registrations, baseline.registrations);
            assert!(after.tokens == baseline.tokens);
            assert_eq!(retry.unwrap()["message_id"], "500000000000009802");
            assert_eq!(all_posts.len(), 1);
            assert_eq!(
                serde_json::from_slice::<Value>(&all_posts[0].body).unwrap(),
                json!({"text":TEXT})
            );
            assert!(all_posts[0].header("Relay-Sender-Proof").is_none());
            assert!(recorder("POST", &format!("/v1/messages/{PARENT}/replies")).is_empty());
        }
    }
    crate::relay::op_sender::fifo_test_child::complete(&home);
}
