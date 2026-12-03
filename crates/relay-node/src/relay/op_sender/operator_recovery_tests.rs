//! Explicit same-user bridge recovery with real Core state and typed routing.
use super::super::{
    Challenge, ChallengeRequest, EnrollRequest, EnrollmentTransport, Incarnation, KeyStore,
    Operation, SenderStates, TransportError,
};
use super::*;

async fn recovery_call(
    h: &Harness,
    method: &str,
    params: Value,
) -> Result<Value, crate::relay::protocol::RpcError> {
    let context = crate::relay::daemon::CallContext {
        peer_pid: Some(std::process::id() as i32),
        connection_id: Some(1),
    };
    crate::relay::methods::call(&h.core, &context, method, params)
        .await
        .expect("registered operator bridge method")
}

async fn recovery_cli_call(h: &Harness, method: &str, params: Value) -> anyhow::Result<Value> {
    let socket = h.config.paths.socket.clone();
    let method = method.to_string();
    tokio::task::spawn_blocking(move || {
        crate::relay::cli::call(Some(&socket), &method, params, Duration::from_secs(10))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn explicit_operator_recovery_is_pinned_and_never_discards_uncertain_signed_or_retire_work() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "explicit_operator_recovery_is_pinned_and_never_discards_uncertain_signed_or_retire_work"
    )) {
        return;
    }
    struct Unsigned;
    impl EnrollmentTransport for Unsigned {
        fn challenge(&self, _: &ChallengeRequest) -> Result<Challenge, TransportError> {
            Err(TransportError::Unavailable)
        }
        fn enroll(&self, _: &EnrollRequest) -> Result<Incarnation, TransportError> {
            panic!("unsigned fixture must not enroll")
        }
    }
    let (h, _model, private, _seen, agent, _fake) = gate_over_https_with_reply_driver(true).await;
    // The warm session send associated this process with Codex. The CLI
    // control uses the real peer PID, classified outside sessions here and
    // explicitly registered inside a session in the refusal phase below.
    h.sessions
        .1
        .lock()
        .unwrap()
        .remove(&(std::process::id() as i32));
    let states = SenderStates::new(&private);
    let keys = KeyStore::new(&private);
    assert!(super::super::run(&states, &keys, &agent, Operation::Renew, &Unsigned).is_err());
    let original = states.load(&agent).unwrap();
    let key_before = keys.load(&agent).unwrap().unwrap().public_key();
    let pending = original.pending.as_ref().unwrap();
    assert!(pending.signature.is_none());
    let pending_id = pending.enrollment_request_id.clone();
    let status = recovery_cli_call(&h, "sender_proof.status", json!({"name":"codex-api"}))
        .await
        .unwrap();
    assert_eq!(status["local_agent_id"], agent);
    assert_eq!(status["pending"]["enrollment_request_id"], pending_id);
    assert_eq!(status["pending"]["abandonable"], true);
    let fields = status["pending"].as_object().unwrap();
    assert_eq!(
        fields.len(),
        3,
        "status exposes only operation, request ID and safe classification"
    );
    let params = |actor: &str, id: &str| json!({"name":"codex-api","expected_local_agent_id":actor,"expected_enrollment_request_id":id});
    let wrong_actor = recovery_cli_call(
        &h,
        "sender_proof.abandon_pending",
        params("different-local-actor", &pending_id),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(wrong_actor.contains("expected local sender identity"));
    let stale = recovery_cli_call(
        &h,
        "sender_proof.abandon_pending",
        params(&agent, "different-pending-id"),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(stale.contains("pending operation changed"));
    assert_eq!(states.load(&agent).unwrap(), original);
    let pid = std::process::id() as i32;
    let registered_session = h.sessions.1.lock().unwrap().get(&IN_CODEX).unwrap().clone();
    assert!(
        !h.sessions.1.lock().unwrap().contains_key(&pid),
        "actual CLI caller starts outside registered sessions"
    );
    h.sessions.call_from(pid, registered_session);
    let refused = recovery_cli_call(
        &h,
        "sender_proof.abandon_pending",
        params(&agent, &pending_id),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        refused.contains("person's agents"),
        "actual bridge applies the session person-control guard"
    );
    assert_eq!(
        states.load(&agent).unwrap(),
        original,
        "denied recovery cannot clear pending authority"
    );
    assert_eq!(keys.load(&agent).unwrap().unwrap().public_key(), key_before);
    let readonly = recovery_cli_call(&h, "sender_proof.status", json!({"name":"codex-api"}))
        .await
        .unwrap();
    assert_eq!(
        readonly, status,
        "safe status remains available under its separate read-only policy"
    );
    h.sessions.1.lock().unwrap().remove(&pid);
    let actor_guard = states.lock(&agent).unwrap();
    let busy = recovery_call(
        &h,
        "sender_proof.abandon_pending",
        params(&agent, &pending_id),
    )
    .await
    .unwrap_err();
    assert_eq!(busy.data.kind, crate::relay::protocol::ErrorKind::Busy);
    drop(actor_guard);
    let token_before = h.core.store.read(|s| s.tokens["codex-api"].clone());
    h.core
        .store
        .update_current(|s| {
            s.tokens.remove("codex-api");
        })
        .unwrap();
    let path = private
        .join("op-sender-state")
        .join(format!("{agent}.json"));
    let save = |state: &super::super::SenderState| {
        std::fs::write(&path, serde_json::to_vec(state).unwrap()).unwrap();
        std::fs::File::open(&path).unwrap().sync_all().unwrap();
        states.settle().unwrap();
    };
    for retire in [false, true] {
        let mut blocked = original.clone();
        let p = blocked.pending.as_mut().unwrap();
        p.signature = Some("PUBLIC-TEST-signed-step-marker".into());
        if retire {
            p.operation = Operation::Retire;
            p.terminal = true;
        }
        save(&blocked);
        let status = recovery_call(&h, "sender_proof.status", json!({"name":"codex-api"}))
            .await
            .unwrap();
        assert_eq!(status["pending"]["abandonable"], false);
        let refused = recovery_cli_call(
            &h,
            "sender_proof.abandon_pending",
            params(&agent, &pending_id),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(refused.contains("cannot be abandoned"));
        assert_eq!(
            states.load(&agent).unwrap(),
            blocked,
            "blocked operation preserved exactly"
        );
    }
    for terminal in [false, true] {
        let mut allowed = original.clone();
        if terminal {
            let p = allowed.pending.as_mut().unwrap();
            p.terminal = true;
            p.signature = Some("PUBLIC-TEST-definitively-refused".into());
        }
        save(&allowed);
        let answer = recovery_cli_call(
            &h,
            "sender_proof.abandon_pending",
            params(&agent, &pending_id),
        )
        .await
        .unwrap();
        assert_eq!(answer["abandoned_operation"], "renew");
        let after = states.load(&agent).unwrap();
        let mut expected = allowed.clone();
        expected.pending = None;
        assert_eq!(
            after, expected,
            "only the explicitly selected safe pending operation is removed"
        );
        assert_eq!(keys.load(&agent).unwrap().unwrap().public_key(), key_before);
        let again = recovery_call(
            &h,
            "sender_proof.abandon_pending",
            params(&agent, &pending_id),
        )
        .await
        .unwrap();
        assert!(again["abandoned_operation"].is_null());
    }
    h.core
        .store
        .update_current(|s| {
            s.tokens.insert("codex-api".into(), token_before);
        })
        .unwrap();
    socket_send(
        &h,
        json!({"to":"alice","text":"existing family still works"}),
        "operator-recovery-positive",
    )
    .await
    .unwrap();
    h.stop().await;
}
