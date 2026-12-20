use super::*;

const OLD: &str = "01a0c221-6806-7210-af25-97e104b15049";
const LEAD: &str = "01a0c221-6806-7210-af25-97e104b1504a";
/// 2026-12-20T10:00:00Z, in ms.
const RETIRED: i64 = 1_797_760_800_000;

fn codex(id: &str) -> Target {
    Target::new(SessionKind::Codex, id)
}

fn at(ms: i64) -> String {
    iso8601_from_seconds(ms as f64 / 1000.0)
}

fn registration(name: &str, target: Target, registered_ms: i64) -> Registration {
    Registration {
        owner_input_generation: None,
        name: name.into(),
        agent_id: format!("id-{name}"),
        target,
        title: name.into(),
        base_url: DEFAULT_BASE_URL.into(),
        registered_at: at(registered_ms),
        workspace_key: Some(Secret::new("rk_live_cloudcloud")),
        machine_prefix: Some("test-desk".into()),
        added_by_session: None,
        auto_activated: Some(true),
        missing_since: None,
        archived_at: None,
        webhook: None,
        reply_with_final_answer: None,
        integration_channel_id: None,
        integration_channel_name: None,
        integrations: None,
        route_binding: None,
        spawn: None,
        mcp: None,
        alias: None,
        retired_aliases: None,
        cleared: None,
        gate: None,
        control_url: None,
    }
}

fn alias(name: &str, agent_id: &str, registered_ms: i64) -> AgentAlias {
    AgentAlias {
        owner_input_generation: None,
        name: name.into(),
        agent_id: agent_id.into(),
        token: Secret::new(format!("at_live_{agent_id}")),
        registered_at: at(registered_ms),
        gate: None,
    }
}

/// The rotated-away session: auto-named, but holding the lead's alias.
fn rotated_away() -> Registration {
    let mut old = registration(
        "codex-relay-delegated-task",
        codex(OLD),
        RETIRED - 3_600_000,
    );
    old.alias = Some(alias("layered-relay", "id-old-alias", RETIRED - 1_800_000));
    old
}

fn with(registrations: Vec<Registration>) -> Store {
    let mut store = Store::default();
    for registration in registrations {
        store
            .tokens
            .insert(registration.name.clone(), Secret::new("at_live_token"));
        store.registrations.push(registration);
    }
    store
}

#[test]
fn a_retirement_survives_a_restart_and_holds_until_new_activity() {
    let mut store = Store::default();
    store.retire_codex_thread(&codex(&OLD.to_ascii_uppercase()), RETIRED);
    let json = serde_json::to_string(&store).unwrap();
    assert!(json.contains("retiredCodexThreads"));
    let restarted: Store = serde_json::from_str(&json).unwrap();
    assert_eq!(
        restarted.codex_thread_retired_at(&codex(OLD)),
        Some(RETIRED)
    );

    let held = |updated| restarted.codex_thread_held(&codex(OLD), updated);
    assert!(held(None), "no activity known");
    assert!(held(Some(RETIRED - 60_000)), "an older update replayed");
    assert!(
        held(Some(RETIRED + 30_000)),
        "the stopped turn's last write"
    );
    assert!(!held(Some(RETIRED + RETIRED_SETTLE_MS)), "a new turn");
    // Other kinds are never retired.
    assert!(!restarted.codex_thread_held(&Target::new(SessionKind::ClaudeTerminal, OLD), None));
}

#[test]
fn a_stale_writer_cannot_restore_an_unregistered_codex_row() {
    // Another writer still held the row in memory and saves it back after
    // this core unregistered it; that writer predates the marks too.
    let base = Store::default();
    let mut ours = Store::default();
    ours.retire_codex_thread(&codex(OLD), RETIRED);
    let theirs = with(vec![rotated_away()]);

    let merged = Store::merged(&base, &ours, &theirs);
    assert!(merged.registrations.is_empty(), "the old row stays gone");
    assert!(merged.tokens.is_empty());
    assert_eq!(merged.codex_thread_retired_at(&codex(OLD)), Some(RETIRED));

    // The same from the side whose save lands last.
    let merged = Store::merged(&base, &theirs, &ours);
    assert!(merged.registrations.is_empty());
    assert_eq!(merged.codex_thread_retired_at(&codex(OLD)), Some(RETIRED));
}

#[test]
fn a_registration_made_after_the_retirement_is_kept_and_ends_it() {
    let base = Store::default();
    let mut ours = Store::default();
    ours.retire_codex_thread(&codex(OLD), RETIRED);
    // A join in the same second as the unregister is a new row.
    let rejoined = registration("layered-relay", codex(OLD), RETIRED + 400);
    let theirs = with(vec![rejoined]);
    let merged = Store::merged(&base, &ours, &theirs);
    assert_eq!(merged.registrations.len(), 1);
    assert_eq!(merged.codex_thread_retired_at(&codex(OLD)), None);

    // Adding one ends it at once, too.
    let mut store = ours.clone();
    assert!(store.add(
        registration("layered-relay", codex(OLD), RETIRED + 1_000),
        Secret::new("at_live_token")
    ));
    assert_eq!(store.codex_thread_retired_at(&codex(OLD)), None);
}

#[test]
fn an_automatic_registration_never_keeps_a_lead_name_another_session_holds() {
    // The fresh lead session, renamed to the lead's name after the old one.
    let mut lead = registration("codex-relay-session", codex(LEAD), RETIRED);
    lead.alias = Some(alias("layered-relay", "id-lead-alias", RETIRED + 60_000));
    let base = with(vec![lead.clone()]);
    let theirs = base.clone();
    let mut ours = base.clone();
    ours.registrations.push(rotated_away());
    let merged = Store::merged(&base, &ours, &theirs);
    let name_of = |store: &Store, target: &Target| {
        store
            .registration_for(target)
            .map(|r| r.display_name().to_owned())
    };
    assert_eq!(
        name_of(&merged, &codex(LEAD)).as_deref(),
        Some("layered-relay")
    );
    assert_eq!(
        name_of(&merged, &codex(OLD)).as_deref(),
        Some("codex-relay-delegated-task"),
        "the rotated-away session falls back to its own name"
    );

    // A registration made by hand always keeps its name.
    let mut by_hand = lead.clone();
    by_hand.auto_activated = None;
    by_hand.alias = Some(alias("layered-relay", "id-lead-alias", RETIRED - 7_200_000));
    let mut store = with(vec![by_hand, rotated_away()]);
    assert_eq!(store.yield_contested_automatic_aliases(), ["layered-relay"]);

    // An older, still current alias of another automatic session, or one
    // only forwarding, does not take a current alias away.
    let mut earlier = lead.clone();
    earlier.alias = Some(alias("layered-relay", "id-lead-alias", RETIRED - 7_200_000));
    let mut forwarding = lead.clone();
    forwarding.alias = None;
    forwarding.retired_aliases = Some(vec![RetiredAlias {
        alias: alias("layered-relay", "id-lead-alias", RETIRED),
        retired_at: at(RETIRED + 1_000),
    }]);
    for other in [earlier, forwarding] {
        let mut store = with(vec![other, rotated_away()]);
        store.yield_contested_automatic_aliases();
        assert_eq!(
            name_of(&store, &codex(OLD)).as_deref(),
            Some("layered-relay"),
            "the later current alias is kept"
        );
    }
}
