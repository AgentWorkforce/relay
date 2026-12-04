//! Runtime key continuity, cached identity, retry outcomes and caller guidance.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test]
async fn runtime5_restored_mismatched_key_cannot_start_binding_but_originals_recover() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "runtime5_restored_mismatched_key_cannot_start_binding_but_originals_recover"
    )) {
        return;
    }
    use super::super::{KeyStore, SenderStates};
    let (mut h, model, private, seen, actor, _fake) = gate_over_https_with_reply_driver(true).await;
    let accepted = json!({"to":"alice","text":"cached key independent original"});
    let first = socket_send(&h, accepted.clone(), "runtime5-key-cached")
        .await
        .unwrap();
    let pending = json!({"to":"alice","text":"pending original key independent"});
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("runtime5-key-pending".into());
        g.outcome_down = true;
    }
    assert_eq!(
        code(socket_send(&h, pending.clone(), "runtime5-key-pending").await),
        (504, "send_in_doubt".into())
    );
    let pending_id = model.state.lock().unwrap().accepted["runtime5-key-pending"].clone();
    let states = SenderStates::new(&private);
    let keys = KeyStore::new(&private);
    let before_state = states.load(&actor).unwrap();
    assert!(before_state.pending.is_none());
    let owner = states.lock(&actor).unwrap();
    keys.remove(&actor).unwrap();
    let replacement = keys.create(&actor).unwrap().public_key();
    assert_ne!(
        replacement,
        before_state
            .incarnation
            .as_ref()
            .unwrap()
            .runtime_public_key
    );
    drop(owner);
    swap_in_unbound_token(&h, &model, "rg_runtime5_restored_key");
    let all_dm_before = (
        requests(&seen, "/v1/dm", None)
            .iter()
            .filter(|request| request.method == "POST")
            .count(),
        h.fake.calls("POST", "/v1/dm").len(),
    );
    let challenges = requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len();
    let enrolls = requests(&seen, ENROLL, None).len();
    let refused = socket_send(
        &h,
        json!({"to":"alice","text":"fresh mismatch"}),
        "runtime5-key-fresh",
    )
    .await;
    assert_eq!(code(refused), (409, "sender_proof_unconfigured".into()));
    assert_eq!(
        states.load(&actor).unwrap(),
        before_state,
        "no automatic pending renewal or implicit key adoption"
    );
    assert_eq!(
        keys.load(&actor).unwrap().unwrap().public_key(),
        replacement
    );
    assert!(requests(&seen, "/v1/dm", Some("runtime5-key-fresh")).is_empty());
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len(),
        challenges
    );
    assert_eq!(requests(&seen, ENROLL, None).len(), enrolls);
    assert!(!super::super::journal::Outbox::new(&private)
        .has_entry(&actor, "runtime5-key-fresh")
        .unwrap());
    model.state.lock().unwrap().outcome_down = false;
    assert_eq!(
        socket_send(&h, accepted, "runtime5-key-cached")
            .await
            .unwrap()["message_id"],
        first["message_id"]
    );
    assert_eq!(
        socket_send(&h, pending, "runtime5-key-pending")
            .await
            .unwrap()["message_id"],
        pending_id
    );
    assert_eq!(
        requests(&seen, "/v1/dm", Some("runtime5-key-cached")).len(),
        1
    );
    assert_eq!(
        requests(&seen, "/v1/dm", Some("runtime5-key-pending")).len(),
        1
    );
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/challenge", None).len(),
        challenges
    );
    assert_eq!(requests(&seen, ENROLL, None).len(), enrolls);
    // Settle the actual daemon/request owners before inspecting either origin;
    // an extra initial send cannot hide behind a replacement or absent key.
    h.core.request_shutdown();
    h.settle_runner().await;
    let all_dm_after = (
        requests(&seen, "/v1/dm", None)
            .iter()
            .filter(|request| request.method == "POST")
            .count(),
        h.fake.calls("POST", "/v1/dm").len(),
    );
    h.stop().await;
    assert_eq!(
        all_dm_after, all_dm_before,
        "mismatch refusal and both recoveries emit no new DM at either origin under any key"
    );
}

async fn runtime5_rate_gate(
    rate: Arc<AtomicBool>,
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
    let (h, actor, private, seen, fake) = opted_in_with_reply_driver(
        true,
        Box::new(move |r| {
            // Scoped HTTP-refusal injection; successful original sends still
            // pass GateModel's actual proof/immutable operation verification.
            if r.method == "POST" && r.path == "/v1/dm" && rate.load(Ordering::SeqCst) {
                return tls::fail(429, "rate_limited");
            }
            answer.answer(r)
        }),
        None,
        true,
    )
    .await;
    {
        let mut g = model.state.lock().unwrap();
        g.agent_id = actor.clone();
        g.valid.insert(gate_token_of(&h));
    }
    socket_send(
        &h,
        json!({"to":"alice","text":"warm"}),
        "runtime5-rate-warm",
    )
    .await
    .unwrap();
    (h, model, private, seen, actor, fake)
}

#[tokio::test]
async fn runtime5_prior_429_recovers_original_but_fresh_429_stays_refused() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "runtime5_prior_429_recovers_original_but_fresh_429_stays_refused"
    )) {
        return;
    }
    use super::super::{
        http::{Client, SendError},
        journal::Outbox,
        KeyStore, Refusal, SenderStates,
    };
    for outcome in ["accepted", "deleted", "missing", "unavailable"] {
        let rate = Arc::new(AtomicBool::new(false));
        let (h, model, private, seen, actor, _fake) = runtime5_rate_gate(rate.clone()).await;
        let (url, bearer) = h.core.store.read(|s| {
            let (r, t) = s.credential_named("codex-api").unwrap();
            (r.base_url, t)
        });
        let client = Client::new(&url, bearer.expose()).unwrap();
        let states = SenderStates::new(&private);
        let keys = KeyStore::new(&private);
        let owner = states.lock(&actor).unwrap();
        let outbox = Outbox::new(&private);
        let key = format!("runtime5-rate-{outcome}");
        let body = json!({"to":"alice","text":"exact retry body"});
        let prepare = |key: &str| {
            outbox
                .prepare_locked(
                    &states, &keys, &actor, "/v1/dm", &body, key, &client, &owner,
                )
                .unwrap()
        };
        {
            let mut g = model.state.lock().unwrap();
            if outcome == "missing" {
                g.forbid.insert(key.clone());
            } else {
                g.drop_answer.insert(key.clone());
                g.outcome_down = true;
            }
        }
        let original = outbox.dispatch(prepare(&key), &client);
        if outcome == "missing" {
            assert!(matches!(
                original,
                Err(SendError::Refused(Refusal::Forbidden))
            ));
            assert!(!model.state.lock().unwrap().accepted.contains_key(&key));
        } else {
            assert!(matches!(original, Err(SendError::InDoubt)));
        }
        {
            let mut g = model.state.lock().unwrap();
            g.forbid.remove(&key);
            g.outcome_down = outcome == "unavailable";
            if outcome == "deleted" {
                g.deleted_originals.insert(key.clone());
            }
        }
        rate.store(true, Ordering::SeqCst);
        let lookups_before = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
        let retry_start = seen.lock().unwrap().len();
        let result = outbox.dispatch(prepare(&key), &client);
        let lookups = requests(&seen, "/v1/agent/sender-incarnation/outcome", None);
        assert_eq!(
            lookups.len(),
            lookups_before + 1,
            "retry429 must ask exact original: {outcome}"
        );
        let requested: Value = serde_json::from_slice(&lookups.last().unwrap().body).unwrap();
        assert_eq!(requested["request_key"], key);
        let posts = requests(&seen, "/v1/dm", Some(&key));
        assert_eq!(posts.len(), 2);
        assert_eq!(
            posts[0].body, posts[1].body,
            "429 retry keeps exact original body"
        );
        for header in [
            "Idempotency-Key",
            "Relay-Sender-Proof",
            "Relay-Sender-Incarnation",
        ] {
            assert_eq!(
                posts[0].header(header),
                posts[1].header(header),
                "original {header}"
            );
        }
        let retry_segment = seen.lock().unwrap()[retry_start..].to_vec();
        assert_eq!(
            retry_segment
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/v1/dm")
                .count(),
            1,
            "429 recovery cannot send another key"
        );
        let retry_post = retry_segment
            .iter()
            .position(|r| {
                r.method == "POST"
                    && r.path == "/v1/dm"
                    && r.header("Idempotency-Key") == Some(key.as_str())
            })
            .unwrap();
        let original_lookup = retry_segment
            .iter()
            .position(|r| {
                r.path == "/v1/agent/sender-incarnation/outcome"
                    && serde_json::from_slice::<Value>(&r.body).unwrap()["request_key"] == key
            })
            .unwrap();
        assert!(
            retry_post < original_lookup,
            "this retry's refused POST precedes its exact-original lookup"
        );
        match outcome {
            "accepted" => assert_eq!(
                result.unwrap().message_id,
                model.state.lock().unwrap().accepted[&key]
            ),
            "deleted" => assert!(matches!(result, Err(SendError::OriginalUnavailable))),
            _ => assert!(matches!(result, Err(SendError::InDoubt))),
        }
        let fresh = "runtime5-fresh-429";
        let before_fresh = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
        assert!(matches!(
            outbox.dispatch(prepare(fresh), &client),
            Err(SendError::Refused(Refusal::RateLimited))
        ));
        assert_eq!(
            requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
            before_fresh
        );
        if matches!(outcome, "missing" | "unavailable") {
            rate.store(false, Ordering::SeqCst);
            model.state.lock().unwrap().outcome_down = false;
            let recovered = outbox.dispatch(prepare(&key), &client).unwrap();
            assert_eq!(
                recovered.message_id,
                model.state.lock().unwrap().accepted[&key]
            );
        }
        drop(owner);
        h.stop().await;
    }
}

#[tokio::test]
async fn runtime5_first_callback_reservation_is_unsent_not_in_doubt() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "runtime5_first_callback_reservation_is_unsent_not_in_doubt"
    )) {
        return;
    }
    use crate::relay::store::AutomaticReplyAttempt;
    let (h, _model, private, seen, actor, _fake) = gate_over_https_with_reply_driver(true).await;
    let parent = "4935";
    let _automatic_owner = h.core.automatic_owner_lock(&actor).unwrap();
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
    seed_unclaimed(&h, &actor, parent);
    let body = json!({"to":"alice","reply_to":parent,"text":"reserved after preparation"});
    let (entered, release) = super::super::hook::test_hold::arm(&private);
    let parent_path = format!("/v1/messages/{parent}/replies");
    let parent_posts_before = requests(&seen, &parent_path, None)
        .iter()
        .filter(|r| r.method == "POST")
        .count();
    let protected_start = seen.lock().unwrap().len();
    let ordinary_start = h.fake.requests().len();
    let sending = socket_send(&h, body.clone(), "runtime5-reserved");
    let competing = async {
        let reached = tokio::task::spawn_blocking(move || {
            entered.recv_timeout(Duration::from_secs(10)).is_ok()
        })
        .await
        .unwrap();
        // Release on either branch before asserting so failed witness can't
        // strand the held blocking prepare.
        if !reached {
            let _ = release.send(());
            return false;
        }
        let written = h
            .core
            .store
            .update_current(|s| {
                let owner = s
                    .registrations
                    .iter()
                    .find(|r| r.agent_id == actor)
                    .unwrap()
                    .clone();
                let row = s
                    .replies
                    .as_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|r| r.agent_id == actor && r.message_id == parent)
                    .unwrap();
                row.claimed = Some(true);
                s.automatic_reply_attempts = Some(vec![AutomaticReplyAttempt {
                    agent_id: actor.clone(),
                    sender_agent_id: actor.clone(),
                    message_id: parent.into(),
                    nonce: "runtime5-competing-auto".into(),
                    invocation_id: None,
                    base_url: owner.base_url.clone(),
                    target: owner.target.clone(),
                    destination: row.destination.clone(),
                    text: "other automatic answer".into(),
                    request_key: format!("desktop-reply-{actor}-{parent}"),
                    may_have_sent: false,
                }]);
            })
            .is_ok();
        let _ = release.send(());
        written
    };
    let (result, seeded) = tokio::join!(sending, competing);
    let is_send = |method: &str, path: &str| {
        let path = path.split('?').next().unwrap_or("");
        method == "POST"
            && (path == "/v1/dm" || path.starts_with("/v1/messages/") && path.ends_with("/replies"))
    };
    // Freeze BOTH origin histories before releasing the competing reservation.
    // A fallback with another key or parent is still an unintended send.
    let protected_blocked_sends = seen.lock().unwrap()[protected_start..]
        .iter()
        .filter(|r| is_send(&r.method, &r.path))
        .count();
    let ordinary_blocked_sends = h.fake.requests()[ordinary_start..]
        .iter()
        .filter(|r| is_send(&r.method, &r.path))
        .count();
    assert!(
        seeded,
        "actual prepare barrier and competing persistent reservation reached"
    );
    let error = result.expect_err("reservation conflict");
    assert_eq!(
        (error.status, error.code.as_str()),
        (409, "reply_answer_pending")
    );
    assert!(error.message.contains("same Idempotency-Key"));
    let path = format!("/v1/messages/{parent}/replies");
    assert!(requests(&seen, &path, Some("runtime5-reserved")).is_empty());
    assert_eq!(
        requests(&seen, &path, None)
            .iter()
            .filter(|r| r.method == "POST")
            .count(),
        parent_posts_before,
        "the blocked request never replies to this parent under another key"
    );
    let pending = super::super::journal::Outbox::new(&private)
        .pending_plan(&actor, "runtime5-reserved")
        .unwrap()
        .unwrap();
    assert_eq!(pending.3.target.as_deref(), Some(parent));
    assert_eq!(
        pending.4,
        Some(false),
        "reservation conflict is not terminal or sent"
    );
    // Explicit fixture control: the competing unsent attempt safely released.
    h.core
        .store
        .update_current(|s| {
            s.automatic_reply_attempts = None;
            s.replies
                .as_mut()
                .unwrap()
                .iter_mut()
                .find(|r| r.message_id == parent)
                .unwrap()
                .claimed = None;
        })
        .unwrap();
    let sent = socket_send(&h, body, "runtime5-reserved").await.unwrap();
    assert!(sent["message_id"].is_string());
    assert_eq!(requests(&seen, &path, Some("runtime5-reserved")).len(), 1);
    drop(_automatic_owner);
    h.stop().await;
    assert_eq!(
        (protected_blocked_sends, ordinary_blocked_sends),
        (0, 0),
        "the blocked phase emits no DM or reply at either origin under any key"
    );
}

#[tokio::test]
async fn runtime5_ordinary_keyed_reservation_preserves_an_earlier_accepted_send() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::runtime5_ordinary_keyed_reservation_preserves_an_earlier_accepted_send"
    )) {
        return;
    }
    use crate::relay::store::AutomaticReplyAttempt;
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let body = json!({"to":"alice","text":"ordinary original whose receipt caller lost"});
    let accepted = socket_send(&h, body.clone(), "ordinary-reserved-original")
        .await
        .unwrap();
    assert!(accepted["message_id"].is_string());
    // Discard the caller's receipt, but retain evidence of actual acceptance.
    let posts_before = h.fake.calls("POST", "/v1/dm").len();
    assert_eq!(posts_before, 1);
    let actor = h
        .core
        .store
        .read(|s| s.registration_named("codex-api").unwrap().agent_id.clone());
    let _automatic_owner = h.core.automatic_owner_lock(&actor).unwrap();
    h.core
        .store
        .update_current(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.agent_id == actor)
                .unwrap()
                .reply_with_final_answer = Some(true);
        })
        .unwrap();
    seed_unclaimed(&h, &actor, "4936");
    h.core
        .store
        .update_current(|s| {
            let owner = s.registration_named("codex-api").unwrap().clone();
            let row = s
                .replies
                .as_mut()
                .unwrap()
                .iter_mut()
                .find(|r| r.agent_id == actor && r.message_id == "4936")
                .unwrap();
            row.claimed = Some(true);
            s.automatic_reply_attempts = Some(vec![AutomaticReplyAttempt {
                agent_id: actor.clone(),
                sender_agent_id: actor.clone(),
                message_id: row.message_id.clone(),
                nonce: "ordinary-reservation".into(),
                invocation_id: None,
                base_url: owner.base_url.clone(),
                target: owner.target.clone(),
                destination: row.destination.clone(),
                text: "new automatic answer".into(),
                request_key: format!("desktop-reply-{actor}-4936"),
                may_have_sent: false,
            }]);
            assert!(s.socket_reply_reserved(
                &actor,
                &crate::relay::links::Endpoint::Name("alice".into()),
                None
            ));
        })
        .unwrap();
    let before = h
        .core
        .store
        .read(|s| (s.replies.clone(), s.automatic_reply_attempts.clone()));
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    assert!(
        !super::super::journal::Outbox::new(&private)
            .has_entry(&actor, "ordinary-reserved-original")
            .unwrap(),
        "ordinary retry has no protected receipt journal"
    );
    let retry = socket_send(&h, body.clone(), "ordinary-reserved-original")
        .await
        .expect_err("retry blocked by newer automatic work");
    assert_eq!((retry.status, retry.code.as_str()), (504, "send_in_doubt"));
    assert!(retry.message.contains("This attempt did not start a send"));
    assert!(retry
        .message
        .contains("Earlier use of this Idempotency-Key may have delivered"));
    assert!(retry
        .message
        .contains("exact same key, recipient, parent and text"));
    assert!(retry.message.contains("earlier delivery remains uncertain"));
    assert!(!retry
        .message
        .to_ascii_lowercase()
        .contains("nothing was sent"));
    assert_eq!(
        h.fake.calls("POST", "/v1/dm").len(),
        posts_before,
        "blocked retry makes no second ordinary POST"
    );
    // This unkeyed attempt is refused before dispatch. Its guidance must
    // scope that refusal without inventing a caller-supplied key.
    let text = body.to_string();
    let raw = format!("POST /send HTTP/1.1\r\nHost: relay\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}", text.len());
    let (status, answer) = http(&h.relay_socket, raw.as_bytes()).await;
    assert_eq!(status, 409);
    assert_eq!(answer["error"]["code"], "reply_answer_pending");
    let unkeyed_message = answer["error"]["message"].as_str().unwrap();
    assert!(unkeyed_message.contains("This attempt did not start a send"));
    assert!(unkeyed_message.contains("reply admission was refused"));
    assert!(unkeyed_message.contains("Inspect the conversation and the current sender/reply state"));
    assert!(!unkeyed_message.contains("Idempotency-Key"));
    assert!(!unkeyed_message.contains("protected operation"));
    assert_eq!(h.fake.calls("POST", "/v1/dm").len(), posts_before);
    assert_eq!(
        h.core
            .store
            .read(|s| (s.replies.clone(), s.automatic_reply_attempts.clone())),
        before,
        "neither blocked path steals automatic ownership"
    );
    drop(_automatic_owner);
    h.stop().await;
}

#[tokio::test]
async fn runtime5_ordinary_acceptance_then_opt_in_refusal_preserves_prior_key_uncertainty() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "runtime5_ordinary_acceptance_then_opt_in_refusal_preserves_prior_key_uncertainty"
    )) {
        return;
    }
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let body = json!({"to":"alice","text":"ordinary accepted before opt-in"});
    let key = "ordinary-then-opt-in";
    let original = socket_send(&h, body.clone(), key).await.unwrap();
    assert!(original["message_id"].is_string());
    let actor = h
        .core
        .store
        .read(|s| s.registration_named("codex-api").unwrap().agent_id.clone());
    let store_path = h.core.store.path();
    let private = store_path.parent().unwrap();
    let states = super::super::SenderStates::new(private);
    assert!(!super::super::journal::Outbox::new(private)
        .has_entry(&actor, key)
        .unwrap());
    states
        .set_approved_ref(&actor, Some("operator-approved-but-not-enrolled"))
        .unwrap();
    let posts = h.fake.calls("POST", "/v1/dm").len();
    assert_eq!(posts, 1, "the same key really delivered once before opt-in");
    let refusal = socket_send(&h, body, key).await.unwrap_err();
    assert_eq!(
        (refusal.status, refusal.code.as_str()),
        (409, "sender_proof_transport")
    );
    assert!(
        refusal.message.contains("HTTPS origin"),
        "strict protected transport refusal precedes enrollment for this plain-HTTP fixture"
    );
    assert!(refusal.message.contains("This protected admission"));
    assert!(refusal
        .message
        .contains("Prior use of this Idempotency-Key may have delivered"));
    assert!(refusal.message.contains("same key"));
    assert!(!refusal
        .message
        .to_ascii_lowercase()
        .contains("nothing was sent"));
    assert_eq!(h.fake.calls("POST", "/v1/dm").len(), posts);
    assert!(states.load(&actor).unwrap().pending.is_none());
    h.stop().await;
}
