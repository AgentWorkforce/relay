use super::*;

#[test]
fn a_stale_queue_read_does_not_replace_a_settled_refusal_reason() {
    let mut store = Store::default();
    store.queue_refusal_with_reason(
        "delivery-a",
        "agent-a",
        Some("this session rejects the message"),
    );
    assert_eq!(
        refusal_settlement_reason(&store, "delivery-a").as_deref(),
        Some("refused by the session: this session rejects the message")
    );

    store.confirm_refusal_settlement("delivery-a");
    assert!(
        store.was_refused("delivery-a"),
        "reinjection remains forbidden"
    );
    assert_eq!(
        refusal_settlement_reason(&store, "delivery-a"),
        None,
        "confirmed settlement must not be submitted again by a stale queue read"
    );

    store.queue_refusal("delivery-b", "agent-a");
    assert_eq!(
        refusal_settlement_reason(&store, "delivery-a"),
        None,
        "another pending refusal must not resurrect settled work"
    );
}

#[test]
fn legacy_and_reasonless_pending_refusals_keep_their_first_settlement() {
    let mut store = Store::default();
    store.record_refused("legacy");
    assert_eq!(store.pending_refusal_settlements, None);
    assert_eq!(
        refusal_settlement_reason(&store, "legacy").as_deref(),
        Some("refused by the session, not resent")
    );

    store.queue_refusal("pending", "agent-a");
    assert_eq!(
        refusal_settlement_reason(&store, "pending").as_deref(),
        Some("refused by the session, not resent")
    );
}

#[test]
fn two_legacy_refusals_settle_sequentially_even_with_an_interleaved_modern_journal() {
    let mut store = Store::default();
    store.record_refused("legacy-a");
    store.record_refused("legacy-b");
    store.confirm_refusal_settlement("legacy-a");
    assert_eq!(refusal_settlement_reason(&store, "legacy-a"), None);
    assert_eq!(
        refusal_settlement_reason(&store, "legacy-b").as_deref(),
        Some("refused by the session, not resent")
    );
    store.queue_refusal_with_reason("modern", "agent-a", Some("modern reason"));
    let mut store = Store::decode(&store.encode(), "test-desk").unwrap().store;
    assert_eq!(refusal_settlement_reason(&store, "legacy-a"), None);
    assert_eq!(
        refusal_settlement_reason(&store, "legacy-b").as_deref(),
        Some("refused by the session, not resent")
    );
    assert_eq!(
        refusal_settlement_reason(&store, "modern").as_deref(),
        Some("refused by the session: modern reason")
    );
    store.confirm_refusal_settlement("legacy-b");
    assert_eq!(refusal_settlement_reason(&store, "legacy-b"), None);
    assert!(store.has_pending_refusal("agent-a"));
}

#[test]
fn retiring_an_unresolvable_refusal_is_not_http_confirmation() {
    let mut store = Store::default();
    store.queue_refusal("retired", "missing-agent");
    store.settle_refusal("retired");
    assert!(!store.was_refusal_settled("retired"));
    assert_eq!(
        refusal_settlement_reason(&store, "retired").as_deref(),
        Some("refused by the session, not resent")
    );
}

#[test]
fn stale_queue_read_after_old_writer_trim_keeps_the_original_settlement() {
    let mut store = Store::default();
    store.queue_refusal_with_reason("delivery", "agent", Some("original reason"));
    store.confirm_refusal_settlement("delivery");
    // The old writer can evict only the injected-history copy of confirmation.
    store
        .injected_delivery_ids
        .retain(|id| !id.starts_with("local-settled-refusal:v1:"));
    let store = Store::decode(&store.encode(), "test-desk").unwrap().store;
    assert!(store.was_refused("delivery"));
    assert_eq!(refusal_settlement_reason(&store, "delivery"), None);
}
