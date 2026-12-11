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
    let (core, _) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(root.join("core.sock")).unwrap(),
            home: root.into(),
            app_data_dir: root.join("app-data"),
            env: Default::default(),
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
    let claim = inbox::claim_exact_if(
        &config,
        &r.target.id,
        "one",
        "exact retained body",
        &owner,
        || core.devin_offer_allowed(&r, "delivery-one", "exact retained body"),
    )
    .unwrap()
    .unwrap();
    assert!(core.pending_devin_for(&r).is_empty());
    assert!(core.devin_offer_allowed(&r, "delivery-one", "exact retained body"));
    inbox::submitted_if(&config, &claim.receipt, || {
        core.devin_offer_allowed(&r, "delivery-one", "exact retained body")
    })
    .unwrap();
    assert!(core.pending_devin_for(&r).is_empty());
    inbox::defer_unsubmitted(&config, &claim.receipt).unwrap();
    assert_eq!(core.pending_devin_for(&r), expected);
}
