//! Recovery, identity and reentrant callback regression journeys.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

async fn new18_gate_with_challenge_fault(
    fail_challenge: Arc<AtomicBool>,
) -> (
    Harness,
    Arc<support::op_sender_tls::GateModel>,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    String,
    support::op_sender_tls::Fake,
) {
    use support::op_sender_tls as tls;
    let model = Arc::new(tls::GateModel::default());
    model.state.lock().unwrap().valid.insert("at_enroll".into());
    let answer = model.clone();
    let (h, agent, private, seen, fake) = opted_in_with_reply_driver(
        true,
        Box::new(move |r| {
            if r.method == "POST"
                && r.path == "/v1/agent/sender-incarnation/challenge"
                && fail_challenge.load(Ordering::SeqCst)
            {
                return tls::fail(400, "undocumented_test_proxy_refusal");
            }
            answer.answer(r)
        }),
        None,
        true,
    )
    .await;
    {
        let mut g = model.state.lock().unwrap();
        g.agent_id = agent.clone();
        g.valid.insert(gate_token_of(&h));
    }
    socket_send(&h, json!({"to":"alice","text":"warm"}), "new18-warm")
        .await
        .unwrap();
    (h, model, private, seen, agent, fake)
}

// 1955: actual binding HTTP failure records an unsigned/signed phase;
// accepted original priority and explicit operator abandonment remain distinct.
#[tokio::test]
async fn new18_unsigned_renewal_guidance_preserves_signed_uncertainty_and_original_priority() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "new18_unsigned_renewal_guidance_preserves_signed_uncertainty_and_original_priority"
    )) {
        return;
    }
    use super::super::{Operation, SenderStates};
    for signed in [false, true] {
        let challenge_fault = Arc::new(AtomicBool::new(false));
        let (h, model, private, seen, agent, _fake) =
            new18_gate_with_challenge_fault(challenge_fault.clone()).await;
        let old_key = "new18-original";
        let old_body = json!({"to":"alice","text":"original priority"});
        {
            let mut g = model.state.lock().unwrap();
            g.drop_answer.insert(old_key.into());
            g.outcome_down = true;
        }
        assert_eq!(
            code(socket_send(&h, old_body.clone(), old_key).await),
            (504, "send_in_doubt".into())
        );
        let original = model.state.lock().unwrap().accepted[old_key].clone();
        let states = SenderStates::new(&private);
        swap_in_unbound_token(
            &h,
            &model,
            if signed {
                "rg_new18_signed"
            } else {
                "rg_new18_unsigned"
            },
        );
        if signed {
            // Challenge succeeds, signature is persisted, enrollment is uncertain.
            model.state.lock().unwrap().control_down = true;
        } else {
            // Undocumented challenge400 is unavailable, not a definitive failure.
            challenge_fault.store(true, Ordering::SeqCst);
        }
        let fresh_body = json!({"to":"alice","text":"renewal guidance"});
        let before_failed_renewal = seen.lock().unwrap().len();
        let failure = socket_send(&h, fresh_body.clone(), "new18-renewal")
            .await
            .unwrap_err();
        assert_eq!(
            (failure.status, failure.code.as_str()),
            (409, "sender_proof_pending")
        );
        assert_eq!(failure.message.contains("abandon"), !signed);
        let pending = states.load(&agent).unwrap().pending.unwrap();
        assert_eq!(pending.operation, Operation::Renew);
        assert_eq!(pending.signature.is_some(), signed);
        assert!(!pending.terminal);
        assert!(requests(&seen, "/v1/dm", Some("new18-renewal")).is_empty());
        assert!(
            !seen.lock().unwrap()[before_failed_renewal..]
                .iter()
                .any(|request| request.method == "POST" && request.path == "/v1/dm"),
            "failed renewal sends no DM under any key"
        );
        let challenges = requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len();
        let enrollments = requests(&seen, ENROLL, None).len();
        model.state.lock().unwrap().outcome_down = false;
        let before_recovery = seen.lock().unwrap().len();
        assert_eq!(
            socket_send(&h, old_body, old_key).await.unwrap()["message_id"],
            original
        );
        assert_eq!(requests(&seen, "/v1/dm", Some(old_key)).len(), 1);
        assert!(
            !seen.lock().unwrap()[before_recovery..]
                .iter()
                .any(|request| request.method == "POST" && request.path == "/v1/dm"),
            "accepted original recovery sends no new DM under any key"
        );
        assert_eq!(
            requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len(),
            challenges
        );
        assert_eq!(
            requests(&seen, ENROLL, None).len(),
            enrollments,
            "accepted original takes no lifecycle side effect"
        );
        if signed {
            assert!(
                states.abandon_pending(&agent).is_err(),
                "signed uncertain renewal cannot be cleared"
            );
        } else {
            assert_eq!(
                states.abandon_pending(&agent).unwrap(),
                Some(Operation::Renew)
            );
            assert!(states.load(&agent).unwrap().pending.is_none());
        }
        challenge_fault.store(false, Ordering::SeqCst);
        model.state.lock().unwrap().control_down = false;
        socket_send(&h, fresh_body, "new18-renewal").await.unwrap();
        assert_eq!(requests(&seen, "/v1/dm", Some("new18-renewal")).len(), 1);
        assert!(states.load(&agent).unwrap().pending.is_none());
        h.stop().await;
    }
}

// 1961: a stale Ready must respect known current identity, while retirement
// alone (no new identity) and absent private key do not hide an old receipt.
#[tokio::test]
async fn new18_stale_ready_terminal_replay_checks_known_identity_but_not_private_key() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "new18_stale_ready_terminal_replay_checks_known_identity_but_not_private_key"
    )) {
        return;
    }
    for (case, change_workspace, change_actor) in [
        ("workspace-only", true, false),
        ("actor-only", false, true),
        ("workspace-and-actor", true, true),
    ] {
        use super::super::{
            http::{Client, SendError},
            journal::Outbox,
            KeyStore, Operation, SenderStates,
        };
        use support::op_sender_tls as tls;
        let new_identity = Arc::new(AtomicBool::new(false));
        let phase = new_identity.clone();
        let public: Arc<Mutex<Option<String>>> = Arc::default();
        let issuer_public = public.clone();
        let fake = tls::start(Box::new(move |r| {
            assert!(r.header("Authorization") == Some("Bearer at_new18_split"));
            if r.path == ENROLL || r.path == "/v1/agent/sender-incarnation/challenge" {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                let (status, raw) = tls::enrollment(r).unwrap();
                let mut value: Value = serde_json::from_str(&raw).unwrap();
                if r.path == ENROLL {
                    *issuer_public.lock().unwrap() =
                        body["runtime_public_key"].as_str().map(str::to_string);
                    if body["operation"] == "retire" {
                        value["data"]["retired"] = true.into();
                    }
                    if phase.load(Ordering::SeqCst) {
                        value["data"]["sender_incarnation"]["id"] = "si_new18_other".into();
                        if change_workspace {
                            value["data"]["sender_incarnation"]["workspace_id"] =
                                "new18-other-workspace".into();
                        }
                        if change_actor {
                            value["data"]["sender_incarnation"]["agent_id"] =
                                "300000000000000009".into();
                        }
                    }
                } else if phase.load(Ordering::SeqCst) {
                    if change_workspace {
                        value["data"]["workspace_id"] = "new18-other-workspace".into();
                    }
                    if change_actor {
                        value["data"]["agent_id"] = "300000000000000009".into();
                    }
                }
                return Some((status, value.to_string()));
            }
            if r.path == "/v1/dm" {
                tls::AcceptedOperation::from_verified_send(
                    r,
                    issuer_public.lock().unwrap().as_deref().unwrap(),
                    "500000000000000196",
                )
                .expect("actual signed first operation");
                return tls::ok(json!({"id":"500000000000000196"}));
            }
            None
        }));
        let url = fake.url.clone();
        let seen = fake.seen.clone();
        tokio::task::spawn_blocking(move || {
            let dir = tempfile::tempdir().unwrap();
            let (states, keys) = (SenderStates::new(dir.path()), KeyStore::new(dir.path()));
            let actor = "new18-split-identity";
            states
                .set_approved_ref(actor, Some("approved-tls"))
                .unwrap();
            let client = Client::new(&url, "at_new18_split").unwrap();
            super::super::run(&states, &keys, actor, Operation::Enroll, &client).unwrap();
            let owner = states.lock(actor).unwrap();
            let outbox = Outbox::new(dir.path());
            let body = json!({"to":"alice","text":"terminal identity"});
            let prepare = || {
                outbox
                    .prepare_locked(
                        &states,
                        &keys,
                        actor,
                        "/v1/dm",
                        &body,
                        "new18-identity",
                        &client,
                        &owner,
                    )
                    .unwrap()
            };
            let first = prepare();
            let retired_replay = prepare();
            let other_identity_replay = prepare();
            assert_eq!(
                outbox.dispatch(first, &client).unwrap().message_id,
                "500000000000000196"
            );
            // Unlike the existing stale Ready controls, these are prepared
            // AFTER acceptance: formerly context-free Prepared::Done values.
            let cached_retired_replay = prepare();
            let cached_other_identity_replay = prepare();
            assert!(cached_retired_replay.completed());
            assert!(cached_retired_replay.answer_plan().is_none());
            super::super::run_locked(&states, &keys, actor, Operation::Retire, &client, &owner)
                .unwrap();
            assert!(states.load(actor).unwrap().incarnation.is_none());
            assert!(keys.load(actor).unwrap().is_none());
            let mut callbacks = 0;
            assert_eq!(
                outbox
                    .dispatch_with(retired_replay, &client, &mut || {
                        callbacks += 1;
                        Ok(())
                    })
                    .unwrap()
                    .message_id,
                "500000000000000196",
                "retired identity still owns old receipt"
            );
            assert_eq!(callbacks, 0);
            assert_eq!(
                outbox
                    .dispatch_with(cached_retired_replay, &client, &mut || panic!(
                        "retired cached replay must not claim"
                    ))
                    .unwrap()
                    .message_id,
                "500000000000000196"
            );
            new_identity.store(true, Ordering::SeqCst);
            super::super::run_locked(&states, &keys, actor, Operation::Enroll, &client, &owner)
                .unwrap();
            let current = states.load(actor).unwrap().incarnation.unwrap();
            assert_eq!(
                current.workspace_id,
                if change_workspace {
                    "new18-other-workspace"
                } else {
                    "4242"
                },
                "{case}: only the selected workspace field changes"
            );
            assert_eq!(
                current.agent_id,
                if change_actor {
                    "300000000000000009"
                } else {
                    "300000000000000001"
                },
                "{case}: only the selected agent field changes"
            );
            let requests_before_replay = seen.lock().unwrap().len();
            assert!(matches!(
                outbox.dispatch_with(other_identity_replay, &client, &mut || {
                    callbacks += 1;
                    Ok(())
                }),
                Err(SendError::Unconfigured)
            ));
            assert_eq!(callbacks, 0);
            assert!(matches!(
                outbox.dispatch_with(cached_other_identity_replay, &client, &mut || panic!(
                    "wrong-identity cached replay must not claim"
                )),
                Err(SendError::Unconfigured)
            ));
            assert!(matches!(
                outbox.prepare_locked(
                    &states,
                    &keys,
                    actor,
                    "/v1/dm",
                    &body,
                    "new18-identity",
                    &client,
                    &owner
                ),
                Err(SendError::Unconfigured)
            ));
            assert_eq!(
                seen.lock().unwrap().len(),
                requests_before_replay,
                "{case}: neither stale Ready nor fresh cached prepare performs HTTP"
            );
            assert_eq!(requests(&seen, "/v1/dm", Some("new18-identity")).len(), 1);
            assert!(requests(&seen, "/v1/agent/sender-incarnation/outcome", None).is_empty());
            drop(owner);
        })
        .await
        .unwrap();
        drop(fake);
    }
}

// 1971: callback reentrancy is a public split-API composition, not concurrent
// actor-lock bypass. The nested dispatch must win before outer state writes.
#[tokio::test]
async fn new18_post_callback_reload_preserves_nested_terminal_and_possible_dispatch() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "new18_post_callback_reload_preserves_nested_terminal_and_possible_dispatch"
    )) {
        return;
    }
    use super::super::{
        http::{Client, SendError},
        journal::Outbox,
        KeyStore, SenderStates,
    };
    for phase in [
        "accepted-taken",
        "accepted-reserved",
        "accepted-ok",
        "pending-taken",
        "pending-claim-failed",
        "recovered-claim-failed",
        "fresh-taken",
    ] {
        let (h, model, private, seen, actor, _fake) = gate_over_https_with_reply_driver(true).await;
        let key = format!("new18-nested-{phase}");
        if phase.starts_with("pending-") || phase == "recovered-claim-failed" {
            let mut g = model.state.lock().unwrap();
            g.drop_answer.insert(key.clone());
            g.outcome_down = true;
        }
        let states = SenderStates::new(&private);
        let keys = KeyStore::new(&private);
        let (url, bearer) = h.core.store.read(|s| {
            let (r, t) = s.credential_named("codex-api").unwrap();
            (r.base_url, t)
        });
        let client = Client::new(&url, bearer.expose()).unwrap();
        let owner = states.lock(&actor).unwrap();
        let outbox = Outbox::new(&private);
        let body = json!({"to":"alice","text":"nested exact operation"});
        let outer = outbox
            .prepare_locked(
                &states, &keys, &actor, "/v1/dm", &body, &key, &client, &owner,
            )
            .unwrap();
        let journal_path = match &outer {
            super::super::journal::Prepared::Ready(
                crate::relay::op_sender::journal::ReadyState { file, .. },
            ) => file.clone(),
            _ => panic!("new plain-DM operation must be Pending Ready"),
        };
        let mut inner = Some(
            outbox
                .prepare_locked(
                    &states, &keys, &actor, "/v1/dm", &body, &key, &client, &owner,
                )
                .unwrap(),
        );
        let request_start = seen.lock().unwrap().len();
        let mut callbacks = 0;
        let result = outbox.dispatch_with(outer, &client, &mut || {
            callbacks += 1;
            if phase != "fresh-taken" {
                let nested = outbox.dispatch(inner.take().expect("callback runs once"), &client);
                if phase.starts_with("accepted-") {
                    assert!(nested.is_ok());
                } else {
                    assert!(nested.is_err());
                }
            }
            if phase == "recovered-claim-failed" {
                model.state.lock().unwrap().outcome_down = false;
            }
            match phase {
                "accepted-ok" => Ok(()),
                "accepted-reserved" => Err(SendError::AnswerReserved),
                "pending-claim-failed" | "recovered-claim-failed" => Err(SendError::ClaimNotSaved),
                _ => Err(SendError::AnswerTaken),
            }
        });
        assert_eq!(callbacks, 1);
        if phase.starts_with("accepted-") || phase == "recovered-claim-failed" {
            let original = model.state.lock().unwrap().accepted[&key].clone();
            assert_eq!(result.unwrap().message_id, original);
            let again = outbox
                .prepare_locked(
                    &states, &keys, &actor, "/v1/dm", &body, &key, &client, &owner,
                )
                .unwrap();
            assert_eq!(
                outbox
                    .dispatch_with(again, &client, &mut || panic!(
                        "cached receipt takes no callback"
                    ))
                    .unwrap()
                    .message_id,
                original
            );
            assert_eq!(requests(&seen, "/v1/dm", Some(&key)).len(), 1);
            let all_posts: Vec<_> = seen.lock().unwrap()[request_start..]
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/v1/dm")
                .cloned()
                .collect();
            assert_eq!(
                all_posts.len(),
                1,
                "one nested DM, no outer/cached POST under any key"
            );
            assert_eq!(all_posts[0].header("Idempotency-Key"), Some(key.as_str()));
        } else if phase == "fresh-taken" {
            assert!(matches!(result, Err(SendError::AnswerTaken)));
            assert!(requests(&seen, "/v1/dm", Some(&key)).is_empty());
            let again = outbox
                .prepare_locked(
                    &states, &keys, &actor, "/v1/dm", &body, &key, &client, &owner,
                )
                .unwrap();
            assert!(matches!(
                outbox.dispatch(again, &client),
                Err(SendError::AnswerTaken)
            ));
        } else {
            assert!(matches!(result, Err(SendError::InDoubt)));
            let persisted: Value =
                serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
            assert_eq!(persisted["intent"]["request_key"], key);
            assert_eq!(persisted["status"], "pending");
            assert_eq!(
                persisted["may_have_sent"], true,
                "the durable plain-DM witness survives a reentrant claim refusal"
            );
            assert!(
                model.state.lock().unwrap().accepted.contains_key(&key),
                "nested POST actually accepted"
            );
            assert_eq!(requests(&seen, "/v1/dm", Some(&key)).len(), 1);
        }
        drop(inner);
        drop(owner);
        if phase.starts_with("pending-") {
            model.state.lock().unwrap().outcome_down = false;
            states
                .set_approved_ref(&actor, Some("new18-outcome-only"))
                .unwrap();
            let original = model.state.lock().unwrap().accepted[&key].clone();
            assert_eq!(
                outbox
                    .send(&states, &keys, &actor, "/v1/dm", &body, &key, &client)
                    .unwrap()
                    .message_id,
                original
            );
            assert_eq!(
                requests(&seen, "/v1/dm", Some(&key)).len(),
                1,
                "recover nested original, never another POST"
            );
        }
        let all_phase_dms: Vec<_> = seen.lock().unwrap()[request_start..]
            .iter()
            .filter(|r| r.method == "POST" && r.path == "/v1/dm")
            .cloned()
            .collect();
        h.stop().await;
        assert_eq!(
            all_phase_dms.len(),
            usize::from(phase != "fresh-taken"),
            "{phase}: no outer, cached, or recovered DM under ANY key"
        );
        assert!(all_phase_dms
            .iter()
            .all(|r| r.header("Idempotency-Key") == Some(key.as_str())));
    }
}

// 2016: damage the current Core Store after real network privacy verification.
// Existing protected journals retain original-only recovery on a route read error.
// With no protected journal, the earlier ordinary-history check cannot establish
// that the caller's key was never sent; it refuses before route/preparation/POST.
// Sender state and protected journals remain readable in both cases.
#[tokio::test]
async fn new18_route_read_failure_recovers_only_confirmed_originals_and_fresh_requests_stay_closed()
{
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "new18_route_read_failure_recovers_only_confirmed_originals_and_fresh_requests_stay_closed"
    )) {
        return;
    }
    use super::super::journal::Outbox;
    for outcome in ["accepted", "deleted", "missing", "unavailable"] {
        let (h, model, private, seen, actor, _fake) = gate_over_https_with_reply_driver(true).await;
        let parent = "4976";
        let key = format!("new18-route-{outcome}");
        h.core
            .store
            .update_current(|s| record_private_dm_route(s, &actor, parent))
            .unwrap();
        seed_unclaimed(&h, &actor, parent);
        let body = json!({"to":"alice","reply_to":parent,"text":"original route read"});
        let accepted = matches!(outcome, "accepted" | "deleted");
        {
            let mut g = model.state.lock().unwrap();
            if accepted {
                g.drop_answer.insert(key.clone());
                g.outcome_down = true;
            } else {
                g.forbid.insert(key.clone());
            }
        }
        assert_eq!(
            code(socket_send(&h, body.clone(), &key).await),
            (504, "send_in_doubt".into())
        );
        let original = model.state.lock().unwrap().accepted.get(&key).cloned();
        assert_eq!(original.is_some(), accepted);
        let path = h.core.store.path().to_path_buf();
        let valid = std::fs::read(&path).unwrap();
        let damaged = Arc::new(AtomicBool::new(false));
        {
            let mut g = model.state.lock().unwrap();
            g.forbid.remove(&key);
            g.outcome_down = outcome == "unavailable";
            if outcome == "deleted" {
                g.deleted_originals.insert(key.clone());
            }
            let path = path.clone();
            let witness = damaged.clone();
            g.on_next_conversations = Some(Box::new(move || {
                std::fs::write(&path, b"new18 deliberately unreadable current route store")
                    .unwrap();
                witness.store(true, Ordering::SeqCst);
            }));
        }
        let retry_log_start = seen.lock().unwrap().len();
        let old_origin_posts = h
            .fake
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && (r.path == "/v1/dm" || r.path.ends_with("/replies")))
            .count();
        let lookups = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
        let binds = [
            "/v1/register",
            "/v1/agent/sender-incarnation/challenge",
            ENROLL,
        ]
        .map(|p| requests(&seen, p, None).len());
        let result = socket_send(&h, body.clone(), &key).await;
        let retry_damaged = damaged.load(Ordering::SeqCst);
        let retry_posts = seen.lock().unwrap()[retry_log_start..]
            .iter()
            .any(|r| r.method == "POST" && (r.path == "/v1/dm" || r.path.ends_with("/replies")));
        let retry_old_origin_posts = h
            .fake
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && (r.path == "/v1/dm" || r.path.ends_with("/replies")))
            .count();
        let retry_lookups = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
        let retry_binds = [
            "/v1/register",
            "/v1/agent/sender-incarnation/challenge",
            ENROLL,
        ]
        .map(|p| requests(&seen, p, None).len());
        // New key under the same route fault must fail before preparation/POST.
        std::fs::write(&path, &valid).unwrap();
        let fresh_key = format!("new18-fresh-{outcome}");
        let fresh_damage = Arc::new(AtomicBool::new(false));
        {
            let path = path.clone();
            let witness = fresh_damage.clone();
            model.state.lock().unwrap().on_next_conversations = Some(Box::new(move || {
                std::fs::write(&path, b"new18 fresh route read failure").unwrap();
                witness.store(true, Ordering::SeqCst);
            }));
        }
        let fresh_log_start = seen.lock().unwrap().len();
        let fresh_old_origin_posts = h
            .fake
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && (r.path == "/v1/dm" || r.path.ends_with("/replies")))
            .count();
        let admission_paths = [
            "/v1/register",
            "/v1/agent/sender-incarnation/challenge",
            ENROLL,
            "/v1/agent/sender-incarnation/outcome",
        ];
        let before_fresh_admission = admission_paths.map(|p| requests(&seen, p, None).len());
        let fresh = socket_send(&h, body, &fresh_key).await;
        let fresh_journal = Outbox::new(&private).has_entry(&actor, &fresh_key);
        let fresh_posts = seen.lock().unwrap()[fresh_log_start..]
            .iter()
            .any(|r| r.method == "POST" && (r.path == "/v1/dm" || r.path.ends_with("/replies")));
        let after_fresh_admission = admission_paths.map(|p| requests(&seen, p, None).len());
        let after_fresh_old_origin_posts = h
            .fake
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && (r.path == "/v1/dm" || r.path.ends_with("/replies")))
            .count();
        // Restore the real Store and settle Core before asserting any new
        // refusal oracle; h.stop consumes the harness and its owned home.
        std::fs::write(&path, &valid).unwrap();
        h.stop().await;
        assert!(
            retry_damaged,
            "real privacy read damaged route before locked admission"
        );
        if outcome == "accepted" {
            assert_eq!(result.unwrap()["message_id"], original.unwrap());
        } else if outcome == "deleted" {
            assert_eq!(code(result), (410, "sender_original_unavailable".into()));
        } else {
            assert_eq!(code(result), (504, "send_in_doubt".into()));
        }
        assert!(
            !retry_posts,
            "route-failed recovery sends no message under ANY key"
        );
        assert_eq!(
            retry_old_origin_posts, old_origin_posts,
            "route-failed recovery cannot escape to original origin"
        );
        assert_eq!(retry_lookups, lookups + 1);
        assert_eq!(retry_binds, binds);
        let fresh = fresh.unwrap_err();
        assert!(
            fresh_damage.load(Ordering::SeqCst),
            "actual privacy callback damaged the current Store"
        );
        assert_eq!((fresh.status, fresh.code.as_str()), (504, "send_in_doubt"));
        assert!(
            fresh.message.contains("may have been accepted")
                && fresh.message.contains("same Idempotency-Key")
                && !fresh
                    .message
                    .to_ascii_lowercase()
                    .contains("nothing was sent")
                && !fresh.message.to_ascii_lowercase().contains("new key"),
            "unreadable ordinary history cannot prove earlier use of the caller key unsent"
        );
        assert_eq!(
            fresh_journal,
            Ok(false),
            "no protected preparation for the refused current attempt"
        );
        assert!(
            !fresh_posts,
            "fresh Store failure sends no message under ANY key"
        );
        assert_eq!(after_fresh_admission, before_fresh_admission,
            "no registration, challenge, enrollment, or nonexistent original lookup for the fresh key");
        assert_eq!(
            after_fresh_old_origin_posts, fresh_old_origin_posts,
            "fresh Store failure cannot escape to original origin"
        );
    }
}

// Covers fresh(false)->true, true->true, and legacy(None)->true, followed by
// callback Ok. The seeded prior POST is definitively forbidden (no original),
// so the later nested POST is the only possible accepted original.
#[tokio::test]
async fn new18_callback_dispatch_revision_resolves_original_without_second_post() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "new18_callback_dispatch_revision_resolves_original_without_second_post"
    )) {
        return;
    }
    use super::super::{
        enrollment::Refusal,
        http::{Client, SendError},
        journal::Outbox,
        KeyStore, SenderStates,
    };
    for initial in ["fresh", "true", "legacy"] {
        for lookup in [
            "accepted",
            "unavailable",
            "missing",
            "deleted",
            "unauthorized",
        ] {
            let (h, model, private, seen, actor, _fake) =
                gate_over_https_with_reply_driver(true).await;
            let key = format!("new18-revision-{initial}-{lookup}");
            let states = SenderStates::new(&private);
            let keys = KeyStore::new(&private);
            let (url, bearer) = h.core.store.read(|s| {
                let (r, t) = s.credential_named("codex-api").unwrap();
                (r.base_url, t)
            });
            let client = Client::new(&url, bearer.expose()).unwrap();
            let owner = states.lock(&actor).unwrap();
            let outbox = Outbox::new(&private);
            let body = json!({"to":"alice","text":"exact callback revision operation"});
            let prepare = || {
                outbox
                    .prepare_locked(
                        &states, &keys, &actor, "/v1/dm", &body, &key, &client, &owner,
                    )
                    .unwrap()
            };
            let first = prepare();
            let file = match &first {
                super::super::journal::Prepared::Ready(
                    crate::relay::op_sender::journal::ReadyState { file, .. },
                ) => file.clone(),
                _ => panic!("fresh operation must be Pending Ready"),
            };
            if initial != "fresh" {
                model.state.lock().unwrap().forbid.insert(key.clone());
                assert!(matches!(
                    outbox.dispatch(first, &client),
                    Err(SendError::Refused(Refusal::Forbidden))
                ));
                let old: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                assert_eq!(old["may_have_sent"], true);
                assert_eq!(old["dispatch_revision"].as_u64(), Some(1));
                assert!(!model.state.lock().unwrap().accepted.contains_key(&key));
                if initial == "legacy" {
                    // Explicit old-format fixture, not a production metadata reset.
                    let mut legacy = old;
                    let object = legacy.as_object_mut().unwrap();
                    object.remove("may_have_sent");
                    object.remove("dispatch_revision");
                    std::fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
                }
                model.state.lock().unwrap().forbid.remove(&key);
            } else {
                drop(first);
            }
            let outer = prepare();
            let mut inner = Some(prepare());
            {
                let mut g = model.state.lock().unwrap();
                if lookup == "missing" {
                    // Truthful no-original case: HTTP attempted but forbidden.
                    g.forbid.insert(key.clone());
                } else {
                    g.drop_answer.insert(key.clone());
                    g.outcome_down = true;
                }
            }
            let before = requests(&seen, "/v1/dm", Some(&key)).len();
            let all_before = requests(&seen, "/v1/dm", None).len();
            let frozen_entry: Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            let frozen_intent: super::super::Intent =
                serde_json::from_value(frozen_entry["intent"].clone()).unwrap();
            let mut outcomes_after_nested = None;
            let mut callbacks = 0;
            let observed = AtomicBool::new(false);
            let result = outbox.dispatch_observed(
                outer,
                &client,
                Some(&mut || {
                    callbacks += 1;
                    let nested =
                        outbox.dispatch(inner.take().expect("only one nested send"), &client);
                    if lookup == "missing" {
                        if initial == "fresh" {
                            assert!(matches!(
                                nested,
                                Err(SendError::Refused(Refusal::Forbidden))
                            ));
                        } else {
                            // An earlier attempted POST makes Forbidden uncertain;
                            // its exact missing outcome preserves that uncertainty.
                            assert!(matches!(nested, Err(SendError::InDoubt)));
                        }
                        assert!(!model.state.lock().unwrap().accepted.contains_key(&key));
                    } else {
                        assert!(matches!(nested, Err(SendError::InDoubt)));
                        assert!(model.state.lock().unwrap().accepted.contains_key(&key));
                    }
                    // The nested send may already have queried outcome. Measure
                    // only the later lookup owed by this outer dispatch.
                    outcomes_after_nested =
                        Some(requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len());
                    let mut g = model.state.lock().unwrap();
                    g.outcome_down = lookup == "unavailable";
                    if lookup == "deleted" {
                        g.deleted_originals.insert(key.clone());
                    }
                    if lookup == "unauthorized" {
                        g.valid.remove(bearer.expose());
                    }
                    Ok(())
                }),
                Some(&mut || {
                    observed.store(true, Ordering::SeqCst);
                }),
            );
            assert!(
                observed.load(Ordering::SeqCst),
                "nested pending dispatch selects observed outcome-only handling"
            );
            assert_eq!(callbacks, 1);
            assert_eq!(
                requests(&seen, "/v1/dm", Some(&key)).len(),
                before + 1,
                "only nested POST, never outer second POST: {initial}/{lookup}"
            );
            let all_posts = requests(&seen, "/v1/dm", None);
            assert_eq!(all_posts.len(), all_before + 1, "no outer DM under ANY key");
            assert_eq!(
                all_posts[all_before].header("Idempotency-Key"),
                Some(key.as_str())
            );
            let outcomes = requests(&seen, "/v1/agent/sender-incarnation/outcome", None);
            assert_eq!(
                outcomes.len(),
                outcomes_after_nested.expect("the actual callback completed its nested dispatch")
                    + 1,
                "outer dispatch must add exactly one original lookup: {initial}/{lookup}"
            );
            let outer_lookup = outcomes.last().unwrap();
            assert_eq!(outer_lookup.method, "POST");
            let requested: Value = serde_json::from_slice(&outer_lookup.body).unwrap();
            assert_eq!(requested["request_key"], key);
            assert_eq!(requested["incarnation_id"], frozen_entry["incarnation_id"]);
            assert_eq!(requested["original_proof_sha256"], frozen_intent.digest());
            let persisted: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(persisted["may_have_sent"], true);
            assert_eq!(
                persisted["dispatch_revision"].as_u64(),
                Some(if initial == "true" { 2 } else { 1 })
            );
            match lookup {
                "accepted" => {
                    let original = model.state.lock().unwrap().accepted[&key].clone();
                    assert_eq!(result.unwrap().message_id, original);
                    assert_eq!(persisted["status"], "accepted");
                    let cached = prepare();
                    assert_eq!(
                        outbox
                            .dispatch_with(cached, &client, &mut || panic!(
                                "cached accepted never claims"
                            ))
                            .unwrap()
                            .message_id,
                        original
                    );
                }
                "deleted" => {
                    assert!(matches!(result, Err(SendError::OriginalUnavailable)));
                    assert_eq!(persisted["status"], "refused");
                    assert!(matches!(
                        outbox.dispatch_with(prepare(), &client, &mut || panic!(
                            "cached deleted never claims"
                        )),
                        Err(SendError::OriginalUnavailable)
                    ));
                }
                "missing" | "unavailable" | "unauthorized" => {
                    if lookup == "unauthorized" {
                        assert!(matches!(
                            result,
                            Err(SendError::OutcomeRefused(Refusal::Unauthorized))
                        ));
                        model
                            .state
                            .lock()
                            .unwrap()
                            .valid
                            .insert(bearer.expose().to_string());
                    } else {
                        assert!(matches!(result, Err(SendError::InDoubt)));
                    }
                    assert_eq!(persisted["status"], "pending");
                    // A distinct later invocation still has the documented exact
                    // retry capability. Keep outcome DOWN in unavailable phase:
                    // a global Pending(true) no-resend policy would fail this.
                    model.state.lock().unwrap().forbid.remove(&key);
                    let again = prepare();
                    let later = outbox
                        .dispatch_with(again, &client, &mut || Ok(()))
                        .unwrap();
                    assert_eq!(later.message_id, model.state.lock().unwrap().accepted[&key]);
                    assert_eq!(requests(&seen, "/v1/dm", Some(&key)).len(), before + 2);
                    let settled: Value =
                        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                    assert_eq!(settled["status"], "accepted");
                    assert_eq!(
                        settled["dispatch_revision"].as_u64(),
                        Some(if initial == "true" { 3 } else { 2 })
                    );
                }
                _ => unreachable!(),
            }
            drop(inner);
            drop(owner);
            h.stop().await;
        }
    }
}

#[tokio::test]
async fn new18_dispatch_revision_failure_never_reposts_an_uncertain_operation() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "new18_dispatch_revision_failure_never_reposts_an_uncertain_operation"
    )) {
        return;
    }
    use super::super::{
        enrollment::Refusal,
        http::{Client, SendError},
        journal::{test_save_failure, Outbox, Prepared},
        KeyStore, SenderStates,
    };
    for fault in ["save", "overflow", "invalid"] {
        let (h, model, private, seen, actor, _fake) = gate_over_https_with_reply_driver(true).await;
        let key = format!("new18-revision-fault-{fault}");
        let states = SenderStates::new(&private);
        let keys = KeyStore::new(&private);
        let (url, token) = h.core.store.read(|s| {
            let (r, t) = s.credential_named("codex-api").unwrap();
            (r.base_url, t)
        });
        let client = Client::new(&url, token.expose()).unwrap();
        let owner = states.lock(&actor).unwrap();
        let outbox = Outbox::new(&private);
        let body = json!({"to":"alice","text":"revision write boundary"});
        let prepare = || {
            outbox.prepare_locked(
                &states, &keys, &actor, "/v1/dm", &body, &key, &client, &owner,
            )
        };
        let first = prepare().unwrap();
        let file = match &first {
            Prepared::Ready(crate::relay::op_sender::journal::ReadyState { file, .. }) => {
                file.clone()
            }
            _ => panic!("fresh ready"),
        };
        model.state.lock().unwrap().forbid.insert(key.clone());
        assert!(matches!(
            outbox.dispatch(first, &client),
            Err(SendError::Refused(Refusal::Forbidden))
        ));
        assert!(!model.state.lock().unwrap().accepted.contains_key(&key));
        let mut persisted: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(persisted["may_have_sent"], true);
        assert_eq!(persisted["dispatch_revision"].as_u64(), Some(1));
        if fault == "overflow" {
            persisted["dispatch_revision"] = json!(u64::MAX);
        }
        if fault == "invalid" {
            persisted["dispatch_revision"] = json!(-1);
        }
        std::fs::write(&file, serde_json::to_vec(&persisted).unwrap()).unwrap();
        let disk_before = std::fs::read(&file).unwrap();
        let frozen_intent: super::super::Intent =
            serde_json::from_value(persisted["intent"].clone()).unwrap();
        assert_eq!(
            frozen_intent,
            super::super::Intent::new(
                &frozen_intent.workspace_id,
                &frozen_intent.agent_id,
                &frozen_intent.incarnation_id,
                &key,
                "/v1/dm",
                &serde_json::to_vec(&body).unwrap(),
            )
            .unwrap(),
            "outcome identity remains bound to the original alice DM bytes"
        );
        let state_before = states.load(&actor).unwrap();
        let claims_before = h.core.store.read(|s| s.reply_claims.clone());
        model.state.lock().unwrap().forbid.remove(&key);
        let posts_before = requests(&seen, "/v1/dm", Some(&key)).len();
        let all_http_before = seen.lock().unwrap().len();
        let mut callbacks = 0;
        let mut injected = None;
        if fault == "invalid" {
            assert!(matches!(prepare(), Err(SendError::Storage)));
        } else {
            let ready = prepare().unwrap();
            let result = outbox.dispatch_with(ready, &client, &mut || {
                callbacks += 1;
                if fault == "save" {
                    injected = Some(test_save_failure::arm(&private, &key));
                }
                Ok(())
            });
            assert!(matches!(result, Err(SendError::InDoubt)));
        }
        assert_eq!(
            callbacks,
            usize::from(fault == "save"),
            "exhausted/invalid revision never enters the before-send claim callback"
        );
        if let Some(injected) = &injected {
            assert!(
                injected.hits() > 0,
                "actual retry revision save hit injected failure"
            );
        }
        drop(injected);
        assert_eq!(
            requests(&seen, "/v1/dm", Some(&key)).len(),
            posts_before,
            "revision failure makes no new POST"
        );
        let after_http = seen.lock().unwrap()[all_http_before..]
            .iter()
            .filter(|r| foreground_op_request(r))
            .cloned()
            .collect::<Vec<_>>();
        if fault == "overflow" {
            // Exhaustion is outcome-only: it must not claim, increment/wrap,
            // bind, renew or POST the operation, but can recover its original.
            assert_eq!(after_http.len(), 1, "only one exact-original lookup");
            let lookup = &after_http[0];
            assert_eq!(lookup.method, "POST");
            assert_eq!(lookup.path, "/v1/agent/sender-incarnation/outcome");
            assert_eq!(
                serde_json::from_slice::<Value>(&lookup.body).unwrap(),
                json!({
                    "request_key": key,
                    "incarnation_id": frozen_intent.incarnation_id,
                    "original_proof_sha256": frozen_intent.digest(),
                }),
                "no other key, incarnation, target or immutable body may be looked up"
            );
            let unresolved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(unresolved["status"], "pending");
            assert_eq!(unresolved["may_have_sent"], true);
            assert_eq!(unresolved["dispatch_revision"].as_u64(), Some(u64::MAX));
        } else {
            assert!(
                after_http.is_empty(),
                "save/invalid pre-POST failure makes no outcome, binding, signing or send HTTP"
            );
        }
        assert_eq!(h.core.store.read(|s| s.reply_claims.clone()), claims_before);
        assert_eq!(states.load(&actor).unwrap(), state_before);
        assert!(!model.state.lock().unwrap().accepted.contains_key(&key));
        assert_eq!(
            std::fs::read(&file).unwrap(),
            disk_before,
            "failed revision leaves durable prior witness intact"
        );
        if fault == "save" {
            let receipt = outbox.dispatch(prepare().unwrap(), &client).unwrap();
            assert_eq!(
                receipt.message_id,
                model.state.lock().unwrap().accepted[&key]
            );
            assert_eq!(
                requests(&seen, "/v1/dm", Some(&key)).len(),
                posts_before + 1
            );
            let final_entry: Value =
                serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert_eq!(final_entry["dispatch_revision"].as_u64(), Some(2));
        }
        drop(owner);
        h.stop().await;
    }
}
