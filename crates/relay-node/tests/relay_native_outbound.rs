//! The trusted native-call API uses the ordinary sender/recipient gates.
//! Provider provenance is independently tested by its application adapter.
mod support {
    pub mod bridge;
    pub mod fake_relaycast;
}
include!("support/outbound_harness.rs");

use agent_relay_node::relay::links::Endpoint;
use agent_relay_node::relay::store::{Destination, Reply};
use agent_relay_node::relay::{outbound::VerifiedNativeSend, sessions::DiscoveredSession};
use std::sync::atomic::{AtomicUsize, Ordering};

type CheckHook = Box<dyn Fn(&Core, &mut DiscoveredSession) + Send + Sync>;

struct Proof {
    session: DiscoveredSession,
    request: Map<String, Value>,
    key: String,
    checks: Arc<AtomicUsize>,
    refuse_at: usize,
    /// Change the session or its registration at one specific authority check.
    at_check: Option<(usize, CheckHook)>,
    /// Runs as authority is refused: what happened meanwhile.
    at_refusal: Option<Box<dyn Fn(&Core) + Send + Sync>>,
}
impl VerifiedNativeSend for Proof {
    fn current_session(
        &self,
        core: &Core,
        request: &Map<String, Value>,
        key: &str,
    ) -> Result<DiscoveredSession, OutboundError> {
        let check = self.checks.fetch_add(1, Ordering::SeqCst);
        if check >= self.refuse_at || request != &self.request || key != self.key {
            if let Some(meanwhile) = &self.at_refusal {
                meanwhile(core);
            }
            return Err(OutboundError::new(
                409,
                "fixture_authority_changed",
                "Native call no longer current.",
            ));
        }
        let mut session = self.session.clone();
        if let Some((at, hook)) = &self.at_check {
            if check == *at {
                hook(core, &mut session);
            }
        }
        Ok(session)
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
            at_check: None,
            at_refusal: None,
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
        // Authorize (2), before and after upload, and before the send.
        assert!(checks.load(Ordering::SeqCst) >= 5);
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
    // Index 4 is the last check, after the claim and before the send.
    for refuse_at in [0, 1, 2, 3, 4] {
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

const CHAT: &str = "cse_01ABCDEFGHJKMNPQRSTVWXYZ01";

/// Queues the automatic answer a send to `peer` replaces; every answer.
fn queue_answer(h: &Harness, name: &str, peer: &str, claimed: Option<bool>) -> Vec<Reply> {
    h.core
        .store
        .update(|store| {
            let agent_id = store
                .registrations
                .iter()
                .find(|r| r.name == name)
                .unwrap()
                .agent_id
                .clone();
            store.replies.get_or_insert_with(Vec::new).push(Reply {
                agent_id,
                message_id: "turn-1".into(),
                destination: Destination::thread("turn-1"),
                claimed,
                sender_name: Some(peer.into()),
                sender_address: None,
                channel_id: None,
                routing_version: Some(1),
            });
            store.replies.clone().unwrap()
        })
        .unwrap()
}

fn answers(core: &Core) -> Vec<Reply> {
    core.store.read(|s| s.replies.clone().unwrap_or_default())
}

#[tokio::test]
async fn native_proof_requires_a_live_initial_session() {
    let h = Harness::start().await;
    h.fake.seed_agent("peer", "agent", json!({}));
    let chat = native(&h, CHAT, "native-a").await;
    let before = queue_answer(&h, "native-a", "peer", None);
    let request = json!({"to":"peer","text":"synthetic"});
    let (mut proof, checks) = proof(&chat, &request, "key", usize::MAX);
    // Only the initial check returns a non-live session; a later recheck
    // would succeed if authorization were allowed to proceed.
    proof.at_check = Some((0, Box::new(|_, session| session.live = false)));
    let error = h
        .outbound
        .send_verified_native(proof, request.as_object().unwrap(), "key".into())
        .await
        .unwrap_err();
    assert_eq!(error.status, 409);
    assert_eq!(error.code, "native_send_authority_changed");
    assert_eq!(checks.load(Ordering::SeqCst), 1);
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    assert_eq!(answers(&h.core), before, "nothing claimed");
    h.stop().await;
}

#[tokio::test]
async fn native_target_change_before_send_restores_claim() {
    let h = Harness::start().await;
    h.fake.seed_agent("peer", "agent", json!({}));
    let chat = native(&h, CHAT, "native-a").await;
    let other = native(&h, "cse_01BCDEFGHJKMNPQRSTVWXYZ02", "native-b").await;
    let before = queue_answer(&h, "native-a", "peer", None);
    let request = json!({"to":"peer","text":"synthetic"});
    let (mut proof, checks) = proof(&chat, &request, "key", usize::MAX);
    // The fifth check is after the claim and before dispatch. The other
    // session is also live, so this exercises target equality alone.
    proof.at_check = Some((
        4,
        Box::new(move |core, session| {
            assert_eq!(answers(core)[0].claimed, Some(true), "claimed first");
            session.target = other.target.clone();
        }),
    ));
    let error = h
        .outbound
        .send_verified_native(proof, request.as_object().unwrap(), "key".into())
        .await
        .unwrap_err();
    assert_eq!(error.status, 409);
    assert_eq!(error.code, "native_send_authority_changed");
    assert_eq!(checks.load(Ordering::SeqCst), 5);
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    assert_eq!(
        answers(&h.core),
        before,
        "the automatic answer is the fallback again"
    );
    h.stop().await;
}

#[tokio::test]
async fn native_changed_registration_before_send_restores_claim() {
    let h = Harness::start().await;
    h.fake.seed_agent("peer", "agent", json!({}));
    let chat = native(&h, CHAT, "native-a").await;
    let before = queue_answer(&h, "native-a", "peer", None);
    let request = json!({"to":"peer","text":"synthetic"});
    let (mut proof, checks) = proof(&chat, &request, "key", usize::MAX);
    // Simulate a fresh registration of the same live target after its
    // original credential was captured and the answer was claimed.
    proof.at_check = Some((
        4,
        Box::new(|core, _| {
            assert_eq!(answers(core)[0].claimed, Some(true), "claimed first");
            core.store
                .update(|store| {
                    let mut registration = store.registration_named("native-a").unwrap().clone();
                    assert_ne!(registration.registered_at, "2026-11-06T01:00:00Z");
                    registration.registered_at = "2026-11-06T01:00:00Z".into();
                    store.update(registration);
                })
                .unwrap();
            assert_eq!(
                core.store.read(|store| store
                    .credential_named("native-a")
                    .unwrap()
                    .0
                    .registered_at),
                "2026-11-06T01:00:00Z"
            );
        }),
    ));
    let error = h
        .outbound
        .send_verified_native(proof, request.as_object().unwrap(), "key".into())
        .await
        .unwrap_err();
    assert_eq!(error.status, 409);
    assert_eq!(error.code, "native_send_authority_changed");
    assert_eq!(checks.load(Ordering::SeqCst), 5);
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    assert_eq!(
        answers(&h.core),
        before,
        "the automatic answer is the fallback again"
    );
    h.stop().await;
}

#[tokio::test]
async fn turning_automatic_answers_off_and_on_retires_a_held_claim() {
    let h = Harness::start().await;
    native(&h, CHAT, "native-a").await;
    queue_answer(&h, "native-a", "peer", None);
    let claim = h
        .core
        .claim_own_socket_reply("native-a", &Endpoint::Name("peer".into()), None)
        .unwrap();
    h.core
        .set_reply_setting("native-a", Some(false))
        .await
        .unwrap();
    h.core
        .set_reply_setting("native-a", Some(true))
        .await
        .unwrap();
    assert!(
        !claim.release(),
        "retired work cannot be restored by an old send"
    );
    assert_eq!(answers(&h.core)[0].claimed, Some(true));
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    h.stop().await;
}

#[tokio::test]
async fn native_authority_lost_after_the_claim_restores_only_this_sends_claim() {
    // (prior claim, a later send reaches the same answer, claimed after)
    for (prior, successor, claimed_after) in [
        (None, false, None),
        (None, true, Some(true)),
        (Some(true), false, Some(true)),
    ] {
        let h = Harness::start().await;
        h.fake.seed_agent("peer", "agent", json!({}));
        let chat = native(&h, CHAT, "native-a").await;
        let before = queue_answer(&h, "native-a", "peer", prior);
        let request = json!({"to":"peer","text":"synthetic"});
        // The fifth check is the first after the claim, before the send.
        let (mut proof, checks) = proof(&chat, &request, "key", 4);
        proof.at_refusal = Some(Box::new(move |core| {
            assert_eq!(answers(core)[0].claimed, Some(true), "claimed first");
            if successor {
                core.claim_socket_reply("native-a", &Endpoint::Name("peer".into()), None)
                    .unwrap();
            }
        }));
        let error = h
            .outbound
            .send_verified_native(proof, request.as_object().unwrap(), "key".into())
            .await
            .unwrap_err();
        assert_eq!(error.code, "fixture_authority_changed");
        assert_eq!(checks.load(Ordering::SeqCst), 5);
        assert!(h.fake.calls("POST", "/v1/dm").is_empty());
        let after = answers(&h.core);
        assert_eq!(after.len(), before.len());
        assert_eq!(after[0].claimed, claimed_after, "{prior:?} {successor}");
        if claimed_after.is_none() {
            assert_eq!(after, before, "the automatic answer is the fallback again");
        }
        h.stop().await;
    }
}

#[tokio::test]
async fn native_reply_into_a_channel_thread_is_refused_before_any_claim_or_send() {
    let h = Harness::start().await;
    h.register(IN_CODEX, json!({"name": "codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    h.fake.seed_channel("swarm", &["codex-api", "alice"]);
    *h.injector.hint.lock().unwrap() = Some("[reply: curl relay]".into());
    let (delivery, parent) = h.fake.queue(
        "codex-api",
        "mention",
        Some("ch_swarm"),
        "alice",
        "@codex-api look",
    );
    eventually("delivered", || {
        h.fake.delivery_state(&delivery).map(|d| d.state).as_deref() == Some("acked")
    })
    .await;
    let chat = native(&h, CHAT, "native-a").await;
    // The native chat was shown the same channel-thread parent.
    h.core
        .store
        .update(|store| {
            let id_of = |name: &str| {
                store
                    .registrations
                    .iter()
                    .find(|r| r.name == name)
                    .unwrap()
                    .agent_id
                    .clone()
            };
            let (codex, native) = (id_of("codex-api"), id_of("native-a"));
            let mut route = store
                .reply_routes
                .iter()
                .flatten()
                .find(|r| r.agent_id == codex && r.message_id == parent)
                .expect("the delivered mention's route")
                .clone();
            route.agent_id = native;
            store.reply_routes.get_or_insert_with(Vec::new).push(route);
        })
        .unwrap();
    queue_answer(&h, "native-a", "alice", None);
    let before = answers(&h.core);
    let request = json!({"to":"alice","text":"synthetic","reply_to":parent});
    let (proof, _) = proof(&chat, &request, "key", usize::MAX);
    let error = h
        .outbound
        .send_verified_native(proof, request.as_object().unwrap(), "key".into())
        .await
        .unwrap_err();
    assert_eq!(error.code, "reply_target_not_direct");
    let replies = format!("/v1/messages/{parent}/replies");
    assert!(h.fake.calls("POST", &replies).is_empty());
    assert!(h.fake.calls("POST", "/v1/dm").is_empty());
    assert_eq!(answers(&h.core), before, "nothing claimed");

    // A process session still answers in that thread.
    h.call(
        IN_CODEX,
        "POST",
        "/send",
        json!({"to":"alice","text":"in the thread","reply_to":parent}),
    )
    .await
    .unwrap();
    assert_eq!(h.fake.calls("POST", &replies).len(), 1);
    h.stop().await;
}

/// Relaycast's SDK repeats a keyed POST after a 5xx, with no authority check
/// between attempts. A verified native send makes exactly one attempt, and
/// its outcome is unknown, so the automatic answer stays claimed.
#[tokio::test]
async fn a_native_send_is_never_repeated_by_the_sdk_after_a_server_error() {
    let h = Harness::start().await;
    h.fake.seed_agent("peer", "agent", json!({}));
    let chat = native(&h, CHAT, "native-a").await;
    queue_answer(&h, "native-a", "peer", None);
    h.fake.set_failing(&["POST /v1/dm"]);
    let request = json!({"to":"peer","text":"synthetic"});
    // Every check after the one before the send refuses: authority is
    // revoked while the first attempt is in flight.
    let (proof, checks) = proof(&chat, &request, "key", 5);
    let error = h
        .outbound
        .send_verified_native(proof, request.as_object().unwrap(), "key".into())
        .await
        .unwrap_err();
    assert_eq!(error.status, 503, "{}", error.code);
    let sent = h.fake.calls("POST", "/v1/dm");
    assert_eq!(sent.len(), 1, "one attempt, never an SDK repeat");
    assert_eq!(sent[0].idempotency_key.as_deref(), Some("key"));
    assert_eq!(sent[0].body["to"], "peer");
    assert_eq!(sent[0].body["text"], "synthetic");
    assert_eq!(checks.load(Ordering::SeqCst), 5, "no check after the send");
    assert_eq!(
        answers(&h.core)[0].claimed,
        Some(true),
        "may have been sent"
    );
    h.stop().await;
}
