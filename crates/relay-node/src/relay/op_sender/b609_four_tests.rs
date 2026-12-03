//! Credential release and resend-authority regressions across independent state changes.
use super::*;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicBool, Ordering};

#[tokio::test]
async fn b609_ended_launch_adopts_other_handle_owed_work_and_keeps_unreadable_store_closed() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "b609_ended_launch_adopts_other_handle_owed_work_and_keeps_unreadable_store_closed"
    )) {
        return;
    }
    use crate::relay::store::{
        AutomaticReplyAttempt, Destination, GateEnrolment, LaunchGate, Reply, SpawnOrigin,
    };
    use support::op_sender_tls as tls;
    for phase in ["queued", "unsent", "malformed", "settled"] {
        let (h, agent, _private, seen, _fake) = opted_in_with_reply_driver(
            false,
            Box::new(|r| {
                if r.method == "DELETE" && r.path == "/v1/agent" {
                    tls::ok(json!({}))
                } else {
                    tls::enrollment(r)
                }
            }),
            None,
            true,
        )
        .await;
        let invocation = "b609-held-launch";
        let (origin, stored_token) = h.core.store.read(|s| {
            let (r, t) = s.credential_named("codex-api").unwrap();
            (r.base_url, t)
        });
        let held_token = crate::relay::workspace::Secret::new("rg_distinct_volatile_launch_only");
        assert!(
            held_token != stored_token,
            "wire deletion must distinguish launch from stored credential"
        );
        h.core
            .store
            .update_current(|s| {
                let r = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.agent_id == agent)
                    .unwrap();
                r.reply_with_final_answer = Some(true);
                r.spawn = Some(serde_json::from_value::<SpawnOrigin>(json!({
                "nodeID":"fixture-node", "nodeName":"fixture-host", "invocationID":invocation,
                "harness":"codex", "gateLaunch":true
            })).unwrap());
            })
            .unwrap();
        h.core.store.launch_gates(|g| {
            g.0.insert(
                "codex-api".into(),
                LaunchGate {
                    invocation_id: invocation.into(),
                    gate_url: origin.clone(),
                    agent_id: agent.clone(),
                    token: held_token.clone(),
                    gate: GateEnrolment {
                        recovery: None,
                        expires_at: "2099-01-01T00:00:00Z".into(),
                        renew_at: "2098-01-01T00:00:00Z".into(),
                    },
                },
            );
        });
        assert!(
            !h.core.store.read(|s| s.owes_automatic_reply(&agent)),
            "Core initially caches no owed work"
        );
        let path = h.core.store.path().to_path_buf();
        let good_bytes = std::fs::read(&path).unwrap();
        let other = crate::relay::store::StoreHandle::open(path.clone(), "test");
        if matches!(phase, "queued" | "unsent") {
            other
                .update_current(|s| {
                    let owner = s
                        .registrations
                        .iter()
                        .find(|r| r.agent_id == agent)
                        .unwrap()
                        .clone();
                    s.replies = Some(vec![Reply {
                        agent_id: agent.clone(),
                        message_id: "4951".into(),
                        destination: Destination::thread("4951"),
                        claimed: (phase == "unsent").then_some(true),
                        sender_name: Some("alice".into()),
                        sender_address: None,
                        channel_id: None,
                        routing_version: Some(1),
                    }]);
                    if phase == "unsent" {
                        s.automatic_reply_attempts = Some(vec![AutomaticReplyAttempt {
                            agent_id: agent.clone(),
                            message_id: "4951".into(),
                            nonce: "b609-owned-unsent".into(),
                            sender_agent_id: agent.clone(),
                            invocation_id: Some(invocation.into()),
                            base_url: origin.clone(),
                            target: owner.target,
                            destination: Destination::thread("4951"),
                            text: "owed fixture answer".into(),
                            request_key: "b609-owned-key".into(),
                            may_have_sent: false,
                        }]);
                    }
                    assert!(s.owes_automatic_reply(&agent));
                })
                .unwrap();
            assert!(
                !h.core.store.read(|s| s.owes_automatic_reply(&agent)),
                "old Core snapshot is genuinely stale"
            );
        } else if phase == "malformed" {
            std::fs::write(&path, b"malformed test-owned Core store").unwrap();
        } else {
            other
                .update_current(|s| s.auto_activate = Some(true))
                .unwrap();
        }
        h.core
            .release_ended_launch_gate("codex-api", invocation, &agent)
            .await;
        let deletes = || {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == "DELETE" && r.path == "/v1/agent")
                .count()
        };
        if phase != "settled" {
            h.core.store.launch_gates(|g| {
                let held = g.0.get("codex-api").expect("held launch retained");
                assert_eq!(held.invocation_id, invocation);
                assert_eq!(held.agent_id, agent);
                assert_eq!(held.gate_url, origin);
                assert!(
                    held.token == held_token,
                    "same held token, without printing it"
                );
            });
            assert_eq!(
                deletes(),
                0,
                "new owed work or adoption failure never releases the only token"
            );
            if phase == "malformed" {
                // Explicit fixture repair, not stale-cache reconstruction by Core.
                std::fs::write(&path, &good_bytes).unwrap();
            } else {
                assert!(
                    h.core.store.read(|s| s.owes_automatic_reply(&agent)),
                    "release adopted the fresh owed snapshot"
                );
                other
                    .update_current(|s| {
                        s.automatic_reply_attempts = None;
                        s.replies.as_mut().unwrap()[0].claimed = Some(true);
                        assert!(!s.owes_automatic_reply(&agent));
                    })
                    .unwrap();
                assert!(
                    h.core.store.read(|s| s.owes_automatic_reply(&agent)),
                    "completion is stale until the next release adopts it"
                );
            }
            h.core
                .release_ended_launch_gate("codex-api", invocation, &agent)
                .await;
        }
        assert!(!h.core.store.launch_gates(|g| g.0.contains_key("codex-api")));
        assert_eq!(
            deletes(),
            1,
            "settled/readable no-owed control releases exactly once"
        );
        let deletion = seen
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.method == "DELETE" && r.path == "/v1/agent")
            .cloned()
            .unwrap();
        let expected_bearer = format!("Bearer {}", held_token.expose());
        assert!(
            deletion.header("Authorization") == Some(expected_bearer.as_str()),
            "the held launch credential performs deletion"
        );

        h.core
            .release_ended_launch_gate("codex-api", invocation, &agent)
            .await;
        assert_eq!(deletes(), 1);
        h.stop().await;
    }
}

#[tokio::test]
async fn b609_unchanged_bearer_pending_key_loss_is_outcome_only_and_restoration_is_a_new_attempt() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "b609_unchanged_bearer_pending_key_loss_is_outcome_only_and_restoration_is_a_new_attempt"
    )) {
        return;
    }
    use super::super::KeyStore;
    for (damage, outcome) in [
        ("missing", "accepted"),
        ("wrong", "accepted"),
        ("unreadable", "accepted"),
        ("missing", "missing"),
        ("wrong", "deleted"),
        ("unreadable", "unavailable"),
    ] {
        let (h, model, private, seen, agent, _fake) = gate_over_https_with_reply_driver(true).await;
        let key = format!("b609-key-{damage}-{outcome}");
        let body = json!({"to":"alice","text":"frozen b609 key journey"});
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
        assert_eq!(
            original.is_some(),
            accepted,
            "outcome does not invent an original"
        );
        let first = requests(&seen, "/v1/dm", Some(&key));
        assert_eq!(first.len(), 1);
        let state_before = sender_state(&private, &agent);
        let current_token = gate_token_of(&h);
        assert_eq!(
            state_before.bound_bearer_sha256,
            Some(sha256_hex(&current_token)),
            "bearer binding is unchanged"
        );
        let key_path = private
            .join("op-sender-keys")
            .join(format!("{agent}.pkcs8"));
        let saved_key = std::fs::read(&key_path).unwrap();
        match damage {
            "missing" => std::fs::remove_file(&key_path).unwrap(),
            "wrong" => {
                let keys = KeyStore::new(&private);
                keys.remove(&agent).unwrap();
                let replacement = keys.create(&agent).unwrap();
                assert_ne!(
                    replacement.public_key(),
                    state_before
                        .incarnation
                        .as_ref()
                        .unwrap()
                        .runtime_public_key
                );
            }
            _ => {
                std::fs::remove_file(&key_path).unwrap();
                std::fs::create_dir(&key_path).unwrap();
            }
        }
        {
            let mut g = model.state.lock().unwrap();
            g.forbid.remove(&key);
            g.outcome_down = outcome == "unavailable";
            if outcome == "deleted" {
                g.deleted_originals.insert(key.clone());
            }
        }
        let control_before = [
            "/v1/register",
            "/v1/agent/sender-incarnation/challenge",
            ENROLL,
        ]
        .map(|p| requests(&seen, p, None).len());
        let outcomes = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
        let all_posts_before = requests(&seen, "/v1/dm", None).len();
        let old_origin_posts_before = h.fake.calls("POST", "/v1/dm").len();
        let result = socket_send(&h, body.clone(), &key).await;
        if outcome == "accepted" {
            assert_eq!(
                result.unwrap()["message_id"],
                original.as_ref().unwrap().as_str()
            );
            let count = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
            assert_eq!(
                socket_send(&h, body.clone(), &key).await.unwrap()["message_id"],
                original.as_ref().unwrap().as_str()
            );
            assert_eq!(
                requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
                count,
                "cached acceptance also ignores unusable keys"
            );
        } else if outcome == "deleted" {
            assert_eq!(code(result), (410, "sender_original_unavailable".into()));
        } else {
            assert_eq!(code(result), (504, "send_in_doubt".into()));
        }
        assert_eq!(
            requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
            outcomes + 1
        );
        assert_eq!(
            requests(&seen, "/v1/dm", Some(&key)).len(),
            1,
            "no resend with unchanged bearer but unusable key"
        );
        assert_eq!(
            requests(&seen, "/v1/dm", None).len(),
            all_posts_before,
            "receipt recovery never emits any DM key at current origin"
        );
        assert_eq!(
            h.fake.calls("POST", "/v1/dm").len(),
            old_origin_posts_before,
            "receipt recovery never emits an unsigned DM at old origin"
        );
        let fresh_key = format!("b609-fresh-{damage}-{outcome}");
        assert!(socket_send(
            &h,
            json!({"to":"alice","text":"fresh key control"}),
            &fresh_key
        )
        .await
        .is_err());
        assert!(requests(&seen, "/v1/dm", Some(&fresh_key)).is_empty());
        assert_eq!(
            requests(&seen, "/v1/dm", None).len(),
            all_posts_before,
            "fresh refusal cannot hide a DM under a different key"
        );
        assert_eq!(
            h.fake.calls("POST", "/v1/dm").len(),
            old_origin_posts_before,
            "fresh refusal cannot hide a DM at the old origin"
        );
        assert_eq!(
            [
                "/v1/register",
                "/v1/agent/sender-incarnation/challenge",
                ENROLL
            ]
            .map(|p| requests(&seen, p, None).len()),
            control_before,
            "no key recreation by binding/renewal"
        );
        if damage == "missing" {
            assert!(!key_path.exists(), "send did not mint a key");
        } else if damage == "unreadable" {
            assert!(key_path.is_dir());
        } else {
            assert_ne!(std::fs::read(&key_path).unwrap(), saved_key);
        }
        if damage == "unreadable" {
            std::fs::remove_dir(&key_path).unwrap();
        }
        std::fs::write(&key_path, &saved_key).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        KeyStore::new(&private).settle().unwrap();
        model.state.lock().unwrap().outcome_down = false;
        if !accepted {
            socket_send(&h, body, &key).await.unwrap();
            let posts = requests(&seen, "/v1/dm", Some(&key));
            assert_eq!(posts.len(), 2, "a separate restored-key caller may resend");
            assert_eq!(posts[0].body, posts[1].body);
            for header in [
                "Idempotency-Key",
                "Relay-Sender-Proof",
                "Relay-Sender-Incarnation",
            ] {
                assert!(
                    posts[0].header(header) == posts[1].header(header),
                    "same frozen {header}"
                );
            }
        }
        socket_send(
            &h,
            json!({"to":"alice","text":"fresh key control"}),
            &fresh_key,
        )
        .await
        .unwrap();
        assert_eq!(requests(&seen, "/v1/dm", Some(&fresh_key)).len(), 1);
        h.stop().await;
    }
}

fn b609_key_sync(dir: &std::path::Path) -> std::io::Result<()> {
    if dir.join("b609-deny-only-this-keystore-sync").exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "test-owned key settlement refusal",
        ));
    }
    super::super::sync_dir(dir)
}

#[tokio::test]
async fn b609_split_ready_rechecks_same_guard_retirement_and_never_upgrades_a_denied_snapshot() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "b609_split_ready_rechecks_same_guard_retirement_and_never_upgrades_a_denied_snapshot"
    )) {
        return;
    }
    use super::super::{
        http::Client,
        journal::{Outbox, Prepared},
        KeyStore, Operation, SenderStates,
    };
    use support::op_sender_tls as tls;
    for phase in [
        "current",
        "retire-missing",
        "retire-accepted",
        "retire-deleted",
        "restore-denied",
        "custom-sync-denied",
    ] {
        let accepted: Arc<Mutex<Option<tls::AcceptedOperation>>> = Arc::default();
        let original = accepted.clone();
        let public_key: Arc<Mutex<Option<String>>> = Arc::default();
        let public = public_key.clone();
        let lost = Arc::new(AtomicBool::new(matches!(
            phase,
            "retire-accepted" | "retire-deleted"
        )));
        let drop_answer = lost.clone();
        let down = Arc::new(AtomicBool::new(matches!(
            phase,
            "retire-accepted" | "retire-deleted"
        )));
        let unavailable = down.clone();
        let deleted = phase == "retire-deleted";
        let fake = tls::start(Box::new(move |r| {
            assert!(r.header("Authorization") == Some("Bearer at_split_fixture"));
            if r.path == ENROLL {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                *public.lock().unwrap() = body["runtime_public_key"].as_str().map(str::to_string);
                let (status, response) = tls::enrollment(r).unwrap();
                let mut response: Value = serde_json::from_str(&response).unwrap();
                if body["operation"] == "retire" {
                    response["data"]["retired"] = true.into();
                }
                return Some((status, response.to_string()));
            }
            if r.path == "/v1/dm" {
                let record = tls::AcceptedOperation::from_verified_send(
                    r,
                    public.lock().unwrap().as_deref().unwrap(),
                    "500000000000000164",
                )
                .expect("real signed original");
                let mut prior = original.lock().unwrap();
                if let Some(old) = prior.as_ref() {
                    assert_eq!(old, &record);
                } else {
                    *prior = Some(record);
                }
                if drop_answer.swap(false, Ordering::SeqCst) {
                    return None;
                }
                return tls::ok(json!({"id":"500000000000000164"}));
            }
            if r.path == "/v1/agent/sender-incarnation/outcome" {
                assert_eq!(r.method, "POST");
                if unavailable.load(Ordering::SeqCst) {
                    return tls::fail(503, "unavailable");
                }
                let lookup: Value = serde_json::from_slice(&r.body).unwrap();
                return match original.lock().unwrap().as_ref() {
                    Some(old) if old.matches_lookup(&lookup) => {
                        if deleted {
                            tls::fail(410, "sender_original_unavailable")
                        } else {
                            tls::ok(
                                json!({"status":"accepted","message_id":old.message_id,"outcome":{"id":old.message_id}}),
                            )
                        }
                    }
                    None => tls::ok(json!({"status":"missing"})),
                    _ => tls::fail(409, "sender_incarnation_conflict"),
                };
            }
            tls::enrollment(r)
        }));
        let url = fake.url.clone();
        let seen = fake.seen.clone();
        tokio::task::spawn_blocking(move || {
            let folder = tempfile::tempdir().unwrap();
            let agent = "b609-split-actor";
            // Public split APIs may use distinct state/key/journal namespaces.
            // Dispatch must preserve these exact objects and custom SyncDir.
            let key_folder = tempfile::tempdir().unwrap();
            let journal_folder = tempfile::tempdir().unwrap();
            let states = SenderStates::new(folder.path());
            let keys = KeyStore::with_sync(key_folder.path(), b609_key_sync);
            states
                .set_approved_ref(agent, Some("approved-tls"))
                .unwrap();
            let client = Client::new(&url, "at_split_fixture").unwrap();
            super::super::run(&states, &keys, agent, Operation::Enroll, &client).unwrap();
            let owner = states.lock(agent).unwrap();
            let outbox = Outbox::new(journal_folder.path());
            let body = json!({"to":"alice","text":"split guard journey"});
            let prepare = || {
                outbox
                    .prepare_locked(
                        &states,
                        &keys,
                        agent,
                        "/v1/dm",
                        &body,
                        "b609-split-key",
                        &client,
                        &owner,
                    )
                    .unwrap()
            };
            let mut ready = prepare();
            assert!(matches!(
                &ready,
                Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                    still_bound: true,
                    ..
                })
            ));
            let mut initial_callbacks = 0;
            if matches!(phase, "retire-accepted" | "retire-deleted") {
                assert!(outbox
                    .dispatch_with(ready, &client, &mut || {
                        initial_callbacks += 1;
                        Ok(())
                    })
                    .is_err());
                assert_eq!(initial_callbacks, 1);
                assert_eq!(requests(&seen, "/v1/dm", Some("b609-split-key")).len(), 1);
                assert!(
                    accepted.lock().unwrap().is_some(),
                    "first POST really accepted"
                );
                ready = prepare();
                assert!(matches!(
                    &ready,
                    Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                        still_bound: true,
                        ..
                    })
                ));
            }
            if phase.starts_with("retire-") {
                assert!(super::super::run_locked(
                    &states,
                    &keys,
                    agent,
                    Operation::Retire,
                    &client,
                    &owner
                )
                .unwrap()
                .is_none());
                assert!(states.load(agent).unwrap().incarnation.is_none());
                assert!(keys.load(agent).unwrap().is_none());
                let retire_requests = requests(&seen, ENROLL, None)
                    .into_iter()
                    .filter(|r| {
                        serde_json::from_slice::<Value>(&r.body).unwrap()["operation"] == "retire"
                    })
                    .count();
                assert_eq!(
                    retire_requests, 1,
                    "actual retirement HTTP ran under the retained guard"
                );
                down.store(false, Ordering::SeqCst);
            } else if phase == "restore-denied" {
                drop(ready);
                let state_path = folder
                    .path()
                    .join("op-sender-state")
                    .join(format!("{agent}.json"));
                let saved: Value =
                    serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
                let mut changed = saved.clone();
                changed["approved_enrollment_ref"] = "different-approval".into();
                // Fixture writer already holds this exact guard; public setter
                // would reacquire it. Preserve all other original record bytes.
                let save = |value: &Value| {
                    std::fs::write(&state_path, serde_json::to_vec(value).unwrap()).unwrap();
                    std::fs::File::open(&state_path)
                        .unwrap()
                        .sync_all()
                        .unwrap();
                    states.settle().unwrap();
                };
                save(&changed);
                ready = prepare();
                assert!(matches!(
                    &ready,
                    Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                        still_bound: false,
                        ..
                    })
                ));
                save(&saved);
                assert_eq!(
                    states
                        .load(agent)
                        .unwrap()
                        .approved_enrollment_ref
                        .as_deref(),
                    Some("approved-tls")
                );
            }
            let sync_marker = key_folder
                .path()
                .join("op-sender-keys")
                .join("b609-deny-only-this-keystore-sync");
            if phase == "custom-sync-denied" {
                std::fs::write(&sync_marker, b"deny").unwrap();
            }
            let posts_before = requests(&seen, "/v1/dm", Some("b609-split-key")).len();
            let outcomes_before =
                requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
            let mut callbacks = 0;
            let result = outbox.dispatch_with(ready, &client, &mut || {
                callbacks += 1;
                Ok(())
            });
            if phase == "current" {
                assert_eq!(callbacks, 1);
                assert_eq!(result.unwrap().message_id, "500000000000000164");
                assert_eq!(requests(&seen, "/v1/dm", Some("b609-split-key")).len(), 1);
            } else {
                assert_eq!(
                    callbacks, 0,
                    "late retirement/earlier denial cannot reach local claim callback"
                );
                assert_eq!(
                    requests(&seen, "/v1/dm", Some("b609-split-key")).len(),
                    posts_before
                );
                assert_eq!(
                    requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
                    outcomes_before + 1
                );
                if phase == "retire-accepted" {
                    assert_eq!(result.unwrap().message_id, "500000000000000164");
                    let recovery_network = seen.lock().unwrap().len();
                    let recovery_outcomes =
                        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
                    let recovery_posts = requests(&seen, "/v1/dm", None).len();
                    let cached = prepare();
                    assert_eq!(
                        outbox
                            .dispatch_with(cached, &client, &mut || {
                                callbacks += 1;
                                Ok(())
                            })
                            .unwrap()
                            .message_id,
                        "500000000000000164"
                    );
                    assert_eq!(
                        callbacks, 0,
                        "cached result remains independent of removed key"
                    );
                    assert_eq!(
                        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
                        recovery_outcomes
                    );
                    assert_eq!(requests(&seen, "/v1/dm", None).len(), recovery_posts);
                    assert_eq!(
                        seen.lock().unwrap().len(),
                        recovery_network,
                        "cached dispatch makes no HTTP request under any key"
                    );
                } else if phase == "retire-deleted" {
                    assert!(matches!(
                        result,
                        Err(super::super::http::SendError::OriginalUnavailable)
                    ));
                } else {
                    assert!(result.is_err(), "missing original cannot become success");
                }
                if matches!(phase, "restore-denied" | "custom-sync-denied") {
                    if phase == "custom-sync-denied" {
                        std::fs::remove_file(&sync_marker).unwrap();
                    }
                    let fresh = prepare();
                    assert!(matches!(
                        &fresh,
                        Prepared::Ready(crate::relay::op_sender::journal::ReadyState {
                            still_bound: true,
                            ..
                        })
                    ));
                    outbox
                        .dispatch_with(fresh, &client, &mut || {
                            callbacks += 1;
                            Ok(())
                        })
                        .unwrap();
                    assert_eq!(
                        callbacks, 1,
                        "new preparation can assess restored authority"
                    );
                    assert_eq!(
                        requests(&seen, "/v1/dm", Some("b609-split-key")).len(),
                        posts_before + 1
                    );
                }
            }
            drop(owner);
        })
        .await
        .unwrap();
        drop(fake);
    }
}

struct B609ClaimFaultCleanup(std::path::PathBuf);
impl Drop for B609ClaimFaultCleanup {
    fn drop(&mut self) {
        crate::relay::delivery::claim_save_failures::arm(&self.0, false);
    }
}

#[tokio::test]
async fn b609_same_socket_call_cannot_restore_denied_approval_through_outcome_401() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "b609_same_socket_call_cannot_restore_denied_approval_through_outcome_401"
    )) {
        return;
    }
    use super::super::{journal::Outbox, SenderStates};
    use crate::relay::delivery::claim_save_failures;
    let (h, model, private, seen, agent, _fake) = gate_over_https_with_reply_driver(true).await;
    let parent = "4953";
    let key = "b609-sticky-denial";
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
    let body = json!({"to":"alice","text":"A Pending then B denied"});
    let _claim_cleanup = B609ClaimFaultCleanup(h.core.store.path().to_path_buf());
    claim_save_failures::arm(&h.core.store.path(), true);
    let first = socket_send(&h, body.clone(), key).await;
    claim_save_failures::arm(&h.core.store.path(), false);
    assert_eq!(code(first), (503, "save_failed".into()));
    assert!(
        requests(&seen, "/v1/dm", Some(key)).is_empty(),
        "A Pending was never posted"
    );
    let pending = Outbox::new(&private)
        .pending_plan(&agent, key)
        .unwrap()
        .expect("actual Pending plan");
    assert_eq!(pending.3.target.as_deref(), Some(parent));
    assert_eq!(pending.4, Some(false));
    SenderStates::new(&private)
        .set_approved_ref(&agent, Some("b609-approval-B"))
        .unwrap();
    let restored = Arc::new(AtomicBool::new(false));
    {
        let dir = private.clone();
        let actor = agent.clone();
        let witness = restored.clone();
        let mut g = model.state.lock().unwrap();
        g.refuse_outcome_once = true;
        g.on_register = Some(Box::new(move || {
            SenderStates::new(&dir)
                .set_approved_ref(&actor, Some("approved-tls"))
                .unwrap();
            witness.store(true, Ordering::SeqCst);
        }));
    }
    let binds =
        ["/v1/agent/sender-incarnation/challenge", ENROLL].map(|p| requests(&seen, p, None).len());
    let outcomes = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
    let privacy = ["/v1/agent", "/v1/dm/conversations"].map(|p| requests(&seen, p, None).len());
    assert_eq!(
        code(socket_send(&h, body.clone(), key).await),
        (504, "send_in_doubt".into())
    );
    assert!(
        restored.load(Ordering::SeqCst),
        "approval A restored during actual Gate registration"
    );
    assert_eq!(requests(&seen, "/v1/register", None).len(), 1);
    assert!(
        !model.state.lock().unwrap().refuse_outcome_once,
        "the first outcome really returned401"
    );
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
        outcomes + 2
    );
    assert!(
        requests(&seen, "/v1/dm", Some(key)).is_empty(),
        "same call cannot upgrade B-denied original after A returns"
    );
    assert_eq!(
        ["/v1/agent/sender-incarnation/challenge", ENROLL].map(|p| requests(&seen, p, None).len()),
        binds,
        "no privacy binding or renewal"
    );
    assert_eq!(
        ["/v1/agent", "/v1/dm/conversations"].map(|p| requests(&seen, p, None).len()),
        privacy
    );
    assert_eq!(
        claim_of(&h, parent),
        None,
        "same call never takes its fixed answer"
    );
    assert_eq!(
        Outbox::new(&private)
            .pending_plan(&agent, key)
            .unwrap()
            .unwrap()
            .4,
        Some(false)
    );
    model.state.lock().unwrap().on_register = None;
    let sent = socket_send(&h, body, key).await.unwrap();
    assert_eq!(
        sent["message_id"],
        model.state.lock().unwrap().accepted[key]
    );
    assert_eq!(
        requests(&seen, "/v1/dm", Some(key)).len(),
        1,
        "distinct caller may freshly admit current A"
    );
    assert_eq!(claim_of(&h, parent), Some(true));
    assert_eq!(
        sender_state(&private, &agent).incarnation.unwrap().id,
        "si_tls_1"
    );
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n10_fifo_runtime_key_recovers_original_without_binding_or_resend_over_real_socket() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n10_fifo_runtime_key_recovers_original_without_binding_or_resend_over_real_socket"
    )) {
        return;
    }
    use super::super::{KeyStore, SenderStates};
    use std::io::Write as _;
    use std::os::unix::{
        ffi::OsStrExt as _,
        fs::{FileTypeExt as _, OpenOptionsExt as _},
    };
    for accepted in [true, false] {
        let (mut h, model, private, seen, actor, _fake) =
            gate_over_https_with_reply_driver(true).await;
        h._temp.disable_cleanup(true);
        struct Shutdown(Arc<crate::relay::daemon::Core>);
        impl Drop for Shutdown {
            fn drop(&mut self) {
                self.0.request_shutdown();
            }
        }
        let _shutdown = Shutdown(h.core.clone());
        let key = if accepted {
            "n10-fifo-accepted"
        } else {
            "n10-fifo-missing"
        };
        let body = json!({"to":"alice","text":"frozen FIFO original"});
        {
            let mut gate = model.state.lock().unwrap();
            if accepted {
                gate.drop_answer.insert(key.into());
                gate.outcome_down = true;
            } else {
                gate.forbid.insert(key.into());
            }
        }
        let first = socket_send(&h, body.clone(), key).await;
        let original = model.state.lock().unwrap().accepted.get(key).cloned();
        assert_eq!(code(first), (504, "send_in_doubt".into()));
        assert_eq!(
            original.is_some(),
            accepted,
            "fake accepted original is explicit"
        );
        let states = SenderStates::new(&private);
        let prior_state = states.load(&actor).unwrap();
        let key_path = private
            .join("op-sender-keys")
            .join(format!("{actor}.pkcs8"));
        let bytes = std::fs::read(&key_path).unwrap();
        std::fs::remove_file(&key_path).unwrap();
        let name = std::ffi::CString::new(key_path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let rescued = Arc::new(AtomicBool::new(false));
        let rescue = rescued.clone();
        let fifo = key_path.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        struct Watchdog {
            done: Option<std::sync::mpsc::Sender<()>>,
            task: Option<std::thread::JoinHandle<()>>,
        }
        impl Watchdog {
            fn finish(&mut self) -> bool {
                if let Some(done) = self.done.take() {
                    let _ = done.send(());
                }
                self.task.take().map_or(false, |task| task.join().is_ok())
            }
            fn rescue_and_join(&mut self) -> bool {
                drop(self.done.take());
                self.task.take().map_or(false, |task| task.join().is_ok())
            }
        }
        impl Drop for Watchdog {
            fn drop(&mut self) {
                // Disconnect is a cleanup failure boundary: rescue any blocked key
                // reader before joining; never detach it against a removed home.
                drop(self.done.take());
                if let Some(task) = self.task.take() {
                    let _ = task.join();
                }
            }
        }
        let mut watchdog = Watchdog {
            done: Some(done_tx),
            task: Some(std::thread::spawn(move || {
                if done_rx.recv_timeout(Duration::from_secs(5)).is_err() {
                    rescue.store(true, Ordering::SeqCst);
                    // O_RDWR|NONBLOCK supplies a real FIFO writer even if a reader
                    // is blocked in open. Keep it until the future path is a safe
                    // malformed regular file, then close so any read gets EOF.
                    let mut writer = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(&fifo)
                        .ok();
                    if let Some(writer) = writer.as_mut() {
                        let _ = writer.write_all(b"test rescue is not a key");
                    }
                    let _ = std::fs::remove_file(&fifo);
                    let _ = std::fs::write(&fifo, b"test rescue is not a key");
                    drop(writer);
                }
            })),
        };
        {
            let mut gate = model.state.lock().unwrap();
            gate.outcome_down = false;
            gate.forbid.remove(key);
        }
        let before_all = requests(&seen, "/v1/dm", None).len();
        let before_old_origin = h.fake.calls("POST", "/v1/dm").len();
        let before_control = [
            "/v1/register",
            "/v1/agent/sender-incarnation/challenge",
            ENROLL,
        ]
        .map(|path| requests(&seen, path, None).len());
        let before_lookup = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
        let recovered =
            tokio::time::timeout(Duration::from_secs(10), socket_send(&h, body.clone(), key)).await;
        let fresh_key = if accepted {
            "n10-fifo-fresh-accepted"
        } else {
            "n10-fifo-fresh-missing"
        };
        let fresh = tokio::time::timeout(
            Duration::from_secs(10),
            socket_send(
                &h,
                json!({"to":"alice","text":"fresh FIFO refused"}),
                fresh_key,
            ),
        )
        .await;
        let writer_health =
            tokio::time::timeout(Duration::from_secs(5), h.core.blocking_writes_stopped()).await;
        let initial_writers_settled = matches!(writer_health, Ok(true));
        let watchdog_joined = if initial_writers_settled {
            watchdog.finish()
        } else {
            watchdog.rescue_and_join()
        };
        let cleanup_health =
            tokio::time::timeout(Duration::from_secs(5), h.core.blocking_writes_stopped()).await;
        let may_restore = matches!(cleanup_health, Ok(true));
        let still_fifo = std::fs::symlink_metadata(&key_path)
            .map(|m| m.file_type().is_fifo())
            .unwrap_or(false);
        let unchanged = states.load(&actor).ok() == Some(prior_state);
        let all_after = requests(&seen, "/v1/dm", None).len();
        let old_origin_after = h.fake.calls("POST", "/v1/dm").len();
        let control_after = [
            "/v1/register",
            "/v1/agent/sender-incarnation/challenge",
            ENROLL,
        ]
        .map(|path| requests(&seen, path, None).len());
        let lookups = requests(&seen, "/v1/agent/sender-incarnation/outcome", None);
        // Restore only after real writers/watchdog have settled, before any
        // assertion. A safety rescue always fails the test, never counts as
        // outcome recovery or matching-key resend authority.
        let (restored, fresh_restored) = if may_restore {
            std::fs::remove_file(&key_path).unwrap();
            std::fs::write(&key_path, &bytes).unwrap();
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            KeyStore::new(&private).settle().unwrap();
            let restored = socket_send(&h, body.clone(), key).await;
            let fresh = socket_send(
                &h,
                json!({"to":"alice","text":"fresh FIFO refused"}),
                fresh_key,
            )
            .await;
            (Some(restored), Some(fresh))
        } else {
            (None, None)
        };
        let restored_posts = requests(&seen, "/v1/dm", Some(key));
        h.stop().await;
        assert!(
            watchdog_joined && !rescued.load(Ordering::SeqCst),
            "actual key read must not need a FIFO writer/watchdog rescue"
        );
        assert!(still_fifo && unchanged && initial_writers_settled && may_restore,
            "no key recreation/binding/state mutation while recovering; actual writers settle before restore");
        assert_eq!(
            all_after, before_all,
            "no DM under ANY key while the key is unusable"
        );
        assert_eq!(
            old_origin_after, before_old_origin,
            "no unsigned fallback at original fixture origin"
        );
        assert_eq!(
            control_after, before_control,
            "no renewal/enrollment/challenge"
        );
        assert_eq!(lookups.len(), before_lookup + 1, "one original lookup only");
        let lookup: Value = serde_json::from_slice(&lookups.last().unwrap().body).unwrap();
        assert_eq!(lookup["request_key"], key);
        let recovered = recovered.expect("real socket recovery completed without FIFO writer");
        if accepted {
            assert_eq!(recovered.unwrap()["message_id"], original.unwrap());
        } else {
            assert_eq!(code(recovered), (504, "send_in_doubt".into()));
        }
        assert!(
            matches!(fresh, Ok(Err(_))),
            "fresh send has no resend authority"
        );
        assert!(
            matches!(restored, Some(Ok(_))) && matches!(fresh_restored, Some(Ok(_))),
            "separate matching-regular-key caller controls work"
        );
        assert_eq!(restored_posts.len(), if accepted { 1 } else { 2 });
        if !accepted {
            assert_eq!(restored_posts[0].body, restored_posts[1].body);
            for name in [
                "Idempotency-Key",
                "Relay-Sender-Proof",
                "Relay-Sender-Incarnation",
            ] {
                assert_eq!(
                    restored_posts[0].header(name),
                    restored_posts[1].header(name)
                );
            }
        }
    }
}
