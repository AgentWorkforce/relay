//! Temporary validation errors hide authority without erasing source identity.
use super::*;

fn snapshot(core: &Core) -> Offer {
    core.delivery
        .lock()
        .unwrap()
        .devin_offers
        .entries
        .front()
        .unwrap()
        .clone()
}
fn assert_same_stage(before: &Offer, after: &Offer) {
    assert_eq!(before.revision, after.revision);
    assert_eq!(before.operation, after.operation);
    assert_eq!(before.message, after.message);
    let (Some(Origin::Staged(before)), Some(Origin::Staged(after))) =
        (&before.origin, &after.origin)
    else {
        panic!("validation must preserve the original staged identity");
    };
    assert_eq!(before, after);
}

#[cfg(unix)]
#[test]
fn descriptor_exhaustion_hides_one_read_but_retains_the_exact_source_offer() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "original body and reply hint");
    let expected = core.pending_devin_for(&r);
    let original = snapshot(&core);
    inbox::StagedOrigin::with_validation_errors(libc::EMFILE, 1, || {
        // Only the first stage-open fails. The entire read must still hide it,
        // rather than expose it on a second validation in the same read.
        assert!(core.pending_devin_for(&r).is_empty());
        assert_same_stage(&original, &snapshot(&core));
        assert_eq!(core.pending_devin_for(&r), expected);
    });
    assert_eq!(core.pending_devin_for(&r), expected);
    assert_same_stage(&original, &snapshot(&core));
}

#[cfg(unix)]
#[test]
fn restored_capacity_never_adopts_foreign_or_uncertain_replacement_bytes() {
    for foreign_claim in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let core = fixture(root.path());
        let r = registration();
        register(&core, &r);
        offer(&core, &r, "one", "identical body");
        let original = snapshot(&core);
        inbox::StagedOrigin::with_validation_error(libc::EMFILE, || {
            assert!(core.pending_devin_for(&r).is_empty());
            assert_same_stage(&original, &snapshot(&core));
        });
        let config = core.devin_inbox_config();
        if foreign_claim {
            let claim = inbox::claim_exact(
                &config,
                &r.target.id,
                "one",
                "identical body",
                &test_consumer("foreign"),
            )
            .unwrap()
            .unwrap();
            inbox::in_doubt(&config, &claim.receipt).unwrap();
            // A leftover matching stage cannot outrank the durable uncertainty.
            crate::platform::fs::write_private(
                &config
                    .inbox()
                    .join(inbox::message_file(&r.target.id, "one")),
                b"identical body",
            )
            .unwrap();
        } else {
            let path = config
                .inbox()
                .join(inbox::message_file(&r.target.id, "one"));
            std::fs::remove_file(&path).unwrap();
            crate::platform::fs::write_private(&path, b"identical body").unwrap();
        }
        assert!(core.pending_devin_for(&r).is_empty());
        assert!(core
            .delivery
            .lock()
            .unwrap()
            .devin_offers
            .entries
            .is_empty());
    }
}

#[cfg(unix)]
#[test]
fn canonical_admin_evidence_refreshes_an_exact_own_claim_without_changing_its_body_or_operation() {
    use crate::relay::{delivery::policy::injected_text, process::SystemProcesses};
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    let push = Delivery {
        id: "delivery-admin-claim".into(),
        message_id: "admin-claim".into(),
        sender: Some("Admin".into()),
        text: Some("original sender body".into()),
        ..Default::default()
    };
    let original = injected_text(&push, &r.name, false, None);
    let config = core.devin_inbox_config();
    std::fs::create_dir_all(config.inbox()).unwrap();
    let path = config
        .inbox()
        .join(inbox::message_file(&r.target.id, &push.message_id));
    crate::platform::fs::write_private(&path, original.as_bytes()).unwrap();
    core.record_devin_offer(
        &r,
        &push,
        &original,
        &InjectOutcome::Accepted("push staged".into()),
    );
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
    assert!(!path.exists());
    let before = snapshot(&core);
    let record_before = std::fs::read(&claim.path).unwrap();
    core.claude_delivery
        .set_organization_hold(Some(std::collections::BTreeSet::from(
            ["admin@host".into()],
        )));
    assert!(!core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
    let canonical = Delivery {
        sender_address: Some("admin@host".into()),
        ..push.clone()
    };
    let changed = injected_text(
        &Delivery {
            text: Some("different body".into()),
            ..canonical.clone()
        },
        &r.name,
        false,
        None,
    );
    core.record_devin_offer(
        &r,
        &canonical,
        &changed,
        &InjectOutcome::Accepted("wrong body".into()),
    );
    assert!(!core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
    let rendered = injected_text(&canonical, &r.name, false, None);
    assert_ne!(rendered, original);
    let outcome = crate::relay::devin::send(
        &config,
        &SystemProcesses::default(),
        crate::relay::peer::current_uid(),
        &r.target.id,
        &canonical.message_id,
        &rendered,
    );
    assert!(matches!(outcome, InjectOutcome::Accepted(_)), "{outcome:?}");
    core.record_devin_offer(&r, &canonical, &rendered, &outcome);
    assert!(core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
    assert!(
        core.pending_devin_for(&r).is_empty(),
        "a retained claim is never an unclaimed offer"
    );
    let after = snapshot(&core);
    assert_ne!(before.revision, after.revision);
    assert_eq!(before.operation, after.operation);
    assert_eq!(after.message.text, original);
    assert_eq!(after.policy.sender_address.as_deref(), Some("admin@host"));
    let Some(Origin::Claimed(receipt)) = after.origin else {
        panic!("refresh must preserve the claimed origin");
    };
    assert_eq!(receipt, claim.receipt);
    assert_eq!(std::fs::read(&claim.path).unwrap(), record_before);
    assert!(!path.exists());
    // A late address-less push cannot erase the canonical admin attribution.
    core.record_devin_offer(&r, &push, &original, &outcome);
    assert!(core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
    inbox::submitted_if(&config, &claim.receipt, || {
        core.devin_offer_allowed(&r, &push.id, &push.message_id, &original)
    })
    .unwrap();
}
