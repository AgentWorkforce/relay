use super::*;
use crate::relay::{
    daemon::{Config, Plugins},
    paths::CorePaths,
    workspace::Secret,
};
use serde_json::json;

fn registration() -> Registration {
    serde_json::from_value(json!({"name":"native", "agentID":"agent-one", "target":{"kind":"devin","id":"native-test"}, "baseURL":"https://relay.invalid", "workspaceKey":"workspace-one", "registeredAt":"2026-12-09T00:00:00Z", "owner_input_generation":"generation-one"})).unwrap()
}
fn fixture(root: &std::path::Path) -> std::sync::Arc<Core> {
    fixture_env(root, Default::default())
}
fn fixture_env(
    root: &std::path::Path,
    env: std::collections::BTreeMap<String, String>,
) -> std::sync::Arc<Core> {
    std::fs::create_dir_all(root).unwrap();
    let (core, _) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(root.join("core.sock")).unwrap(),
            home: root.into(),
            app_data_dir: root.join("app-data"),
            env,
            version: "test".into(),
            host_name: "test".into(),
            rediscover_every: std::time::Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        },
        Plugins::default(),
    );
    core
}
fn register(core: &Core, r: &Registration) {
    core.store
        .update(|s| {
            s.add(r.clone(), Secret::new("test-token"));
        })
        .unwrap();
}
fn offer(core: &Core, r: &Registration, id: &str, text: &str) {
    let config = core.devin_inbox_config();
    std::fs::create_dir_all(config.inbox()).unwrap();
    crate::platform::fs::write_private(
        &config.inbox().join(inbox::message_file(&r.target.id, id)),
        text.as_bytes(),
    )
    .unwrap();
    core.record_devin_offer(
        r,
        &Delivery {
            id: format!("delivery-{id}"),
            message_id: id.into(),
            ..Default::default()
        },
        text,
        &InjectOutcome::Accepted("staged".into()),
    );
}

#[test]
fn read_is_non_consuming_ordered_and_scoped_to_the_full_current_registration() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "one");
    offer(&core, &r, "two", "two");
    let first = core.pending_devin_for(&r);
    assert_eq!(
        first
            .iter()
            .map(|m| m.message_id.as_str())
            .collect::<Vec<_>>(),
        vec!["one", "two"]
    );
    assert_eq!(first, core.pending_devin_for(&r));
    for change in ["workspace", "generation", "agent", "session"] {
        let mut other = r.clone();
        match change {
            "workspace" => other.workspace_key = Some(Secret::new("another")),
            "generation" => other.owner_input_generation = Some("new".into()),
            "agent" => other.agent_id = "another".into(),
            _ => other.target.id = "another".into(),
        }
        assert!(core.pending_devin_for(&other).is_empty());
    }
    assert_eq!(core.pending_devin_for(&r), first);
    assert!(!core.devin_inbox_config().inbox().join("claimed").exists());
}
#[test]
fn a_new_organization_hold_blocks_staged_mail_but_preserves_approved_and_admin_messages() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "ordinary", "held text");
    core.claude_delivery
        .set_organization_hold(Some(std::collections::BTreeSet::from(
            ["admin@host".into()],
        )));
    assert!(core.pending_devin_for(&r).is_empty());
    let delivery = Delivery {
        id: "delivery-ordinary".into(),
        message_id: "ordinary".into(),
        ..Default::default()
    };
    core.claude_delivery.hold(&r, &delivery).unwrap();
    core.claude_delivery.approve(&delivery.id).unwrap();
    assert_eq!(core.pending_devin_for(&r)[0].message_id, "ordinary");
    core.claude_delivery
        .consume(
            &delivery.id,
            &r.name,
            crate::relay::claude_delivery_policy::PriorOutcome::Delivered,
        )
        .unwrap();
    assert!(core.pending_devin_for(&r).is_empty());
    let config = core.devin_inbox_config();
    crate::platform::fs::write_private(
        &config
            .inbox()
            .join(inbox::message_file(&r.target.id, "admin")),
        b"admin text",
    )
    .unwrap();
    core.record_devin_offer(
        &r,
        &Delivery {
            id: "delivery-admin".into(),
            message_id: "admin".into(),
            sender: Some("Admin".into()),
            ..Default::default()
        },
        "admin text",
        &InjectOutcome::Accepted("push omitted the address".into()),
    );
    assert!(core.pending_devin_for(&r).is_empty());
    core.record_devin_offer(
        &r,
        &Delivery {
            id: "delivery-admin".into(),
            message_id: "admin".into(),
            sender: Some("Admin".into()),
            sender_address: Some("admin@host".into()),
            ..Default::default()
        },
        "admin text",
        &InjectOutcome::Accepted("staged".into()),
    );
    assert_eq!(
        core.pending_devin_for(&r)
            .iter()
            .map(|o| o.message_id.as_str())
            .collect::<Vec<_>>(),
        vec!["admin"]
    );
    core.claude_delivery.set_organization_hold(None);
    assert_eq!(
        core.pending_devin_for(&r)
            .iter()
            .map(|o| o.message_id.as_str())
            .collect::<Vec<_>>(),
        vec!["admin"]
    );
}

#[cfg(unix)]
#[test]
fn a_canonical_admin_header_refreshes_policy_without_replacing_the_staged_text() {
    use crate::relay::{delivery::policy::injected_text, process::SystemProcesses};
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    let push = Delivery {
        id: "delivery-admin-header".into(),
        message_id: "admin-header".into(),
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
    assert_eq!(core.pending_devin_for(&r)[0].text, original);
    core.claude_delivery
        .set_organization_hold(Some(std::collections::BTreeSet::from(
            ["admin@host".into()],
        )));
    assert!(core.pending_devin_for(&r).is_empty());

    let canonical = Delivery {
        sender_address: Some("admin@host".into()),
        ..push.clone()
    };
    // Even an erroneous Accepted result cannot attach an admin's metadata to
    // a different sender body under the same IDs.
    let changed = injected_text(
        &Delivery {
            text: Some("changed sender body".into()),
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
        &InjectOutcome::Accepted("not a matching body".into()),
    );
    assert!(core.pending_devin_for(&r).is_empty());
    let rendered = injected_text(&canonical, &r.name, false, None);
    assert_ne!(
        rendered, original,
        "the real renderer adds the canonical address to the header"
    );
    let outcome = super::super::send(
        &config,
        &SystemProcesses::default(),
        crate::relay::peer::current_uid(),
        &r.target.id,
        &canonical.message_id,
        &rendered,
    );
    assert!(matches!(outcome, InjectOutcome::Accepted(_)), "{outcome:?}");
    core.record_devin_offer(&r, &canonical, &rendered, &outcome);
    let visible = core.pending_devin_for(&r);
    assert_eq!(
        visible.len(),
        1,
        "canonical admin metadata must become visible during the hold"
    );
    assert_eq!(visible[0].text, original);
    // A delayed completion for the original address-less push must not erase
    // the canonical attribution just established by the queue read.
    core.record_devin_offer(&r, &push, &original, &outcome);
    assert_eq!(core.pending_devin_for(&r), visible);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    assert!(!config.inbox().join("claimed").exists());
}

#[test]
fn stale_generation_is_not_carried_into_a_new_binding() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let old = registration();
    register(&core, &old);
    offer(&core, &old, "one", "old");
    let mut new = old.clone();
    new.owner_input_generation = Some("new-generation".into());
    core.store
        .update(|s| {
            s.registrations = vec![new.clone()];
        })
        .unwrap();
    assert!(core.pending_devin_for(&old).is_empty());
    assert!(core.pending_devin_for(&new).is_empty());
    assert!(core
        .devin_inbox_config()
        .inbox()
        .join(inbox::message_file(&old.target.id, "one"))
        .exists());
    offer(&core, &new, "two", "new");
    assert_eq!(core.pending_devin_for(&new)[0].text, "new");
}

#[test]
fn restart_and_redrive_cannot_repopulate_a_claimed_message() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "text");
    let config = core.devin_inbox_config();
    let payload = json!({"session_id":r.target.id,"hook_event_name":"PostToolUse"});
    let (_, paths) = super::super::hook_answer_in(&config.inbox(), &payload).unwrap();
    assert!(core.pending_devin_for(&r).is_empty());
    let restarted = fixture(root.path());
    restarted.record_devin_offer(
        &r,
        &Delivery {
            id: "delivery-one".into(),
            message_id: "one".into(),
            ..Default::default()
        },
        "text",
        &InjectOutcome::Accepted("retry".into()),
    );
    assert!(restarted.pending_devin_for(&r).is_empty());
    super::super::settle(&paths);
    assert!(restarted.pending_devin_for(&r).is_empty());
}

#[test]
fn view_caps_leave_every_original_delivery_staged() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    for n in 0..PER_REGISTRATION + 1 {
        offer(&core, &r, &format!("mail-{n}"), "small");
    }
    assert_eq!(core.pending_devin_for(&r).len(), PER_REGISTRATION);
    assert_eq!(
        std::fs::read_dir(core.devin_inbox_config().inbox())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "msg"))
            .count(),
        PER_REGISTRATION + 1
    );
    let mut bounded = Offers::default();
    assert!(!bounded.publish(
        &r,
        PendingMessage {
            delivery_id: "large".into(),
            message_id: "large".into(),
            text: "x".repeat(PER_REGISTRATION_BYTES + 1)
        }
    ));
    assert!(bounded.entries.is_empty());
}

#[test]
fn submitted_removed_and_settled_offers_disappear_without_consuming_other_mail() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    for id in ["one", "two", "three"] {
        offer(&core, &r, id, id);
    }
    let queued = HashSet::from(["delivery-two"]);
    core.delivery
        .lock()
        .unwrap()
        .devin_offers
        .keep_queued(&r.name, &queued);
    assert_eq!(core.pending_devin_for(&r)[0].message_id, "two");
    core.delivery
        .lock()
        .unwrap()
        .devin_offers
        .settled("delivery-two");
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(core
        .devin_inbox_config()
        .inbox()
        .join(inbox::message_file(&r.target.id, "two"))
        .exists());
    for untouched in ["one", "three"] {
        assert_eq!(
            std::fs::read_to_string(
                core.devin_inbox_config()
                    .inbox()
                    .join(inbox::message_file(&r.target.id, untouched))
            )
            .unwrap(),
            untouched
        );
    }
}

#[test]
fn a_rendered_retry_preserves_the_original_known_offer() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body plus original reply hint");
    core.record_devin_offer(
        &r,
        &Delivery {
            id: "delivery-one".into(),
            message_id: "one".into(),
            ..Default::default()
        },
        "body plus changed reply hint",
        &InjectOutcome::Accepted("retry".into()),
    );
    assert_eq!(
        core.pending_devin_for(&r)[0].text,
        "body plus original reply hint"
    );
}

#[test]
fn the_global_count_and_byte_caps_do_not_evict_existing_offers() {
    let mut count = Offers::default();
    for n in 0..MAX_OFFERS {
        let mut r = registration();
        r.name = format!("agent-{n}");
        r.agent_id = r.name.clone();
        r.target.id = format!("session-{n}");
        assert!(count.publish(
            &r,
            PendingMessage {
                delivery_id: "d".into(),
                message_id: "m".into(),
                text: "small".into()
            }
        ));
    }
    let last = registration();
    assert!(!count.publish(
        &last,
        PendingMessage {
            delivery_id: "extra".into(),
            message_id: "extra".into(),
            text: "small".into()
        }
    ));
    assert_eq!(count.entries.len(), MAX_OFFERS);
    let mut bytes = Offers::default();
    let mut accepted = 0;
    for n in 0..MAX_OFFERS {
        let mut r = registration();
        r.name = format!("agent-{n}");
        r.agent_id = r.name.clone();
        r.target.id = format!("session-{n}");
        if !bytes.publish(
            &r,
            PendingMessage {
                delivery_id: "d".into(),
                message_id: "m".into(),
                text: "x".repeat(256 * 1024),
            },
        ) {
            break;
        }
        accepted += 1;
    }
    assert!(accepted > 0 && accepted < MAX_OFFERS);
    assert_eq!(bytes.entries.len(), accepted);
}

#[test]
fn filesystem_validation_never_holds_the_global_delivery_lock_or_erases_a_new_offer() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "old", "old");
    let mut checked = 0;
    core.prune_devin_with(|_| {
        checked += 1;
        let mut state = core
            .delivery
            .try_lock()
            .expect("filesystem validation must not hold global delivery lock");
        state.devin_offers.settled("delivery-old");
        assert!(state.devin_offers.publish(
            &r,
            PendingMessage {
                delivery_id: "delivery-old".into(),
                message_id: "old".into(),
                text: "replacement".into()
            }
        ));
        false
    });
    assert_eq!(checked, 1);
    let state = core.delivery.lock().unwrap();
    assert_eq!(state.devin_offers.read(&r)[0].text, "replacement");
}

#[test]
fn a_claim_hides_the_retained_offer_and_zero_write_deferral_exposes_it_again() {
    use crate::relay::process::ProcessInfo;
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "exact retained body");
    let expected = core.pending_devin_for(&r);
    assert_eq!(expected.len(), 1);
    let config = core.devin_inbox_config();
    let owner = inbox::Consumer::Hook {
        process: ProcessInfo {
            pid: 40,
            uid: crate::relay::peer::current_uid(),
            parent: 0,
            start: 1,
        }
        .into(),
    };
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "exact retained body",
            &owner,
            || true,
        )
        .unwrap()
        .unwrap();
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(core.devin_offer_allowed(&r, "delivery-one", "one", "exact retained body"));
    inbox::submitted_if(&config, &claim.receipt, || {
        core.devin_offer_allowed(&r, "delivery-one", "one", "exact retained body")
    })
    .unwrap();
    assert!(core.pending_devin_for(&r).is_empty());
    core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "exact retained body",
        &claim.receipt,
    )
    .unwrap();
    assert_eq!(core.pending_devin_for(&r), expected);
}

fn test_consumer(generation: &str) -> inbox::Consumer {
    use crate::relay::process::ProcessInfo;
    let process = |pid, parent| ProcessInfo {
        pid,
        parent,
        uid: crate::relay::peer::current_uid(),
        start: pid as u64,
    };
    inbox::Consumer::acp(process(40, 0), process(41, 0), process(42, 40), generation).unwrap()
}
#[test]
fn admission_binds_both_ids_even_when_a_delivery_id_and_body_are_reused() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "same body");
    let config = core.devin_inbox_config();
    let other = config
        .inbox()
        .join(inbox::message_file(&r.target.id, "two"));
    crate::platform::fs::write_private(&other, b"same body").unwrap();
    core.record_devin_offer(
        &r,
        &Delivery {
            id: "delivery-one".into(),
            message_id: "two".into(),
            ..Default::default()
        },
        "same body",
        &InjectOutcome::Accepted("another source ID".into()),
    );
    assert!(core.devin_offer_allowed(&r, "delivery-one", "one", "same body"));
    assert!(!core.devin_offer_allowed(&r, "delivery-one", "two", "same body"));
    assert!(core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "two",
            "same body",
            &test_consumer("one"),
            || true
        )
        .unwrap()
        .is_none());
    assert_eq!(std::fs::read_to_string(other).unwrap(), "same body");
}
#[test]
fn two_installations_cannot_revive_each_others_cached_offer_after_claim_and_deferral() {
    let root = tempfile::tempdir().unwrap();
    let shared = root.path().join("shared-data");
    let env = || {
        std::collections::BTreeMap::from([(
            "XDG_DATA_HOME".into(),
            shared.to_string_lossy().into_owned(),
        )])
    };
    let first = fixture_env(&root.path().join("first"), env());
    let second = fixture_env(&root.path().join("second"), env());
    let r = registration();
    let mut foreign = r.clone();
    foreign.workspace_key = Some(Secret::new("foreign-workspace"));
    foreign.agent_id = "foreign-agent".into();
    register(&first, &r);
    register(&second, &foreign);
    offer(&first, &r, "one", "identical body");
    // This second Core has its own authenticated source acceptance, initially
    // naming the same shared stage. Its later reservation must remain its own.
    second.record_devin_offer(
        &foreign,
        &Delivery {
            id: "delivery-one".into(),
            message_id: "one".into(),
            ..Default::default()
        },
        "identical body",
        &InjectOutcome::Accepted("foreign source".into()),
    );
    assert_eq!(first.pending_devin_for(&r).len(), 1);
    assert_eq!(second.pending_devin_for(&foreign).len(), 1);
    let claim = second
        .claim_devin_offer_if(
            &foreign,
            "delivery-one",
            "one",
            "identical body",
            &test_consumer("foreign"),
            || true,
        )
        .unwrap()
        .unwrap();
    second
        .defer_devin_offer(
            &foreign,
            "delivery-one",
            "one",
            "identical body",
            &claim.receipt,
        )
        .unwrap();
    // No intermediate first-Core poll may be needed to retire the old object.
    assert!(first.pending_devin_for(&r).is_empty());
    assert_eq!(second.pending_devin_for(&foreign)[0].text, "identical body");
    assert!(first
        .defer_devin_offer(&r, "delivery-one", "one", "identical body", &claim.receipt)
        .is_err());
    assert!(first.pending_devin_for(&r).is_empty());
}
#[test]
fn foreign_generic_claim_defer_and_identical_restage_cannot_renew_old_origin() {
    for defer in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let core = fixture(root.path());
        let r = registration();
        register(&core, &r);
        offer(&core, &r, "one", "identical body");
        let config = core.devin_inbox_config();
        if defer {
            let claim = inbox::claim_exact(
                &config,
                &r.target.id,
                "one",
                "identical body",
                &test_consumer("foreign"),
            )
            .unwrap()
            .unwrap();
            inbox::defer_unsubmitted(&config, &claim.receipt).unwrap();
        } else {
            let path = config
                .inbox()
                .join(inbox::message_file(&r.target.id, "one"));
            std::fs::remove_file(&path).unwrap();
            crate::platform::fs::write_private(&path, b"identical body").unwrap();
        }
        assert!(core.pending_devin_for(&r).is_empty());
        assert!(!core.devin_offer_allowed(&r, "delivery-one", "one", "identical body"));
    }
}
#[test]
fn a_prune_waiting_for_the_journal_cannot_erase_a_completed_own_deferral() {
    use std::sync::mpsc;
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body plus original reply hint");
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body plus original reply hint",
            &test_consumer("own"),
            || true,
        )
        .unwrap()
        .unwrap();
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let job = {
        let (core, r) = (core.clone(), r.clone());
        std::thread::spawn(move || {
            let mut first = true;
            inbox::test_sync::set_journal(move |acquired| {
                if !acquired && first {
                    first = false;
                    waiting_tx.send(()).unwrap();
                    continue_rx.recv().unwrap();
                }
            });
            core.pending_devin_for(&r)
        })
    };
    waiting_rx.recv().unwrap();
    core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body plus original reply hint",
        &claim.receipt,
    )
    .unwrap();
    continue_tx.send(()).unwrap();
    let pending = job.join().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].text, "body plus original reply hint");
    assert_eq!(core.pending_devin_for(&r), pending);
}

#[test]
fn an_old_own_claim_cannot_be_retained_by_a_foreign_retry_receipt() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "identical body");
    let owner = test_consumer("own");
    let own = core
        .claim_devin_offer_if(&r, "delivery-one", "one", "identical body", &owner, || true)
        .unwrap()
        .unwrap();
    let config = core.devin_inbox_config();
    // Simulate another caller's direct generic operation; it cannot update
    // this Core's cached Origin::Claimed receipt or authorize its new stage.
    inbox::defer_unsubmitted(&config, &own.receipt).unwrap();
    let foreign = inbox::claim_exact(
        &config,
        &r.target.id,
        "one",
        "identical body",
        &test_consumer("foreign"),
    )
    .unwrap()
    .unwrap();
    assert!(core
        .defer_devin_offer(
            &r,
            "delivery-one",
            "one",
            "identical body",
            &foreign.receipt
        )
        .is_err());
    assert!(core.pending_devin_for(&r).is_empty());
    inbox::defer_unsubmitted(&config, &foreign.receipt).unwrap();
    assert!(core.pending_devin_for(&r).is_empty());
}

fn refresh_policy(core: &Core, registration: &Registration) {
    core.record_devin_offer(
        registration,
        &Delivery {
            id: "delivery-one".into(),
            message_id: "one".into(),
            sender: Some("canonical-peer".into()),
            sender_address: Some("peer@example.test".into()),
            ..Default::default()
        },
        "body with original reply hint",
        &InjectOutcome::Accepted("canonical queue acceptance".into()),
    );
}
fn hook_consumer() -> inbox::Consumer {
    inbox::Consumer::Hook {
        process: crate::relay::process::ProcessInfo {
            pid: 40,
            uid: crate::relay::peer::current_uid(),
            parent: 0,
            start: 40,
        }
        .into(),
    }
}
fn remove_offer(core: &Core, r: &Registration, removal: &str) {
    let mut state = core.delivery.lock().unwrap();
    match removal {
        "settled" => state.devin_offers.settled("delivery-one"),
        "forgotten" => state.devin_offers.forget_agent(&r.name),
        "unqueued" => state.devin_offers.keep_queued(&r.name, &HashSet::new()),
        _ => panic!("unknown test removal {removal}"),
    }
}

#[test]
fn source_policy_refresh_during_reserving_does_not_lose_the_operation() {
    use std::sync::mpsc;
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let job = {
        let (core, r) = (core.clone(), r.clone());
        std::thread::spawn(move || {
            let mut first = true;
            inbox::test_sync::set_journal(move |acquired| {
                if !acquired && first {
                    first = false;
                    waiting_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            core.claim_devin_offer_if(
                &r,
                "delivery-one",
                "one",
                "body with original reply hint",
                &test_consumer("own"),
                || true,
            )
        })
    };
    waiting_rx.recv().unwrap();
    refresh_policy(&core, &r);
    {
        let state = core.delivery.lock().unwrap();
        let offer = state.devin_offers.entries.front().unwrap();
        assert!(matches!(offer.origin, Some(Origin::Reserving)));
        assert_ne!(offer.operation, Some(offer.revision));
        assert_eq!(
            offer.policy.sender_address.as_deref(),
            Some("peer@example.test")
        );
    }
    release_tx.send(()).unwrap();
    let claim = job.join().unwrap().unwrap().unwrap();
    core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    )
    .unwrap();
    assert_eq!(
        core.pending_devin_for(&r)[0].text,
        "body with original reply hint"
    );
}

#[test]
fn source_policy_refresh_during_deferring_preserves_its_distinct_operation_identity() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true,
        )
        .unwrap()
        .unwrap();
    // Explicit transition phases reproduce the source-publication ordering at
    // the operation boundary without scheduler delays or a policy-only fake.
    let operation = core
        .defer_origin(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &claim.receipt,
        )
        .unwrap();
    inbox::defer_unsubmitted(&core.devin_inbox_config(), &claim.receipt).unwrap();
    refresh_policy(&core, &r);
    {
        let state = core.delivery.lock().unwrap();
        let offer = state.devin_offers.entries.front().unwrap();
        assert_ne!(offer.revision, operation);
        assert!(matches!(offer.origin, Some(Origin::Deferring)));
        assert_eq!(offer.operation, Some(operation));
    }
    let stage = inbox::staged_origin(
        &core.devin_inbox_config(),
        &r.target.id,
        "one",
        "body with original reply hint",
    )
    .unwrap();
    assert!(core.finish_origin(operation, Some(Origin::Staged(stage))));
    assert_eq!(
        core.pending_devin_for(&r)[0].text,
        "body with original reply hint"
    );
}

#[test]
fn a_failed_claim_with_an_in_doubt_record_never_advertises_its_leftover_stage() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    inbox::test_sync::set_remove_stage(|_| {
        Err(std::io::Error::other("injected stage unlink failure"))
    });
    let result = core.claim_devin_offer_if(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &test_consumer("own"),
        || true,
    );
    inbox::test_sync::set_remove_stage(|_| Ok(()));
    assert!(result.is_err());
    let config = core.devin_inbox_config();
    assert!(config
        .inbox()
        .join(inbox::message_file(&r.target.id, "one"))
        .exists());
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(!core.devin_offer_allowed(&r, "delivery-one", "one", "body with original reply hint"));
    refresh_policy(&core, &r);
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(
        inbox::claim_in(&config.inbox(), &r.target.id, &hook_consumer(), 1)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn an_existing_uncertain_claim_wins_over_an_original_staged_file_on_empty_claim_result() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let config = core.devin_inbox_config();
    inbox::test_sync::set_remove_stage(|_| {
        Err(std::io::Error::other("injected stage unlink failure"))
    });
    assert!(inbox::claim_exact(
        &config,
        &r.target.id,
        "one",
        "body with original reply hint",
        &test_consumer("foreign")
    )
    .is_err());
    inbox::test_sync::set_remove_stage(|_| Ok(()));
    assert!(core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true
        )
        .unwrap()
        .is_none());
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(
        inbox::claim_in(&config.inbox(), &r.target.id, &hook_consumer(), 1)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn removal_during_claim_never_restages_mail_for_a_normal_hook() {
    for removal in ["settled", "forgotten", "unqueued"] {
        for after_publish in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let core = fixture(root.path());
            let r = registration();
            register(&core, &r);
            offer(&core, &r, "one", "body with original reply hint");
            let (later_core, later_r) = (core.clone(), r.clone());
            inbox::test_sync::set_remove_stage(move |_| {
                if after_publish {
                    remove_offer(&later_core, &later_r, removal);
                }
                Ok(())
            });
            let result = core
                .claim_devin_offer_if(
                    &r,
                    "delivery-one",
                    "one",
                    "body with original reply hint",
                    &test_consumer("own"),
                    || {
                        if !after_publish {
                            remove_offer(&core, &r, removal);
                        }
                        true
                    },
                )
                .unwrap();
            inbox::test_sync::set_remove_stage(|_| Ok(()));
            assert!(result.is_none(), "{removal}");
            let config = core.devin_inbox_config();
            assert!(
                !config
                    .inbox()
                    .join(inbox::message_file(&r.target.id, "one"))
                    .exists(),
                "{removal}"
            );
            assert!(core.pending_devin_for(&r).is_empty());
            assert!(
                inbox::claim_in(&config.inbox(), &r.target.id, &hook_consumer(), 1)
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

#[test]
fn removal_during_deferral_discards_stage_before_a_normal_hook_can_claim_it() {
    for removal in ["settled", "forgotten", "unqueued"] {
        for after_restore in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let core = fixture(root.path());
            let r = registration();
            register(&core, &r);
            offer(&core, &r, "one", "body with original reply hint");
            let claim = core
                .claim_devin_offer_if(
                    &r,
                    "delivery-one",
                    "one",
                    "body with original reply hint",
                    &test_consumer("own"),
                    || true,
                )
                .unwrap()
                .unwrap();
            let (early_core, early_r) = (core.clone(), r.clone());
            inbox::test_sync::set_journal(move |acquired| {
                if acquired && !after_restore {
                    remove_offer(&early_core, &early_r, removal);
                }
            });
            let (checked_core, checked_r) = (core.clone(), r.clone());
            inbox::test_sync::set_defer_restored(move || {
                let config = checked_core.devin_inbox_config();
                // This is the crash-safe completion boundary: source bytes are
                // restored but the old durable claim still excludes normal hooks.
                assert!(config
                    .inbox()
                    .join(inbox::message_file(&checked_r.target.id, "one"))
                    .exists());
                assert!(!inbox::pending_exact(&config, &checked_r.target.id, "one").unwrap());
                if after_restore {
                    remove_offer(&checked_core, &checked_r, removal);
                }
            });
            let result = core.defer_devin_offer(
                &r,
                "delivery-one",
                "one",
                "body with original reply hint",
                &claim.receipt,
            );
            inbox::test_sync::set_defer_restored(|| {});
            inbox::test_sync::set_journal(|_| {});
            assert!(result.is_err(), "{removal}");
            let config = core.devin_inbox_config();
            assert!(
                !config
                    .inbox()
                    .join(inbox::message_file(&r.target.id, "one"))
                    .exists(),
                "{removal}"
            );
            assert!(core.pending_devin_for(&r).is_empty());
            assert!(
                inbox::claim_in(&config.inbox(), &r.target.id, &hook_consumer(), 1)
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

#[test]
fn a_late_deferral_commit_error_never_advertises_a_still_claimed_stage() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true,
        )
        .unwrap()
        .unwrap();
    inbox::test_sync::set_defer_commit(|| {
        Err(std::io::Error::other(
            "injected late deferral commit failure",
        ))
    });
    let result = core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    );
    inbox::test_sync::set_defer_commit(|| Ok(()));
    assert!(result.is_err());
    let config = core.devin_inbox_config();
    assert!(config
        .inbox()
        .join(inbox::message_file(&r.target.id, "one"))
        .exists());
    assert!(!inbox::pending_exact(&config, &r.target.id, "one").unwrap());
    assert!(core.pending_devin_for(&r).is_empty());
    refresh_policy(&core, &r);
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(
        inbox::claim_in(&config.inbox(), &r.target.id, &hook_consumer(), 1)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_full_journal_preserves_original_offer_bytes_through_canonical_header_refresh_and_retry() {
    use crate::relay::delivery::policy::injected_text;
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    let push = Delivery {
        id: "delivery-header-backpressure".into(),
        message_id: "header-backpressure".into(),
        sender: Some("Peer".into()),
        text: Some("original sender body".into()),
        ..Default::default()
    };
    let original = injected_text(&push, &r.name, false, Some("[reply: original hint]"));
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
    let directory = config.inbox().join("claimed");
    std::fs::create_dir_all(&directory).unwrap();
    crate::platform::fs::set_mode(&directory, 0o700).unwrap();
    // Fill the real 4096-record replay-fence budget, not an injected error.
    // The new stage has no record; none of the old fences may be evicted.
    let fences: Vec<_> = (0..4096)
        .map(|n| directory.join(inbox::message_file(&r.target.id, &format!("fence-{n}"))))
        .collect();
    for fence in &fences {
        std::fs::write(fence, b"retained replay fence").unwrap();
    }
    let error = core
        .claim_devin_offer_if(
            &r,
            &push.id,
            &push.message_id,
            &original,
            &test_consumer("own"),
            || true,
        )
        .err()
        .unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), fences.len());
    assert!(fences.iter().all(|fence| fence.exists()));
    assert_eq!(core.pending_devin_for(&r)[0].text, original);
    assert!(inbox::pending_exact(&config, &r.target.id, &push.message_id).unwrap());
    let canonical = Delivery {
        sender_address: Some("peer@example.test".into()),
        ..push.clone()
    };
    let refreshed = injected_text(&canonical, &r.name, false, Some("[reply: refreshed hint]"));
    assert_ne!(
        refreshed, original,
        "the canonical sender address changes the actual header"
    );
    core.record_devin_offer(
        &r,
        &canonical,
        &refreshed,
        &InjectOutcome::Accepted("canonical queue acceptance".into()),
    );
    assert_eq!(core.pending_devin_for(&r)[0].text, original);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    {
        let state = core.delivery.lock().unwrap();
        assert_eq!(
            state
                .devin_offers
                .entries
                .front()
                .unwrap()
                .policy
                .sender_address
                .as_deref(),
            Some("peer@example.test")
        );
    }
    std::fs::remove_file(&fences[0]).unwrap();
    let claim = core
        .claim_devin_offer_if(
            &r,
            &push.id,
            &push.message_id,
            &original,
            &test_consumer("retry"),
            || true,
        )
        .unwrap()
        .unwrap();
    assert_eq!(claim.text, original);
    assert!(!path.exists());
    assert!(core.pending_devin_for(&r).is_empty());
    core.defer_devin_offer(&r, &push.id, &push.message_id, &original, &claim.receipt)
        .unwrap();
    assert_eq!(core.pending_devin_for(&r)[0].text, original);
}

#[path = "validation_tests.rs"]
mod validation_tests;

#[test]
fn a_removed_offer_preserves_the_original_claim_publication_io_error() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let (checked_core, checked_r) = (core.clone(), r.clone());
    inbox::test_sync::set_remove_stage(move |_| {
        remove_offer(&checked_core, &checked_r, "settled");
        Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            "original publication failure",
        ))
    });
    let result = core.claim_devin_offer_if(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &test_consumer("own"),
        || true,
    );
    inbox::test_sync::set_remove_stage(|_| Ok(()));
    let error = result.err().unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::Other);
    assert_eq!(error.to_string(), "original publication failure");
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(inbox::claim_in(
        &core.devin_inbox_config().inbox(),
        &r.target.id,
        &hook_consumer(),
        1
    )
    .unwrap()
    .is_empty());
}

#[test]
fn a_confirmed_pre_unlink_deferral_failure_keeps_the_exact_receipt_retryable() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true,
        )
        .unwrap()
        .unwrap();
    inbox::test_sync::set_defer_commit(|| Err(std::io::Error::other("before unlink")));
    let failed = core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    );
    inbox::test_sync::set_defer_commit(|| Ok(()));
    assert!(failed.is_err());
    assert!(
        matches!(core.delivery.lock().unwrap().devin_offers.entries.front().unwrap().origin.as_ref(), Some(Origin::Claimed(receipt)) if receipt == &claim.receipt)
    );
    assert!(core.pending_devin_for(&r).is_empty());
    core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    )
    .unwrap();
    assert_eq!(
        core.pending_devin_for(&r)[0].text,
        "body with original reply hint"
    );
}

#[test]
fn a_post_unlink_sync_failure_restores_the_original_fence_before_returning_and_can_retry() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true,
        )
        .unwrap()
        .unwrap();
    let record = std::fs::read(&claim.path).unwrap();
    let absent = claim.path.clone();
    inbox::test_sync::set_defer_unlinked(move || {
        assert!(
            !absent.exists(),
            "fault must occur AFTER actual claim unlink"
        );
        Err(std::io::Error::other("claimed directory sync failed"))
    });
    let result = core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    );
    inbox::test_sync::set_defer_unlinked(|| Ok(()));
    let error = result.unwrap_err();
    assert!(error.to_string().contains("original claim fence restored"));
    assert_eq!(std::fs::read(&claim.path).unwrap(), record);
    let config = core.devin_inbox_config();
    assert!(!config
        .inbox()
        .join(inbox::message_file(&r.target.id, "one"))
        .exists());
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(
        inbox::claim_in(&config.inbox(), &r.target.id, &hook_consumer(), 1)
            .unwrap()
            .is_empty()
    );
    core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    )
    .unwrap();
    assert_eq!(
        core.pending_devin_for(&r)[0].text,
        "body with original reply hint"
    );
}

#[test]
fn failed_post_unlink_fence_recovery_reports_visible_uncertainty_without_claimed_authority() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true,
        )
        .unwrap()
        .unwrap();
    inbox::test_sync::set_defer_unlinked(|| Err(std::io::Error::other("directory sync failed")));
    inbox::test_sync::set_defer_rollback(|| Err(std::io::Error::other("fence restoration failed")));
    let result = core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    );
    inbox::test_sync::set_defer_unlinked(|| Ok(()));
    inbox::test_sync::set_defer_rollback(|| Ok(()));
    let error = result.unwrap_err();
    assert!(error.to_string().contains("commit uncertain"));
    assert!(error
        .to_string()
        .contains("may already be queued; do not repeat"));
    assert!(!claim.path.exists());
    assert!(!matches!(
        core.delivery
            .lock()
            .unwrap()
            .devin_offers
            .entries
            .front()
            .unwrap()
            .origin,
        Some(Origin::Claimed(_))
    ));
    // The zero-write requeue won before the commit fault. A positive fresh
    // source proof may expose that stage, but the caller still receives Err.
    assert_eq!(
        core.pending_devin_for(&r)[0].text,
        "body with original reply hint"
    );
    assert!(inbox::submitted(&core.devin_inbox_config(), &claim.receipt).is_err());
}

#[test]
fn an_unverified_receipt_requires_fresh_durable_confirmation_before_a_defer_retry() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true,
        )
        .unwrap()
        .unwrap();
    core.delivery
        .lock()
        .unwrap()
        .devin_offers
        .entries
        .front_mut()
        .unwrap()
        .origin = Some(Origin::UnverifiedClaim(claim.receipt.clone()));
    assert!(!core.devin_offer_allowed(&r, "delivery-one", "one", "body with original reply hint"));
    assert!(core.pending_devin_for(&r).is_empty());
    core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    )
    .unwrap();
    assert_eq!(
        core.pending_devin_for(&r)[0].text,
        "body with original reply hint"
    );
}

#[cfg(unix)]
#[test]
fn managed_claim_propagates_origin_io_errors_but_keeps_refusals_and_mismatches_empty() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    inbox::StagedOrigin::with_validation_error(libc::EMFILE, || {
        let result = core.claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true,
        );
        assert_eq!(result.err().unwrap().raw_os_error(), Some(libc::EMFILE));
        assert!(core.pending_devin_for(&r).is_empty());
    });
    assert_eq!(
        core.pending_devin_for(&r)[0].text,
        "body with original reply hint"
    );
    assert!(core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || false
        )
        .unwrap()
        .is_none());
    assert_eq!(
        core.pending_devin_for(&r),
        vec![PendingMessage {
            delivery_id: "delivery-one".into(),
            message_id: "one".into(),
            text: "body with original reply hint".into(),
        }]
    );
    let config = core.devin_inbox_config();
    let path = config
        .inbox()
        .join(inbox::message_file(&r.target.id, "one"));
    std::fs::remove_file(&path).unwrap();
    crate::platform::fs::write_private(&path, b"body with original reply hint").unwrap();
    assert!(core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true
        )
        .unwrap()
        .is_none());
    assert!(inbox::pending_exact(&config, &r.target.id, "one").unwrap());
}

#[test]
fn a_complete_rollback_awaiting_directory_sync_retains_unverified_receipt_for_durable_retry() {
    let root = tempfile::tempdir().unwrap();
    let core = fixture(root.path());
    let r = registration();
    register(&core, &r);
    offer(&core, &r, "one", "body with original reply hint");
    let claim = core
        .claim_devin_offer_if(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &test_consumer("own"),
            || true,
        )
        .unwrap()
        .unwrap();
    let original = std::fs::read(&claim.path).unwrap();
    inbox::test_sync::set_defer_unlinked(|| Err(std::io::Error::other("unlink sync failed")));
    inbox::test_sync::set_io_event(|event| {
        if event == "rollback-dir-sync" {
            Err(std::io::Error::other("rollback directory sync failed"))
        } else {
            Ok(())
        }
    });
    let result = core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    );
    inbox::test_sync::set_defer_unlinked(|| Ok(()));
    inbox::test_sync::set_io_event(|_| Ok(()));
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("authority unverified"));
    assert_eq!(std::fs::read(&claim.path).unwrap(), original);
    assert!(
        matches!(core.delivery.lock().unwrap().devin_offers.entries.front().unwrap().origin.as_ref(), Some(Origin::UnverifiedClaim(receipt)) if receipt == &claim.receipt)
    );
    assert!(!core.devin_offer_allowed(&r, "delivery-one", "one", "body with original reply hint"));
    assert!(core.pending_devin_for(&r).is_empty());
    core.defer_devin_offer(
        &r,
        "delivery-one",
        "one",
        "body with original reply hint",
        &claim.receipt,
    )
    .unwrap();
    assert_eq!(
        core.pending_devin_for(&r)[0].text,
        "body with original reply hint"
    );
}

#[test]
fn committing_survives_a_pending_read_and_policy_refresh_before_final_recovery_publication() {
    for phase in ["before-unlink", "rollback", "success"] {
        let root = tempfile::tempdir().unwrap();
        let core = fixture(root.path());
        let r = registration();
        register(&core, &r);
        offer(&core, &r, "one", "body with original reply hint");
        let claim = core
            .claim_devin_offer_if(
                &r,
                "delivery-one",
                "one",
                "body with original reply hint",
                &test_consumer("own"),
                || true,
            )
            .unwrap()
            .unwrap();
        inbox::test_sync::set_defer_commit(move || {
            if phase == "before-unlink" {
                Err(std::io::Error::other("before unlink"))
            } else {
                Ok(())
            }
        });
        inbox::test_sync::set_defer_unlinked(move || {
            if phase == "rollback" {
                Err(std::io::Error::other("after unlink"))
            } else {
                Ok(())
            }
        });
        let (checked_core, checked_r) = (core.clone(), r.clone());
        inbox::test_sync::set_io_event(move |event| {
            if event == "defer-result" {
                assert!(checked_core.pending_devin_for(&checked_r).is_empty());
                assert!(matches!(
                    checked_core
                        .delivery
                        .lock()
                        .unwrap()
                        .devin_offers
                        .entries
                        .front()
                        .unwrap()
                        .origin,
                    Some(Origin::Committing)
                ));
                assert!(!checked_core.devin_offer_allowed(
                    &checked_r,
                    "delivery-one",
                    "one",
                    "body with original reply hint"
                ));
                if phase == "success" {
                    refresh_policy(&checked_core, &checked_r);
                }
            }
            Ok(())
        });
        let result = core.defer_devin_offer(
            &r,
            "delivery-one",
            "one",
            "body with original reply hint",
            &claim.receipt,
        );
        inbox::test_sync::set_defer_commit(|| Ok(()));
        inbox::test_sync::set_defer_unlinked(|| Ok(()));
        inbox::test_sync::set_io_event(|_| Ok(()));
        if phase == "success" {
            result.unwrap();
            assert_eq!(
                core.delivery
                    .lock()
                    .unwrap()
                    .devin_offers
                    .entries
                    .front()
                    .unwrap()
                    .policy
                    .sender_address
                    .as_deref(),
                Some("peer@example.test")
            );
        } else {
            assert!(result.is_err());
            assert!(
                matches!(core.delivery.lock().unwrap().devin_offers.entries.front().unwrap().origin.as_ref(), Some(Origin::Claimed(receipt)) if receipt == &claim.receipt)
            );
            core.defer_devin_offer(
                &r,
                "delivery-one",
                "one",
                "body with original reply hint",
                &claim.receipt,
            )
            .unwrap();
        }
        assert_eq!(
            core.pending_devin_for(&r)[0].text,
            "body with original reply hint"
        );
    }
}

#[path = "policy_race_tests.rs"]
mod policy_race_tests;
