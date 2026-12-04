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

#[tokio::test]
async fn n41_channel_history_finishes_before_the_final_reply_route_authorization() {
    use crate::relay::daemon::lifecycle_probe::within;
    use crate::relay::outbound::channels::prewrite_test_hold;
    use crate::relay::store::ordinary_fallbacks::{History, Prior, Scope};
    let Some(child_home) = super::super::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n41_channel_history_finishes_before_the_final_reply_route_authorization"
        ),
        Duration::from_secs(60),
    ) else {
        return;
    };
    super::super::fifo_test_child::loading(&child_home);
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    h.fake.seed_channel("swarm", &["alice", "codex-api"]);
    let (delivery, parent) = h.fake.queue(
        "codex-api",
        "message",
        Some("ch_swarm"),
        "alice",
        "channel route boundary",
    );
    eventually(
        "actual channel delivery settled before route-removal control",
        || {
            h.fake
                .delivery_state(&delivery)
                .map(|item| item.state)
                .as_deref()
                == Some("acked")
        },
    )
    .await;
    let registration = h
        .core
        .store
        .read(|store| store.registration_named("codex-api").unwrap().clone());
    let actor = registration.agent_id;
    let route = crate::relay::outbound::channels::thread_route("swarm", &parent);
    let key = "channel-history-route-boundary";
    let text = "same frozen channel reply";
    let operation = json!({"channel_thread_reply":{"channel":"swarm","thread":parent,"text":text}});
    let scope = Scope::for_send(&actor, &registration.base_url, key, &operation).unwrap();
    let mut history = History::default();
    let initial = history.begin(scope, false).unwrap().unwrap();
    history.not_written(&initial).unwrap();
    assert_eq!(history.prior(&actor, key), Ok(Prior::KnownUnsent));
    h.core
        .store
        .update_current(|store| {
            store.record_reply_route(&actor, &route);
            store.ordinary_fallback_history = Some(history.clone());
        })
        .unwrap();
    let store_path = h.core.store.path();
    let (hold, entered) = prewrite_test_hold::arm(&store_path);
    let post_path = format!("/v1/messages/{parent}/replies");
    let sending = within(
        Duration::from_secs(15),
        socket_send(
            &h,
            json!({"channel":"swarm","thread_id":parent,"text":text}),
            key,
        ),
    );
    let removal = async {
        let arrived = within(Duration::from_secs(5), entered).await;
        let decision = if matches!(arrived, Ok(Ok(()))) {
            // update_current reloads disk under the real file lock. Inspect
            // the new generation before removing the exact allowed route;
            // this same Core handle also publishes the removal to its cache.
            Some(h.core.store.update_current(|store| {
                let changed = store.ordinary_fallback_history.as_ref() != Some(&history);
                let possible = store
                    .ordinary_fallback_history
                    .as_ref()
                    .is_some_and(|value| value.prior(&actor, key) == Ok(Prior::PossiblySent));
                let allowed = store.reply_route(&actor, &route).is_some();
                store.forget_reply_route(&actor, &route);
                (changed, possible, allowed)
            }))
        } else {
            None
        };
        drop(hold); // release on every bounded arrival/Store outcome
        (arrived, decision)
    };
    let (result, (arrived, decision)) = tokio::join!(sending, removal);
    let recorded = h.fake.call_recorder();
    h.stop().await; // settle the actual connection/writers before asserting
    assert!(
        matches!(arrived, Ok(Ok(()))),
        "actual channel prewrite hold reached"
    );
    assert!(
        matches!(decision, Some(Ok((true, true, true)))),
        "own history Start was saved before hold and exact route existed before fresh removal"
    );
    let error = result
        .expect("actual socket request settled after hold release")
        .unwrap_err();
    assert_eq!(
        (error.status, error.code.as_str()),
        (403, "reply_target_not_allowed")
    );
    assert!(
        recorded("POST", &post_path).is_empty(),
        "no reply POST after route removal"
    );
    assert!(
        recorded("POST", "/v1/dm").is_empty(),
        "no alternate DM send"
    );
    super::super::fifo_test_child::complete(&child_home);
}

#[tokio::test]
async fn n49_channel_control_route_changes_refuse_before_history_and_before_writing() {
    use crate::relay::daemon::lifecycle_probe::within;
    use crate::relay::outbound::channels::{prewrite_test_hold, RENEWAL_WAITS};
    use crate::relay::store::ordinary_fallbacks::{History, Prior, Scope};
    use crate::relay::store::StoreHandle;
    let Some(child_home) = super::super::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n49_channel_control_route_changes_refuse_before_history_and_before_writing"
        ),
        Duration::from_secs(120),
    ) else {
        return;
    };
    super::super::fifo_test_child::loading(&child_home);
    for after_history in [false, true] {
        for change_control in [false, true] {
            for older_possible in [false, true] {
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
                h.fake.seed_channel("swarm", &["alice", "codex-api"]);
                let (delivery, parent) = h.fake.queue(
                    "codex-api",
                    "message",
                    Some("ch_swarm"),
                    "alice",
                    "control route parent",
                );
                let store_path = h.core.store.path();
                let key = "channel-control-route-fixture";
                let text = "same captured channel reply";
                let post_path = format!("/v1/messages/{parent}/replies");
                let mut original = None;
                let mut seeded = None;
                let mut during = None;
                let mut response = None;
                let mut expected_auth = None;
                let scenario: Result<(), &'static str> = async {
                    within(Duration::from_secs(8), async {
                        loop {
                            if h.fake.delivery_state(&delivery).map(|d| d.state).as_deref()
                                == Some("acked")
                            {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .map_err(|_| "actual delivered parent did not ACK")?;
                    if !matches!(
                        within(Duration::from_secs(5), h.core.deliveries_stopped()).await,
                        Ok(true)
                    ) {
                        return Err("actual parent route writer did not settle");
                    }
                    let (registration, token) = h
                        .core
                        .store
                        .try_read_current(|s| s.credential_named("codex-api"))
                        .map_err(|_| "fresh credential read failed")?
                        .ok_or("actual sender credential missing")?;
                    if registration.gate.is_none() {
                        return Err(
                            "actual Gate registration required for captured renewal boundary",
                        );
                    }
                    expected_auth = Some(format!("Bearer {}", token.expose()));
                    let actor = registration.agent_id.clone();
                    let route = crate::relay::outbound::channels::thread_route("swarm", &parent);
                    let operation = json!({"channel_thread_reply":{
                        "channel":"swarm", "thread":parent, "text":text
                    }});
                    let scope = Scope::for_send(&actor, &registration.base_url, key, &operation)
                        .map_err(|_| "fixture history scope failed")?;
                    let mut history = History::default();
                    let old = history
                        .begin(scope, false)
                        .map_err(|_| "fixture history Start failed")?
                        .ok_or("fixture history Start missing")?;
                    if !older_possible {
                        history
                            .not_written(&old)
                            .map_err(|_| "fixture NoWrite failed")?;
                    }
                    h.core
                        .store
                        .update_current(|s| {
                            s.record_reply_route(&actor, &route);
                            s.ordinary_fallback_history = Some(history);
                        })
                        .map_err(|_| "fixture history save failed")?;
                    original = Some(registration);
                    seeded = Some(
                        h.core
                            .store
                            .try_read_current(|s| s.ordinary_fallback_history.clone())
                            .map_err(|_| "seeded history physical read failed")?
                            .ok_or("seeded history missing")?,
                    );
                    // The real Gate renewal lock is reached after authorize_sender
                    // captures registration. The other boundary follows its own
                    // durable Start and precedes the final deciding owner read.
                    let mut renewal = if after_history {
                        None
                    } else {
                        Some(h.core.gate_locks.get("codex-api").lock_owned().await)
                    };
                    let (mut hold, entered) = if after_history {
                        let (hold, entered) = prewrite_test_hold::arm(&store_path);
                        (Some(hold), Some(entered))
                    } else {
                        (None, None)
                    };
                    let sending = within(
                        Duration::from_secs(15),
                        socket_send(
                            &h,
                            json!({"channel":"swarm", "thread_id":parent, "text":text}),
                            key,
                        ),
                    );
                    let changing = async {
                        let reached = if let Some(entered) = entered {
                            matches!(within(Duration::from_secs(5), entered).await, Ok(Ok(())))
                        } else {
                            within(Duration::from_secs(5), async {
                                loop {
                                    let reached =
                                        RENEWAL_WAITS.lock().unwrap().contains(&store_path);
                                    if reached {
                                        break;
                                    }
                                    tokio::task::yield_now().await;
                                }
                            })
                            .await
                            .is_ok()
                        };
                        let edited: Result<_, &'static str> = if reached {
                            let other =
                                StoreHandle::open(store_path.clone(), &h.core.machine_prefix);
                            other
                                .update_current(|s| {
                                    let captured_history = s.ordinary_fallback_history.clone();
                                    let current =
                                        s.registrations.iter_mut().find(|r| r.name == "codex-api");
                                    let edited = if let Some(current) = current {
                                        if change_control {
                                            current.control_url =
                                                Some("https://control-changed.invalid".into());
                                        }
                                        true
                                    } else {
                                        false
                                    };
                                    (captured_history, edited)
                                })
                                .map_err(|_| "independent current Store edit failed")
                        } else {
                            Err("actual captured boundary not reached")
                        };
                        // Release on every arrival/edit outcome before propagating
                        // a failure, so the actual socket/writer can always settle.
                        drop(hold.take());
                        drop(renewal.take());
                        edited
                    };
                    let (result, edit) = tokio::join!(sending, changing);
                    response = Some(result);
                    let (observed, edited) = edit?;
                    if !edited {
                        return Err("current sender absent at exact edit boundary");
                    }
                    during = Some(observed.ok_or("boundary history missing")?);
                    Ok(())
                }
                .await;
                let settled =
                    within(Duration::from_secs(5), h.core.blocking_writes_stopped()).await;
                let final_state = h.core.store.try_read_current(|s| {
                    (
                        s.registration_named("codex-api").cloned(),
                        s.ordinary_fallback_history.clone(),
                    )
                });
                let recorded = h.fake.call_recorder();
                h.stop().await;
                // Every assertion follows held-request settlement and consuming
                // daemon cleanup; no assertion can detach an owned background send.
                assert!(
                    scenario.is_ok(),
                    "controlled channel setup/arrival/edit failed: {scenario:?}"
                );
                assert!(matches!(settled, Ok(true)), "actual Store workers settled");
                let (actual_registration, actual_history) = final_state.unwrap();
                let mut expected_registration = original.unwrap();
                if change_control {
                    expected_registration.control_url =
                        Some("https://control-changed.invalid".into());
                }
                let actor = expected_registration.agent_id.clone();
                assert!(actual_registration.as_ref() == Some(&expected_registration),
                    "only the intended Control route changed; captured actor/origin/key/token route stays fixed");
                let before = seeded.unwrap();
                let observed = during.unwrap();
                let after = actual_history.unwrap();
                let events = |history: &History| -> Vec<Value> {
                    serde_json::to_value(history).unwrap()["records"]
                        .as_object()
                        .unwrap()
                        .values()
                        .flat_map(|v| v.as_array().unwrap().iter().cloned())
                        .collect()
                };
                let before_events = events(&before);
                let observed_events = events(&observed);
                if after_history {
                    assert_eq!(
                        observed_events.len(),
                        before_events.len() + 1,
                        "own Start must already be durable at the post-history hold"
                    );
                    assert!(before_events
                        .iter()
                        .all(|old| observed_events.contains(old)));
                } else {
                    assert!(
                        observed == before,
                        "captured renewal wait precedes any new Start"
                    );
                }
                let outcome = response
                    .unwrap()
                    .expect("released actual socket request settled");
                let posts = recorded("POST", &post_path);
                if change_control {
                    let error = outcome.unwrap_err();
                    assert_eq!(
                        (error.status, error.code.as_str()),
                        (403, "reply_target_not_allowed")
                    );
                    assert!(
                        error.message.contains("Earlier delivery")
                            && error.message.contains("same key")
                            && error.message.contains("recipient, parent and text")
                    );
                    assert!(
                        posts.is_empty(),
                        "changed Control route cannot supply channel admission"
                    );
                    if after_history {
                        let own: Vec<_> = observed_events
                            .iter()
                            .filter(|e| !before_events.contains(e))
                            .cloned()
                            .collect();
                        assert_eq!(own.len(), 1);
                        assert_eq!(own[0]["notWritten"], false);
                        let mut closed = own[0].clone();
                        closed["notWritten"] = json!(true);
                        let mut expected = observed_events;
                        expected.push(closed);
                        assert_eq!(
                            events(&after),
                            expected,
                            "only the actual newly captured generation receives NoWrite"
                        );
                    } else {
                        assert!(after == before, "first fence refusal saves no new Start");
                    }
                    assert_eq!(
                        after.prior(&actor, key),
                        Ok(if older_possible {
                            Prior::PossiblySent
                        } else {
                            Prior::KnownUnsent
                        })
                    );
                } else {
                    let reply = outcome.expect("unchanged actual owner remains admitted");
                    assert!(id_of(&reply["message_id"]).is_some());
                    assert_eq!(posts.len(), 1, "unchanged route writes exactly one reply");
                    assert!(
                        posts[0].authorization.as_ref() == expected_auth.as_ref(),
                        "reply uses the actual captured actor bearer"
                    );
                    assert!(posts[0].idempotency_key.as_deref() == Some(key));
                    assert_eq!(posts[0].body, json!({"text":text}));
                    if after_history {
                        assert!(after == observed, "success leaves its Start uncertain");
                    } else {
                        let after_events = events(&after);
                        assert_eq!(after_events.len(), before_events.len() + 1);
                        assert!(before_events.iter().all(|old| after_events.contains(old)));
                        assert_eq!(
                            after_events
                                .iter()
                                .filter(|e| !before_events.contains(e))
                                .next()
                                .unwrap()["notWritten"],
                            false
                        );
                    }
                    assert_eq!(after.prior(&actor, key), Ok(Prior::PossiblySent));
                }
                assert!(
                    recorded("POST", "/v1/dm").is_empty(),
                    "no alternate DM send"
                );
            }
        }
    }
    super::super::fifo_test_child::complete(&child_home);
}
