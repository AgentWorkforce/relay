//! The trusted native-call API uses the ordinary sender/recipient gates.
//! Provider provenance is independently tested by its application adapter.
mod support {
    pub mod bridge;
    pub mod fake_relaycast;
}
include!("support/outbound_harness.rs");

use agent_relay_node::relay::{outbound::VerifiedNativeSend, sessions::DiscoveredSession};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Proof {
    session: DiscoveredSession,
    request: Map<String, Value>,
    key: String,
    checks: Arc<AtomicUsize>,
    refuse_at: usize,
}
impl VerifiedNativeSend for Proof {
    fn current_session(
        &self,
        _: &Core,
        request: &Map<String, Value>,
        key: &str,
    ) -> Result<DiscoveredSession, OutboundError> {
        if self.checks.fetch_add(1, Ordering::SeqCst) >= self.refuse_at
            || request != &self.request
            || key != self.key
        {
            return Err(OutboundError::new(
                409,
                "fixture_authority_changed",
                "Native call no longer current.",
            ));
        }
        Ok(self.session.clone())
    }
}
fn proof(
    chat: &DiscoveredSession,
    request: &Value,
    key: &str,
    refuse_at: usize,
) -> (Proof, Arc<AtomicUsize>) {
    let checks = Arc::new(AtomicUsize::new(0));
    (
        Proof {
            session: chat.clone(),
            request: request.as_object().unwrap().clone(),
            key: key.into(),
            checks: checks.clone(),
            refuse_at,
        },
        checks,
    )
}
async fn native(h: &Harness, id: &str, name: &str) -> DiscoveredSession {
    let chat = session(SessionKind::ClaudeCloud, id, "/fixture/native-chat");
    h.sessions.0.lock().unwrap().push(chat.clone());
    h.core
        .register_session(&chat, Some(name), None, false)
        .await
        .unwrap();
    chat
}

#[tokio::test]
async fn native_verified_threads_send_with_separate_existing_credentials() {
    let h = Harness::start().await;
    h.fake.seed_agent("peer", "agent", json!({}));
    let a = native(&h, "cse_01ABCDEFGHJKMNPQRSTVWXYZ01", "native-a").await;
    let b = native(&h, "cse_01BCDEFGHJKMNPQRSTVWXYZ02", "native-b").await;
    for (chat, name, key) in [
        (&a, "native-a", "native-key-a"),
        (&b, "native-b", "native-key-b"),
    ] {
        let request = json!({"to":"peer","text":"synthetic native reply"});
        let (proof, checks) = proof(chat, &request, key, usize::MAX);
        let result = h
            .outbound
            .send_verified_native(proof, request.as_object().unwrap(), key.into())
            .await
            .unwrap();
        assert_eq!(result["from"], name);
        assert!(checks.load(Ordering::SeqCst) >= 4);
        let sent = h.fake.calls("POST", "/v1/dm").pop().unwrap();
        assert_eq!(
            sent.authorization,
            Some(format!("Bearer {}", h.fake.agent(name).unwrap().token))
        );
        assert_eq!(sent.idempotency_key.as_deref(), Some(key));
    }
    assert_eq!(h.fake.calls("POST", "/v1/dm").len(), 2);
    h.stop().await;
}

#[tokio::test]
async fn native_proof_failure_initially_or_before_dispatch_sends_nothing() {
    for refuse_at in [0, 1, 2, 3] {
        let h = Harness::start().await;
        h.fake.seed_agent("peer", "agent", json!({}));
        let chat = native(&h, "cse_01ABCDEFGHJKMNPQRSTVWXYZ01", "native-a").await;
        let request = json!({"to":"peer","text":"synthetic"});
        let (proof, _) = proof(&chat, &request, "key", refuse_at);
        let error = h
            .outbound
            .send_verified_native(proof, request.as_object().unwrap(), "key".into())
            .await
            .unwrap_err();
        assert_eq!(error.code, "fixture_authority_changed");
        assert!(h.fake.calls("POST", "/v1/dm").is_empty());
        h.stop().await;
    }
}

#[tokio::test]
async fn native_proof_is_for_one_exact_operation_and_key() {
    let h = Harness::start().await;
    h.fake.seed_agent("peer", "agent", json!({}));
    let chat = native(&h, "cse_01ABCDEFGHJKMNPQRSTVWXYZ01", "native-a").await;
    let original = json!({"to":"peer","text":"original"});
    for (request, key) in [
        (json!({"to":"peer","text":"changed"}), "key"),
        (original.clone(), "other-key"),
    ] {
        let (proof, _) = proof(&chat, &original, "key", usize::MAX);
        let error = h
            .outbound
            .send_verified_native(proof, request.as_object().unwrap(), key.into())
            .await
            .unwrap_err();
        assert_eq!(error.code, "fixture_authority_changed");
    }
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    h.stop().await;
}

#[tokio::test]
async fn native_unregistered_thread_never_creates_a_sender() {
    let h = Harness::start().await;
    let chat = session(
        SessionKind::ClaudeCloud,
        "cse_01ABCDEFGHJKMNPQRSTVWXYZ01",
        "/fixture",
    );
    let request = json!({"to":"peer","text":"synthetic"});
    let (proof, _) = proof(&chat, &request, "key", usize::MAX);
    assert_eq!(
        h.outbound
            .send_verified_native(proof, request.as_object().unwrap(), "key".into())
            .await
            .unwrap_err()
            .code,
        "not_a_relay_session"
    );
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    h.stop().await;
}

#[tokio::test]
async fn native_reply_must_still_belong_to_the_verified_senders_deliveries() {
    let h = Harness::start().await;
    h.fake.seed_agent("peer", "agent", json!({}));
    let chat = native(&h, "cse_01ABCDEFGHJKMNPQRSTVWXYZ01", "native-a").await;
    let request = json!({"to":"peer","text":"synthetic","reply_to":"unknown-parent"});
    let (proof, _) = proof(&chat, &request, "key", usize::MAX);
    assert_eq!(
        h.outbound
            .send_verified_native(proof, request.as_object().unwrap(), "key".into())
            .await
            .unwrap_err()
            .code,
        "reply_target_not_allowed"
    );
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    h.stop().await;
}

#[tokio::test]
async fn native_sender_fields_and_unreviewed_mutations_never_reach_authority() {
    let h = Harness::start().await;
    let chat = session(
        SessionKind::ClaudeCloud,
        "cse_01ABCDEFGHJKMNPQRSTVWXYZ01",
        "/fixture",
    );
    for request in [
        json!({"to":"peer","text":"x","from":"other"}),
        json!({"channel":"room","text":"x"}),
        json!({"to":"peer","text":"x","files":["/private"]}),
        json!({"to":"peer","text":"x","owner_approval":{}}),
    ] {
        let (proof, checks) = proof(&chat, &request, "key", usize::MAX);
        assert_eq!(
            h.outbound
                .send_verified_native(proof, request.as_object().unwrap(), "key".into())
                .await
                .unwrap_err()
                .code,
            "native_send_request_unsupported"
        );
        assert_eq!(checks.load(Ordering::SeqCst), 0);
    }
    h.stop().await;
}

#[tokio::test]
async fn a_socket_request_cannot_supply_native_authority() {
    let h = Harness::start().await;
    native(&h, "cse_01ABCDEFGHJKMNPQRSTVWXYZ01", "native-a").await;
    let result=h.call(OUTSIDE,"POST","/send",json!({"to":"peer","text":"x","native_session":{"kind":"claude-cloud","id":"cse_01ABCDEFGHJKMNPQRSTVWXYZ01"}})).await;
    assert_eq!(code(result).0, 403);
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    h.stop().await;
}
