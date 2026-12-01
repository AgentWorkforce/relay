//! Protected sends through the actual session socket `/send`, against local
//! HTTPS fakes (an Engine, and relaygate's token binding), with the core
//! test harness. `cfg(test)` only: a fake's own CA is trusted for its own
//! origin alone through `relay::test_tls`, which no non-test build contains.
#![allow(dead_code, unused_imports, unused_macros)]
#![allow(clippy::all)]

#[path = "../../../tests/support/bridge.rs"]
pub mod bridge;
#[path = "../../../tests/support/fake_relaycast.rs"]
pub mod fake_relaycast;
#[path = "../../../tests/support/op_sender_tls.rs"]
pub mod op_sender_tls;

mod support {
    pub use super::{bridge, fake_relaycast, op_sender_tls};
}

include!("../../../tests/support/outbound_harness.rs");

/// One keyed `/send` over the actual session socket (HTTP over the Unix
/// socket, as `curl --unix-socket` makes it), from this process as the
/// harness's Codex session: socket parsing, peer authorization and routing
/// included.
async fn socket_send(h: &Harness, body: Value, key: &str) -> Result<Value, OutboundError> {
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
        "POST /send HTTP/1.1\r\nHost: relay\r\nIdempotency-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let (status, answer) = http(&h.relay_socket, raw.as_bytes()).await;
    if status == 200 {
        return Ok(answer["data"].clone());
    }
    Err(OutboundError {
        status,
        code: answer["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        message: answer["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        retry_after_secs: None,
    })
}

// MARK: Test trust isolation

fn challenge(url: &str) -> Result<super::Challenge, super::TransportError> {
    use super::EnrollmentTransport as _;
    let client = super::http::Client::new(url, "at_isolation").unwrap();
    client.challenge(&super::ChallengeRequest {
        operation: super::Operation::Enroll,
        enrollment_request_id: "isolation-1".into(),
        approved_enrollment_ref: "approved-tls".into(),
        runtime_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
        expected_current_id: None,
    })
}

fn challenger() -> support::op_sender_tls::Responder {
    Box::new(support::op_sender_tls::enrollment)
}

// Two fakes with distinct CAs: a client for each origin trusts only that
// fake's CA. A fake whose certificate another CA issued is refused before
// any request, as is a fake with no test trust; the shared platform
// configuration trusts neither; and a stopped fake's trust is withdrawn.
#[tokio::test]
async fn test_trust_is_per_origin_and_never_reaches_platform_clients() {
    use support::op_sender_tls::{start_with, A, B};
    let a = start_with(&A, Some(A.ca), challenger());
    let b = start_with(&B, Some(B.ca), challenger());
    let (ua, ub) = (a.url.clone(), b.url.clone());
    let (ra, rb) = tokio::task::spawn_blocking(move || (challenge(&ua), challenge(&ub)))
        .await
        .unwrap();
    assert!(ra.is_ok(), "{ra:?}");
    assert!(rb.is_ok(), "{rb:?}");
    // B's server certificate, with A's CA trusted for its origin.
    let crossed = start_with(&B, Some(A.ca), challenger());
    // No test trust at all.
    let untrusted = start_with(&A, None, challenger());
    let (uc, uu) = (crossed.url.clone(), untrusted.url.clone());
    let (rc, ru) = tokio::task::spawn_blocking(move || (challenge(&uc), challenge(&uu)))
        .await
        .unwrap();
    assert!(rc.is_err() && ru.is_err(), "{rc:?} {ru:?}");
    assert!(crossed.seen.lock().unwrap().is_empty(), "refused at TLS");
    assert!(untrusted.seen.lock().unwrap().is_empty(), "refused at TLS");
    // The shared platform configuration (Cloud, SDK, WebSocket clients).
    let platform = reqwest::Client::builder()
        .use_preconfigured_tls((*crate::relay::websocket_tls::client_config()).clone())
        .build()
        .unwrap();
    for url in [&a.url, &b.url] {
        assert!(platform
            .get(format!("{url}/v1/agent"))
            .send()
            .await
            .is_err());
    }
    assert!(a.seen.lock().unwrap().len() == 1 && b.seen.lock().unwrap().len() == 1);
    let origin = a.url.clone();
    drop(a);
    assert!(crate::relay::test_tls::for_origin(&origin).is_none());
    assert!(crate::relay::test_tls::for_origin(&b.url).is_some());
}

/// An opted-in agent ("codex-api") with a test-owned enrollment at an
/// HTTPS fake Engine, which is also its Relaycast origin. The fake's TEST CA
/// is trusted only by this test build (`op_sender::http::trust_test_root`).
/// Returns the harness, the agent's id, its private directory and the fake's
/// request log.
async fn opted_in_over_https(
    gate: bool,
    responder: support::op_sender_tls::Responder,
) -> (
    Harness,
    String,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    support::op_sender_tls::Fake,
) {
    use agent_relay_node::relay::op_sender::{self, http, KeyStore, Operation, SenderStates};
    use support::op_sender_tls as tls;
    // The fake's CA is trusted for its own origin only, while it runs.
    let fake = tls::start(responder);
    let (engine, seen) = (fake.url.clone(), fake.seen.clone());
    let h = if gate {
        Harness::start_gate().await
    } else {
        Harness::start().await
    };
    h.register(IN_CODEX, json!({"name": "codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    let agent_id = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()
    });
    SenderStates::new(&private)
        .set_approved_ref(&agent_id, Some("approved-tls"))
        .unwrap();
    let (dir, agent, url) = (private.clone(), agent_id.clone(), engine.clone());
    tokio::task::spawn_blocking(move || {
        let client = http::Client::new(&url, "at_enroll").unwrap();
        op_sender::run(
            &SenderStates::new(&dir),
            &KeyStore::new(&dir),
            &agent,
            Operation::Enroll,
            &client,
        )
    })
    .await
    .unwrap()
    .unwrap();
    h.core
        .store
        .update(|s| {
            for r in s.registrations.iter_mut().filter(|r| r.name == "codex-api") {
                r.base_url = engine.clone();
            }
        })
        .unwrap();
    (h, agent_id, private, seen, fake)
}

/// The fake Engine's sends: each key's message gets one id, kept for
/// that key (Relaycast's idempotency).
fn engine_sends() -> impl Fn(&support::op_sender_tls::Seen) -> Option<(u16, String)> {
    let ids: Mutex<std::collections::HashMap<String, String>> = Mutex::default();
    move |r| {
        let key = r.header("Idempotency-Key").unwrap_or_default().to_string();
        let mut ids = ids.lock().unwrap();
        let next = format!("5000000000000000{:02}", ids.len() + 1);
        let id = ids.entry(key).or_insert(next).clone();
        Some((
            201,
            json!({"ok": true, "data": {"id": id, "message": {"id": id}}}).to_string(),
        ))
    }
}

#[tokio::test]
async fn an_opted_in_agent_sends_protected_dms_and_replies_through_send() {
    // OP#106 positive path through the real Core socket /send.
    use agent_relay_node::relay::store::{Destination, Reply};
    use support::op_sender_tls as tls;
    let sends = engine_sends();
    let (h, agent_id, _, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            "/v1/dm" | "/v1/messages/888/replies" => {
                if r.header("Idempotency-Key") == Some("reply-refused") {
                    return tls::fail(409, "sender_incarnation_stale");
                }
                sends(r)
            }
            _ => tls::enrollment(r),
        }),
    )
    .await;
    let count = |path: &str| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == path)
            .count()
    };

    // A protected DM: signed, keyed, journaled, and its id returned.
    let sent = socket_send(
        &h,
        json!({"to": "alice", "text": "protected hello"}),
        "dm-1",
    )
    .await
    .unwrap();
    let dm_id = sent["message_id"].as_str().unwrap().to_string();
    assert_eq!(dm_id, "500000000000000001", "the Engine's own id");
    let dm = seen
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.path == "/v1/dm")
        .unwrap()
        .clone();
    assert_eq!(dm.header("Idempotency-Key"), Some("dm-1"));
    assert_eq!(dm.header("Relay-Sender-Incarnation"), Some("si_tls_1"));
    assert!(dm
        .header("Relay-Sender-Proof")
        .is_some_and(|p| !p.is_empty()));
    assert!(dm.header("Authorization").is_some());
    let body: Value = serde_json::from_slice(&dm.body).unwrap();
    assert_eq!(
        body,
        json!({"to": "alice", "text": "protected hello", "mode": "wait"})
    );
    // Same key again: the original receipt from the journal, no new request.
    let again = socket_send(
        &h,
        json!({"to": "alice", "text": "protected hello"}),
        "dm-1",
    )
    .await
    .unwrap();
    assert_eq!(again["message_id"], dm_id.as_str());
    assert_eq!(count("/v1/dm"), 1);

    // A protected reply beneath a parent that has an eligible, unclaimed
    // automatic answer.
    let reply = |claimed: Option<bool>| Reply {
        agent_id: agent_id.clone(),
        message_id: "888".into(),
        destination: Destination::thread("888"),
        claimed,
        sender_name: Some("alice".into()),
        sender_address: None,
        channel_id: None,
        routing_version: Some(1),
    };
    let set_claim = |claimed: Option<bool>| {
        let r = reply(claimed);
        h.core
            .store
            .update(move |s| {
                s.record_reply_route(&r.agent_id, "888");
                let replies = s.replies.get_or_insert_with(Vec::new);
                replies.retain(|x| x.message_id != "888");
                replies.push(r);
            })
            .unwrap();
    };
    let claim = || {
        h.core.store.read(|s| {
            s.replies
                .iter()
                .flatten()
                .find(|r| r.message_id == "888")
                .and_then(|r| r.claimed)
        })
    };
    set_claim(None);
    let replied = socket_send(
        &h,
        json!({"to": "alice", "text": "protected reply", "reply_to": "888"}),
        "reply-1",
    )
    .await
    .unwrap();
    assert!(replied["message_id"].is_string());
    assert_eq!(count("/v1/messages/888/replies"), 1);
    let reply_req = seen
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.path == "/v1/messages/888/replies")
        .unwrap()
        .clone();
    assert_eq!(
        serde_json::from_slice::<Value>(&reply_req.body).unwrap(),
        json!({"text": "protected reply"})
    );

    // A cached acceptance: the original receipt, no request, and the
    // eligible automatic answer stays unclaimed.
    set_claim(None);
    let cached = socket_send(
        &h,
        json!({"to": "alice", "text": "protected reply", "reply_to": "888"}),
        "reply-1",
    )
    .await
    .unwrap();
    assert_eq!(cached["message_id"], replied["message_id"]);
    assert_eq!(count("/v1/messages/888/replies"), 1);
    assert_eq!(claim(), None, "a cached acceptance claims nothing");

    // A refusal is recorded; replayed, it is the same refusal with no
    // request, and the eligible automatic answer stays unclaimed.
    set_claim(None);
    let body = json!({"to": "alice", "text": "refused", "reply_to": "888"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "reply-refused").await),
        (409, "sender_proof_refused".into())
    );
    let attempts = count("/v1/messages/888/replies");
    set_claim(None);
    assert_eq!(
        code(socket_send(&h, body, "reply-refused").await),
        (409, "sender_proof_refused".into())
    );
    assert_eq!(
        count("/v1/messages/888/replies"),
        attempts,
        "no new request"
    );
    assert_eq!(claim(), None, "a cached refusal claims nothing");
    h.stop().await;
}

/// A Gate agent opted in over HTTPS against [`GateModel`] (relaygate's
/// token binding), enrolled with a separate test bearer, then one warm-up
/// protected DM ("warm", message ...01), which binds the agent's own Gate
/// token by a same-key renewal first.
async fn gate_over_https() -> (
    Harness,
    Arc<support::op_sender_tls::GateModel>,
    std::path::PathBuf,
    Arc<Mutex<Vec<support::op_sender_tls::Seen>>>,
    String,
    support::op_sender_tls::Fake,
) {
    let model = Arc::new(support::op_sender_tls::GateModel::default());
    model.state.lock().unwrap().valid.insert("at_enroll".into());
    let answer = model.clone();
    let (h, agent_id, private, seen, fake) =
        opted_in_over_https(true, Box::new(move |r| answer.answer(r))).await;
    let token = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.agent_id = agent_id.clone();
        g.valid.insert(token);
    }
    let warm = socket_send(&h, json!({"to": "alice", "text": "warm"}), "warm")
        .await
        .unwrap();
    assert_eq!(warm["message_id"], "500000000000000001");
    (h, model, private, seen, agent_id, fake)
}

fn gate_token_of(h: &Harness) -> String {
    h.core
        .store
        .read(|s| s.tokens.get("codex-api").cloned())
        .unwrap()
        .expose()
        .to_string()
}

fn sender_state(
    private: &std::path::Path,
    agent: &str,
) -> agent_relay_node::relay::op_sender::SenderState {
    agent_relay_node::relay::op_sender::SenderStates::new(private)
        .load(agent)
        .unwrap()
}

fn requests(
    seen: &Mutex<Vec<support::op_sender_tls::Seen>>,
    path: &str,
    key: Option<&str>,
) -> Vec<support::op_sender_tls::Seen> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == path && (key.is_none() || r.header("Idempotency-Key") == key))
        .cloned()
        .collect()
}

const ENROLL: &str = "/v1/agent/sender-incarnation/enroll";

fn sha256_hex(text: &str) -> String {
    agent_relay_node::relay::op_sender::sha256_hex(text.as_bytes())
}

// relaygate binds an incarnation to the exact token it was enrolled or
// renewed with. The agent's own Gate token is bound (a same-key renewal)
// before its first protected send; a 401 later renews the registration
// once, binds the new token the same way, preserving the incarnation and
// runtime key, and sends the identical frozen request: one message.
#[tokio::test]
async fn a_gate_agent_binds_each_token_by_renewal_and_resends_the_frozen_request_once() {
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    let before = sender_state(&private, &agent);
    let first = gate_token_of(&h);
    let renewals = requests(&seen, ENROLL, None);
    assert_eq!(
        renewals.len(),
        2,
        "the test enrollment, then the binding renewal"
    );
    let bind: Value = serde_json::from_slice(&renewals[1].body).unwrap();
    assert_eq!(bind["operation"], "renew");
    assert_eq!(bind["expected_current_id"], "si_tls_1");
    assert_eq!(
        renewals[1].header("Authorization"),
        Some(format!("Bearer {first}").as_str())
    );
    assert_eq!(before.bound_bearer_sha256, Some(sha256_hex(&first)));

    // The token expires.
    model.state.lock().unwrap().valid.remove(&first);
    let sent = socket_send(
        &h,
        json!({"to": "alice", "text": "after expiry"}),
        "gate-dm",
    )
    .await
    .unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    let renewed = gate_token_of(&h);
    assert_eq!(renewed, "rg_codex-api_renewed_1");
    assert_eq!(model.state.lock().unwrap().registers, 1);
    let renewals = requests(&seen, ENROLL, None);
    assert_eq!(renewals.len(), 3);
    let bind: Value = serde_json::from_slice(&renewals[2].body).unwrap();
    assert_eq!(
        (
            bind["operation"].as_str(),
            bind["expected_current_id"].as_str()
        ),
        (Some("renew"), Some("si_tls_1"))
    );
    assert_eq!(
        renewals[2].header("Authorization"),
        Some(format!("Bearer {renewed}").as_str())
    );
    let dms = requests(&seen, "/v1/dm", Some("gate-dm"));
    assert_eq!(dms.len(), 2, "one refused send and one resend");
    assert_eq!(
        dms[0].header("Authorization"),
        Some(format!("Bearer {first}").as_str())
    );
    assert_eq!(
        dms[1].header("Authorization"),
        Some(format!("Bearer {renewed}").as_str())
    );
    for name in ["Relay-Sender-Incarnation", "Relay-Sender-Proof"] {
        assert_eq!(dms[0].header(name), dms[1].header(name), "{name}");
    }
    assert_eq!(dms[0].body, dms[1].body, "the identical frozen request");
    let after = sender_state(&private, &agent);
    assert_eq!(
        after.incarnation, before.incarnation,
        "the same incarnation"
    );
    assert_eq!(after.bound_bearer_sha256, Some(sha256_hex(&renewed)));
    assert_eq!(
        model.state.lock().unwrap().accepted.len(),
        2,
        "warm and gate-dm, once each"
    );
    assert!(h.fake.calls("POST", "/v1/dm").is_empty(), "never unsigned");
    h.stop().await;
}

// Accepted, its answer lost, and the outcome lookup refused (401): in doubt
// until renewal, then the original message is answered, never sent again.
#[tokio::test]
async fn a_lost_acceptance_with_a_refused_outcome_is_recovered_after_renewal() {
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("lost".into());
        g.expire_on_accept = true;
    }
    let sent = socket_send(&h, json!({"to": "alice", "text": "lost"}), "lost")
        .await
        .unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
        1
    );
    assert_eq!(model.state.lock().unwrap().registers, 1);
    assert_eq!(
        model.state.lock().unwrap().accepted.len(),
        2,
        "one message for 'lost'"
    );
    h.stop().await;
}

// The same, but the renewal fails: in doubt with the same-key instruction,
// never "refused" or "nothing was sent"; the key later recovers the
// original once the bearer works again.
#[tokio::test]
async fn a_lost_acceptance_whose_renewal_fails_stays_in_doubt_and_recovers() {
    let (h, model, _, _, _, _fake) = gate_over_https().await;
    let token = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("lost".into());
        g.expire_on_accept = true;
        g.register_down = true;
    }
    let body = json!({"to": "alice", "text": "lost"});
    let doubt = socket_send(&h, body.clone(), "lost")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(
        doubt.message.contains("same Idempotency-Key"),
        "{}",
        doubt.message
    );
    assert_eq!(model.state.lock().unwrap().registers, 0);
    // relaygate accepts the bearer again.
    model.state.lock().unwrap().valid.insert(token);
    let recovered = socket_send(&h, body, "lost").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(
        model.state.lock().unwrap().accepted.len(),
        2,
        "one message for 'lost'"
    );
    h.stop().await;
}

// The registration renews but the new token cannot be bound (Control is
// unavailable): no unbound resend, in doubt; the pending renewal completes
// on the same key's retry, which then sends once.
#[tokio::test]
async fn a_renewed_token_that_cannot_be_bound_is_never_used_to_resend() {
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    let first = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.valid.remove(&first);
        g.control_down = true;
    }
    let body = json!({"to": "alice", "text": "unbound"});
    let doubt = socket_send(&h, body.clone(), "unbound")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(
        requests(&seen, "/v1/dm", Some("unbound")).len(),
        1,
        "no unbound resend"
    );
    assert!(
        sender_state(&private, &agent).pending.is_some(),
        "the renewal stays pending"
    );
    model.state.lock().unwrap().control_down = false;
    // The same key again: its original outcome is asked first (never
    // accepted), then the actor's own unfinished renewal of the same
    // incarnation is completed with the new token, and the frozen request
    // is sent once.
    let outcomes = requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len();
    let sent = socket_send(&h, body, "unbound").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    assert_eq!(
        requests(&seen, "/v1/agent/sender-incarnation/outcome", None).len(),
        outcomes + 1,
        "the original outcome first"
    );
    let state = sender_state(&private, &agent);
    assert!(state.pending.is_none());
    assert_eq!(state.incarnation.unwrap().id, "si_tls_1");
    assert_eq!(
        state.bound_bearer_sha256,
        Some(sha256_hex("rg_codex-api_renewed_1"))
    );
    assert_eq!(model.state.lock().unwrap().registers, 1);
    let dms = requests(&seen, "/v1/dm", Some("unbound"));
    assert_eq!(dms.len(), 2);
    assert_eq!(dms[0].body, dms[1].body);
    h.stop().await;
}

// A renewal answered with a different incarnation is not adopted, and
// nothing is resent under it.
#[tokio::test]
async fn a_renewal_that_changes_the_incarnation_is_never_adopted() {
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    let first = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.valid.remove(&first);
        g.renew_changes_epoch = true;
    }
    let doubt = socket_send(&h, json!({"to": "alice", "text": "epoch"}), "epoch")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(requests(&seen, "/v1/dm", Some("epoch")).len(), 1);
    let state = sender_state(&private, &agent);
    assert_eq!(state.incarnation.unwrap().id, "si_tls_1");
    assert!(state.pending.is_some());
    h.stop().await;
}

// After renewal and binding, the second admission cannot read the journal:
// the original may have been accepted (its answer was lost), so in doubt,
// and the same key recovers it once storage works: one message.
#[tokio::test]
async fn a_storage_fault_after_renewal_keeps_the_operation_in_doubt() {
    let (h, model, private, _, _, _fake) = gate_over_https().await;
    let dir = private.join("op-sender-outbox");
    let jammed = dir.clone();
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("jam".into());
        g.expire_on_accept = true;
        g.on_register = Some(Box::new(move || {
            std::fs::rename(&jammed, jammed.with_extension("aside")).unwrap();
            std::fs::write(&jammed, b"not a directory").unwrap();
        }));
    }
    let body = json!({"to": "alice", "text": "jam"});
    let doubt = socket_send(&h, body.clone(), "jam")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(!doubt.message.contains("nothing was sent"));
    // The registration (and its jam) completed within the send, which
    // awaited it before admitting again.
    assert_eq!(model.state.lock().unwrap().registers, 1);
    assert!(dir.is_file(), "jammed during the send");
    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(dir.with_extension("aside"), &dir).unwrap();
    let recovered = socket_send(&h, body, "jam").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2);
    h.stop().await;
}

// A plain 403 is not a renewable bearer: no re-registration, the operation
// stays pending (in doubt), and the same key sends it later.
#[tokio::test]
async fn a_forbidden_protected_send_does_not_renew_and_stays_recoverable() {
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    model
        .state
        .lock()
        .unwrap()
        .forbid
        .insert("forbidden".into());
    let body = json!({"to": "alice", "text": "forbidden"});
    let doubt = socket_send(&h, body.clone(), "forbidden")
        .await
        .expect_err("in doubt");
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert_eq!(
        model.state.lock().unwrap().registers,
        0,
        "no re-registration"
    );
    assert_eq!(requests(&seen, ENROLL, None).len(), 2, "no renewal either");
    model.state.lock().unwrap().forbid.clear();
    let sent = socket_send(&h, body, "forbidden").await.unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    h.stop().await;
}

// Storage faults through /send, worded for their phase: before anything is
// sent, "nothing was sent" and no request; after Relaycast accepted, "may
// have been accepted", and the same key recovers the original receipt.
#[tokio::test]
async fn an_opted_in_agent_reports_storage_faults_by_phase() {
    use support::op_sender_tls as tls;
    // The journal directory replaced by a file: nothing can be saved in it.
    fn jam(dir: &std::path::Path) {
        std::fs::rename(dir, dir.with_extension("aside")).unwrap();
        std::fs::write(dir, b"not a directory").unwrap();
    }
    fn unjam(dir: &std::path::Path) {
        std::fs::remove_file(dir).unwrap();
        std::fs::rename(dir.with_extension("aside"), dir).unwrap();
    }
    let outbox: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::default();
    let jam_on_accept = outbox.clone();
    let sends = engine_sends();
    let (h, _, private, seen, _fake) = opted_in_over_https(
        false,
        Box::new(move |r| match r.path.as_str() {
            "/v1/dm" => {
                // Accept, but first make the acceptance unrecordable.
                if let Some(dir) = jam_on_accept.lock().unwrap().take() {
                    jam(&dir);
                }
                sends(r)
            }
            _ => tls::enrollment(r),
        }),
    )
    .await;
    let dir = private.join("op-sender-outbox");
    std::fs::create_dir_all(&dir).unwrap();
    let dms = || {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/v1/dm")
            .count()
    };

    // Before the send, the journal cannot be read: whether this key was
    // ever sent cannot be told, so no promise that nothing was sent.
    jam(&dir);
    let unknown = socket_send(&h, json!({"to": "alice", "text": "unsaved"}), "before-send")
        .await
        .expect_err("refused");
    unjam(&dir);
    assert_eq!(
        (unknown.status, unknown.code.as_str()),
        (504, "send_in_doubt")
    );
    assert!(!unknown.message.contains("nothing was sent"));
    assert_eq!(dms(), 0);

    // A positively fresh operation (no journal entry for its key) refused
    // before any network: here its runtime key is missing.
    let keys = private.join("op-sender-keys");
    let key_file = std::fs::read_dir(&keys)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::rename(&key_file, key_file.with_extension("aside")).unwrap();
    let refused = socket_send(&h, json!({"to": "alice", "text": "fresh"}), "fresh-refused")
        .await
        .expect_err("refused");
    std::fs::rename(key_file.with_extension("aside"), &key_file).unwrap();
    assert_eq!(
        (refused.status, refused.code.as_str()),
        (409, "sender_proof_unconfigured")
    );
    assert!(
        refused.message.contains("nothing was sent"),
        "{}",
        refused.message
    );
    assert_eq!(dms(), 0, "nothing was sent");

    // After acceptance: the receipt cannot be recorded.
    *outbox.lock().unwrap() = Some(dir.clone());
    let body = json!({"to": "alice", "text": "accepted"});
    let doubt = socket_send(&h, body.clone(), "after-accept")
        .await
        .expect_err("in doubt");
    unjam(&dir);
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(
        doubt.message.contains("may have been accepted"),
        "{}",
        doubt.message
    );
    assert!(!doubt.message.contains("nothing was sent"));
    assert_eq!(dms(), 1);
    // The same key recovers the original message, not a second one.
    let recovered = socket_send(&h, body, "after-accept").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000001");
    h.stop().await;
}

// MARK: Original authority first (CORE-RENEW-1/2/3 at 9395072)

/// Requests to OP or registration routes (not the background delivery
/// polling, which any Gate agent does).
fn op_requests(seen: &Mutex<Vec<support::op_sender_tls::Seen>>) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|r| !r.path.starts_with("/v1/deliveries"))
        .count()
}

/// The agent's Gate token replaced (as a background renewal would) by one
/// relaygate accepts but has never bound.
fn swap_in_unbound_token(h: &Harness, model: &support::op_sender_tls::GateModel, token: &str) {
    model.state.lock().unwrap().valid.insert(token.into());
    let token = token.to_string();
    h.core
        .store
        .update(move |s| {
            s.tokens.insert(
                "codex-api".into(),
                crate::relay::workspace::Secret::new(token),
            );
        })
        .unwrap();
}

// Recorded answers are returned as they are: a changed token and an
// unavailable Control renew nothing and make no request at all.
#[tokio::test]
async fn cached_answers_take_no_renewal_and_make_no_request() {
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    model.state.lock().unwrap().stale.insert("refused".into());
    let accepted = socket_send(&h, json!({"to": "alice", "text": "a"}), "accepted")
        .await
        .unwrap();
    assert_eq!(accepted["message_id"], "500000000000000002");
    let refused = json!({"to": "alice", "text": "r"});
    assert_eq!(
        code(socket_send(&h, refused.clone(), "refused").await),
        (409, "sender_proof_refused".into())
    );
    swap_in_unbound_token(&h, &model, "rg_codex-api_background");
    model.state.lock().unwrap().control_down = true;
    let before = (op_requests(&seen), sender_state(&private, &agent));
    let again = socket_send(&h, json!({"to": "alice", "text": "a"}), "accepted")
        .await
        .unwrap();
    assert_eq!(again["message_id"], "500000000000000002");
    assert_eq!(
        code(socket_send(&h, refused, "refused").await),
        (409, "sender_proof_refused".into())
    );
    assert_eq!(op_requests(&seen), before.0, "no request");
    assert_eq!(
        sender_state(&private, &agent),
        before.1,
        "no lifecycle change"
    );
    h.stop().await;
}

// A pending operation frozen at origin A, while the agent's registration
// is now at origin B with another bearer: no request to B (or A), and no
// lifecycle change; it stays in doubt.
#[tokio::test]
async fn a_pending_operation_frozen_at_one_origin_makes_no_request_to_another() {
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    model.state.lock().unwrap().forbid.insert("pending".into());
    let body = json!({"to": "alice", "text": "p"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "pending").await),
        (504, "send_in_doubt".into())
    );
    let other = Arc::new(support::op_sender_tls::GateModel::default());
    other.state.lock().unwrap().valid.insert("rg_other".into());
    let answer = other.clone();
    let b = support::op_sender_tls::start(Box::new(move |r| answer.answer(r)));
    let url = b.url.clone();
    h.core
        .store
        .update(move |s| {
            for r in s.registrations.iter_mut().filter(|r| r.name == "codex-api") {
                r.base_url = url.clone();
            }
            s.tokens.insert(
                "codex-api".into(),
                crate::relay::workspace::Secret::new("rg_other"),
            );
        })
        .unwrap();
    let before = (op_requests(&seen), sender_state(&private, &agent));
    assert_eq!(
        code(socket_send(&h, body, "pending").await),
        (504, "send_in_doubt".into())
    );
    assert!(op_requests(&b.seen) == 0, "nothing to origin B");
    assert_eq!(op_requests(&seen), before.0, "nothing to origin A");
    assert_eq!(
        sender_state(&private, &agent),
        before.1,
        "no lifecycle change"
    );
    h.stop().await;
}

// An operation from before an approved-ref change is answered by its
// original outcome only (relaygate allows that on any valid token): no
// renewal under the changed approval, no resend, one message.
#[tokio::test]
async fn an_old_operation_after_a_ref_change_is_recovered_by_its_outcome_only() {
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("old".into());
        g.expire_on_accept = true;
        g.register_down = true;
    }
    let body = json!({"to": "alice", "text": "old"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "old").await),
        (504, "send_in_doubt".into())
    );
    super::SenderStates::new(&private)
        .set_approved_ref(&agent, Some("approved-other"))
        .unwrap();
    swap_in_unbound_token(&h, &model, "rg_codex-api_background");
    model.state.lock().unwrap().control_down = true;
    let enrolls = requests(&seen, ENROLL, None).len();
    let recovered = socket_send(&h, body, "old").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(requests(&seen, ENROLL, None).len(), enrolls, "no renewal");
    assert_eq!(requests(&seen, "/v1/dm", Some("old")).len(), 1, "no resend");
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2);
    h.stop().await;
}

// Accepted with its answer lost, the outcome refused (401), the token
// renewed but not bindable (Control down). No retry is ever told nothing
// was sent: the next one learns the original outcome.
#[tokio::test]
async fn a_retry_of_a_lost_acceptance_never_promises_nothing_was_sent() {
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("lost".into());
        g.expire_on_accept = true;
        g.control_down = true;
    }
    let body = json!({"to": "alice", "text": "lost"});
    let first = socket_send(&h, body.clone(), "lost")
        .await
        .expect_err("in doubt");
    assert_eq!((first.status, first.code.as_str()), (504, "send_in_doubt"));
    // Control is still down.
    let again = socket_send(&h, body, "lost").await.unwrap();
    assert_eq!(again["message_id"], "500000000000000002");
    assert_eq!(requests(&seen, "/v1/dm", Some("lost")).len(), 1);
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2);
    h.stop().await;
}

// After a lost acceptance, the next call cannot read the journal: in
// doubt, no request, never "nothing was sent"; restored, it recovers the
// original.
#[tokio::test]
async fn an_unreadable_journal_on_a_retry_stays_in_doubt() {
    let (h, model, private, seen, _, _fake) = gate_over_https().await;
    let token = gate_token_of(&h);
    {
        let mut g = model.state.lock().unwrap();
        g.drop_answer.insert("lost".into());
        g.expire_on_accept = true;
        g.register_down = true;
    }
    let body = json!({"to": "alice", "text": "lost"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "lost").await),
        (504, "send_in_doubt".into())
    );
    let dir = private.join("op-sender-outbox");
    std::fs::rename(&dir, dir.with_extension("aside")).unwrap();
    std::fs::write(&dir, b"not a directory").unwrap();
    let before = op_requests(&seen);
    let doubt = socket_send(&h, body.clone(), "lost")
        .await
        .expect_err("in doubt");
    std::fs::remove_file(&dir).unwrap();
    std::fs::rename(dir.with_extension("aside"), &dir).unwrap();
    assert_eq!((doubt.status, doubt.code.as_str()), (504, "send_in_doubt"));
    assert!(!doubt.message.contains("nothing was sent"));
    assert_eq!(op_requests(&seen), before, "no request");
    model.state.lock().unwrap().valid.insert(token);
    let recovered = socket_send(&h, body, "lost").await.unwrap();
    assert_eq!(recovered["message_id"], "500000000000000002");
    assert_eq!(model.state.lock().unwrap().accepted.len(), 2);
    h.stop().await;
}

// Where directory sync is unsupported (as on Windows), an ordinary Gate
// agent still sends, with no OP request; a real I/O error still fails
// closed.
#[tokio::test]
async fn an_ordinary_gate_agent_sends_where_directory_sync_is_unsupported() {
    let h = Harness::start_gate().await;
    h.register(IN_CODEX, json!({"name": "codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    let unsupported = super::test_sync::unsupported_under(&private);
    for key in [None, Some("ordinary-key")] {
        let body = json!({"to": "alice", "text": "ordinary"});
        let sent = match key {
            Some(key) => socket_send(&h, body, key).await,
            None => h.call(IN_CODEX, "POST", "/send", body).await,
        }
        .unwrap();
        assert!(sent["message_id"].is_string(), "{sent}");
    }
    assert!(h
        .fake
        .requests()
        .iter()
        .all(|r| !r.path.starts_with("/v1/agent/sender-incarnation")));
    assert!(!private.join("op-sender-outbox").exists());
    drop(unsupported);
    // A real I/O error is no "unsupported": fail closed.
    let state = private.join("op-sender-state");
    let _ = std::fs::remove_dir_all(&state);
    std::fs::write(&state, b"not a directory").unwrap();
    let failed = h
        .call(
            IN_CODEX,
            "POST",
            "/send",
            json!({"to": "alice", "text": "io"}),
        )
        .await;
    assert!(failed.is_err(), "{failed:?}");
    h.stop().await;
}

// The same Unsupported sync for an opted-in agent, and for a journaled
// operation after opting out: protected guarantees need it, so both are
// refused with no request.
#[tokio::test]
async fn protected_and_journaled_sends_fail_closed_where_directory_sync_is_unsupported() {
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    model.state.lock().unwrap().forbid.insert("pending".into());
    let body = json!({"to": "alice", "text": "p"});
    assert_eq!(
        code(socket_send(&h, body.clone(), "pending").await),
        (504, "send_in_doubt".into())
    );
    model.state.lock().unwrap().forbid.clear();
    let _unsupported = super::test_sync::unsupported_under(&private);
    let before = op_requests(&seen);
    let fresh = socket_send(&h, json!({"to": "alice", "text": "u"}), "u1").await;
    assert!(fresh.is_err(), "{fresh:?}");
    super::SenderStates::new(&private)
        .set_approved_ref(&agent, None)
        .unwrap_err();
    // Opting out needs the same durability; with it restored, opt out and
    // make sync unsupported again.
    drop(_unsupported);
    super::SenderStates::new(&private)
        .set_approved_ref(&agent, None)
        .unwrap();
    let _unsupported = super::test_sync::unsupported_under(&private);
    let journaled = socket_send(&h, body, "pending").await;
    assert!(journaled.is_err(), "{journaled:?}");
    assert_eq!(op_requests(&seen), before, "no request");
    h.stop().await;
}

// The agent's token expired before it was ever bound: relaygate refuses the
// binding renewal (401). The Gate registration is renewed once, the new
// token bound, and the message sent; nothing went out on the refused one.
#[tokio::test]
async fn a_token_refused_while_binding_renews_the_registration_once() {
    let (h, model, _, seen, _, _fake) = gate_over_https().await;
    // A token Core holds but relaygate no longer accepts, never bound.
    h.core
        .store
        .update(|s| {
            s.tokens.insert(
                "codex-api".into(),
                crate::relay::workspace::Secret::new("rg_codex-api_expired"),
            );
        })
        .unwrap();
    let sent = socket_send(&h, json!({"to": "alice", "text": "x"}), "expired")
        .await
        .unwrap();
    assert_eq!(sent["message_id"], "500000000000000002");
    assert_eq!(model.state.lock().unwrap().registers, 1);
    assert_eq!(requests(&seen, "/v1/dm", Some("expired")).len(), 1);
    assert_eq!(gate_token_of(&h), "rg_codex-api_renewed_1");
    h.stop().await;
}

// An invalid protected request is refused before any binding renewal: no
// lifecycle traffic for a send that could never be made.
#[tokio::test]
async fn an_invalid_request_never_renews_a_binding() {
    let (h, model, private, seen, agent, _fake) = gate_over_https().await;
    swap_in_unbound_token(&h, &model, "rg_codex-api_background");
    let agent_id = agent.clone();
    h.core
        .store
        .update(move |s| s.record_reply_route(&agent_id, "abc"))
        .unwrap();
    let before = (
        requests(&seen, ENROLL, None).len(),
        sender_state(&private, &agent),
    );
    let refused = socket_send(
        &h,
        json!({"to": "alice", "text": "x", "reply_to": "abc"}),
        "bad",
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(requests(&seen, ENROLL, None).len(), before.0, "no renewal");
    assert_eq!(sender_state(&private, &agent), before.1);
    h.stop().await;
}
