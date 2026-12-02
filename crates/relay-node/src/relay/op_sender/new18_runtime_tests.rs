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
        let challenges = requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len();
        let enrollments = requests(&seen, ENROLL, None).len();
        model.state.lock().unwrap().outcome_down = false;
        assert_eq!(
            socket_send(&h, old_body, old_key).await.unwrap()["message_id"],
            original
        );
        assert_eq!(requests(&seen, "/v1/dm", Some(old_key)).len(), 1);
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
            super::super::journal::Prepared::Ready { file, .. } => file.clone(),
            _ => panic!("new plain-DM operation must be Pending Ready"),
        };
        let mut inner = Some(
            outbox
                .prepare_locked(
                    &states, &keys, &actor, "/v1/dm", &body, &key, &client, &owner,
                )
                .unwrap(),
        );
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
        h.stop().await;
    }
}

// 2016: fail only the current Core-store route read after real network privacy
// verification. State/journal remain readable; all authority for resending is denied.
#[tokio::test]
async fn new18_route_read_failure_recovers_only_confirmed_originals_and_fresh_requests_stay_closed()
{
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
        let before = requests(&seen, &format!("/v1/messages/{parent}/replies"), Some(&key)).len();
        let lookups = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
        let binds = [
            "/v1/register",
            "/v1/agent/sender-incarnation/challenge",
            ENROLL,
        ]
        .map(|p| requests(&seen, p, None).len());
        let result = socket_send(&h, body.clone(), &key).await;
        assert!(
            damaged.load(Ordering::SeqCst),
            "real privacy read damaged route before locked admission"
        );
        if outcome == "accepted" {
            assert_eq!(result.unwrap()["message_id"], original.unwrap());
        } else if outcome == "deleted" {
            assert_eq!(code(result), (410, "sender_original_unavailable".into()));
        } else {
            assert_eq!(code(result), (504, "send_in_doubt".into()));
        }
        assert_eq!(
            requests(&seen, &format!("/v1/messages/{parent}/replies"), Some(&key)).len(),
            before
        );
        assert_eq!(
            requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
            lookups + 1
        );
        assert_eq!(
            [
                "/v1/register",
                "/v1/agent/sender-incarnation/challenge",
                ENROLL
            ]
            .map(|p| requests(&seen, p, None).len()),
            binds
        );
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
        let fresh = socket_send(&h, body, &fresh_key).await.unwrap_err();
        assert!(fresh_damage.load(Ordering::SeqCst));
        assert_eq!((fresh.status, fresh.code.as_str()), (503, "save_failed"));
        assert!(!Outbox::new(&private).has_entry(&actor, &fresh_key).unwrap());
        assert!(requests(
            &seen,
            &format!("/v1/messages/{parent}/replies"),
            Some(&fresh_key)
        )
        .is_empty());
        std::fs::write(&path, &valid).unwrap();
        h.stop().await;
    }
}
