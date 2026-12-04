//! Actual session-socket prior ordinary-key and channel deadline controls.
use super::*;

#[tokio::test]
async fn prior_ordinary_keyed_reply_privacy_refusal_never_recommends_a_new_message() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "prior_ordinary_keyed_reply_privacy_refusal_never_recommends_a_new_message"
    )) {
        return;
    }
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    // Real delivery must receive the injector's reply capability before Core
    // records an allowed private parent; do not synthesize route authority.
    *h.injector.hint.lock().unwrap() = Some("[reply: curl relay]".into());
    let (delivery, parent) = h
        .fake
        .send_private_dm("alice", "codex-api", "ordinary reply parent");
    eventually("private delivery acked", || {
        h.fake.delivery_state(&delivery).map(|d| d.state).as_deref() == Some("acked")
    })
    .await;
    let registration = h
        .core
        .store
        .read(|s| s.registration_named("codex-api").unwrap().clone());
    let route = h
        .core
        .reply_route_current(&registration, &parent)
        .unwrap()
        .expect("actual hinted private delivery must record its parent route");
    assert!(h.core.reply_parents("codex-api").contains(&parent));
    assert_eq!(route.kind.as_deref(), Some("dm"));
    assert_eq!(
        route.peer_id.as_deref(),
        Some(h.fake.agent("alice").unwrap().id.as_str())
    );
    assert!(
        matches!(
            route.binding(&crate::relay::links::Endpoint::Name("alice".into())),
            crate::relay::store::ReplyBinding::DirectCandidate { .. }
        ),
        "actual recorded route, not test-written authorization, must reach privacy verification"
    );
    let body = json!({"to":"alice","reply_to":parent,"text":"original ordinary reply"});
    let key = "ordinary-reply-before-opt-in";
    let first = socket_send(&h, body.clone(), key).await.unwrap();
    assert!(id_of(&first["message_id"]).is_some());
    let actor = h
        .core
        .store
        .read(|s| s.registration_named("codex-api").unwrap().agent_id.clone());
    let store_path = h.core.store.path();
    let private = store_path.parent().unwrap();
    let states = super::super::SenderStates::new(private);
    let outbox = super::super::journal::Outbox::new(private);
    assert!(!outbox.has_entry(&actor, key).unwrap());
    states
        .set_approved_ref(&actor, Some("approved-but-not-enrolled"))
        .unwrap();
    h.fake.set_api_error(
        "GET /v1/dm/conversations",
        Some((503, "fixture_unavailable")),
    );
    let path = format!("/v1/messages/{parent}/replies");
    let before = h.fake.calls("POST", &path).len();
    assert_eq!(before, 1, "ordinary original really posted before opt-in");
    let refused = socket_send(&h, body, key).await.unwrap_err();
    assert_eq!(
        (refused.status, refused.code.as_str()),
        (409, "reply_target_unverified")
    );
    assert!(refused.message.contains("This attempt did not send"));
    assert!(refused.message.contains("Earlier delivery") && refused.message.contains("same key"));
    assert!(
        !refused.message.contains("new message")
            && !refused.message.contains("without \"reply_to\"")
    );
    assert!(!refused
        .message
        .to_ascii_lowercase()
        .contains("nothing was sent"));
    assert_eq!(h.fake.calls("POST", &path).len(), before);
    assert!(!outbox.has_entry(&actor, key).unwrap());
    assert!(states.load(&actor).unwrap().pending.is_none());
    h.stop().await;
}

#[tokio::test]
async fn keyed_channel_retry_timeout_after_ordinary_admission_preserves_the_original_uncertainty() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "keyed_channel_retry_timeout_after_ordinary_admission_preserves_the_original_uncertainty"
    )) {
        return;
    }
    use crate::relay::outbound::channels::prewrite_test_hold;
    for keyed in [false, true] {
        let mut h = Harness::start().await;
        h.register(IN_CODEX, json!({"name":"codex-api"})).await;
        h.fake.seed_agent("alice", "agent", json!({}));
        let parent = socket_send(
            &h,
            json!({"to":"alice","text":"channel route fixture"}),
            "ordinary-channel-parent",
        )
        .await
        .unwrap()["message_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let actor = h
            .core
            .store
            .read(|s| s.registration_named("codex-api").unwrap().agent_id.clone());
        let route = crate::relay::outbound::channels::thread_route("swarm", &parent);
        h.core
            .store
            .update_current(|s| {
                s.reply_routes
                    .get_or_insert_with(Vec::new)
                    .push(crate::relay::store::ReplyRoute {
                        agent_id: actor,
                        message_id: route,
                        ..Default::default()
                    })
            })
            .unwrap();
        let body =
            json!({"channel":"swarm","thread_id":parent,"text":"fixed ordinary channel reply"});
        let key = "ordinary-channel-retry-timeout";
        let path = format!("/v1/messages/{parent}/replies");
        if keyed {
            let first = socket_send(&h, body.clone(), key).await.unwrap();
            assert!(id_of(&first["message_id"]).is_some());
            assert_eq!(h.fake.calls("POST", &path).len(), 1);
        }
        let controlled_deadline =
            keyed.then(|| crate::relay::outbound::send_trace::control_test_expiry(key));
        let store_path = h.core.store.path();
        let (hold, entered) = prewrite_test_hold::arm(&store_path);
        let before = h.fake.calls("POST", &path).len();
        if keyed {
            let sending = socket_send(&h, body.clone(), key);
            let arrival = async {
                let reached =
                    crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), entered)
                        .await;
                // Expire only after the actual prewrite boundary (or after a
                // failed bounded arrival, to release the owned request).
                controlled_deadline.as_ref().unwrap().expire();
                reached
            };
            let (result, arrival) = tokio::join!(sending, arrival);
            drop(hold);
            let error = result.unwrap_err();
            assert!(
                matches!(arrival, Ok(Ok(()))),
                "actual channel admission completed before the held prewrite timeout"
            );
            assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
            assert!(error.message.contains("Idempotency-Key") && error.message.contains("same key"),
                "pre-Writing uncertainty must identify the caller's original key and require its reuse");
            assert!(!error
                .message
                .to_ascii_lowercase()
                .contains("nothing was sent"));
            assert_eq!(
                h.fake.calls("POST", &path).len(),
                before,
                "retry timed out before any second POST"
            );
        } else {
            let text = body.to_string();
            let raw = format!("POST /send HTTP/1.1\r\nHost: relay\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}", text.len());
            let sending = http(&h.relay_socket, raw.as_bytes());
            tokio::pin!(sending);
            let arrival =
                crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), entered);
            tokio::pin!(arrival);
            let (reached, completed) = tokio::select! {
                arrived = &mut arrival => (matches!(arrived, Ok(Ok(()))), None),
                result = &mut sending => (false, Some(result)),
            };
            drop(hold);
            let (status, result) = match completed {
                Some(result) => result,
                None => sending.await,
            };
            assert!(reached);
            assert_eq!(
                status, 200,
                "released ordinary unkeyed send remains healthy"
            );
            assert_eq!(result["ok"], true);
            let posts = h.fake.calls("POST", &path);
            assert_eq!(posts.len(), before + 1);
            assert!(posts.last().unwrap().idempotency_key.is_none());
        }
        // A released prewrite hold is not proof its continuation finished.
        // Join the actual daemon's admitted connections/writers, retaining the
        // fake until after the final all-key effect count can be inspected.
        h.core.request_shutdown();
        h.settle_runner().await;
        let after_settlement = h.fake.calls("POST", &path).len();
        h.stop().await;
        assert_eq!(after_settlement, before + usize::from(!keyed),
            "no late retry POST after real shutdown settlement; ordinary keyless positive still sends once");
    }
}

#[tokio::test]
async fn a_keyed_ordinary_claim_storage_failure_preserves_prior_delivery_uncertainty() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "a_keyed_ordinary_claim_storage_failure_preserves_prior_delivery_uncertainty"
    )) {
        return;
    }
    use crate::relay::delivery::claim_save_failures;
    struct Disarm(std::path::PathBuf);
    impl Drop for Disarm {
        fn drop(&mut self) {
            claim_save_failures::arm(&self.0, false);
        }
    }
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let body = json!({"to":"alice","text":"same ordinary request"});
    let key = "ordinary-before-claim-fault";
    let original = socket_send(&h, body.clone(), key).await.unwrap();
    assert!(id_of(&original["message_id"]).is_some());
    let before = h.fake.calls("POST", "/v1/dm").len();
    assert_eq!(before, 1, "original ordinary request actually accepted");
    let path = h.core.store.path();
    claim_save_failures::arm(&path, true);
    let disarm = Disarm(path);
    let error = socket_send(&h, body.clone(), key).await.unwrap_err();
    assert_eq!((error.status, error.code.as_str()), (500, "save_failed"));
    assert!(error.message.contains("This attempt did not start a send"));
    assert!(error
        .message
        .contains("Prior use of this Idempotency-Key may have delivered"));
    assert!(error
        .message
        .contains("preserve the exact same key, recipient, parent and text for any retry"));
    assert!(error.message.contains("Earlier delivery remains uncertain"));
    assert!(!error.message.contains("nothing was sent") && !error.message.contains("recover it"));
    assert_eq!(
        h.fake.calls("POST", "/v1/dm").len(),
        before,
        "no retry POST after failed claim"
    );
    let text = body.to_string();
    let raw=format!("POST /send HTTP/1.1\r\nHost: relay\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",text.len());
    let (status, result) = http(&h.relay_socket, raw.as_bytes()).await;
    assert_eq!(status, 500);
    assert_eq!(result["error"]["code"], "save_failed");
    let message = result["error"]["message"].as_str().unwrap();
    assert!(message.contains("This attempt did not start a send"));
    assert!(message
        .contains("If an earlier attempt used an Idempotency-Key, its delivery remains uncertain"));
    assert!(message.contains("preserve the same key, recipient, parent and text for any retry"));
    assert!(!message.contains("nothing was sent") && !message.contains("recover it"));
    assert_eq!(h.fake.calls("POST", "/v1/dm").len(), before);
    drop(disarm);
    h.stop().await;
}
