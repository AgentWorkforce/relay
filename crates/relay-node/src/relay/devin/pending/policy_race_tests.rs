//! Source policy and operation publication have distinct proof boundaries.
use super::*;
use crate::relay::{delivery::policy::injected_text, process::SystemProcesses};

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
fn held(core: &Core) {
    core.claude_delivery
        .set_organization_hold(Some(std::collections::BTreeSet::from(
            ["admin@host".into()],
        )));
}
fn reset_hook() {
    inbox::test_sync::set_io_event(|_| Ok(()));
}

#[test]
fn pending_rechecks_live_reservation_after_the_hold_lifts() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "original body");
    held(&core);
    let (job, registration) = (core.clone(), r.clone());
    let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let worker = std::sync::Arc::new(std::sync::Mutex::new(None));
    let saved = worker.clone();
    let mut release_rx = Some(release_rx);
    inbox::test_sync::set_io_event(move |event| {
        if event == "pending-snapshot" {
            let (claim_core, claim_registration, waiting) =
                (job.clone(), registration.clone(), waiting_tx.clone());
            let release = release_rx.take().unwrap();
            *saved.lock().unwrap() = Some(std::thread::spawn(move || {
                let mut first = true;
                inbox::test_sync::set_journal(move |acquired| {
                    if !acquired && first {
                        first = false;
                        waiting.send(()).unwrap();
                        release.recv().unwrap();
                    }
                });
                claim_core.claim_devin_offer_if(
                    &claim_registration,
                    "delivery-one",
                    "one",
                    "original body",
                    &test_consumer("own"),
                    || true,
                )
            }));
            // Actual claim has published Reserving, before its journal wait.
            waiting_rx.recv().unwrap();
            job.claude_delivery.set_organization_hold(None);
        }
        Ok(())
    });
    assert!(core.pending_devin_for(&r).is_empty());
    reset_hook();
    assert!(matches!(snapshot(&core).origin, Some(Origin::Reserving)));
    release_tx.send(()).unwrap();
    assert!(worker
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .join()
        .unwrap()
        .unwrap()
        .is_some());
}

#[test]
fn submission_rechecks_removed_offer_after_the_hold_lifts() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "original body");
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "original body",
            &test_consumer("own"),
            || true,
        )
        .unwrap()
        .unwrap();
    held(&core);
    let (job, registration) = (core.clone(), r.clone());
    inbox::test_sync::set_io_event(move |event| {
        if event == "allowed-snapshot" {
            // A complete empty queue read wins before policy can Deliver.
            remove_offer(&job, &registration, "unqueued");
            job.claude_delivery.set_organization_hold(None);
        }
        Ok(())
    });
    let config = core.devin_inbox_config();
    assert!(
        inbox::submitted_if(&config, &claim.receipt, || core.devin_offer_allowed(
            &r,
            "delivery-one",
            "one",
            "original body"
        ))
        .is_err()
    );
    reset_hook();
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&claim.path).unwrap()).unwrap();
    assert_eq!(record["state"], "Claimed");
    assert!(!core.devin_offer_allowed(&r, "delivery-one", "one", "original body"));
}

fn canonical_fixture(
    root: &std::path::Path,
) -> (std::sync::Arc<Core>, Registration, Delivery, String) {
    let core = fixture(root);
    let r = registration();
    register(&core, &r);
    let push = Delivery {
        id: "delivery-one".into(),
        message_id: "one".into(),
        sender: Some("Admin".into()),
        text: Some("original sender body".into()),
        ..Default::default()
    };
    let original = injected_text(&push, &r.name, false, None);
    let config = core.devin_inbox_config();
    std::fs::create_dir_all(config.inbox()).unwrap();
    crate::platform::fs::write_private(
        &config
            .inbox()
            .join(inbox::message_file(&r.target.id, "one")),
        original.as_bytes(),
    )
    .unwrap();
    core.record_devin_offer(
        &r,
        &push,
        &original,
        &InjectOutcome::Accepted("push staged".into()),
    );
    (core, r, push, original)
}
fn accept_canonical(core: &Core, r: &Registration, delivery: &Delivery) {
    let rendered = injected_text(delivery, &r.name, false, None);
    let outcome = crate::relay::devin::send(
        &core.devin_inbox_config(),
        &SystemProcesses::default(),
        crate::relay::peer::current_uid(),
        &r.target.id,
        &delivery.message_id,
        &rendered,
    );
    assert!(matches!(outcome, InjectOutcome::Accepted(_)), "{outcome:?}");
    core.record_devin_offer(r, delivery, &rendered, &outcome);
}
fn admin(push: &Delivery) -> Delivery {
    Delivery {
        sender_address: Some("admin@host".into()),
        ..push.clone()
    }
}

#[test]
fn canonical_admin_during_claim_publication_waits_for_own_receipt_proof() {
    let root = tempfile::tempdir().unwrap();
    let (core, r, push, original) = canonical_fixture(root.path());
    let (job, registration, source) = (core.clone(), r.clone(), push.clone());
    let record_before = std::sync::Arc::new(std::sync::Mutex::new(None));
    let saved = record_before.clone();
    inbox::test_sync::set_io_event(move |event| {
        if event == "claim-result" {
            let config = job.devin_inbox_config();
            assert!(!config
                .inbox()
                .join(inbox::message_file(&registration.target.id, "one"))
                .exists());
            let path = config
                .inbox()
                .join("claimed")
                .join(inbox::message_file(&registration.target.id, "one"));
            *saved.lock().unwrap() = Some(std::fs::read(path).unwrap());
            held(&job);
            // Neither a different body nor excessive metadata can become a
            // candidate, even if a caller erroneously reports acceptance.
            let wrong = Delivery {
                text: Some("wrong body".into()),
                ..admin(&source)
            };
            job.record_devin_offer(
                &registration,
                &wrong,
                &injected_text(&wrong, &registration.name, false, None),
                &InjectOutcome::Accepted("wrong body".into()),
            );
            assert!(snapshot(&job).deferred_policy.is_none());
            let oversized = Delivery {
                sender_address: Some("x".repeat(MAX_POLICY_BYTES + 1)),
                ..source.clone()
            };
            job.record_devin_offer(
                &registration,
                &oversized,
                &injected_text(&oversized, &registration.name, false, None),
                &InjectOutcome::Accepted("oversized metadata".into()),
            );
            assert!(snapshot(&job).deferred_policy.is_none());
            accept_canonical(&job, &registration, &admin(&source));
            // A delayed address-less acceptance cannot erase the candidate.
            accept_canonical(&job, &registration, &source);
            let offer = snapshot(&job);
            assert!(matches!(offer.origin, Some(Origin::Reserving)));
            assert!(offer.policy.sender_address.is_none());
            let (operation, candidate) = offer.deferred_policy.unwrap();
            assert_eq!(Some(operation), offer.operation);
            assert_eq!(candidate, policy_metadata(&admin(&source)).unwrap());
            assert!(candidate.text.is_none());
            assert!(candidate.attachments.is_empty());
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
    reset_hook();
    assert!(core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
    let after = snapshot(&core);
    assert_eq!(after.message.text, original);
    assert!(after.deferred_policy.is_none());
    assert!(matches!(after.origin, Some(Origin::Claimed(ref own)) if *own == claim.receipt));
    assert_eq!(after.policy.sender_address.as_deref(), Some("admin@host"));
    assert_eq!(
        std::fs::read(&claim.path).unwrap(),
        record_before.lock().unwrap().as_ref().unwrap().as_slice()
    );
    assert!(core.pending_devin_for(&r).is_empty());
}

#[test]
fn failed_own_receipt_proof_cannot_promote_canonical_policy_and_redrive_retries_explicitly() {
    for failure in ["io", "uncertain"] {
        let root = tempfile::tempdir().unwrap();
        let (core, r, push, original) = canonical_fixture(root.path());
        let (job, registration, source) = (core.clone(), r.clone(), push.clone());
        inbox::test_sync::set_io_event(move |event| {
            if event == "claim-result" {
                held(&job);
                accept_canonical(&job, &registration, &admin(&source));
                if failure == "uncertain" {
                    let path = job
                        .devin_inbox_config()
                        .inbox()
                        .join("claimed")
                        .join(inbox::message_file(&registration.target.id, "one"));
                    let record: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                    let receipt = serde_json::from_value(record["receipt"].clone()).unwrap();
                    inbox::in_doubt(&job.devin_inbox_config(), &receipt).unwrap();
                }
            }
            if event == "operation-policy-proof" && failure == "io" {
                return Err(std::io::Error::other("receipt inspection unavailable"));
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
        reset_hook();
        assert!(!core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
        assert!(snapshot(&core).policy.sender_address.is_none());
        if failure == "io" {
            assert!(snapshot(&core).deferred_policy.is_some());
            accept_canonical(&core, &r, &admin(&push));
            assert!(core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
            assert!(snapshot(&core).deferred_policy.is_none());
            assert!(
                matches!(snapshot(&core).origin, Some(Origin::Claimed(ref own)) if *own == claim.receipt)
            );
        } else {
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
}

#[test]
fn removing_the_operation_discards_its_canonical_candidate_without_returning_a_grant() {
    let root = tempfile::tempdir().unwrap();
    let (core, r, push, original) = canonical_fixture(root.path());
    let (job, registration, source) = (core.clone(), r.clone(), push.clone());
    inbox::test_sync::set_io_event(move |event| {
        if event == "claim-result" {
            held(&job);
            accept_canonical(&job, &registration, &admin(&source));
            assert!(snapshot(&job).deferred_policy.is_some());
            remove_offer(&job, &registration, "unqueued");
        }
        Ok(())
    });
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
    reset_hook();
    assert!(core.pending_devin_for(&r).is_empty());
    let config = core.devin_inbox_config();
    assert!(!config
        .inbox()
        .join(inbox::message_file(&r.target.id, "one"))
        .exists());
    assert!(core
        .delivery
        .lock()
        .unwrap()
        .devin_offers
        .entries
        .is_empty());
}

#[test]
fn a_newer_verified_policy_clears_an_older_candidate_before_completion() {
    let root = tempfile::tempdir().unwrap();
    let (core, r, push, original) = canonical_fixture(root.path());
    let (job, registration, source) = (core.clone(), r.clone(), push.clone());
    inbox::test_sync::set_io_event(move |event| {
        if event == "claim-result" {
            held(&job);
            accept_canonical(&job, &registration, &admin(&source));
        }
        if event == "operation-policy-proof" {
            return Err(std::io::Error::other("receipt inspection unavailable"));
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
    reset_hook();
    assert!(snapshot(&core).deferred_policy.is_some());
    let newer = Delivery {
        sender_address: Some("peer@host".into()),
        ..push.clone()
    };
    accept_canonical(&core, &r, &newer);
    let refreshed = snapshot(&core);
    assert!(refreshed.deferred_policy.is_none());
    assert_eq!(
        refreshed.policy.sender_address.as_deref(),
        Some("peer@host")
    );
    assert!(core.finish_origin(
        refreshed.operation.unwrap(),
        Some(Origin::Claimed(claim.receipt))
    ));
    assert_eq!(
        snapshot(&core).policy.sender_address.as_deref(),
        Some("peer@host")
    );
    assert!(!core.devin_offer_allowed(&r, &push.id, &push.message_id, &original));
}

#[path = "policy_downgrade_tests.rs"]
mod downgrade;
