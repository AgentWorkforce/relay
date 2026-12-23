//! Origin completion is distinct from newer canonical source evidence.
use super::*;
use std::sync::{Arc, Mutex};

struct Paused {
    _root: tempfile::TempDir,
    core: Arc<Core>,
    registration: Registration,
    push: Delivery,
    original: String,
    worker: Arc<Mutex<Option<ClaimWorker>>>,
}
fn paused(initial_admin: bool) -> Paused {
    let root = tempfile::tempdir().unwrap();
    let (core, registration, push, original) = canonical_fixture(root.path());
    if initial_admin {
        accept_canonical(&core, &registration, &admin(&push));
    }
    let worker = ClaimWorker::spawn(
        core.clone(),
        registration.clone(),
        original.clone(),
        inbox::Consumer::hook().unwrap(),
        Boundary::ClaimResult,
    );
    if let Err(error) = worker.wait_ready() {
        let result = worker.finish();
        panic!(
            "claim publication readiness failed: {error:?}; worker: {}",
            result.is_ok()
        );
    }
    held(&core);
    Paused {
        _root: root,
        core,
        registration,
        push,
        original,
        worker: Arc::new(Mutex::new(Some(worker))),
    }
}
fn finish(worker: &Arc<Mutex<Option<ClaimWorker>>>) -> Option<inbox::Claim> {
    worker.lock().unwrap().take().unwrap().finish().unwrap()
}
fn peer(push: &Delivery) -> Delivery {
    Delivery {
        sender_address: Some("peer@host".into()),
        ..push.clone()
    }
}

#[test]
fn canonical_retry_revalidates_the_exact_receipt_when_the_same_claim_finishes() {
    let p = paused(false);
    let before = snapshot(&p.core);
    let (job, worker) = (p.core.clone(), p.worker.clone());
    let receipt = Arc::new(Mutex::new(None));
    let saved = receipt.clone();
    inbox::test_sync::set_io_event(move |event| {
        if event == "before-policy-candidate" {
            let claim = finish(&worker).unwrap();
            let completed = snapshot(&job);
            assert!(
                matches!(completed.origin, Some(Origin::Claimed(ref own)) if *own == claim.receipt)
            );
            assert_ne!(completed.revision, before.revision);
            assert_eq!(completed.source_revision, before.source_revision);
            assert_eq!(completed.operation, before.operation);
            *saved.lock().unwrap() = Some(claim.receipt);
        }
        Ok(())
    });
    accept_canonical(&p.core, &p.registration, &admin(&p.push));
    reset_hook();
    let after = snapshot(&p.core);
    assert_eq!(after.message.text, p.original);
    assert!(after.deferred_policy.is_none());
    assert_eq!(after.policy.sender_address.as_deref(), Some("admin@host"));
    let receipt = receipt.lock().unwrap().take().unwrap();
    assert!(matches!(after.origin, Some(Origin::Claimed(ref own)) if *own == receipt));
    assert!(p.core.devin_offer_allowed(
        &p.registration,
        &p.push.id,
        &p.push.message_id,
        &p.original
    ));
    inbox::submitted_if(&p.core.devin_inbox_config(), &receipt, || {
        p.core
            .devin_offer_allowed(&p.registration, &p.push.id, &p.push.message_id, &p.original)
    })
    .unwrap();
}

#[test]
fn newer_equal_and_aba_source_evidence_wins_over_a_stale_canonical_retry() {
    for change in ["equal", "canonical-aba", "candidate-aba"] {
        let p = paused(change == "canonical-aba");
        if change == "candidate-aba" {
            accept_canonical(&p.core, &p.registration, &admin(&p.push));
        }
        let before = snapshot(&p.core);
        let (job, registration, push, worker) = (
            p.core.clone(),
            p.registration.clone(),
            p.push.clone(),
            p.worker.clone(),
        );
        inbox::test_sync::set_io_event(move |event| {
            if event == "before-policy-candidate" {
                if change == "candidate-aba" {
                    accept_canonical(&job, &registration, &peer(&push));
                    accept_canonical(&job, &registration, &admin(&push));
                    let current = snapshot(&job);
                    assert_eq!(current.deferred_policy, before.deferred_policy);
                    assert_ne!(current.source_revision, before.source_revision);
                    finish(&worker).unwrap();
                } else {
                    finish(&worker).unwrap();
                    if change == "canonical-aba" {
                        accept_canonical(&job, &registration, &peer(&push));
                        accept_canonical(&job, &registration, &admin(&push));
                    } else {
                        accept_canonical(&job, &registration, &push);
                    }
                    let current = snapshot(&job);
                    assert_eq!(current.policy, before.policy);
                    assert_ne!(current.source_revision, before.source_revision);
                }
            }
            Ok(())
        });
        let stale = if change == "equal" {
            admin(&p.push)
        } else {
            peer(&p.push)
        };
        accept_canonical(&p.core, &p.registration, &stale);
        reset_hook();
        let after = snapshot(&p.core);
        assert!(after.deferred_policy.is_none());
        let expected = if change == "equal" {
            None
        } else {
            Some("admin@host")
        };
        assert_eq!(after.policy.sender_address.as_deref(), expected, "{change}");
        assert_eq!(after.message.text, p.original);
    }
}

#[test]
fn same_operation_retry_never_adopts_removed_replaced_or_unprovable_claims() {
    for change in ["removed", "new-operation", "io", "foreign"] {
        let p = paused(false);
        let (job, registration, push, original, worker) = (
            p.core.clone(),
            p.registration.clone(),
            p.push.clone(),
            p.original.clone(),
            p.worker.clone(),
        );
        inbox::test_sync::set_io_event(move |event| {
            if event == "before-policy-candidate" {
                if change == "removed" {
                    remove_offer(&job, &registration, "unqueued");
                    assert!(finish(&worker).is_none());
                } else {
                    let claim = finish(&worker).unwrap();
                    if change == "new-operation" {
                        job.defer_devin_offer(
                            &registration,
                            &push.id,
                            &push.message_id,
                            &original,
                            &claim.receipt,
                        )
                        .unwrap();
                    } else if change == "foreign" {
                        let config = job.devin_inbox_config();
                        inbox::defer_unsubmitted(&config, &claim.receipt).unwrap();
                        let foreign = inbox::claim_exact(
                            &config,
                            &registration.target.id,
                            &push.message_id,
                            &original,
                            &inbox::Consumer::hook().unwrap(),
                        )
                        .unwrap()
                        .unwrap();
                        assert_ne!(foreign.receipt, claim.receipt);
                    }
                }
            }
            if event == "policy-retry-proof" && change == "io" {
                return Err(std::io::Error::other("own receipt inspection unavailable"));
            }
            Ok(())
        });
        accept_canonical(&p.core, &p.registration, &admin(&p.push));
        reset_hook();
        assert!(
            !p.core.devin_offer_allowed(
                &p.registration,
                &p.push.id,
                &p.push.message_id,
                &p.original
            ),
            "{change}"
        );
        assert!(p.core.pending_devin_for(&p.registration).is_empty());
        let state = p.core.delivery.lock().unwrap();
        for offer in &state.devin_offers.entries {
            assert!(offer.policy.sender_address.is_none());
            assert_eq!(offer.deferred_policy.is_some(), change == "io");
        }
        drop(state);
        if change == "io" {
            // A fresh source retry can explicitly revalidate the saved receipt.
            accept_canonical(&p.core, &p.registration, &admin(&p.push));
            assert!(p.core.devin_offer_allowed(
                &p.registration,
                &p.push.id,
                &p.push.message_id,
                &p.original
            ));
        }
    }
}

#[test]
fn receipt_validation_cannot_overwrite_newer_aba_evidence_before_publication() {
    let p = paused(true);
    let before = snapshot(&p.core);
    let (job, registration, push, worker) = (
        p.core.clone(),
        p.registration.clone(),
        p.push.clone(),
        p.worker.clone(),
    );
    inbox::test_sync::set_io_event(move |event| {
        if event == "before-policy-candidate" {
            finish(&worker).unwrap();
        }
        if event == "policy-retry-validated" {
            accept_canonical(&job, &registration, &peer(&push));
            accept_canonical(&job, &registration, &admin(&push));
            let current = snapshot(&job);
            assert_eq!(current.policy, before.policy);
            assert_ne!(current.source_revision, before.source_revision);
        }
        Ok(())
    });
    accept_canonical(&p.core, &p.registration, &peer(&p.push));
    reset_hook();
    assert_eq!(
        snapshot(&p.core).policy.sender_address.as_deref(),
        Some("admin@host")
    );
    assert!(snapshot(&p.core).deferred_policy.is_none());
}

#[test]
fn exhausted_source_tokens_cannot_clear_a_newer_unresolved_policy_downgrade() {
    let p = paused(true);
    accept_canonical(&p.core, &p.registration, &peer(&p.push));
    {
        let mut state = p.core.delivery.lock().unwrap();
        let offers = &mut state.devin_offers;
        let before = offers.entries.front().unwrap().clone();
        assert!(before.deferred_policy.is_some());
        assert_eq!(before.policy.sender_address.as_deref(), Some("admin@host"));
        let counter = offers.revision;
        offers.revision = u64::MAX;
        assert!(!offers.publish_with_policy(
            &p.registration,
            before.message.clone(),
            &admin(&p.push),
            before.origin.clone()
        ));
        let after = offers.entries.front().unwrap();
        assert_eq!(after.policy, before.policy);
        assert_eq!(after.deferred_policy, before.deferred_policy);
        assert_eq!(after.source_revision, before.source_revision);
        assert_eq!(after.revision, before.revision);
        // Restore the test-only exhaustion injection before releasing the real
        // owned worker, which must still finish its normal durable claim.
        offers.revision = counter;
    }
    assert!(!p.core.devin_offer_allowed(
        &p.registration,
        &p.push.id,
        &p.push.message_id,
        &p.original
    ));
    finish(&p.worker).unwrap();
    assert_eq!(
        snapshot(&p.core).policy.sender_address.as_deref(),
        Some("peer@host")
    );
}

#[test]
fn a_newer_nonadmin_candidate_denies_an_old_admin_grant_when_advanced_receipt_proof_fails() {
    let p = paused(true);
    assert!(p.core.devin_offer_allowed(
        &p.registration,
        &p.push.id,
        &p.push.message_id,
        &p.original
    ));
    let (worker, receipt) = (p.worker.clone(), Arc::new(Mutex::new(None)));
    let saved = receipt.clone();
    inbox::test_sync::set_io_event(move |event| {
        if event == "before-policy-candidate" {
            *saved.lock().unwrap() = Some(finish(&worker).unwrap().receipt);
        }
        if event == "policy-retry-proof" {
            return Err(std::io::Error::other(
                "advanced own receipt inspection unavailable",
            ));
        }
        Ok(())
    });
    accept_canonical(&p.core, &p.registration, &peer(&p.push));
    reset_hook();
    let current = snapshot(&p.core);
    assert_eq!(current.policy.sender_address.as_deref(), Some("admin@host"));
    let (operation, candidate) = current.deferred_policy.as_ref().unwrap();
    assert_eq!(Some(*operation), current.operation);
    assert_eq!(candidate.sender_address.as_deref(), Some("peer@host"));
    assert!(matches!(current.origin, Some(Origin::Claimed(_))));
    assert!(!p.core.devin_offer_allowed(
        &p.registration,
        &p.push.id,
        &p.push.message_id,
        &p.original
    ));
    assert!(p.core.pending_devin_for(&p.registration).is_empty());
    let receipt = receipt.lock().unwrap().take().unwrap();
    let config = p.core.devin_inbox_config();
    let error = inbox::submitted_if(&config, &receipt, || {
        p.core
            .devin_offer_allowed(&p.registration, &p.push.id, &p.push.message_id, &p.original)
    })
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(snapshot(&p.core).deferred_policy.is_some());
    // A fresh accepted source record explicitly revalidates the saved own
    // receipt, installs the downgrade, and keeps the organization hold.
    accept_canonical(&p.core, &p.registration, &peer(&p.push));
    let verified = snapshot(&p.core);
    assert!(verified.deferred_policy.is_none());
    assert_eq!(verified.policy.sender_address.as_deref(), Some("peer@host"));
    assert_eq!(verified.message.text, p.original);
    assert!(!p.core.devin_offer_allowed(
        &p.registration,
        &p.push.id,
        &p.push.message_id,
        &p.original
    ));
}
