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
