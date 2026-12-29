//! An unverified downgrade must not be erased by a new operation.
use super::*;

#[test]
fn an_unverified_policy_downgrade_survives_deferral_and_cannot_be_laundered_by_a_new_claim() {
    let root = tempfile::tempdir().unwrap();
    let (core, r, push, original) = canonical_fixture(root.path());
    accept_canonical(&core, &r, &admin(&push));
    held(&core);
    assert!(core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
    let peer = Delivery {
        sender_address: Some("peer@host".into()),
        ..push.clone()
    };
    let (job, registration, source, addressless) =
        (core.clone(), r.clone(), peer.clone(), push.clone());
    inbox::test_sync::set_io_event(move |event| {
        if event == "claim-result" {
            accept_canonical(&job, &registration, &source);
            accept_canonical(&job, &registration, &addressless);
            assert_eq!(
                snapshot(&job)
                    .deferred_policy
                    .as_ref()
                    .unwrap()
                    .1
                    .sender_address
                    .as_deref(),
                Some("peer@host")
            );
        }
        if event == "operation-policy-proof" {
            return Err(std::io::Error::other(
                "receipt or stage inspection unavailable",
            ));
        }
        Ok(())
    });
    let claim = core
        .claim_devin_offer_if(
            &r,
            &push.id,
            &push.message_id,
            &original,
            &inbox::Consumer::hook().unwrap(),
            || true,
        )
        .unwrap()
        .unwrap();
    // Older verified admin evidence cannot grant while a newer explicit
    // nonadmin address remains unverified, including across zero-write defer.
    assert!(snapshot(&core).deferred_policy.is_some());
    reset_hook();
    assert!(!core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
    inbox::test_sync::set_io_event(|event| {
        if event == "operation-policy-proof" {
            Err(std::io::Error::other("stage inspection unavailable"))
        } else {
            Ok(())
        }
    });
    core.defer_devin_offer(&r, &push.id, &push.message_id, &original, &claim.receipt)
        .unwrap();
    reset_hook();
    let staged = snapshot(&core);
    assert!(matches!(staged.origin, Some(Origin::Staged(_))));
    assert_eq!(
        staged.deferred_policy.as_ref().unwrap().0,
        staged.operation.unwrap()
    );
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(core
        .claim_devin_offer_if(
            &r,
            &push.id,
            &push.message_id,
            &original,
            &inbox::Consumer::hook().unwrap(),
            || true
        )
        .unwrap()
        .is_none());
    assert!(snapshot(&core).deferred_policy.is_some());
    assert!(!core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
    // Explicit source redrive proves this exact Core's restored stage and
    // installs the downgrade; lifting the hold then permits a normal retry.
    accept_canonical(&core, &r, &peer);
    assert!(snapshot(&core).deferred_policy.is_none());
    assert_eq!(
        snapshot(&core).policy.sender_address.as_deref(),
        Some("peer@host")
    );
    assert!(!core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
    core.claude_delivery.set_organization_hold(None);
    assert!(core
        .claim_devin_offer_if(
            &r,
            &push.id,
            &push.message_id,
            &original,
            &inbox::Consumer::hook().unwrap(),
            || true
        )
        .unwrap()
        .is_some());
}
