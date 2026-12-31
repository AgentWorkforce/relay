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

    store.settle_refusal("delivery-a");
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
