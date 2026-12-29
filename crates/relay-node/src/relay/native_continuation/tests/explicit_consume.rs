//! Fake-backed Core-to-HTTP evidence recovery. No real provider or Engine.
use super::*;
use crate::relay::message_pointer::DeliveredTexts;
use crate::relay::native_consumption::ReadTurn;

struct ReadSessions {
    target: Target,
    turn: Mutex<Option<ReadTurn>>,
    proof_calls: std::sync::atomic::AtomicUsize,
}
impl crate::relay::sessions::SessionDirectory for ReadSessions {
    fn sessions(&self) -> Vec<crate::relay::sessions::DiscoveredSession> {
        Vec::new()
    }
    fn caller(
        &self,
        pid: i32,
    ) -> Result<crate::relay::sessions::DiscoveredSession, crate::relay::sessions::CallerMiss> {
        if pid != 4100 {
            return Err(crate::relay::sessions::CallerMiss::NotASession);
        }
        Ok(crate::relay::sessions::DiscoveredSession {
            target: self.target.clone(),
            title: "Synthetic".into(),
            directory: None,
            updated_at_ms: None,
            host: None,
            live: true,
            holder: None,
        })
    }
    fn native_read_turn(
        &self,
        pid: i32,
        target: &Target,
        _: &str,
        _: &std::path::Path,
    ) -> Option<ReadTurn> {
        self.proof_calls.fetch_add(1, Ordering::SeqCst);
        (pid == 4100 && *target == self.target)
            .then(|| self.turn.lock().unwrap().clone())
            .flatten()
    }
}
struct NoDirect;
impl crate::relay::setup::DirectDelivery for NoDirect {
    fn delivers_directly(&self) -> bool {
        false
    }
    fn managed_value(&self) -> Option<String> {
        None
    }
    fn user_choice(&self) -> Option<String> {
        None
    }
    fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
        Err("fixture does not change settings".into())
    }
}

#[tokio::test]
async fn native_consumption_backlog_does_not_delay_later_independent_refusal() {
    held_consumption_with_later_refusal(None).await;
}

#[derive(Clone, Copy, Debug)]
enum InterveningRetry {
    AcceptanceWorkspace,
    AcceptanceAgent,
    RefusalWorkspace,
    RefusalAgent,
}

#[tokio::test]
async fn native_consumption_contended_terminal_retry_does_not_delay_another_workspace() {
    for retry in [
        InterveningRetry::AcceptanceWorkspace,
        InterveningRetry::AcceptanceAgent,
        InterveningRetry::RefusalWorkspace,
        InterveningRetry::RefusalAgent,
    ] {
        held_consumption_with_later_refusal(Some(retry)).await;
    }
}

async fn held_consumption_with_later_refusal(intervening: Option<InterveningRetry>) {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_with_poll("codex", Some(Duration::from_millis(30))).await;
    server.set_native_settlement(true);
    native.receipts.store(true, Ordering::SeqCst);
    let (id, message_id) = server.send_dm("owner", "native", "synthetic held consumption");
    delivery.id = id.clone();
    delivery.message_id = message_id;
    core.handle_native_fixture(&delivery, &registration).await;
    let binding = core
        .store
        .read(|s| s.native_reads.clone().unwrap().remove(0).binding);
    let kept = DeliveredTexts::under(&core.config.app_data_dir)
        .read(
            &registration.target.key(),
            &binding.message_ref,
            crate::relay::state::now_ms(),
        )
        .unwrap();
    let turn = ReadTurn {
        session_id: registration.target.id.clone(),
        turn_id: "consumer-turn".into(),
        call_id: "exec-fairness".into(),
        pid: 4100,
        start: 123,
    };
    let ticket = core
        .native_read_ticket(&registration, &kept, &turn)
        .unwrap();
    assert!(core
        .acknowledge_native_read(&registration, &kept, &turn, &ticket)
        .unwrap());
    let request = format!("POST /v1/deliveries/{id}/consume");
    let release = server.hold(&request);
    let polling = {
        let core = core.clone();
        tokio::spawn(async move { core.poll_once().await })
    };
    server
        .wait_for("held consumption", |server| server.held(&request) > 0)
        .await;

    let mut held_agent = None;
    let mut blocked = None;
    if let Some(retry) = intervening {
        let agent = server.seed_agent("blocked-native", "agent", json!({}));
        let mut recipient = registration.clone();
        recipient.name = agent.name.clone();
        recipient.agent_id = agent.id.clone();
        recipient.target.id = "blocked-session".into();
        recipient.missing_since = Some(chrono::Utc::now().to_rfc3339());
        let (blocked_id, message_id) =
            server.send_dm("owner", "blocked-native", "intervening retry");
        if matches!(
            retry,
            InterveningRetry::AcceptanceAgent | InterveningRetry::RefusalAgent
        ) {
            held_agent = Some(core.agent_locks.get(&recipient.name).lock_owned().await);
        }
        let acceptance = matches!(
            retry,
            InterveningRetry::AcceptanceWorkspace | InterveningRetry::AcceptanceAgent
        );
        let stage = match retry {
            InterveningRetry::AcceptanceWorkspace => {
                crate::relay::delivery::RetryCheckpoint::AcceptanceWorkspace
            }
            InterveningRetry::AcceptanceAgent => {
                crate::relay::delivery::RetryCheckpoint::AcceptanceAgent
            }
            InterveningRetry::RefusalWorkspace => {
                crate::relay::delivery::RetryCheckpoint::RefusalWorkspace
            }
            InterveningRetry::RefusalAgent => crate::relay::delivery::RetryCheckpoint::RefusalAgent,
        };
        let checkpoint = Arc::new(tokio::sync::Notify::new());
        core.delivery.lock().unwrap().retry_checkpoint =
            Some((blocked_id.clone(), stage, checkpoint.clone()));
        core.store
            .update_latest(|s| {
                s.add(recipient.clone(), Secret::new(agent.token));
                if acceptance {
                    let mut evidence = binding.accepted.clone();
                    evidence.message_id = message_id.clone();
                    evidence.session_id = recipient.target.id.clone();
                    evidence.evidence_id = "intervening-acceptance".into();
                    assert!(s.record_native_settlement(
                        crate::relay::store::PendingNativeSettlement {
                            delivery_id: blocked_id.clone(),
                            recipient_id: recipient.agent_id,
                            base_url: recipient.base_url,
                            session_id: recipient.target.id,
                            message_id,
                            acceptance: Some(evidence),
                            confirmed: false,
                            ready_to_submit: false,
                        }
                    ));
                } else {
                    s.queue_refusal(&blocked_id, &agent.id);
                }
            })
            .unwrap();
        blocked = Some((blocked_id, acceptance));
        // Enqueue unrelated work only after this retry reaches the selected
        // contended lock. Notify retains a permit if the attempt ran first.
        tokio::time::timeout(Duration::from_secs(3), checkpoint.notified())
            .await
            .unwrap();
    }

    // Different workspace: writes within one workspace intentionally share
    // a settlement lock, but its backlog must not suspend the next global pass.
    let late_server = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    late_server.seed_agent("owner", "human", json!({}));
    // Each fake server numbers IDs from one. Keep unrelated recipients
    // distinct so this test isolates scheduling rather than ID lookup.
    let mut agent = late_server.seed_agent("late-native", "agent", json!({}));
    while core
        .store
        .read(|s| s.credential_for_agent_id(&agent.id).is_some())
    {
        agent = late_server.seed_agent("late-native", "agent", json!({}));
    }
    let mut late = registration.clone();
    late.name = agent.name.clone();
    late.agent_id = agent.id.clone();
    late.target.id = "late-session".into();
    late.base_url = late_server.base_url.clone();
    // An absent session has no queue drainer: only the terminal retry pass
    // can settle this refusal, so ordinary delivery cannot mask starvation.
    late.missing_since = Some(chrono::Utc::now().to_rfc3339());
    let (late_id, _) = late_server.send_dm("owner", "late-native", "synthetic refusal");
    core.store
        .update_latest(|s| {
            s.add(late, Secret::new(agent.token));
            s.queue_refusal(&late_id, &agent.id);
        })
        .unwrap();
    let refusal = tokio::time::timeout(Duration::from_secs(3), async {
        while !late_server
            .delivery_state(&late_id)
            .is_some_and(|d| d.state == "failed")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    drop(held_agent);
    release.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), polling)
        .await
        .unwrap()
        .unwrap();
    assert!(
        refusal.is_ok(),
        "held consumption and {intervening:?} delayed a new refusal pass"
    );
    assert!(core
        .store
        .read(|s| s.native_reads.as_ref().unwrap()[0].confirmed));
    assert_eq!(native.calls.lock().unwrap().len(), 1);
    if let Some((blocked_id, acceptance)) = blocked {
        // A skipped busy row stays durable and completes on a later pass.
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                core.poll_once().await;
                let done = if acceptance {
                    core.store.read(|s| {
                        s.pending_native_settlements
                            .as_ref()
                            .unwrap()
                            .iter()
                            .any(|a| a.delivery_id == blocked_id && a.confirmed)
                    })
                } else {
                    server
                        .delivery_state(&blocked_id)
                        .is_some_and(|d| d.state == "failed")
                };
                if done {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(native.calls.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn native_consumption_stale_ack_refuses_a_replaced_recipient_from_another_handle() {
    stale_ack_after_external_write(false).await;
}

#[tokio::test]
async fn native_consumption_stale_ack_refuses_a_conflicting_binding_from_another_handle() {
    stale_ack_after_external_write(true).await;
}

async fn stale_ack_after_external_write(conflicting_binding: bool) {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    native.receipts.store(true, Ordering::SeqCst);
    let (delivery_id, message_id) = server.send_dm("owner", "native", "synthetic race input");
    delivery.id = delivery_id.clone();
    delivery.message_id = message_id;
    core.handle_native_fixture(&delivery, &registration).await;
    let binding = core
        .store
        .read(|s| s.native_reads.clone().unwrap().remove(0).binding);
    let kept = DeliveredTexts::under(&core.config.app_data_dir)
        .read(
            &registration.target.key(),
            &binding.message_ref,
            crate::relay::state::now_ms(),
        )
        .unwrap();
    let turn = ReadTurn {
        session_id: registration.target.id.clone(),
        turn_id: "consumer-turn".into(),
        call_id: "exec-stale-read".into(),
        pid: 4100,
        start: 123,
    };
    let ticket = core
        .native_read_ticket(&registration, &kept, &turn)
        .unwrap();

    // Another handle commits after the read ticket was issued. Core keeps
    // its old registration and binding until the acknowledgment transaction.
    let writer = crate::relay::store::StoreHandle::open(
        core.config
            .app_data_dir
            .join(crate::relay::app_store::STORE_FILE),
        &core.machine_prefix,
    );
    writer
        .update_latest(|store| {
            if conflicting_binding {
                store.native_reads.as_mut().unwrap()[0].binding.text_sha256 =
                    "changed-original-digest".into();
            } else {
                store
                    .registrations
                    .iter_mut()
                    .find(|r| r.target == registration.target)
                    .unwrap()
                    .agent_id = "replacement-recipient".into();
            }
        })
        .unwrap();
    assert_eq!(
        core.store
            .read(|s| s.registration_for(&registration.target).cloned()),
        Some(registration.clone())
    );
    assert!(!core
        .store
        .read(|s| s.native_reads.as_ref().unwrap()[0].conflicted));
    assert!(
        !core
            .acknowledge_native_read(&registration, &kept, &turn, &ticket)
            .unwrap(),
        "a stale snapshot must not report consume_queued after an external scope change"
    );
    assert!(core.store.read(|s| s
        .native_reads
        .as_ref()
        .unwrap()
        .iter()
        .all(|row| row.consumption.is_none())));
    writer.reload().unwrap();
    assert!(writer.read(|s| s
        .native_reads
        .as_ref()
        .unwrap()
        .iter()
        .all(|row| row.consumption.is_none())));
    core.retry_native_consumptions().await;
    assert!(server
        .calls("POST", &format!("/v1/deliveries/{delivery_id}/consume"))
        .is_empty());
    assert_eq!(native.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn native_consumption_socket_requires_separate_ack_from_same_verified_read_command() {
    use crate::relay::outbound::{Outbound, Request};
    let (home, server, core, native, registration, mut delivery, cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    native.receipts.store(true, Ordering::SeqCst);
    let (id, message_id) = server.send_dm("owner", "native", "synthetic socket input");
    delivery.id = id;
    delivery.message_id = message_id;
    core.handle_native_fixture(&delivery, &registration).await;
    let binding = core
        .store
        .read(|s| s.native_reads.clone().unwrap().remove(0).binding);
    drop(core);
    let sessions = Arc::new(ReadSessions {
        target: registration.target.clone(),
        turn: Mutex::new(None),
        proof_calls: Default::default(),
    });
    let (core, _) = Core::with_plugins(
        config(home.path()),
        Plugins {
            cloud,
            injector: native.clone(),
            sessions: sessions.clone(),
            ..Plugins::default()
        },
    );
    let outbound = Outbound::new(core.clone(), Arc::new(NoDirect));
    let uid = crate::relay::peer::current_uid();
    let legacy_ref = DeliveredTexts::under(&core.config.app_data_dir)
        .keep(
            &registration.target.key(),
            "legacy-message",
            "synthetic legacy input",
            crate::relay::state::now_ms(),
        )
        .unwrap();
    let legacy = Request {
        method: "GET".into(),
        path: "/messages".into(),
        query: vec![("ref".into(), legacy_ref)],
        ..Request::default()
    };
    assert!(outbound
        .handle(4100, uid, &legacy)
        .await
        .unwrap()
        .get("consume_ticket")
        .is_none());
    assert_eq!(
        sessions.proof_calls.load(Ordering::SeqCst),
        0,
        "a non-native read must not wait on provider proof"
    );
    let read = Request {
        method: "GET".into(),
        path: "/messages".into(),
        query: vec![("ref".into(), binding.message_ref.clone())],
        ..Request::default()
    };
    let ordinary = outbound.handle(4100, uid, &read).await.unwrap();
    assert!(ordinary.get("consume_ticket").is_none());
    let turn = ReadTurn {
        session_id: registration.target.id.clone(),
        turn_id: "consume-turn".into(),
        call_id: "exec-read".into(),
        pid: 4100,
        start: 123,
    };
    *sessions.turn.lock().unwrap() = Some(turn.clone());
    let reply = outbound.handle(4100, uid, &read).await.unwrap();
    let ticket = reply["consume_ticket"].as_str().unwrap();
    assert!(
        core.store
            .read(|s| s.native_reads.as_ref().unwrap()[0].consumption.is_none()),
        "GET alone cannot consume"
    );
    let mut ack = Request {
        method: "POST".into(),
        path: "/messages/consume".into(),
        body: serde_json::to_vec(&json!({"ref": binding.message_ref, "ticket": ticket})).unwrap(),
        ..Request::default()
    };
    assert_eq!(
        outbound.handle(4101, uid, &ack).await.unwrap_err().code,
        "not_a_relay_session"
    );
    *sessions.turn.lock().unwrap() = None;
    assert_eq!(
        outbound.handle(4100, uid, &ack).await.unwrap_err().code,
        "consume_unverified"
    );
    let mut changed = turn.clone();
    changed.turn_id = "different-turn".into();
    *sessions.turn.lock().unwrap() = Some(changed);
    assert_eq!(
        outbound.handle(4100, uid, &ack).await.unwrap_err().code,
        "consume_unverified"
    );
    *sessions.turn.lock().unwrap() = Some(turn);
    let valid_body = ack.body.clone();
    ack.body = serde_json::to_vec(
        &json!({"ref": binding.message_ref, "ticket": ticket, "session_id": "forged"}),
    )
    .unwrap();
    assert_eq!(
        outbound.handle(4100, uid, &ack).await.unwrap_err().code,
        "consume_unverified"
    );
    ack.body = valid_body;
    let blocked = BlockFixtureStore::new(
        core.config
            .app_data_dir
            .join(crate::relay::app_store::STORE_FILE),
    );
    let error = outbound.handle(4100, uid, &ack).await.unwrap_err();
    assert_eq!(
        (error.status, error.code.as_str()),
        (503, "consume_save_unavailable")
    );
    assert!(core
        .store
        .read(|s| s.native_reads.as_ref().unwrap()[0].consumption.is_none()));
    drop(blocked);
    assert_eq!(
        outbound.handle(4100, uid, &ack).await.unwrap(),
        json!({"consume_queued": true})
    );
    assert!(core
        .store
        .read(|s| s.native_reads.as_ref().unwrap()[0].consumption.is_some()));
    assert!(!core
        .store
        .read(|s| s.native_reads.as_ref().unwrap()[0].confirmed));
    assert_eq!(native.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn native_consumption_keeps_current_alias_recipient_authority() {
    consume_alias(false).await;
}

#[tokio::test]
async fn native_consumption_keeps_forwarding_alias_recipient_authority() {
    consume_alias(true).await;
}

async fn consume_alias(forwarding: bool) {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    native.receipts.store(true, Ordering::SeqCst);
    let alias = server.seed_agent("native-alias", "agent", json!({}));
    let alias_record = crate::relay::store::AgentAlias {
        owner_input_generation: None,
        name: alias.name.clone(),
        agent_id: alias.id.clone(),
        token: Secret::new(alias.token.clone()),
        registered_at: chrono::Utc::now().to_rfc3339(),
        gate: None,
    };
    core.store
        .update_latest(|s| {
            s.registrations
                .iter_mut()
                .find(|r| r.target == registration.target)
                .unwrap()
                .alias = Some(alias_record.clone())
        })
        .unwrap();
    let alias_registration = core
        .store
        .read(|s| s.credential_for_agent_id(&alias.id).unwrap().0);
    let (id, message_id) = server.send_dm("owner", &alias.name, "synthetic alias input");
    delivery.id = id.clone();
    delivery.message_id = message_id;
    core.handle_native_fixture(&delivery, &alias_registration)
        .await;
    if forwarding {
        core.store
            .update_latest(|s| {
                let r = s
                    .registrations
                    .iter_mut()
                    .find(|r| r.target == registration.target)
                    .unwrap();
                r.alias = None;
                r.retired_aliases = Some(vec![crate::relay::store::RetiredAlias {
                    alias: alias_record.clone(),
                    retired_at: chrono::Utc::now().to_rfc3339(),
                }]);
            })
            .unwrap();
    }
    let parent = core
        .store
        .read(|s| s.credential_for_agent_id(&registration.agent_id).unwrap().0);
    let binding = core
        .store
        .read(|s| s.native_reads.clone().unwrap().remove(0).binding);
    assert_eq!(binding.recipient_id, alias.id);
    let kept = DeliveredTexts::under(&core.config.app_data_dir)
        .read(
            &parent.target.key(),
            &binding.message_ref,
            crate::relay::state::now_ms(),
        )
        .unwrap();
    let turn = ReadTurn {
        session_id: parent.target.id.clone(),
        turn_id: "alias-consuming-turn".into(),
        call_id: "exec-read-alias".into(),
        pid: 4100,
        start: 123,
    };
    let ticket = core
        .native_read_ticket(&parent, &kept, &turn)
        .expect("the calling session can read its alias input");
    assert!(core
        .acknowledge_native_read(&parent, &kept, &turn, &ticket)
        .unwrap());
    let path = format!("/v1/deliveries/{id}/consume");
    core.store
        .update_latest(|s| {
            let r = s
                .registrations
                .iter_mut()
                .find(|r| r.target == parent.target)
                .unwrap();
            r.alias = None;
            r.retired_aliases = None;
        })
        .unwrap();
    core.retry_native_consumptions().await;
    assert!(
        server.calls("POST", &path).is_empty(),
        "a removed alias cannot borrow the canonical recipient credential"
    );
    core.store
        .update_latest(|s| {
            *s.registrations
                .iter_mut()
                .find(|r| r.target == parent.target)
                .unwrap() = parent.clone()
        })
        .unwrap();
    core.retry_native_consumptions().await;
    assert!(core
        .store
        .read(|s| s.native_reads.as_ref().unwrap()[0].confirmed));
    let writes = server.calls("POST", &path);
    assert_eq!(writes.len(), 1);
    assert_eq!(
        writes[0].authorization.as_deref(),
        Some(format!("Bearer {}", alias.token).as_str())
    );
    assert_eq!(native.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn native_consumption_core_recovers_lost_response_after_recipient_restart_without_reinjection(
) {
    let (home, server, core, native, mut registration, mut delivery, cloud) =
        fixture_kind("codex").await;
    // A pinned binding requires the canonical Codex session ID shape.
    registration.target.id = "00000000-0000-4000-8000-000000000011".into();
    core.store
        .update(|store| store.registrations[0] = registration.clone())
        .unwrap();
    server.set_native_settlement(true);
    native.receipts.store(true, Ordering::SeqCst);
    let (delivery_id, message_id) = server.send_dm("owner", "native", "full synthetic input");
    delivery.id = delivery_id.clone();
    delivery.message_id = message_id;
    core.handle_native_fixture(&delivery, &registration).await;
    let original = core
        .native_settlement_reservation(&registration, &delivery_id)
        .unwrap();
    assert!(original.confirmed);
    let row = core
        .store
        .read(|s| s.native_reads.clone().unwrap().remove(0));
    assert!(
        row.consumption.is_none(),
        "acceptance and cache creation must not consume"
    );
    let path = format!("/v1/deliveries/{delivery_id}/consume");
    core.retry_native_consumptions().await;
    assert!(server.calls("POST", &path).is_empty());
    let kept = DeliveredTexts::under(&core.config.app_data_dir)
        .read(
            &registration.target.key(),
            &row.binding.message_ref,
            crate::relay::state::now_ms(),
        )
        .unwrap();
    let turn = ReadTurn {
        session_id: registration.target.id.clone(),
        turn_id: "provider-later-turn".into(),
        call_id: "exec-read-fixture".into(),
        pid: 100,
        start: 1000,
    };
    let ticket = core
        .native_read_ticket(&registration, &kept, &turn)
        .unwrap();
    let mut wrong = turn.clone();
    wrong.session_id = "foreign-session".into();
    assert!(!core
        .acknowledge_native_read(&registration, &kept, &wrong, &ticket)
        .unwrap());
    assert!(!core
        .acknowledge_native_read(&registration, &kept, &turn, &"a".repeat(64))
        .unwrap());
    assert!(core
        .acknowledge_native_read(&registration, &kept, &turn, &ticket)
        .unwrap());
    let queued = core
        .store
        .read(|s| s.native_reads.clone().unwrap().remove(0));
    let event = queued.consumption.as_ref().unwrap();
    assert_eq!(
        event.evidence.turn_id,
        original.acceptance.as_ref().unwrap().turn_id
    );
    assert_eq!(event.consume_turn_id, turn.turn_id);

    // A capability or authority loss cannot trigger a consume write or ACK fallback.
    server.set_native_settlement(false);
    core.retry_native_consumptions().await;
    assert!(server.calls("POST", &path).is_empty());
    server.set_native_settlement(true);
    server.set_api_error(
        "GET /v1/deliveries/capabilities",
        Some((401, "unauthorized")),
    );
    core.retry_native_consumptions().await;
    assert!(server.calls("POST", &path).is_empty());
    server.set_api_error("GET /v1/deliveries/capabilities", None);
    *cloud.user.lock().unwrap() = Some("other-person".into());
    core.retry_native_consumptions().await;
    assert!(server.calls("POST", &path).is_empty());
    *cloud.user.lock().unwrap() = Some("person".into());

    // Server commits, but every response is lost. The durable first event
    // must stay pending locally, even if the HTTP client itself retries.
    server.drop_responses(&format!("POST {path}"), true);
    tokio::time::timeout(Duration::from_secs(30), core.retry_native_consumptions())
        .await
        .unwrap();
    let first_writes = server.calls("POST", &path);
    assert!(!first_writes.is_empty());
    assert!(!core
        .store
        .read(|s| s.native_reads.as_ref().unwrap()[0].confirmed));
    let original_body = first_writes[0].body.clone();
    drop(core);

    // Reopen the same recipient journal in a new Core. It does not need a
    // live helper/process to retry evidence that was genuinely admitted.
    server.drop_responses(&format!("POST {path}"), false);
    let mut config = config(home.path());
    let gate = crate::relay::incumbent::test_gate(&mut config, &registration);
    gate(true, 1);
    let (restarted, _) = Core::with_plugins(
        config,
        Plugins {
            cloud,
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    assert_eq!(
        restarted
            .store
            .read(|s| s.native_reads.clone().unwrap().remove(0)),
        queued
    );
    restarted.retry_native_consumptions().await;
    assert_eq!(server.calls("POST", &path).len(), first_writes.len());
    assert_eq!(
        restarted
            .store
            .read(|s| s.native_reads.clone().unwrap().remove(0)),
        queued
    );
    gate(false, 2);
    restarted.retry_native_consumptions().await;
    assert!(restarted
        .store
        .read(|s| s.native_reads.as_ref().unwrap()[0].confirmed));
    assert_eq!(
        native.calls.lock().unwrap().len(),
        1,
        "evidence retry never reinjects"
    );
    let writes = server.calls("POST", &path);
    assert!(writes.len() > first_writes.len());
    assert!(writes.iter().all(|call| call.body == original_body));
    let recipient = server.agent("native").unwrap();
    assert!(writes.iter().all(|call| call.authorization.as_deref()
        == Some(format!("Bearer {}", recipient.token).as_str())));
    for action in ["ack", "fail"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{delivery_id}/{action}"))
            .is_empty());
    }
    let mut omitted = original_body;
    omitted.as_object_mut().unwrap().remove("consume_turn_id");
    let http =
        crate::relay::sdk_gaps::http(&server.base_url, &Secret::new(recipient.token)).unwrap();
    let replay: relaycast::Result<Value> = http.post(&path, Some(omitted), None).await;
    assert!(
        matches!(replay, Err(relaycast::RelayError::Api { status: 409, .. })),
        "dropping an original evidence field cannot be an exact replay"
    );
}

#[tokio::test]
async fn native_consumption_input_admission_allows_metadata_refresh_but_fences_original_scope() {
    let (_home, server, core, _native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "scope fixture");
    delivery.id = id.clone();
    delivery.message_id = message;
    let mut prepared = registration.clone();
    prepared.title = "metadata refreshed during preparation".into();
    let account = core
        .input_observation_account(&prepared)
        .await
        .expect("same original authority");
    let text = format!(
        "[via Agent Relay — from @fixture · ref {}]\nbody",
        crate::relay::delivery::policy::MessageRef::of(&delivery.message_id)
    );
    assert!(core
        .record_input_observation(&prepared, &delivery, &text, &account)
        .unwrap());
    assert_eq!(
        core.native_settlement_reservation(&registration, &id)
            .unwrap()
            .session_id,
        registration.target.id
    );
    for field in ["session", "origin", "recipient"] {
        let mut foreign = prepared.clone();
        match field {
            "session" => foreign.target.id.push('x'),
            "origin" => foreign.base_url.push('x'),
            _ => foreign.agent_id.push('x'),
        }
        assert!(core.input_observation_account(&foreign).await.is_none());
        assert!(!core
            .record_input_observation(&foreign, &delivery, &text, &account)
            .unwrap());
    }
}

#[tokio::test]
async fn native_consumption_capability_backoff_does_not_pause_ordinary_ack() {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    server.set_api_error(
        "GET /v1/deliveries/capabilities",
        Some((429, "rate_limited")),
    );
    server.set_api_retry_after(Some("60"));
    for n in 0..2 {
        let (id, message) = server.send_dm("owner", "native", &format!("peer input {n}"));
        delivery.id = id.clone();
        delivery.message_id = message;
        delivery.sender = None;
        delivery.sender_id = None;
        *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
        core.handle_native_fixture(&delivery, &registration).await;
        assert!(!server
            .calls("POST", &format!("/v1/deliveries/{id}/ack"))
            .is_empty());
        assert!(core
            .native_settlement_reservation(&registration, &id)
            .is_none());
    }
    assert_eq!(server.calls("GET", "/v1/deliveries/capabilities").len(), 1);
}

#[tokio::test]
async fn native_consumption_peer_delivery_preserves_legacy_ack_without_capability() {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    let (id, message) = server.send_dm("owner", "native", "synthetic peer input");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(core
        .native_settlement_reservation(&registration, &id)
        .is_none());
    assert!(core
        .store
        .read(|store| store.native_reads.as_deref().unwrap_or_default().is_empty()));
    assert!(!server
        .calls("POST", &format!("/v1/deliveries/{id}/ack"))
        .is_empty());
    assert!(server
        .calls("POST", &format!("/v1/deliveries/{id}/consume"))
        .is_empty());
}

#[tokio::test]
async fn native_consumption_peer_late_input_survives_restart_and_preserves_acceptance() {
    let (home, server, core, native, registration, mut delivery, cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "synthetic peer input");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    let original_store = crate::relay::inject::InputStore::Codex {
        home: home.path().join("original-worker"),
        sqlite_home: home.path().join("original-sqlite"),
    };
    *native.input_store_snapshot.lock().unwrap() = Some(original_store.clone());
    core.handle_native_fixture(&delivery, &registration).await;
    let acceptance = core
        .native_settlement_reservation(&registration, &id)
        .unwrap();
    assert!(acceptance.confirmed);
    assert!(acceptance.acceptance.as_ref().unwrap().turn_id.is_none());
    assert!(server
        .calls("POST", &format!("/v1/deliveries/{id}/ack"))
        .is_empty());
    core.retry_native_consumptions().await;
    let consume_path = format!("/v1/deliveries/{id}/consume");
    assert!(server.calls("POST", &consume_path).is_empty());
    assert!(core
        .store
        .read(|store| store.native_reads.as_ref().unwrap()[0]
            .consumption
            .is_none()));
    drop(core);
    let (restarted, _) = Core::with_plugins(
        config(home.path()),
        Plugins {
            cloud,
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    assert_eq!(
        restarted
            .store
            .read(|store| store.native_reads.as_ref().unwrap()[0]
                .binding
                .input_store
                .clone()),
        Some(original_store)
    );
    *native.input_turn.lock().unwrap() = Some("provider-verified-later-turn".into());
    restarted.retry_native_consumptions().await;
    assert!(restarted
        .store
        .read(|store| store.native_reads.as_ref().unwrap()[0]
            .consumption
            .is_some()));
    restarted.retry_native_consumptions().await;
    let row = restarted
        .store
        .read(|store| store.native_reads.as_ref().unwrap()[0].clone());
    assert!(row.confirmed);
    assert_eq!(row.binding.accepted, acceptance.acceptance.unwrap());
    assert_eq!(
        row.consumption.as_ref().unwrap().consume_turn_id,
        "provider-verified-later-turn"
    );
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    restarted.retry_native_consumptions().await;
    assert_eq!(
        restarted
            .store
            .read(|store| store.native_reads.as_ref().unwrap()[0].clone()),
        row
    );
    assert_eq!(server.calls("POST", &consume_path).len(), 1);
}

#[tokio::test]
async fn native_consumption_failed_post_delivery_store_save_recovers_after_retry_and_restart() {
    let (home, server, core, native, registration, mut delivery, cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "post-delivery save failure");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    *native.peer_save_fault.lock().unwrap() = Some(
        core.config
            .app_data_dir
            .join(crate::relay::app_store::STORE_FILE),
    );
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(core
        .native_settlement_reservation(&registration, &id)
        .is_none());
    let journal = std::fs::read_dir(core.config.app_data_dir.join("native-input-recovery"))
        .unwrap()
        .map(|file| file.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .unwrap();
    let original: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    // A retry while the main store remains unavailable cannot hand over again.
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(server
        .calls("POST", &format!("/v1/deliveries/{id}/ack"))
        .is_empty());
    assert!(server
        .calls("POST", &format!("/v1/deliveries/{id}/settle"))
        .is_empty());
    drop(core);
    drop(native.store_block.lock().unwrap().take());
    let original_user = cloud.user.lock().unwrap().take();
    let (restarted, _) = Core::with_plugins(
        config(home.path()),
        Plugins {
            cloud: cloud.clone(),
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    assert!(restarted
        .native_settlement_reservation(&registration, &id)
        .is_none());
    restarted
        .handle_native_fixture(&delivery, &registration)
        .await;
    assert!(
        journal.exists(),
        "a missing original account must not adopt the handover"
    );
    assert!(restarted
        .native_settlement_reservation(&registration, &id)
        .is_none());
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    *cloud.user.lock().unwrap() = original_user;
    // A changed target cannot bypass the pending original by selecting a new
    // recovery filename and handing the same delivery to another session.
    let mut replacement = registration.clone();
    replacement.target.id = "replacement-session".into();
    restarted
        .store
        .update_latest(|store| store.update(replacement))
        .unwrap();
    restarted
        .handle_native_fixture(&delivery, &registration)
        .await;
    assert!(journal.exists());
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(restarted
        .native_settlement_reservation(&registration, &id)
        .is_none());
    restarted
        .store
        .update_latest(|store| store.update(registration.clone()))
        .unwrap();
    restarted
        .handle_native_fixture(&delivery, &registration)
        .await;
    let recovered = restarted
        .native_settlement_reservation(&registration, &id)
        .unwrap();
    assert!(recovered.confirmed);
    assert_eq!(
        serde_json::to_value(&recovered.acceptance).unwrap(),
        original["attempt"]["acceptance"]
    );
    assert_eq!(
        native.peer_attempts.load(Ordering::SeqCst),
        1,
        "restart must recover the handover, never repeat it"
    );
    assert!(
        !journal.exists(),
        "remove recovery record only after main-store commit"
    );
    for action in ["ack", "consume", "fail"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }
    let writes = server.calls("POST", &format!("/v1/deliveries/{id}/settle"));
    assert_eq!(writes.len(), 1);
    let mut expected = original["attempt"]["acceptance"].clone();
    expected["kind"] = json!("native_accepted");
    assert_eq!(writes[0].body, expected);
}

#[tokio::test]
async fn native_consumption_pending_settlement_fences_delivery_after_injected_marker_eviction() {
    let (home, server, core, native, registration, mut delivery, cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "pending marker eviction");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    let request = format!("POST /v1/deliveries/{id}/settle");
    server.set_api_error(&request, Some((503, "temporarily_unavailable")));
    core.handle_native_fixture(&delivery, &registration).await;
    let first = core
        .native_settlement_reservation(&registration, &id)
        .unwrap();
    assert!(!first.confirmed);
    core.store
        .update_latest(|store| {
            store.injected_delivery_ids = std::iter::once(id.clone())
                .chain(
                    (1..crate::relay::store::REMEMBERED_DELIVERIES).map(|n| format!("newer-{n}")),
                )
                .collect();
            store.record_injected("evicts-oldest");
            assert!(!store.was_handled(&id));
        })
        .unwrap();
    core.retry_native_consumptions().await;
    assert_eq!(
        core.native_settlement_reservation(&registration, &id)
            .unwrap(),
        first
    );
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    drop(core);
    let (restarted, _) = Core::with_plugins(
        config(home.path()),
        Plugins {
            cloud,
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    assert!(!restarted.store.read(|store| store.was_handled(&id)));
    assert_eq!(
        restarted
            .native_settlement_reservation(&registration, &id)
            .unwrap(),
        first
    );
    server.set_api_error(&request, None);
    restarted
        .handle_native_fixture(&delivery, &registration)
        .await;
    let recovered = restarted
        .native_settlement_reservation(&registration, &id)
        .unwrap();
    assert!(recovered.confirmed);
    assert_eq!(recovered.acceptance, first.acceptance);
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(server
        .calls("POST", &format!("/v1/deliveries/{id}/ack"))
        .is_empty());
    let writes = server.calls("POST", &format!("/v1/deliveries/{id}/settle"));
    assert!(writes.len() >= 2);
    let mut expected = serde_json::to_value(&first.acceptance).unwrap();
    expected["kind"] = json!("native_accepted");
    assert!(writes.iter().all(|write| write.body == expected));
}

#[tokio::test]
async fn native_consumption_discovery_does_not_claim_workspace_probe() {
    let (_home, server, core, _native, registration, _delivery, _cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (_, token) = core
        .store
        .read(|store| store.credential_for_agent_id(&registration.agent_id))
        .unwrap();
    let workspace = core.relaycast_registration_scope(&registration, &token);
    let capability = workspace.operation("native-input-capability");
    server.set_api_error(
        "GET /v1/deliveries/capabilities",
        Some((429, "rate_limited")),
    );
    assert!(core
        .input_observation_account(&registration)
        .await
        .is_none());
    assert_eq!(server.calls("GET", "/v1/deliveries/capabilities").len(), 1);
    core.relaycast_backoff.hold_for_test(&capability);
    core.relaycast_backoff
        .record_write_pause(&workspace, Some(Duration::from_secs(60)));
    core.relaycast_backoff.expire_for_test(&workspace);
    assert!(core
        .input_observation_account(&registration)
        .await
        .is_none());
    assert_eq!(server.calls("GET", "/v1/deliveries/capabilities").len(), 1);
    assert!(
        core.relaycast_write_allowed(&workspace),
        "capability backoff must leave workspace probe for a real write"
    );
    core.relaycast_backoff.record_write_success(&workspace);
    core.relaycast_backoff.expire_for_test(&capability);
    server.set_api_error("GET /v1/deliveries/capabilities", None);
    core.relaycast_backoff
        .record_write_pause(&workspace, Some(Duration::from_secs(60)));
    core.relaycast_backoff.expire_for_test(&workspace);
    assert!(core
        .input_observation_account(&registration)
        .await
        .is_some());
    assert_eq!(server.calls("GET", "/v1/deliveries/capabilities").len(), 2);
    assert!(
        core.relaycast_write_allowed(&workspace),
        "successful discovery must leave workspace probe for settlement"
    );
}

#[tokio::test]
async fn native_consumption_journal_write_failure_retains_handover_and_restart_intent() {
    let (home, server, core, native, registration, mut delivery, cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "journal publication failure");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    let original_store = crate::relay::inject::InputStore::Codex {
        home: home.path().join("original-worker"),
        sqlite_home: home.path().join("original-sqlite"),
    };
    *native.input_store_snapshot.lock().unwrap() = Some(original_store.clone());
    *native.required_input_store.lock().unwrap() = Some(original_store.clone());
    let root = core.config.app_data_dir.join("native-input-recovery");
    *native.peer_journal_fault.lock().unwrap() = Some(root.clone());
    *native.peer_save_fault.lock().unwrap() = Some(
        core.config
            .app_data_dir
            .join(crate::relay::app_store::STORE_FILE),
    );
    core.handle_native_fixture(&delivery, &registration).await;
    let journal = std::fs::read_dir(&root)
        .unwrap()
        .map(|f| f.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    let original: Value = serde_json::from_slice(&std::fs::read(&journal).unwrap()).unwrap();
    assert_eq!(
        original["handover_confirmed"], false,
        "publication after Delivered must fail in this fixture"
    );
    assert_eq!(
        original["binding"]["input_store"],
        serde_json::to_value(&original_store).unwrap(),
        "the correct original store must already be durable before the handover"
    );
    assert_eq!(core.native_unsaved_inputs.lock().unwrap().len(), 1);
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(server
        .calls("POST", &format!("/v1/deliveries/{id}/settle"))
        .is_empty());
    drop(core);
    crate::platform::fs::set_mode(&root, 0o700).unwrap();
    drop(native.store_block.lock().unwrap().take());
    *native.input_store_snapshot.lock().unwrap() = Some(crate::relay::inject::InputStore::Codex {
        home: home.path().join("replacement-worker"),
        sqlite_home: home.path().join("replacement-sqlite"),
    });

    let (restarted, _) = Core::with_plugins(
        config(home.path()),
        Plugins {
            cloud,
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    // Restoring spawn metadata must not bypass an original existing-session fence.
    let mut restored = registration.clone();
    restored.spawn = Some(serde_json::from_value(json!({
        "nodeID":"fixture-node", "nodeName":"fixture-node", "invocationID":"fixture-invocation", "harness":"codex"
    })).unwrap());
    restarted
        .store
        .update_latest(|store| store.update(restored.clone()))
        .unwrap();
    restarted.handle_native_fixture(&delivery, &restored).await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(
        restarted
            .native_settlement_reservation(&restored, &id)
            .is_none(),
        "intent alone is not Delivered"
    );
    assert!(journal.exists());
    // The exact provider input is the only promotion of an uncertain handover.
    *native.input_turn.lock().unwrap() = Some("verified-recovery-turn".into());
    restarted.handle_native_fixture(&delivery, &restored).await;
    let acceptance = restarted
        .native_settlement_reservation(&restored, &id)
        .unwrap();
    assert!(acceptance.confirmed);
    assert_eq!(
        restarted
            .store
            .read(|store| store.native_reads.as_ref().unwrap()[0]
                .binding
                .input_store
                .clone()),
        Some(original_store)
    );

    assert_eq!(
        serde_json::to_value(&acceptance.acceptance).unwrap(),
        original["attempt"]["acceptance"]
    );
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(!journal.exists());
    for action in ["ack", "fail"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }
}

#[tokio::test]
async fn native_consumption_fresh_delivery_falls_back_when_journal_unavailable_or_full() {
    for full in [false, true] {
        let (_home, server, core, native, registration, mut delivery, _cloud) =
            fixture_kind("codex").await;
        server.set_native_settlement(true);
        let (id, message) = server.send_dm("owner", "native", "fresh ordinary fallback");
        delivery.id = id.clone();
        delivery.message_id = message;
        delivery.sender = None;
        delivery.sender_id = None;
        *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
        let root = core.config.app_data_dir.join("native-input-recovery");
        std::fs::create_dir_all(&root).unwrap();
        if full {
            for n in 0..1000 {
                std::fs::write(root.join(format!("retained-{n}.json")), b"{}").unwrap();
            }
        } else {
            std::fs::create_dir(root.join("journal.lock")).unwrap();
        }
        core.handle_native_fixture(&delivery, &registration).await;
        assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
        assert!(core.store.read(|store| store.was_handled(&id)));
        assert!(core
            .native_settlement_reservation(&registration, &id)
            .is_none());
        assert_eq!(
            server
                .calls("POST", &format!("/v1/deliveries/{id}/ack"))
                .len(),
            1
        );
        for action in ["settle", "consume"] {
            assert!(server
                .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
                .is_empty());
        }
    }
}

#[tokio::test]
async fn native_consumption_unreadable_original_still_fences_injection() {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "unreadable original");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    let text = format!(
        "[via Agent Relay — from @fixture · ref {}]\nbody",
        crate::relay::delivery::policy::MessageRef::of(&delivery.message_id)
    );
    let account = core.input_observation_account(&registration).await.unwrap();
    assert!(core
        .prepare_input_observation(&registration, &delivery, &text, &account)
        .await
        .unwrap());
    let root = core.config.app_data_dir.join("native-input-recovery");
    let journal = std::fs::read_dir(root)
        .unwrap()
        .map(|f| f.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    std::fs::write(&journal, b"incomplete original").unwrap();
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 0);
    assert!(!core.store.read(|store| store.was_handled(&id)));
    for action in ["ack", "settle", "consume"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }
}

#[tokio::test]
async fn native_consumption_capability_plan_limit_has_no_workspace_pause_notice() {
    let (_home, server, core, _native, registration, _delivery, _cloud) =
        fixture_kind("codex").await;
    server.set_api_error(
        "GET /v1/deliveries/capabilities",
        Some((429, "plan_limit_exceeded")),
    );
    let mut events = core.hub.subscribe();
    assert!(core
        .input_observation_account(&registration)
        .await
        .is_none());
    assert_eq!(server.calls("GET", "/v1/deliveries/capabilities").len(), 1);
    while let Ok(event) = events.try_recv() {
        assert!(!event.data.to_string().contains("messages are paused"));
    }
    let (_, token) = core
        .store
        .read(|s| s.credential_for_agent_id(&registration.agent_id))
        .unwrap();
    let workspace = core.relaycast_registration_scope(&registration, &token);
    assert!(core.relaycast_write_allowed(&workspace));
}

#[tokio::test]
async fn native_consumption_uncertain_handover_avoids_legacy_terminal_settlement() {
    let (home, server, core, native, registration, mut delivery, cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "uncertain native input");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    *native.peer_outcome.lock().unwrap() =
        Some(InjectOutcome::InDoubt("provider response was lost".into()));
    core.handle_native_fixture(&delivery, &registration).await;
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(core
        .native_settlement_reservation(&registration, &id)
        .is_none());
    assert!(!core.store.read(|store| store.was_handled(&id)));
    for action in ["ack", "fail", "settle", "consume"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }
    drop(core);
    let (restarted, _) = Core::with_plugins(
        config(home.path()),
        Plugins {
            cloud,
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    restarted
        .handle_native_fixture(&delivery, &registration)
        .await;
    assert!(restarted
        .native_settlement_reservation(&registration, &id)
        .is_none());
    *native.input_turn.lock().unwrap() = Some("verified-after-lost-response".into());
    restarted
        .handle_native_fixture(&delivery, &registration)
        .await;
    assert!(
        restarted
            .native_settlement_reservation(&registration, &id)
            .unwrap()
            .confirmed
    );
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    for action in ["ack", "fail"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }
}

// Recovery may finish an offer Codex has not taken yet only with the
// authority a fresh hand-over would have now: an owner delegate line in the
// recorded text needs its verdict still current. A restarted core holds no
// verdict, so it only observes the offer, never advances it (#2552 review).
#[tokio::test]
async fn recovery_never_advances_an_untaken_offer_whose_owner_delegate_verdict_lapsed() {
    let (home, server, core, native, registration, mut delivery, cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "pending pointer delivery");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    *native.peer_outcome.lock().unwrap() = Some(InjectOutcome::WaitingForTurn(
        "original provider owns the handoff".into(),
    ));
    *native.input_store_snapshot.lock().unwrap() = Some(crate::relay::inject::InputStore::Codex {
        home: home.path().join("original-worker"),
        sqlite_home: home.path().join("original-sqlite"),
    });
    core.handle_native_fixture(&delivery, &registration).await;
    let root = core.config.app_data_dir.join("native-input-recovery");
    let path = std::fs::read_dir(root)
        .unwrap()
        .map(|f| f.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    drop(core);
    let restart = || {
        Core::with_plugins(
            config(home.path()),
            Plugins {
                cloud: cloud.clone(),
                injector: native.clone(),
                ..Plugins::default()
            },
        )
        .0
    };
    // The plain text: the untaken offer may be finished.
    let restarted = restart();
    restarted
        .handle_native_fixture(&delivery, &registration)
        .await;
    // (The periodic sweep, which has no delivery, only ever observes.)
    assert!(native.handoff_resumes.lock().unwrap().contains(&true));
    drop(restarted);
    // The same record carrying an owner delegate line no verdict here backs.
    let mut intent: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let text = intent["binding"]["input_text"]
        .as_str()
        .unwrap()
        .to_string();
    let framed = crate::relay::delivery::policy::with_owner_delegate_line(&text, "grok");
    assert!(
        crate::relay::delivery::policy::owner_delegate_framed(&framed),
        "{framed}"
    );
    intent["binding"]["input_text"] = json!(framed);
    intent["binding"]["text_sha256"] =
        json!(crate::relay::native_consumption::text_digest(&framed));
    std::fs::write(&path, serde_json::to_vec(&intent).unwrap()).unwrap();
    native.handoff_resumes.lock().unwrap().clear();
    let restarted = restart();
    restarted
        .handle_native_fixture(&delivery, &registration)
        .await;
    let resumes = native.handoff_resumes.lock().unwrap().clone();
    assert!(!resumes.is_empty(), "the offer is still observed");
    assert!(resumes.iter().all(|resume| !resume), "{resumes:?}");
}

#[tokio::test]
async fn native_consumption_pending_handoff_can_confirm_delivery_without_read_after_restart() {
    let (home, server, core, native, registration, mut delivery, cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "pending pointer delivery");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    *native.peer_outcome.lock().unwrap() = Some(InjectOutcome::WaitingForTurn(
        "original provider owns the handoff".into(),
    ));
    let source = crate::relay::inject::InputStore::Codex {
        home: home.path().join("original-worker"),
        sqlite_home: home.path().join("original-sqlite"),
    };
    *native.input_store_snapshot.lock().unwrap() = Some(source.clone());
    core.handle_native_fixture(&delivery, &registration).await;
    assert!(core
        .native_settlement_reservation(&registration, &id)
        .is_none());
    let root = core.config.app_data_dir.join("native-input-recovery");
    let path = std::fs::read_dir(root)
        .unwrap()
        .map(|f| f.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "json"))
        .unwrap();
    let intent: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(
        intent["binding"]["input_store"],
        serde_json::to_value(&source).unwrap()
    );
    drop(core);
    let (restarted, _) = Core::with_plugins(
        config(home.path()),
        Plugins {
            cloud,
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    native.handoff_delivered.store(true, Ordering::SeqCst);
    restarted
        .handle_native_fixture(&delivery, &registration)
        .await;
    assert!(
        restarted
            .native_settlement_reservation(&registration, &id)
            .unwrap()
            .confirmed
    );
    restarted.retry_native_consumptions().await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(native.handoff_probes.load(Ordering::SeqCst) > 0);
    let row = restarted
        .store
        .read(|store| store.native_reads.as_ref().unwrap()[0].clone());
    assert!(
        row.consumption.is_none(),
        "delivery confirmation is not Read"
    );
    assert_eq!(row.binding.input_store, Some(source));
    assert!(server
        .calls("POST", &format!("/v1/deliveries/{id}/consume"))
        .is_empty());
    assert!(server
        .calls("POST", &format!("/v1/deliveries/{id}/ack"))
        .is_empty());
}

#[tokio::test]
async fn native_consumption_unavailable_original_store_keeps_ordinary_delivery() {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    let (id, message) = server.send_dm("owner", "native", "untracked input source");
    delivery.id = id.clone();
    delivery.message_id = message;
    delivery.sender = None;
    delivery.sender_id = None;
    *native.allowed_peer.lock().unwrap() = Some(delivery.message_id.clone());
    *native.input_store_snapshot.lock().unwrap() =
        Some(crate::relay::inject::InputStore::Unavailable);
    core.handle_native_fixture(&delivery, &registration).await;
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 1);
    assert!(core.store.read(|store| store.was_handled(&id)));
    assert!(core
        .native_settlement_reservation(&registration, &id)
        .is_none());
    assert_eq!(
        server
            .calls("POST", &format!("/v1/deliveries/{id}/ack"))
            .len(),
        1
    );
    for action in ["settle", "consume"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }
}

#[tokio::test]
async fn native_consumption_unframed_or_foreign_reference_never_reserves_input_observation() {
    let (_home, server, core, native, registration, delivery, _cloud) = fixture_kind("codex").await;
    server.set_native_settlement(true);
    let account = core.input_observation_account(&registration).await.unwrap();
    let wrong = format!(
        "[via Agent Relay — from @fixture · ref {}]\nbody",
        crate::relay::delivery::policy::MessageRef::of("another-message")
    );
    for text in ["unframed native owner input", wrong.as_str()] {
        assert!(!core
            .prepare_input_observation(&registration, &delivery, text, &account)
            .await
            .unwrap());
    }
    assert!(!core
        .config
        .app_data_dir
        .join("native-input-recovery")
        .exists());
    assert!(core.native_unsaved_inputs.lock().unwrap().is_empty());
    assert!(core
        .native_settlement_reservation(&registration, &delivery.id)
        .is_none());
    assert_eq!(native.peer_attempts.load(Ordering::SeqCst), 0);
}
