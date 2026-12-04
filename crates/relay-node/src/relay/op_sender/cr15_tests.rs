//! Actual socket and manual-pass regressions for recovery and cleanup boundaries.
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

async fn cr15_unkeyed_socket_send(h: &Harness, body: Value) -> (u16, Value) {
    h.sessions.call_from(
        std::process::id() as i32,
        session(
            SessionKind::Codex,
            CODEX,
            "/Users/me/Projects/Relay Desktop",
        ),
    );
    let body = body.to_string();
    let raw = format!(
        "POST /send HTTP/1.1\r\nHost: relay\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    http(&h.relay_socket, raw.as_bytes()).await
}

// 3492: missing and duplicate authority fields cannot become ordinary send
// authority. Explicit null is accepted even without the optional old bound hash.
#[tokio::test]
async fn missing_or_duplicate_approval_never_authorizes_an_unsigned_socket_send() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "missing_or_duplicate_approval_never_authorizes_an_unsigned_socket_send"
    )) {
        return;
    }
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
    h.fake.seed_agent("alice", "agent", json!({}));
    let agent = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()
    });
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    super::super::SenderStates::new(&private)
        .set_approved_ref(&agent, None)
        .unwrap();
    let path = private
        .join("op-sender-state")
        .join(format!("{agent}.json"));
    let before = h.fake.calls("POST", "/v1/dm").len();
    for damaged in [
        r#"{"incarnation":null,"pending":null}"#,
        r#"{"approved_enrollment_ref":null,"approved_enrollment_ref":"approved-tls","incarnation":null,"pending":null}"#,
        r#"{"approved_enrollment_ref":"approved-tls","approved_enrollment_ref":null,"incarnation":null,"pending":null}"#,
    ] {
        std::fs::write(&path, damaged).unwrap();
        let (status, answer) =
            cr15_unkeyed_socket_send(&h, json!({"to":"alice","text":"must not downgrade"})).await;
        assert_eq!(
            (status, answer["error"]["code"].as_str()),
            (503, Some("save_failed"))
        );
        assert_eq!(
            h.fake.calls("POST", "/v1/dm").len(),
            before,
            "zero unsigned POSTs"
        );
    }
    std::fs::write(
        &path,
        r#"{"approved_enrollment_ref":null,"incarnation":null,"pending":null}"#,
    )
    .unwrap();
    let (status, answer) =
        cr15_unkeyed_socket_send(&h, json!({"to":"alice","text":"explicit opt-out control"})).await;
    assert_eq!(status, 200);
    assert!(id_of(&answer["data"]["message_id"]).is_some_and(|id| !id.is_empty()));
    assert_eq!(h.fake.calls("POST", "/v1/dm").len(), before + 1);
    h.stop().await;
}

#[tokio::test]
async fn a_legacy_approved_record_without_only_the_bound_hash_still_sends_protected() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_legacy_approved_record_without_only_the_bound_hash_still_sends_protected"
    )) {
        return;
    }
    let (h, model, private, seen, agent, _fake) = gate_over_https_with_reply_driver(true).await;
    let path = private
        .join("op-sender-state")
        .join(format!("{agent}.json"));
    let mut legacy: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(legacy["approved_enrollment_ref"], "approved-tls");
    assert!(legacy
        .as_object_mut()
        .unwrap()
        .remove("bound_bearer_sha256")
        .is_some());
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let sent = socket_send(
        &h,
        json!({"to":"alice","text":"legacy approved"}),
        "cr15-legacy",
    )
    .await
    .unwrap();
    assert_eq!(
        sent["message_id"],
        model.state.lock().unwrap().accepted["cr15-legacy"]
    );
    let posts = requests(&seen, "/v1/dm", Some("cr15-legacy"));
    assert_eq!(posts.len(), 1);
    assert!(posts[0].header("Relay-Sender-Proof").is_some());
    assert!(posts[0].header("Relay-Sender-Incarnation").is_some());
    assert!(
        h.fake.calls("POST", "/v1/dm").is_empty(),
        "no unsigned fallback"
    );
    h.stop().await;
}

// 3498: key settlement is a signing/binding/resend condition, not a receipt
// recovery dependency. File/link damage and namespaced sync failure are distinct.
#[tokio::test]
async fn unusable_key_directories_allow_cached_and_pending_receipts_but_no_new_dispatch() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "unusable_key_directories_allow_cached_and_pending_receipts_but_no_new_dispatch"
    )) {
        return;
    }
    for damage in ["regular-file", "dangling-link", "unsettled"] {
        for phase in ["cached", "pending"] {
            let (h, model, private, seen, _agent, _fake) =
                gate_over_https_with_reply_driver(true).await;
            let key = format!("cr15-key-{damage}-{phase}");
            let body = json!({"to":"alice","text":"frozen original"});
            if phase == "pending" {
                let mut g = model.state.lock().unwrap();
                g.drop_answer.insert(key.clone());
                g.outcome_down = true;
            }
            let first = socket_send(&h, body.clone(), &key).await;
            if phase == "cached" {
                first.unwrap();
            } else {
                assert_eq!(code(first), (504, "send_in_doubt".into()));
            }
            let original = model
                .state
                .lock()
                .unwrap()
                .accepted
                .get(&key)
                .cloned()
                .expect("actual accepted POST");
            assert_eq!(requests(&seen, "/v1/dm", Some(&key)).len(), 1);
            let keys = private.join("op-sender-keys");
            let saved = private.join("cr15-saved-runtime-keys");
            let unsupported = if damage == "unsettled" {
                Some(super::super::test_sync::unsupported_under(&keys))
            } else {
                std::fs::rename(&keys, &saved).unwrap();
                if damage == "regular-file" {
                    std::fs::write(&keys, b"not a key directory").unwrap();
                } else {
                    std::os::unix::fs::symlink(private.join("cr15-missing-key-directory"), &keys)
                        .unwrap();
                }
                None
            };
            model.state.lock().unwrap().outcome_down = false;
            let outcomes_before =
                requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
            let control_before = [
                "/v1/register",
                "/v1/agent/sender-incarnation/challenge",
                ENROLL,
            ]
            .map(|path| requests(&seen, path, None).len());
            let dm_before = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == "POST" && r.path == "/v1/dm")
                .count();
            let other_origin_dm_before = h.fake.calls("POST", "/v1/dm").len();
            let recovered = socket_send(&h, body, &key).await.unwrap();
            assert_eq!(recovered["message_id"], original.as_str());
            assert_eq!(
                requests(&seen, "/v1/dm", None).len(),
                dm_before,
                "receipt recovery cannot POST under any key"
            );
            assert_eq!(
                h.fake.calls("POST", "/v1/dm").len(),
                other_origin_dm_before,
                "receipt recovery cannot fall back to original origin"
            );
            assert_eq!(
                requests(&seen, "/v1/dm", Some(&key)).len(),
                1,
                "no resend with unusable keys"
            );
            assert_eq!(
                requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
                outcomes_before + usize::from(phase == "pending"),
                "cached receipt is local; Pending asks only the original outcome"
            );
            assert_eq!(
                [
                    "/v1/register",
                    "/v1/agent/sender-incarnation/challenge",
                    ENROLL,
                ]
                .map(|path| requests(&seen, path, None).len()),
                control_before,
                "no registration or binding"
            );
            let fresh_key = format!("cr15-fresh-{damage}-{phase}");
            let fresh =
                socket_send(&h, json!({"to":"alice","text":"must not sign"}), &fresh_key).await;
            assert!(
                fresh.is_err(),
                "a fresh send still needs usable settled keys"
            );
            assert!(requests(&seen, "/v1/dm", Some(&fresh_key)).is_empty());
            assert_eq!(
                seen.lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.method == "POST" && r.path == "/v1/dm")
                    .count(),
                dm_before,
                "unusable keys cannot cause a same-origin DM under any key or proof mode"
            );
            assert_eq!(
                h.fake.calls("POST", "/v1/dm").len(),
                other_origin_dm_before,
                "no accidental DM to the separate original fixture"
            );
            assert!(!model
                .state
                .lock()
                .unwrap()
                .accepted
                .contains_key(&fresh_key));
            assert_eq!(
                [
                    "/v1/register",
                    "/v1/agent/sender-incarnation/challenge",
                    ENROLL,
                ]
                .map(|path| requests(&seen, path, None).len()),
                control_before,
                "fresh failure cannot bind either"
            );
            drop(unsupported);
            if damage != "unsettled" {
                std::fs::remove_file(&keys).unwrap();
                std::fs::rename(&saved, &keys).unwrap();
            }
            socket_send(
                &h,
                json!({"to":"alice","text":"usable keys restored"}),
                &fresh_key,
            )
            .await
            .unwrap();
            assert_eq!(
                requests(&seen, "/v1/dm", Some(&fresh_key)).len(),
                1,
                "restored fresh-send control"
            );
            h.stop().await;
        }
    }
}

// 3510: the later plain403 does not disprove an earlier ambiguous acceptance.
#[tokio::test]
async fn a_plain_403_after_ambiguity_queries_the_original_and_never_invents_fresh_success() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_plain_403_after_ambiguity_queries_the_original_and_never_invents_fresh_success"
    )) {
        return;
    }
    let (h, model, _private, seen, _agent, _fake) = gate_over_https_with_reply_driver(true).await;
    let key = "cr15-ambiguous-403";
    let body = json!({"to":"alice","text":"accepted before plain403"});
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert(key.into());
        g.outcome_down = true;
    }
    assert_eq!(
        code(socket_send(&h, body.clone(), key).await),
        (504, "send_in_doubt".into())
    );
    let original = model.state.lock().unwrap().accepted[key].clone();
    let original_post = requests(&seen, "/v1/dm", Some(key));
    assert_eq!(
        original_post.len(),
        1,
        "original acceptance preceded all retries"
    );
    let register_attempts_before = requests(&seen, "/v1/register", None).len();
    model.state.lock().unwrap().forbid.insert(key.into());
    let outcomes_before = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
    let second_start = seen.lock().unwrap().len();
    assert_eq!(
        code(socket_send(&h, body.clone(), key).await),
        (504, "send_in_doubt".into())
    );
    let second_calls = seen.lock().unwrap()[second_start..].to_vec();
    let retry_posts = second_calls
        .iter()
        .enumerate()
        .filter(|(_, r)| {
            r.method == "POST" && r.path == "/v1/dm" && r.header("Idempotency-Key") == Some(key)
        })
        .collect::<Vec<_>>();
    let original_lookups = second_calls
        .iter()
        .enumerate()
        .filter(|(_, r)| r.method == "POST" && r.path == "/v1/agent/sender-incarnation/outcome")
        .collect::<Vec<_>>();
    assert_eq!(
        retry_posts.len(),
        1,
        "second call actually retries the original keyed POST"
    );
    assert_eq!(
        original_lookups.len(),
        1,
        "second call looks up exactly one original outcome"
    );
    assert!(
        retry_posts[0].0 < original_lookups[0].0,
        "the plain403 retry precedes outcome recovery"
    );
    let lookup: Value = serde_json::from_slice(&original_lookups[0].1.body).unwrap();
    assert_eq!(
        lookup["request_key"], key,
        "recovery uses the original request key"
    );
    assert_eq!(requests(&seen, "/v1/dm", Some(key)).len(), 2);
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
        outcomes_before + 1,
        "unresolved later403 still asks outcome and keeps Pending"
    );
    model.state.lock().unwrap().outcome_down = false;
    let recovered = socket_send(&h, body, key).await.unwrap();
    assert_eq!(recovered["message_id"], original.as_str());
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
        outcomes_before + 2
    );
    let retried = requests(&seen, "/v1/dm", Some(key));
    assert_eq!(
        retried.len(),
        3,
        "one accepted original, two plain403 attempts"
    );
    for post in retried {
        assert_eq!(post.body, original_post[0].body);
        for header in [
            "Idempotency-Key",
            "Relay-Sender-Proof",
            "Relay-Sender-Incarnation",
        ] {
            assert!(
                post.header(header) == original_post[0].header(header),
                "same frozen {header}"
            );
        }
    }
    let fresh_key = "cr15-fresh-403";
    model.state.lock().unwrap().forbid.insert(fresh_key.into());
    let outcomes = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
    assert_eq!(
        code(socket_send(&h, json!({"to":"alice","text":"fresh refused"}), fresh_key).await),
        (504, "send_in_doubt".into())
    );
    assert_eq!(requests(&seen, "/v1/dm", Some(fresh_key)).len(), 1);
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
        outcomes,
        "a first plain403 has no prior ambiguity to look up"
    );
    assert!(!model.state.lock().unwrap().accepted.contains_key(fresh_key));
    assert_eq!(
        requests(&seen, "/v1/register", None).len(),
        register_attempts_before,
        "plain403 never attempts registration, including refused attempts"
    );
    h.stop().await;
}

// 3582: A dispatched, B verified after renewal, but B only recovers during
// preparation. A's attempted-send flag must not make that B receipt metadata.
#[tokio::test]
async fn renewed_route_preparation_recovery_omits_reply_metadata_but_a_real_b_send_keeps_it() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "renewed_route_preparation_recovery_omits_reply_metadata_but_a_real_b_send_keeps_it"
    )) {
        return;
    }
    let (h, model, _private, seen, agent, _fake) = gate_over_https_with_reply_driver(true).await;
    let parent = "4932";
    let key = "cr15-route-recovery";
    h.core
        .store
        .update_current(|s| record_private_dm_route(s, &agent, parent))
        .unwrap();
    seed_unclaimed(&h, &agent, parent);
    let changed = Arc::new(AtomicBool::new(false));
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert(key.into());
        g.expire_on_accept = true;
        let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
        let owner = agent.clone();
        let witness = changed.clone();
        g.on_register = Some(Box::new(move || {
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
                    route.peer_address = Some("alice@cr15-laptop".into());
                })
                .unwrap();
            witness.store(true, Ordering::SeqCst);
        }));
    }
    let enrollments_before = requests(&seen, ENROLL, None).len();
    let received = socket_send(
        &h,
        json!({"to":"alice","reply_to":parent,"text":"recover A"}),
        key,
    )
    .await
    .unwrap();
    assert!(
        changed.load(Ordering::SeqCst),
        "B installed during the actual registration renewal"
    );
    assert_eq!(
        received["message_id"],
        model.state.lock().unwrap().accepted[key]
    );
    assert!(
        received.get("reply").is_none(),
        "cached recovery did not dispatch under renewed B"
    );
    assert_eq!(
        requests(&seen, "/v1/messages/4932/replies", Some(key)).len(),
        1,
        "only A was posted"
    );
    assert_eq!(
        requests(&seen, ENROLL, None).len(),
        enrollments_before,
        "new bearer was not bound for original recovery"
    );
    assert_eq!(requests(&seen, "/v1/register", None).len(), 1);
    let renewed = format!("Bearer {}", gate_token_of(&h));
    assert!(
        requests(&seen, "/v1/dm/conversations", None)
            .iter()
            .any(|r| r.method == "GET" && r.header("Authorization") == Some(renewed.as_str())),
        "B was actually verified with renewed bearer"
    );
    model.state.lock().unwrap().on_register = None;
    let fresh_parent = "4933";
    h.core
        .store
        .update_current(|s| {
            record_private_dm_route(s, &agent, fresh_parent);
            s.reply_routes
                .as_mut()
                .unwrap()
                .iter_mut()
                .find(|r| r.agent_id == agent && r.message_id == fresh_parent)
                .unwrap()
                .peer_address = Some("alice@cr15-laptop".into());
        })
        .unwrap();
    seed_unclaimed(&h, &agent, fresh_parent);
    let fresh = socket_send(
        &h,
        json!({"to":"alice","reply_to":fresh_parent,"text":"actual B send"}),
        "cr15-real-b",
    )
    .await
    .unwrap();
    assert_eq!(
        requests(&seen, "/v1/messages/4933/replies", Some("cr15-real-b")).len(),
        1
    );
    assert_eq!(
        fresh["reply"]["recipient_checked"], true,
        "real renewed B send retains metadata"
    );
    assert_eq!(fresh["reply"]["parent"], fresh_parent);
    assert_eq!(fresh["reply"]["channel_id"], format!("dmch_{PRIVATE_PAIR}"));
    h.stop().await;
}

/// Namespaced fault cleanup on unwind; not a process-global environment toggle.
struct Cr15SettleCleanup(std::path::PathBuf);
impl Drop for Cr15SettleCleanup {
    fn drop(&mut self) {
        crate::relay::delivery::claim_save_failures::arm_settle(&self.0, false);
    }
}

// 3467: create the terminal memo from actual HTTP, then let a different
// store handle prune its row. Memo-only cleanup may settle, never send/extract.
#[tokio::test]
async fn an_orphan_terminal_memo_settles_after_external_history_pruning_without_http_or_extraction()
{
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "an_orphan_terminal_memo_settles_after_external_history_pruning_without_http_or_extraction"
    )) {
        return;
    }
    use crate::relay::delivery::{claim_save_failures, policy::MessageRef};
    use support::op_sender_tls as tls;
    let holder: Arc<Mutex<Option<std::sync::Weak<crate::relay::daemon::Core>>>> = Arc::default();
    let fault = holder.clone();
    let posts = Arc::new(AtomicUsize::new(0));
    let count = posts.clone();
    let parent = "4934";
    let (h, agent, _private, seen, _fake) = opted_in_with_reply_driver(false, Box::new(move |r| {
        if r.method == "POST" && r.path == "/v1/messages/4934/replies" {
            count.fetch_add(1, Ordering::SeqCst);
            let core = fault.lock().unwrap().as_ref().unwrap().upgrade().unwrap();
            claim_save_failures::arm_settle(&core.store.path(), true);
            return tls::ok(json!({"id":"500000000000000134", "agent_id":"fixture", "agent_name":"codex-api", "text":"terminal CR15", "blocks":null, "created_at":"2026-12-02T00:00:00Z"}));
        }
        tls::enrollment(r)
    }), Some((parent, "terminal CR15")), true).await;
    *holder.lock().unwrap() = Some(Arc::downgrade(&h.core));
    let path = h.core.store.path().to_path_buf();
    let _fault_cleanup = Cr15SettleCleanup(path.clone());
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
    seed_unclaimed(&h, &agent, parent);
    h.injector
        .answers
        .lock()
        .unwrap()
        .insert(MessageRef::of(parent), "terminal CR15".into());
    h.core.check_replies().await;
    assert_eq!(
        posts.load(Ordering::SeqCst),
        1,
        "real accepted automatic POST"
    );
    assert_eq!(requests(&seen, "/v1/messages/4934/replies", None).len(), 1);
    assert!(
        h.core.activity_list(None).iter().any(|a| {
            a.outcome == crate::relay::delivery::DeliveryOutcome::Answered
                && a.preview == "terminal CR15"
        }),
        "actual automatic reply completed before history pruning"
    );
    let memo = h.core.store.read(|s| {
        assert!(s.automatic_reply_attempts.is_none());
        assert_eq!(s.automatic_reply_releases.0.len(), 1);
        let memo = s.automatic_reply_releases.0[0].clone();
        assert!(memo.visible);
        memo
    });
    let reads = h.injector.answer_reads.lock().unwrap().len();
    let other = crate::relay::store::StoreHandle::open(h.core.store.path(), "test");
    other
        .update_current(|s| {
            assert!(
                s.automatic_reply_releases.0.is_empty(),
                "local memo is not another handle's authority"
            );
            let template = s
                .replies
                .iter()
                .flatten()
                .find(|r| r.message_id == parent)
                .unwrap()
                .clone();
            for n in 0..=crate::relay::store::REMEMBERED_REPLIES {
                let mut row = template.clone();
                row.message_id = format!("cr15-completed-{n}");
                row.destination = crate::relay::store::Destination::thread(&row.message_id);
                row.claimed = Some(true);
                s.replies.as_mut().unwrap().push(row);
            }
            s.prune_replies();
            assert!(!s.replies.iter().flatten().any(|r| r.message_id == parent));
        })
        .unwrap();
    h.core.check_replies().await;
    assert!(!h
        .core
        .store
        .read(|s| s.replies.iter().flatten().any(|r| r.message_id == parent)));
    assert_eq!(
        h.core
            .store
            .read(|s| s.automatic_reply_releases.0[0].attempt.nonce.clone()),
        memo.attempt.nonce
    );
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    assert_eq!(
        requests(&seen, "/v1/messages/4934/replies", None).len(),
        1,
        "not even a rejected repeat POST"
    );
    assert_eq!(h.injector.answer_reads.lock().unwrap().len(), reads);
    claim_save_failures::arm_settle(&path, false);
    h.core.check_replies().await;
    assert!(
        h.core
            .store
            .read(|s| s.automatic_reply_releases.0.is_empty()),
        "orphan memo settled without needing its row"
    );
    h.core.check_replies().await;
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    assert_eq!(requests(&seen, "/v1/messages/4934/replies", None).len(), 1);
    assert_eq!(h.injector.answer_reads.lock().unwrap().len(), reads);
    *holder.lock().unwrap() = None;
    h.stop().await;
}

// 3482: in-process retirement remains cleanup-only until its directory
// settlement succeeds. This does not simulate a restart, crash or power loss.
#[tokio::test]
async fn failed_unsent_retirement_settlement_blocks_same_process_reuse_until_settled() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "failed_unsent_retirement_settlement_blocks_same_process_reuse_until_settled"
    )) {
        return;
    }
    use crate::relay::delivery::{claim_save_failures, policy::MessageRef};
    use crate::relay::store::AutomaticReplyAttempt;
    use support::op_sender_tls as tls;
    let posts = Arc::new(AtomicUsize::new(0));
    let count = posts.clone();
    let parent = "4935";
    let (h, agent, _private, seen, _fake) = opted_in_with_reply_driver(false, Box::new(move |r| {
        if r.method == "POST" && r.path == "/v1/messages/4935/replies" {
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            assert_eq!(body["text"], "fresh after CR15 cancellation");
            count.fetch_add(1, Ordering::SeqCst);
            return tls::ok(json!({"id":"500000000000000135", "agent_id":"fixture", "agent_name":"codex-api", "text":"fresh after CR15 cancellation", "blocks":null, "created_at":"2026-12-02T00:00:00Z"}));
        }
        tls::enrollment(r)
    }), Some((parent, "fresh after CR15 cancellation")), true).await;
    seed_unclaimed(&h, &agent, parent);
    let path = h.core.store.path().to_path_buf();
    let _fault_cleanup = Cr15SettleCleanup(path.clone());
    h.core
        .store
        .update_current(|s| {
            let owner = s
                .registrations
                .iter_mut()
                .find(|r| r.agent_id == agent)
                .unwrap();
            owner.reply_with_final_answer = Some(false);
            let owner = owner.clone();
            let row = s
                .replies
                .as_mut()
                .unwrap()
                .iter_mut()
                .find(|r| r.message_id == parent)
                .unwrap();
            row.claimed = Some(true);
            s.automatic_reply_attempts = Some(vec![AutomaticReplyAttempt {
                agent_id: agent.clone(),
                sender_agent_id: agent.clone(),
                message_id: parent.into(),
                nonce: "cr15-cancelled-unsent".into(),
                invocation_id: owner.spawn.as_ref().map(|s| s.invocation_id.clone()),
                base_url: owner.base_url,
                target: owner.target,
                destination: row.destination.clone(),
                text: "cancelled OLD body".into(),
                request_key: format!("desktop-reply-{agent}-{parent}"),
                may_have_sent: false,
            }]);
        })
        .unwrap();
    let reads = h.injector.answer_reads.lock().unwrap().len();
    claim_save_failures::arm_settle(&path, true);
    h.core.check_replies().await;
    assert!(h.core.store.read(|s| s.automatic_reply_attempts.is_none()));
    assert_eq!(h.core.store.read(|s| s.automatic_reply_releases.0.len()), 1);
    assert!(h
        .core
        .store
        .read(|s| s.automatic_reply_releases.0[0].visible));
    assert_eq!(posts.load(Ordering::SeqCst), 0);
    assert!(
        requests(&seen, "/v1/messages/4935/replies", None).is_empty(),
        "retirement never attempts the old POST"
    );
    assert_eq!(h.injector.answer_reads.lock().unwrap().len(), reads);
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
    seed_unclaimed(&h, &agent, parent);
    h.injector.answers.lock().unwrap().insert(
        MessageRef::of(parent),
        "fresh after CR15 cancellation".into(),
    );
    h.core.check_replies().await;
    assert_eq!(
        posts.load(Ordering::SeqCst),
        0,
        "policy re-enable cannot bypass unsettled retirement"
    );
    assert!(
        requests(&seen, "/v1/messages/4935/replies", None).is_empty(),
        "no rejected replay hidden by the responder"
    );
    assert_eq!(h.injector.answer_reads.lock().unwrap().len(), reads);
    assert_eq!(
        h.core
            .store
            .read(|s| s.automatic_reply_releases.0[0].attempt.nonce.clone()),
        "cr15-cancelled-unsent"
    );
    claim_save_failures::arm_settle(&path, false);
    h.core.check_replies().await;
    assert!(h
        .core
        .store
        .read(|s| s.automatic_reply_releases.0.is_empty()));
    assert_eq!(
        posts.load(Ordering::SeqCst),
        0,
        "settlement pass does not send"
    );
    assert!(requests(&seen, "/v1/messages/4935/replies", None).is_empty());
    assert_eq!(h.injector.answer_reads.lock().unwrap().len(), reads);
    h.core.check_replies().await;
    assert_eq!(
        posts.load(Ordering::SeqCst),
        1,
        "later fresh pass sends once"
    );
    let actual = requests(&seen, "/v1/messages/4935/replies", None);
    assert_eq!(actual.len(), 1);
    assert_eq!(
        serde_json::from_slice::<Value>(&actual[0].body).unwrap()["text"],
        "fresh after CR15 cancellation"
    );
    assert!(h.injector.answer_reads.lock().unwrap().len() > reads);
    assert!(h.core.activity_list(None).iter().any(|a| a.outcome
        == crate::relay::delivery::DeliveryOutcome::Answered
        && a.preview == "fresh after CR15 cancellation"));
    h.stop().await;
}

#[tokio::test]
async fn unkeyed_opted_in_admission_failures_do_not_offer_a_nonexistent_recovery_key() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "unkeyed_opted_in_admission_failures_do_not_offer_a_nonexistent_recovery_key"
    )) {
        return;
    }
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
    h.fake.seed_agent("alice", "agent", json!({}));
    let actor = h
        .core
        .store
        .read(|s| s.registration_named("codex-api").unwrap().agent_id.clone());
    let store_path = h.core.store.path();
    let private = store_path.parent().unwrap();
    let states = super::super::SenderStates::new(private);
    states
        .set_approved_ref(&actor, Some("approved-but-not-enrolled"))
        .unwrap();
    let state_path = private
        .join("op-sender-state")
        .join(format!("{actor}.json"));
    let valid = std::fs::read(&state_path).unwrap();
    for phase in ["busy", "unreadable"] {
        let guard = if phase == "busy" {
            Some(states.lock(&actor).unwrap())
        } else {
            None
        };
        if phase == "unreadable" {
            std::fs::write(&state_path, b"invalid sender state").unwrap();
        }
        let posts = h.fake.calls("POST", "/v1/dm").len();
        let op_rpcs = h
            .fake
            .requests()
            .iter()
            .filter(|r| r.path.contains("/sender-incarnation/"))
            .count();
        let (status, answer) =
            cr15_unkeyed_socket_send(&h, json!({"to":"alice","text":"unkeyed refused"})).await;
        let expected = if phase == "busy" {
            (409, "sender_proof_busy")
        } else {
            (503, "save_failed")
        };
        assert_eq!(
            (status, answer["error"]["code"].as_str().unwrap()),
            expected
        );
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.contains("This unkeyed admission did not send"));
        assert!(!message.contains("Idempotency-Key") && !message.contains("same key"));
        // The same local fault with an actual caller key must retain the
        // existing unknown-prior-delivery classification, not borrow the
        // unkeyed diagnostic or pretend it knows the journal's contents.
        let keyed = socket_send(
            &h,
            json!({"to":"alice","text":"keyed refused"}),
            "admission-unknown-key",
        )
        .await
        .unwrap_err();
        assert_eq!((keyed.status, keyed.code.as_str()), (504, "send_in_doubt"));
        assert!(keyed.message.contains("same Idempotency-Key"));
        assert_eq!(h.fake.calls("POST", "/v1/dm").len(), posts);
        assert_eq!(
            h.fake
                .requests()
                .iter()
                .filter(|r| r.path.contains("/sender-incarnation/"))
                .count(),
            op_rpcs
        );
        drop(guard);
        if phase == "unreadable" {
            std::fs::write(&state_path, &valid).unwrap();
            states.settle().unwrap();
        }
    }
    let (status, answer) =
        cr15_unkeyed_socket_send(&h, json!({"to":"alice","text":"healthy but unkeyed"})).await;
    assert_eq!(
        (status, answer["error"]["code"].as_str()),
        (400, Some("idempotency_key_required"))
    );
    let guidance = answer["error"]["message"].as_str().unwrap();
    assert!(guidance.contains("send --idempotency-key") && guidance.contains("idempotency_key"));
    assert!(guidance.contains("same key") && guidance.contains("exact recipient, parent and text"));
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    h.stop().await;
}
