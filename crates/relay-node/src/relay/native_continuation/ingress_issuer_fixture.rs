//! Synthetic producer for response-policy-authority review. No runtime
//! registration, credential loading, enrollment, or dispatch calls.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use ring::signature::{self, KeyPair};
use serde::Serialize;

#[derive(Clone, Copy, Serialize)]
struct Scope<'a> {
    policy_version: &'static str,
    workspace_id: &'a str,
    message_id: &'a str,
    delivery_id: &'a str,
    sender_id: &'a str,
    recipient_id: &'a str,
    session_id: &'a str,
    owner_id: &'a str,
}

#[derive(Clone, Copy)]
struct CapturedIngress<'a> {
    scope: Scope<'a>,
    event_id: &'a str,
    producer_id: &'a str,
    registration_epoch: &'a str,
    reply_required: Option<bool>,
    authenticated: bool,
    received_at: Option<&'a str>,
}

#[derive(Serialize)]
struct Claims<'a> {
    contract_version: &'static str,
    proof_id: &'a str,
    issuer: &'static str,
    purpose: &'static str,
    intended_verifier: &'static str,
    issued_at: &'a str,
    expires_at: &'a str,
    #[serde(flatten)]
    scope: Scope<'a>,
    event_id: &'a str,
    producer_id: &'a str,
    registration_epoch: &'a str,
    reply_required: bool,
    received_at: &'a str,
}

const FIXTURE_SEED: [u8; 32] = [0x42; 32];
const FIXTURE_KID: &str = "fixture-ingress-ed25519";

fn encode_jws(payload: &[u8], seed: &[u8; 32], kid: &str) -> String {
    #[derive(Serialize)]
    struct ProtectedHeader<'a> {
        alg: &'static str,
        typ: &'static str,
        kid: &'a str,
    }

    let protected = serde_json::to_vec(&ProtectedHeader {
        alg: "EdDSA",
        typ: "relaycast-policy-ingress-v1+jws",
        kid,
    })
    .unwrap();
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(protected),
        URL_SAFE_NO_PAD.encode(payload)
    );
    let key = signature::Ed25519KeyPair::from_seed_unchecked(seed).unwrap();
    let signature = key.sign(signing_input.as_bytes());
    format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()))
}

fn issue(
    captured: CapturedIngress<'_>,
    current_epoch: &str,
    proof_id: &str,
    issued_at: &str,
    expires_at: &str,
) -> Option<String> {
    if !captured.authenticated
        || captured.reply_required != Some(true)
        || captured.registration_epoch != current_epoch
    {
        return None;
    }
    let received_at = captured.received_at?;
    let utc = |text: &str| {
        text.ends_with('Z')
            .then(|| chrono::DateTime::parse_from_rfc3339(text).ok())
            .flatten()
    };
    let issued = utc(issued_at)?;
    if utc(received_at)? > issued || issued >= utc(expires_at)? {
        return None;
    }
    let claims = Claims {
        contract_version: "response-policy-authority.v1",
        proof_id,
        issuer: "fixture-issuer",
        purpose: "relay.ingress.v1",
        intended_verifier: "fixture-policy-verifier",
        issued_at,
        expires_at,
        scope: captured.scope,
        event_id: captured.event_id,
        producer_id: captured.producer_id,
        registration_epoch: captured.registration_epoch,
        reply_required: true,
        received_at,
    };
    Some(encode_jws(
        &serde_json::to_vec(&claims).unwrap(),
        &FIXTURE_SEED,
        FIXTURE_KID,
    ))
}

fn captured() -> CapturedIngress<'static> {
    CapturedIngress {
        scope: Scope {
            policy_version: "response-sla.v1",
            workspace_id: "fixture-workspace",
            message_id: "fixture-message",
            delivery_id: "fixture-delivery",
            sender_id: "fixture-sender",
            recipient_id: "fixture-recipient",
            session_id: "fixture-session",
            owner_id: "fixture-owner",
        },
        event_id: "fixture-event",
        producer_id: "fixture-producer",
        registration_epoch: "fixture-epoch",
        reply_required: Some(true),
        authenticated: true,
        received_at: Some("2026-11-30T20:00:00Z"),
    }
}

fn mint(captured: CapturedIngress<'_>, epoch: &str) -> Option<String> {
    issue(captured, epoch, "fixture-proof", "2026-11-30T20:04:00Z", "2026-11-30T20:05:00Z")
}

#[test]
fn synthetic_ingress_issuer_preserves_original_time_and_scope_after_busy_wait() {
    let captured = captured();
    let token = mint(captured, "fixture-epoch").unwrap();
    assert_eq!(token, mint(captured, "fixture-epoch").unwrap());
    let (signing_input, signature) = token.rsplit_once('.').unwrap();
    let (protected, payload) = signing_input.split_once('.').unwrap();
    let key = signature::Ed25519KeyPair::from_seed_unchecked(&FIXTURE_SEED).unwrap();
    signature::UnparsedPublicKey::new(&signature::ED25519, key.public_key().as_ref())
        .verify(signing_input.as_bytes(), &URL_SAFE_NO_PAD.decode(signature).unwrap())
        .unwrap();
    let header: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(protected).unwrap()).unwrap();
    assert_eq!(header, serde_json::json!({
        "alg": "EdDSA",
        "typ": "relaycast-policy-ingress-v1+jws",
        "kid": FIXTURE_KID,
    }));
    let claims: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
    assert_eq!(claims["purpose"], "relay.ingress.v1");
    assert_eq!(claims["intended_verifier"], "fixture-policy-verifier");
    assert_eq!(claims["received_at"], "2026-11-30T20:00:00Z");
    assert_eq!(claims["issued_at"], "2026-11-30T20:04:00Z");
    assert_eq!(claims["registration_epoch"], "fixture-epoch");
    assert_eq!(claims["delivery_id"], "fixture-delivery");

    let mut changed = captured;
    changed.scope.delivery_id = "another-delivery";
    assert_ne!(token, mint(changed, "fixture-epoch").unwrap());
}

#[test]
fn synthetic_ingress_issuer_refuses_unqualified_intent_epoch_and_time() {
    let valid = captured();
    assert!(mint(valid, "another-epoch").is_none());
    for unqualified in [
        CapturedIngress { authenticated: false, ..valid },
        CapturedIngress { reply_required: None, ..valid },
        CapturedIngress { reply_required: Some(false), ..valid },
        CapturedIngress { received_at: None, ..valid },
        CapturedIngress { received_at: Some("2026-11-30T20:04:01Z"), ..valid },
    ] {
        assert!(mint(unqualified, "fixture-epoch").is_none());
    }
}

#[test]
fn synthetic_ingress_public_vector_matches_rust_signing_input() {
    // Published in Relaycast #732, issue comment 7292763302.
    let vector: serde_json::Value =
        serde_json::from_str(include_str!("synthetic_ingress_public_vector.json")).unwrap();
    let token = vector["token"].as_str().unwrap();
    let (signed, proof) = token.rsplit_once('.').unwrap();
    let public = URL_SAFE_NO_PAD.decode(vector["public_key"].as_str().unwrap()).unwrap();
    signature::UnparsedPublicKey::new(&signature::ED25519, public)
        .verify(signed.as_bytes(), &URL_SAFE_NO_PAD.decode(proof).unwrap())
        .unwrap();

    let rust_token = mint(captured(), "fixture-epoch").unwrap();
    assert_eq!(rust_token.rsplit_once('.').unwrap().0, signed);
}

/// Fixture-only binding between verified ingress claims and the separately
/// selected immutable work item. This is not the admission request hash.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DispatchBinding<'a> {
    admission_id: &'a str,
    task_id: &'a str,
    task_digest: &'a str,
    intake_path: &'a str,
    session_id: &'a str,
    registration_epoch: &'a str,
}

fn fixture_reservation_current(
    submitted: DispatchBinding<'_>,
    current: DispatchBinding<'_>,
    already_submitted: bool,
) -> bool {
    !already_submitted && submitted == current
}

#[test]
fn synthetic_ingress_dispatch_binding_fences_changed_work_after_busy_wait() {
    let verified = captured();
    for path in ["layered_task", "direct_native"] {
        let original = DispatchBinding {
            admission_id: "fixture-admission",
            task_id: "fixture-task",
            task_digest: "fixture-immutable-content-digest",
            intake_path: path,
            session_id: verified.scope.session_id,
            registration_epoch: verified.registration_epoch,
        };
        assert!(fixture_reservation_current(original, original, false));
        assert!(!fixture_reservation_current(original, original, true));
        for changed in [
            DispatchBinding { task_id: "another-task", ..original },
            DispatchBinding { task_digest: "changed-content-digest", ..original },
            DispatchBinding { session_id: "replacement-session", ..original },
            DispatchBinding { registration_epoch: "replacement-epoch", ..original },
            DispatchBinding { admission_id: "another-admission", ..original },
        ] {
            assert!(!fixture_reservation_current(original, changed, false));
        }
    }
}
