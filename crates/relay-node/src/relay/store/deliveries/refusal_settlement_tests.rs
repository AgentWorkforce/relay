use super::*;

fn restarted(store: &Store) -> Store {
    Store::decode(&store.encode(), "test-desk").unwrap().store
}

#[test]
fn confirmed_legacy_refusals_are_remembered_individually_after_restart() {
    let mut store = Store::default();
    store.record_refused("legacy-a");
    store.record_refused("legacy-b");
    store.confirm_refusal_settlement("legacy-a");
    let mut store = restarted(&store);
    assert!(store.was_refusal_settled("legacy-a"));
    assert!(!store.was_refusal_settled("legacy-b"));
    assert!(store.was_refused("legacy-a") && store.was_refused("legacy-b"));
    store.confirm_refusal_settlement("legacy-b");
    let store = restarted(&store);
    assert!(store.was_refusal_settled("legacy-a") && store.was_refusal_settled("legacy-b"));
}

#[test]
fn stale_merges_cannot_recreate_a_confirmed_refusal_or_its_archive_hold() {
    let mut base = Store::default();
    base.record_refused("delivery");
    let mut settled = base.clone();
    settled.confirm_refusal_settlement("delivery");
    let mut stale = base.clone();
    stale.queue_refusal_with_reason("delivery", "archived-agent", Some("archived"));
    let mut legacy = serde_json::to_value(&stale).unwrap();
    for field in [
        "refusedDeliveryIDs",
        "pendingRefusalSettlements",
        "inDoubtDeliveryIDs",
    ] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    let stale = Store::decode(&serde_json::to_vec(&legacy).unwrap(), "test-desk")
        .unwrap()
        .store;
    for store in [
        Store::merged(&base, &settled, &stale),
        Store::merged(&base, &stale, &settled),
    ] {
        let store = restarted(&store);
        assert!(store.was_refusal_settled("delivery"));
        assert!(store.was_refused("delivery"));
        assert!(!store.has_pending_refusal("archived-agent"));
    }
}

#[test]
fn confirmed_markers_share_the_bounded_refusal_history_window() {
    let mut store = Store::default();
    for n in 0..REMEMBERED_DELIVERIES + 3 {
        let id = format!("refusal-{n}");
        store.record_refused(&id);
        store.confirm_refusal_settlement(&id);
    }
    for n in 0..REMEMBERED_DELIVERIES + 3 {
        store.record_injected(&format!("ordinary-{n}"));
    }
    let store = restarted(&store);
    assert!(!store.was_refused("refusal-0"));
    assert!(!store.was_refusal_settled("refusal-0"));
    assert!(store.was_refused(&format!("refusal-{}", REMEMBERED_DELIVERIES + 2)));
    assert!(store.was_refusal_settled(&format!("refusal-{}", REMEMBERED_DELIVERIES + 2)));
    assert_eq!(store.settled_refusal_ids().len(), REMEMBERED_DELIVERIES);
    assert_eq!(store.injected_delivery_ids.len(), REMEMBERED_DELIVERIES * 4);
}

// A 29027eb4 writer treats local-settled-refusal entries in injectedDeliveryIDs
// as ordinary history. After 1,000 ordinary injections they are absent. Its
// established refusedDeliveryIDs list survives, bounded to 1,000 strings.
fn older_writer_rewrite(store: &Store) -> Store {
    let mut json = serde_json::to_value(store).unwrap();
    let object = json.as_object_mut().unwrap();
    let refusals = object["refusedDeliveryIDs"].as_array_mut().unwrap();
    if refusals.len() > REMEMBERED_DELIVERIES {
        refusals.drain(..refusals.len() - REMEMBERED_DELIVERIES);
    }
    let mut injected: Vec<serde_json::Value> = (0..REMEMBERED_DELIVERIES)
        .map(|n| serde_json::json!(format!("older-ordinary-{n}")))
        .collect();
    for id in refusals.iter().filter_map(serde_json::Value::as_str) {
        injected.push(serde_json::json!(id));
        injected.push(serde_json::json!(format!("{REFUSED_DELIVERY_MARKER}{id}")));
    }
    object.insert("injectedDeliveryIDs".into(), injected.into());
    Store::decode(&serde_json::to_vec(&json).unwrap(), "test-desk")
        .unwrap()
        .store
}

#[test]
fn older_writer_ordinary_trim_cannot_forget_confirmed_settlement() {
    let mut base = Store::default();
    base.queue_refusal_with_reason("delivery", "archived-agent", Some("original reason"));
    base.confirm_refusal_settlement("delivery");
    let rewritten = older_writer_rewrite(&base);
    assert!(rewritten.was_refused("delivery"));
    assert!(rewritten.was_refusal_settled("delivery"));
    assert!(!rewritten.has_pending_refusal("archived-agent"));
    for store in [
        restarted(&rewritten),
        Store::merged(&base, &base, &rewritten),
        Store::merged(&base, &rewritten, &base),
    ] {
        let store = restarted(&store);
        assert!(store.was_refusal_settled("delivery"));
        assert!(!store.has_pending_refusal("archived-agent"));
    }
}

#[test]
fn older_writer_refusal_bound_never_retains_a_refusal_without_its_confirmation() {
    let mut store = Store::default();
    for n in 0..REMEMBERED_DELIVERIES {
        let id = format!("refusal-{n}");
        store.record_refused(&id);
        store.confirm_refusal_settlement(&id);
    }
    // A pending refusal makes the old writer's 1,000-string boundary odd,
    // so the oldest retained confirmation may outlive its real ID.
    store.queue_refusal("pending", "archived-agent");
    let mut store = restarted(&older_writer_rewrite(&store));
    store.record_injected("new-writer-resumed");
    let retained: Vec<_> = (0..REMEMBERED_DELIVERIES)
        .map(|n| format!("refusal-{n}"))
        .filter(|id| store.was_refused(id))
        .collect();
    assert_eq!(retained.len(), REMEMBERED_DELIVERIES / 2 - 1);
    assert!(store.has_pending_refusal("archived-agent"));
    assert!(retained.iter().all(|id| store.was_refusal_settled(id)));
}
