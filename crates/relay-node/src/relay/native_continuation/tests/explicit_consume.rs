//! Fake-backed Core-to-HTTP evidence recovery. No real provider or Engine.
use super::*;
use crate::relay::message_pointer::DeliveredTexts;
use crate::relay::native_consumption::ReadTurn;

struct ReadSessions {
    target: Target,
    turn: Mutex<Option<ReadTurn>>,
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
    assert!(outbound.handle(4101, uid, &ack).await.is_err());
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
async fn native_consumption_core_recovers_lost_response_after_recipient_restart_without_reinjection(
) {
    let (home, server, core, native, registration, mut delivery, cloud) =
        fixture_kind("codex").await;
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
    assert!(!core.acknowledge_native_read(&registration, &kept, &wrong, &ticket));
    assert!(!core.acknowledge_native_read(&registration, &kept, &turn, &"a".repeat(64)));
    assert!(core.acknowledge_native_read(&registration, &kept, &turn, &ticket));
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
            .read(|s| s.native_reads.clone().unwrap().remove(0)),
        queued
    );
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
}
