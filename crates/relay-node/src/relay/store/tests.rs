use super::*;
use crate::relay::delivery::policy::Delivery;
use serde_json::json;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const THREAD: &str = "01a0c221-6806-7210-af25-97e104b15049";
const PREFIX: &str = "test-desk";

fn target(id: &str) -> Target {
    Target::new(SessionKind::Codex, id)
}

fn registration(name: &str, target: Target) -> Registration {
    Registration {
        name: name.into(),
        agent_id: format!("id-{name}"),
        target,
        title: name.into(),
        base_url: DEFAULT_BASE_URL.into(),
        registered_at: iso8601_from_seconds(0.0),
        workspace_key: Some(Secret::new("rk_live_cloudcloud")),
        machine_prefix: Some(PREFIX.into()),
        added_by_session: None,
        auto_activated: None,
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

fn fresh(name: &str) -> Registration {
    registration(name, target(&random_uuid()))
}

fn token(value: &str) -> Secret {
    Secret::new(value)
}

#[test]
fn recent_spawn_folders_are_absolute_deduplicated_and_newest_first() {
    let root = tempfile::tempdir().unwrap();
    let older = root.path().join("older").to_string_lossy().into_owned();
    let newer = root.path().join("newer").to_string_lossy().into_owned();
    std::fs::create_dir_all(&older).unwrap();
    std::fs::create_dir_all(&newer).unwrap();
    let spawned = |name: &str, folder: &str| {
        let mut row = registration(name, target(&random_uuid()));
        row.spawn = Some(
            serde_json::from_value(json!({
                "nodeID": "node_desktop_1",
                "nodeName": "test-desk-desktop",
                "invocationID": format!("inv_{name}"),
                "harness": "codex",
                "workerCwd": folder,
            }))
            .unwrap(),
        );
        row
    };
    let mut store = Store::default();
    assert!(store.add(spawned("old", &older), token("old-token")));
    assert!(store.add(
        spawned("relative", "relative/folder"),
        token("relative-token")
    ));
    assert!(store.add(spawned("new", &newer), token("new-token")));
    assert!(store.add(
        spawned("same-again", &format!("{older}/")),
        token("same-token")
    ));

    // Release does not erase the history, and reusing an older folder moves
    // it to the front without leaving a duplicate.
    store.registrations.clear();
    assert_eq!(
        store.spawn_folder_candidates(),
        [older.clone(), newer.clone()]
    );
    assert_eq!(
        serde_json::to_value(&store).unwrap()["spawnRecentFolders"],
        json!([older, newer])
    );
}

#[test]
fn concurrent_and_legacy_writers_preserve_recent_folder_order() {
    let base = Store {
        spawn_recent_folders: vec!["/work/b".into(), "/work/a".into()],
        ..Store::default()
    };
    let ours = Store {
        spawn_recent_folders: vec!["/work/a".into(), "/work/b".into()],
        ..base.clone()
    };
    let theirs = Store {
        spawn_recent_folders: vec!["/work/c".into(), "/work/b".into(), "/work/a".into()],
        ..base.clone()
    };
    assert_eq!(
        Store::merged(&base, &ours, &theirs).spawn_recent_folders,
        ["/work/a", "/work/b", "/work/c"]
    );

    let legacy = Store {
        spawn_recent_folders: Vec::new(),
        ..base.clone()
    };
    assert_eq!(
        Store::merged(&base, &legacy, &base).spawn_recent_folders,
        ["/work/b", "/work/a"]
    );
}

#[test]
fn forward_owner_binding_survives_store_roundtrip_and_retires_with_agent() {
    let mut store = Store::default();
    let registration = fresh("owned");
    let id = registration.agent_id.clone();
    assert!(store.add(registration, token("agent-token")));
    store.agent_owners.insert(
        id.clone(),
        crate::relay::cloud_session::AgentOwner {
            user_id: "human-1".into(),
            workspace_id: Some("workspace-1".into()),
        },
    );

    let serialized = serde_json::to_string(&store).unwrap();
    let mut restored: Store = serde_json::from_str(&serialized).unwrap();
    assert_eq!(restored.agent_owners.get(&id).unwrap().user_id, "human-1");
    restored.remove("owned");
    assert!(!restored.agent_owners.contains_key(&id));
    assert!(Store::default().agent_owners.is_empty());
}

fn cloud() -> CloudWorkspace {
    CloudWorkspace {
        key: Secret::new("rk_live_cloudcloud"),
        base_url: DEFAULT_BASE_URL.into(),
        workspace_id: Some("rw_cloud".into()),
        account_workspace_id: None,
        name: None,
        relayfile_workspace_id: None,
        gate_url: None,
    }
}

// A cloud record written before relaygate decodes and re-encodes to the
// same bytes: no `relaygateURL` key appears when there is no gate.
#[test]
fn a_cloud_record_without_a_gate_round_trips_byte_for_byte() {
    let old = r#"{"key":"rk_live_cloudcloud","baseURL":"https://cast.agentrelay.com","workspaceID":"rw_cloud","accountWorkspaceID":"workspace","name":"Acme","relayfileWorkspaceID":"rf_1"}"#;
    let decoded: CloudWorkspace = serde_json::from_str(old).unwrap();
    assert_eq!(decoded.gate_url, None);
    assert_eq!(serde_json::to_string(&decoded).unwrap(), old);
    let minimal = r#"{"key":"rk_live_cloudcloud","baseURL":""}"#;
    let decoded: CloudWorkspace = serde_json::from_str(minimal).unwrap();
    assert_eq!(serde_json::to_string(&decoded).unwrap(), minimal);

    let store = decode(&format!(
        r#"{{"registrations":[],"tokens":{{}},"cloud":{old}}}"#
    ));
    assert_eq!(
        store.cloud,
        Some(CloudWorkspace {
            account_workspace_id: Some("workspace".into()),
            name: Some("Acme".into()),
            relayfile_workspace_id: Some("rf_1".into()),
            ..cloud()
        })
    );
    let encoded = store.encode();
    assert!(!String::from_utf8_lossy(&encoded).contains("relaygateURL"));
    let encoded: Value = serde_json::from_slice(&encoded).unwrap();
    let old: Value = serde_json::from_str(old).unwrap();
    assert_eq!(encoded["cloud"], old);
}

#[test]
fn a_gate_url_round_trips_under_its_own_key() {
    let gated = CloudWorkspace {
        key: Secret::default(),
        gate_url: Some("https://gate.corp.test".into()),
        ..cloud()
    };
    let json = serde_json::to_value(&gated).unwrap();
    assert_eq!(json["relaygateURL"], "https://gate.corp.test");
    let store = Store {
        cloud: Some(gated.clone()),
        ..Store::default()
    };
    let restored = Store::decode(&store.encode(), PREFIX).unwrap().store;
    assert_eq!(restored.cloud, Some(gated));
}

// A registration saved before gate enrolment decodes and re-encodes to the
// same bytes: no `gate` key appears for a Relaycast-key agent.
#[test]
fn a_registration_without_a_gate_round_trips_byte_for_byte() {
    let old = serde_json::to_string(&registration("codex-x", target(THREAD))).unwrap();
    assert!(!old.contains("\"gate\""));
    let decoded: Registration = serde_json::from_str(&old).unwrap();
    assert_eq!(decoded.gate, None);
    assert_eq!(serde_json::to_string(&decoded).unwrap(), old);

    let store = decode(&format!(
        r#"{{"registrations":[{old}],"tokens":{{"codex-x":"at_live_x"}}}}"#
    ));
    assert_eq!(store.registrations[0].gate, None);
    let encoded = store.encode();
    assert!(!String::from_utf8_lossy(&encoded).contains("\"gate\""));
    let again = Store::decode(&encoded, PREFIX).unwrap();
    assert!(!again.migrated);
    assert_eq!(again.store.encode(), encoded);
}

#[test]
fn a_gate_enrolment_round_trips_with_its_recovery() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-11-16T08:00:00Z")
        .unwrap()
        .to_utc();
    let expires = now + chrono::TimeDelta::hours(10);
    let enrolment = GateEnrolment::issued(Secret::new("recovery-proof-0123456789"), now, expires);
    assert_eq!(enrolment.expires_at, "2026-11-16T18:00:00.000Z");
    // Renewed at 80% of the token's lifetime.
    assert_eq!(enrolment.renew_at, "2026-11-16T16:00:00.000Z");
    assert!(!enrolment.due(now + chrono::TimeDelta::hours(7)));
    assert!(enrolment.due(now + chrono::TimeDelta::hours(8)));
    let damaged = GateEnrolment {
        renew_at: "soon".into(),
        ..enrolment.clone()
    };
    assert!(damaged.due(now));

    let gated = Registration {
        base_url: "https://gate.corp.test".into(),
        workspace_key: None,
        gate: Some(enrolment.clone()),
        ..registration("codex-x", target(THREAD))
    };
    let json = serde_json::to_value(&gated).unwrap();
    assert_eq!(json["gate"]["recovery"], "recovery-proof-0123456789");
    assert_eq!(json["gate"]["expiresAt"], "2026-11-16T18:00:00.000Z");
    assert_eq!(json["gate"]["renewAt"], "2026-11-16T16:00:00.000Z");
    let store = Store {
        registrations: vec![gated.clone()],
        ..Store::default()
    };
    let restored = Store::decode(&store.encode(), PREFIX).unwrap().store;
    assert_eq!(restored.registrations[0], gated);
    let encoded = restored.encode();
    let again = Store::decode(&encoded, PREFIX).unwrap();
    assert!(!again.migrated);
    assert_eq!(again.store.encode(), encoded);
}

// A name's recovery proof is kept once and never replaced, and outlives
// the registration's removal: relaygate keeps the name for that proof.
#[test]
fn a_gate_recovery_is_kept_once_and_outlives_removal() {
    const GATE: &str = "https://gate.corp.test";
    let mut store = Store::default();
    assert_eq!(store.gate_recovery(GATE, "codex-x"), None);
    let kept = store.keep_gate_recovery(GATE, "codex-x", Secret::new("first-proof-0123456789"));
    assert_eq!(kept.expose(), "first-proof-0123456789");
    let again = store.keep_gate_recovery(GATE, "codex-x", Secret::new("second-proof-0123456789"));
    assert_eq!(again.expose(), "first-proof-0123456789");
    assert_eq!(store.gate_recoveries.as_ref().unwrap().len(), 1);
    // Scoped to the gate.
    assert_eq!(
        store.gate_recovery("https://other.corp.test", "codex-x"),
        None
    );

    // A registration enrolled before recoveries were kept leaves its own.
    let now = chrono::Utc::now();
    let gated = Registration {
        base_url: GATE.into(),
        workspace_key: None,
        gate: Some(GateEnrolment::issued(
            Secret::new("registration-proof-0123456789"),
            now,
            now + chrono::TimeDelta::hours(1),
        )),
        ..registration("claude-x", target(THREAD))
    };
    store.registrations.push(gated);
    store
        .tokens
        .insert("claude-x".into(), Secret::new("rg_claude"));
    store.remove("claude-x");
    assert!(store.registrations.is_empty());
    assert_eq!(
        store
            .gate_recovery(GATE, "claude-x")
            .map(|r| r.expose().to_owned()),
        Some("registration-proof-0123456789".into())
    );
    let restored = Store::decode(&store.encode(), PREFIX).unwrap().store;
    assert_eq!(restored.gate_recoveries, store.gate_recoveries);
}

// Removing a workspace-key agent keeps no recovery, and a store without a
// gate never writes the key.
#[test]
fn a_key_agent_removal_keeps_no_gate_recovery() {
    let mut store = Store::default();
    store
        .registrations
        .push(registration("codex-x", target(THREAD)));
    store
        .tokens
        .insert("codex-x".into(), Secret::new("at_live_x"));
    store.remove("codex-x");
    assert_eq!(store.gate_recoveries, None);
    assert!(!String::from_utf8_lossy(&store.encode()).contains("gateRecoveries"));
}

#[test]
fn concurrent_saves_keep_both_gate_recoveries() {
    const GATE: &str = "https://gate.corp.test";
    let base = Store::default();
    let mut ours = base.clone();
    ours.keep_gate_recovery(GATE, "a", Secret::new("proof-a-0123456789"));
    let mut theirs = base.clone();
    theirs.keep_gate_recovery(GATE, "b", Secret::new("proof-b-0123456789"));
    let merged = Store::merged(&base, &ours, &theirs);
    assert!(merged.gate_recovery(GATE, "a").is_some());
    assert!(merged.gate_recovery(GATE, "b").is_some());
}

fn delivery(id: &str, reason: &str) -> Delivery {
    Delivery {
        id: id.into(),
        message_id: id.into(),
        status: "delivered".into(),
        reason: Some(reason.into()),
        sender: Some("alice".into()),
        text: Some("question".into()),
        ..Delivery::default()
    }
}

fn decode(json: &str) -> Store {
    Store::decode(json.as_bytes(), PREFIX).unwrap().store
}

#[test]
fn desktop_identity_source_is_generated_once_during_store_migration() {
    let decoded = Store::decode(br#"{"registrations":[],"tokens":{}}"#, PREFIX).unwrap();
    let source = decoded.store.desktop_sync_source_id.unwrap();
    assert!(is_uuid(&source));
    assert!(decoded.migrated);
}

#[test]
fn desktop_identity_clear_generations_keep_their_own_sessions() {
    let old_session = CloudSession {
        access_token: Secret::new("access"),
        access_token_expires_at: Some("2099-01-01T00:00:00Z".into()),
        refresh_token: Some(Secret::new("refresh")),
        refresh_token_expires_at: Some("2099-01-01T00:00:00Z".into()),
        site_url: "https://agentrelay.com".into(),
    };
    let mut store = Store {
        desktop_sync_source_id: Some(random_uuid()),
        cloud_session: Some(old_session.clone()),
        cloud: Some(CloudWorkspace {
            key: Secret::new("rk_live_cloudcloud"),
            base_url: DEFAULT_BASE_URL.into(),
            workspace_id: Some("rw_cast".into()),
            account_workspace_id: Some("workspace".into()),
            name: None,
            relayfile_workspace_id: None,
            gate_url: None,
        }),
        ..Store::default()
    };
    assert!(store.queue_desktop_identity_clear(false));
    let new_session = CloudSession {
        access_token: Secret::new("new-access"),
        access_token_expires_at: Some("2099-01-01T00:00:00Z".into()),
        refresh_token: Some(Secret::new("new-refresh")),
        refresh_token_expires_at: Some("2099-01-01T00:00:00Z".into()),
        site_url: "https://agentrelay.com".into(),
    };
    store.cloud_session = Some(new_session.clone());
    assert!(store.queue_desktop_identity_clear(true));
    let clears = store.desktop_identity_clears_pending.unwrap();
    assert_eq!(clears.len(), 2);
    assert_ne!(clears[0].request_id, clears[1].request_id);
    assert_eq!(clears[0].session, old_session);
    assert!(!clears[0].revoke_after);
    assert_eq!(clears[1].session, new_session);
    assert!(clears[1].revoke_after);
}

#[test]
fn a_completed_legacy_identity_clear_is_not_resurrected_by_migration() {
    let legacy = DesktopIdentityClear {
        request_id: None,
        workspace_id: "workspace".into(),
        source_id: "source".into(),
        session: CloudSession {
            access_token: Secret::new("access"),
            access_token_expires_at: None,
            refresh_token: None,
            refresh_token_expires_at: None,
            site_url: "https://agentrelay.com".into(),
        },
        revoke_after: true,
    };
    let base = Store {
        desktop_identity_clears_pending: Some(vec![legacy.clone()]),
        ..Store::default()
    };
    let ours = Store {
        desktop_identity_clears_pending: Some(vec![legacy.normalized()]),
        ..base.clone()
    };
    let theirs = Store {
        desktop_identity_clears_pending: None,
        ..base.clone()
    };
    assert!(Store::merged(&base, &ours, &theirs)
        .desktop_identity_clears_pending
        .is_none());
}

// MARK: Targets

// InjectableAgentsTests.testTargetsOnlyAcceptTheirKindsIdShape.
#[test]
fn targets_only_accept_their_kinds_id_shape() {
    assert!(Target::new(SessionKind::Codex, THREAD).is_valid());
    assert!(!Target::new(SessionKind::Codex, "my-thread-name").is_valid());
    assert!(Target::new(
        SessionKind::ClaudeTerminal,
        "c635e116-20de-4d65-bd85-2547b35f0768"
    )
    .is_valid());
    assert!(!Target::new(SessionKind::ClaudeTerminal, "--print").is_valid());
    assert!(Target::new(SessionKind::ClaudeCloud, "session_01AbCdEf23").is_valid());
    assert!(!Target::new(SessionKind::ClaudeCloud, THREAD).is_valid());
    assert!(!Target::new(SessionKind::ClaudeCloud, "session_short").is_valid());
    assert!(Target::new(SessionKind::Grok, THREAD).is_valid());
    assert!(!Target::new(SessionKind::Grok, "grok-terminal-title").is_valid());
    assert!(Target::new(SessionKind::OpenCode, "ses_1234ABCD").is_valid());
    assert!(!Target::new(SessionKind::OpenCode, "ses_../foreign").is_valid());
}

// testUploadKeyMatchesTheUploadersSessionKey.
#[test]
fn upload_keys_match_the_uploaders_session_keys() {
    let claude = "c635e116-20de-4d65-bd85-2547b35f0768";
    assert_eq!(
        Target::new(SessionKind::CursorCli, THREAD).upload_key(),
        Some(format!("cursor:{THREAD}"))
    );
    assert_eq!(
        Target::new(SessionKind::Codex, THREAD).upload_key(),
        Some(format!("codex:{THREAD}"))
    );
    assert_eq!(
        Target::new(SessionKind::ClaudeTerminal, claude).upload_key(),
        Some(format!("claude:{claude}"))
    );
    assert_eq!(
        Target::new(SessionKind::ClaudeCloud, "session_01AbCdEf23").upload_key(),
        None
    );
    assert_eq!(
        Target::new(SessionKind::Grok, THREAD).upload_key(),
        Some(format!("grok:{THREAD}"))
    );
    assert_eq!(
        Target::new(SessionKind::GrokOpen, THREAD).upload_key(),
        Some(format!("grok:{THREAD}"))
    );
    for kind in [SessionKind::OpenCode, SessionKind::OpenCodeOpen] {
        assert_eq!(
            Target::new(kind, "ses_1234ABCD").upload_key().as_deref(),
            Some("opencode:ses_1234ABCD")
        );
    }
    assert_eq!(
        Target::new(SessionKind::MuseOpen, THREAD).upload_key(),
        Some(format!("muse:{THREAD}"))
    );
    for id in ["real-gallium", "devin-0123456789abcdef0123456789abcdef"] {
        assert_eq!(
            Target::new(SessionKind::Devin, id).upload_key(),
            Some(format!("devin:{id}"))
        );
    }
    assert_eq!(
        Target::new(SessionKind::Antigravity, THREAD).upload_key(),
        Some(format!("antigravity:{THREAD}"))
    );
    for kind in [
        SessionKind::OpenClaw,
        SessionKind::Hermes,
        SessionKind::Pi,
        SessionKind::Omp,
    ] {
        assert_eq!(Target::new(kind, "agent").upload_key(), None);
    }
}

// InjectableRepliesTests.testRegistrationKeepsItsMachinePrefix and
// test_registration_keeps_machine_prefix_after_hostname_changes.
#[test]
fn a_registration_keeps_its_machine_prefix() {
    let mut first = registration("agent", target(THREAD));
    first.agent_id = "123".into();
    first.machine_prefix = Some("first-computer-local".into());
    assert_eq!(
        first.direct_address("renamed-computer"),
        "agent@first-computer-local-123"
    );
    assert_eq!(
        first
            .renamed("new", "456")
            .direct_address("renamed-computer"),
        "new@first-computer-local-456"
    );
    let decoded: Registration =
        serde_json::from_value(serde_json::to_value(&first).unwrap()).unwrap();
    assert_eq!(decoded, first);
}

// testRenameKeepsTheSessionAndWebhook.
#[test]
fn a_rename_keeps_the_session_and_webhook() {
    let mut original = registration("old", target(THREAD));
    original.webhook = Some(Webhook {
        id: "wh_1".into(),
        url: "https://cast.agentrelay.com/v1/hooks/wh_1".into(),
        token: token("wh_live_x"),
        channel_name: "hook-old".into(),
        channel_id: "c1".into(),
    });
    let renamed = original.renamed("new", "2");
    assert_eq!(
        (renamed.name.as_str(), renamed.agent_id.as_str()),
        ("new", "2")
    );
    assert_eq!(renamed.target, original.target);
    assert_eq!(renamed.webhook, original.webhook);
    assert_eq!(renamed.workspace_key, original.workspace_key);

    let mut store = Store::default();
    store.add(original.clone(), token("at_old"));
    let mut without_hook = original;
    without_hook.webhook = None;
    store.update(without_hook);
    assert_eq!(store.registrations[0].webhook, None);
    assert_eq!(store.tokens["old"], token("at_old"));
    assert_eq!(Webhook::channel_name("codex-api", None), "hook-codex-api");
    let recreated = Webhook::channel_name(&"a".repeat(60), Some("0123456789abcdef"));
    assert_eq!(recreated.len(), 64);
    assert!(recreated.ends_with("-0123456789abcdef"));
}

// MARK: Store

// testStoreRemembersInjectedDeliveriesWithABound.
#[test]
fn injected_deliveries_are_remembered_with_a_bound() {
    let mut store = Store::default();
    store.record_injected("del_1");
    store.record_injected("del_1");
    assert_eq!(store.injected_delivery_ids, ["del_1"]);
    for index in 0..REMEMBERED_DELIVERIES + 5 {
        store.record_injected(&format!("d{index}"));
    }
    assert_eq!(store.injected_delivery_ids.len(), REMEMBERED_DELIVERIES);
    assert!(!store.was_injected("del_1"));
    assert!(store.was_injected(&format!("d{}", REMEMBERED_DELIVERIES + 4)));
}

// test_an_in_doubt_delivery_is_never_resent_after_later_traffic_evicts_it_from_injected.
#[test]
fn in_doubt_deliveries_are_bounded_apart_from_injected_ones() {
    let mut store = Store::default();
    store.record_in_doubt("del_doubt");
    for index in 0..REMEMBERED_DELIVERIES {
        store.record_injected(&format!("other-{index}"));
    }
    assert!(!store.was_injected("del_doubt"));
    assert!(store.was_in_doubt("del_doubt") && store.was_handled("del_doubt"));
}

/// The macOS app keeps no `inDoubtDeliveryIDs` and saves the file without
/// them; the delivery must still never be injected again.
#[test]
fn an_in_doubt_delivery_stays_handled_after_a_writer_that_drops_in_doubt_ids() {
    let mut base = Store::default();
    base.record_in_doubt("del_doubt");
    let mut theirs = base.clone();
    theirs.in_doubt_delivery_ids.clear();
    theirs.allow_self_registration = Some(false);
    let mut ours = base.clone();
    ours.auto_activate = Some(true);
    let merged = Store::merged(&base, &ours, &theirs);
    assert!(merged.was_handled("del_doubt"));
}

// testStoreReplacesARegistrationForTheSameSessionOrName.
#[test]
fn the_same_session_is_replaced() {
    let mut store = Store::default();
    store.add(registration("one", target(THREAD)), token("at_1"));
    store.add(registration("two", target(THREAD)), token("at_2"));
    assert_eq!(
        store
            .registrations
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>(),
        ["two"]
    );
    assert_eq!(store.registration_for(&target(THREAD)).unwrap().name, "two");
    store.remove("two");
    assert!(store.registrations.is_empty() && store.tokens.is_empty());
}

// testStoreNeverReplacesAnotherSessionsRegistrationWithTheSameName and
// test_a_name_held_in_another_workspace_is_refused_and_its_token_kept.
#[test]
fn another_sessions_name_is_never_displaced() {
    let mut store = Store::default();
    let first = target(THREAD);
    let second = target("01a0c221-6806-7210-af25-97e104b15050");
    let mut old = registration("shared", first.clone());
    old.base_url = "https://old.example".into();
    assert!(store.add(old, token("at_first")));
    assert!(!store.add(registration("shared", second.clone()), token("at_second")));
    assert_eq!(
        store
            .registrations
            .iter()
            .map(|r| &r.target)
            .collect::<Vec<_>>(),
        [&first]
    );
    assert_eq!(store.tokens.get("shared"), Some(&token("at_first")));
    assert_eq!(store.name_holder("shared", &second).unwrap().target, first);
}

// testPendingCleanupsAreRecordedOnce.
#[test]
fn pending_cleanups_are_recorded_once() {
    let mut store = Store::default();
    let cleanup = PendingCleanup {
        kind: CleanupKind::Channel,
        name: "agent-events-1".into(),
        base_url: DEFAULT_BASE_URL.into(),
        workspace_key: token("rk_live_k"),
    };
    store.add_pending_cleanup(cleanup.clone());
    store.add_pending_cleanup(cleanup);
    store.add_pending_cleanup(PendingCleanup {
        kind: CleanupKind::Agent,
        name: "old-name".into(),
        base_url: DEFAULT_BASE_URL.into(),
        workspace_key: token("rk_live_k"),
    });
    assert_eq!(store.pending_cleanups.unwrap().len(), 2);
}

// testSelfRegistrationMarkerAndOptOutRoundTrip,
// testAutoActivateDefaultsOffAndOptInRoundTrips,
// testStoreRoundTripsTheAgentLedDefaultsMarker.
#[test]
fn settings_default_to_self_registration_on_and_auto_activation_off() {
    let store = decode(r#"{"registrations":[],"tokens":{},"injectedDeliveryIDs":[]}"#);
    assert!(store.allows_self_registration());
    assert!(!store.auto_activates());
    let store = decode(
        r#"{"registrations":[],"tokens":{},"injectedDeliveryIDs":[],"allowSelfRegistration":false,"autoActivate":true,"agentLedDefaultsApplied":true}"#,
    );
    assert!(!store.allows_self_registration());
    assert!(store.auto_activates());
    assert_eq!(store.agent_led_defaults_applied, Some(true));
    let restored = Store::decode(&store.encode(), PREFIX).unwrap().store;
    assert_eq!(restored, store);
    let mut opted_out = restored;
    opted_out.auto_activate = Some(false);
    let restored = Store::decode(&opted_out.encode(), PREFIX).unwrap().store;
    assert!(!restored.auto_activates());
    assert_eq!(restored, opted_out);
}

#[test]
fn automatic_lifecycle_fields_round_trip_and_accept_linux_seconds() {
    let mut store = Store::default();
    store.ensure_desktop_sync_source_id();
    let mut agent = registration("automatic", target(THREAD));
    agent.auto_activated = Some(true);
    agent.missing_since = Some("2026-10-01T12:00:00Z".into());
    store.registrations.push(agent);
    store.auto_activation_events = Some(vec!["2026-10-01T12:01:00Z".into()]);
    assert_eq!(Store::decode(&store.encode(), PREFIX).unwrap().store, store);

    let decoded = decode(&format!(
        r#"{{"registrations":[{{"name":"automatic","agentID":"a1","target":{{"kind":"codex","id":"{THREAD}"}},"title":"work","baseURL":"https://cast.agentrelay.com","registeredAt":1790856000,"autoActivated":true,"missingSince":1790856060}}],"tokens":{{}},"autoActivationEvents":[1790856120],"injectedDeliveryIDs":[]}}"#
    ));
    assert_eq!(
        decoded.registrations[0].missing_since.as_deref(),
        Some("2026-10-01T12:01:00Z")
    );
    assert_eq!(
        decoded.auto_activation_events.as_deref(),
        Some(&["2026-10-01T12:02:00Z".to_string()][..])
    );
}

// MARK: Replies

// testReplyDestinationsAndPreference.
#[test]
fn reply_destinations_and_preference() {
    let mut agent = registration("agent", target(THREAD));
    agent.agent_id = "a1".into();
    let reply =
        |d: &Delivery, r: &Registration| Reply::for_delivery(d, r, PREFIX).map(|r| r.destination);
    assert_eq!(
        reply(&delivery("m1", "dm"), &agent),
        Some(Destination::thread("m1"))
    );
    let mut addressed = delivery("m1", "dm");
    addressed.sender_address = Some("alice@laptop".into());
    assert_eq!(reply(&addressed, &agent), Some(Destination::thread("m1")));
    let mut same_named_remote = delivery("m2", "dm");
    same_named_remote.sender = Some("agent".into());
    same_named_remote.sender_address = Some("agent@other-machine".into());
    assert_eq!(
        reply(&same_named_remote, &agent),
        Some(Destination::thread("m2"))
    );
    let mut exact_self = delivery("m3", "dm");
    exact_self.sender = Some("someone".into());
    exact_self.sender_address = Some(agent.direct_address(PREFIX));
    assert_eq!(reply(&exact_self, &agent), None);
    let mut mention = delivery("m1", "mention");
    mention.channel_id = Some("c1".into());
    assert_eq!(reply(&mention, &agent), Some(Destination::thread("m1")));
    let mut threaded = delivery("m1", "thread-reply");
    threaded.channel_id = Some("c1".into());
    threaded.thread_id = Some("root".into());
    assert_eq!(reply(&threaded, &agent), Some(Destination::thread("root")));
    let mut own = delivery("m1", "dm");
    own.sender = Some("agent".into());
    assert_eq!(reply(&own, &agent), None);
    agent.webhook = Some(Webhook {
        id: "hook".into(),
        url: "https://example.com".into(),
        token: token("test"),
        channel_name: "hook-agent".into(),
        channel_id: "c1".into(),
    });
    let mut posted = delivery("m1", "message");
    posted.channel_id = Some("c1".into());
    assert_eq!(reply(&posted, &agent), None);
    assert!(reply(&threaded, &agent).is_some());
    agent.reply_with_final_answer = Some(false);
    assert_eq!(reply(&delivery("m1", "dm"), &agent), None);
    assert_eq!(
        agent.renamed("new", "a2").reply_with_final_answer,
        Some(false)
    );
}

// testNoAutomaticReplyToIntegrationOrWebhookEvents.
#[test]
fn no_automatic_reply_to_integration_or_webhook_events() {
    let mut agent = registration("codex-api", target(THREAD));
    agent.integration_channel_id = Some("ch_events".into());
    let mut integration = delivery("m1", "message");
    integration.channel_id = Some("ch_events".into());
    integration.sender = Some("__relay_webhook__".into());
    assert_eq!(Reply::for_delivery(&integration, &agent, PREFIX), None);
    let mut hook = delivery("m2", "mention");
    hook.channel_id = Some("ch_other".into());
    hook.sender = Some("__relay_webhook__".into());
    assert_eq!(Reply::for_delivery(&hook, &agent, PREFIX), None);
    let mut person = delivery("m3", "dm");
    person.channel_id = Some("dmch_1".into());
    assert!(Reply::for_delivery(&person, &agent, PREFIX).is_some());
}

// testRepliesQueuedBeforeTheUpgradeCannotReachAProvider.
#[test]
fn replies_queued_before_the_upgrade_cannot_reach_a_provider() {
    let store = decode(
        r#"{"registrations":[],"tokens":{},"injectedDeliveryIDs":[],"replies":[
        {"agentID":"a","messageID":"event","destination":{"thread":{"_0":"event"}}},
        {"agentID":"a","messageID":"dm","destination":{"dm":{"_0":"alice"}}},
        {"agentID":"a","messageID":"sent","destination":{"thread":{"_0":"sent"}},"claimed":true}]}"#,
    );
    assert_eq!(
        store
            .replies
            .as_ref()
            .unwrap()
            .iter()
            .map(|r| r.message_id.as_str())
            .collect::<Vec<_>>(),
        ["dm", "sent"],
    );

    let mut agent = registration("codex-api", target(THREAD));
    agent.integration_channel_id = Some("ch_events".into());
    let mut mention = delivery("m", "mention");
    mention.channel_id = Some("ch_general".into());
    let reply = Reply::for_delivery(&mention, &agent, PREFIX).unwrap();
    assert_eq!(reply.channel_id.as_deref(), Some("ch_general"));
    assert!(!reply.targets_integration(&agent));
    let mut misrouted = reply;
    misrouted.channel_id = Some("ch_events".into());
    assert!(misrouted.targets_integration(&agent));
}

// testNewDMThreadReplySurvivesRelaunchCleanupWithoutChannelID.
#[test]
fn a_new_dm_thread_reply_survives_relaunch_cleanup_without_a_channel() {
    let agent = registration("codex-api", target(THREAD));
    let reply = Reply::for_delivery(&delivery("m", "dm"), &agent, PREFIX).unwrap();
    assert_eq!(reply.routing_version, Some(1));
    let store = Store {
        replies: Some(vec![reply.clone()]),
        ..Store::default()
    };
    let restored = Store::decode(&store.encode(), PREFIX).unwrap().store;
    assert_eq!(restored.replies, Some(vec![reply]));
}

// testLegacyPersistedNameRepliesStillDecode.
#[test]
fn legacy_name_replies_still_decode() {
    let reply: Reply = serde_json::from_str(
        r#"{"agentID":"a","messageID":"m","destination":{"dm":{"_0":"alice"}}}"#,
    )
    .unwrap();
    assert_eq!(
        reply.destination,
        Destination::Dm(Payload {
            value: "alice".into()
        })
    );
}

#[test]
fn pre_queue_synthesis_requires_one_live_intent_for_the_exact_operation() {
    let mut store = Store::default();
    let mut agent = fresh("worker");
    agent.reply_with_final_answer = Some(true);
    let id = agent.agent_id.clone();
    store.add(agent, token("test"));
    let endpoint = Endpoint::Name("peer".into());
    let claim = |store: &mut Store| {
        store.claim_socket_reply_target(
            &id,
            &endpoint,
            Some("parent"),
            Some("parent"),
            "key",
            true,
            &id,
        )
    };
    let intent = |owner: &str| ReplyClaim {
        agent_id: id.clone(),
        message_id: "parent".into(),
        owner: owner.into(),
        journal_actor_id: Some(id.clone()),
    };
    store.reply_routes = Some(vec![ReplyRoute {
        agent_id: id.clone(),
        message_id: "parent".into(),
        ..ReplyRoute::default()
    }]);
    assert_eq!(claim(&mut store), TargetClaim::Gone);
    store.pre_queue_intents = Some(vec![intent("different")]);
    assert_eq!(claim(&mut store), TargetClaim::Gone);
    store.pre_queue_intents = Some(vec![intent("key"), intent("different")]);
    assert_eq!(claim(&mut store), TargetClaim::Gone);
    store.pre_queue_intents = Some(vec![intent("key")]);
    let route = store.reply_routes.take();
    assert_eq!(
        claim(&mut store),
        TargetClaim::Gone,
        "an orphan intent is not eligibility"
    );
    store.reply_routes = route;
    store.pre_queue_intents.as_mut().unwrap()[0].journal_actor_id = None;
    assert_eq!(
        claim(&mut store),
        TargetClaim::Gone,
        "legacy journal namespace is unknown"
    );
    store.pre_queue_intents.as_mut().unwrap()[0].journal_actor_id = Some("another-alias".into());
    assert_eq!(
        claim(&mut store),
        TargetClaim::Gone,
        "raw keys across actors do not identify one operation"
    );
    store.pre_queue_intents.as_mut().unwrap()[0].journal_actor_id = Some(id.clone());
    assert_eq!(claim(&mut store), TargetClaim::Claimed);
    assert_eq!(claim(&mut store), TargetClaim::Owned);
    assert_eq!(
        store.claim_socket_reply_target(
            &id,
            &endpoint,
            Some("parent"),
            Some("parent"),
            "key",
            true,
            "another-alias"
        ),
        TargetClaim::Taken
    );
    store.reply_claims.as_mut().unwrap()[0].journal_actor_id = None;
    assert_eq!(
        claim(&mut store),
        TargetClaim::Gone,
        "legacy ownership never becomes proven own ownership"
    );
}

#[test]
fn legacy_owner_omission_is_unknown_after_merge_and_reopen_and_never_restores_a_stale_owner() {
    let mut base = Store::default();
    base.replies = Some(vec![Reply {
        agent_id: "a".into(),
        message_id: "m".into(),
        destination: Destination::thread("m"),
        claimed: Some(true),
        sender_name: Some("alice".into()),
        sender_address: None,
        channel_id: None,
        routing_version: Some(1),
    }]);
    base.reply_claims = Some(vec![ReplyClaim {
        agent_id: "a".into(),
        message_id: "m".into(),
        owner: "original".into(),
        journal_actor_id: Some("a".into()),
    }]);
    let endpoint = Endpoint::Name("alice".into());
    assert_eq!(
        base.clone().claim_socket_reply_target(
            "a",
            &endpoint,
            None,
            Some("m"),
            "original",
            false,
            "a"
        ),
        TargetClaim::Owned
    );
    assert_eq!(
        base.clone().claim_socket_reply_target(
            "a",
            &endpoint,
            None,
            Some("m"),
            "foreign",
            false,
            "a"
        ),
        TargetClaim::Taken
    );
    let mut legacy = base.clone();
    legacy.reply_claims = None;
    for merged in [
        Store::merged(&base, &base, &legacy),
        Store::merged(&base, &legacy, &base),
    ] {
        let mut reopened = Store::decode(&merged.encode(), PREFIX).unwrap().store;
        assert_eq!(
            reopened.claim_socket_reply_target(
                "a",
                &endpoint,
                None,
                Some("m"),
                "original",
                false,
                "a"
            ),
            TargetClaim::Gone
        );
        assert!(
            reopened.reply_claims.is_none(),
            "no historical owner resurrection"
        );
    }
    // Prune and reinsert the same parent: absence is also an intentional
    // deletion, so a stale unchanged writer cannot restore its old owner.
    let mut reinserted = base.clone();
    reinserted.replies = None;
    reinserted.prune_replies();
    reinserted.replies = base.replies.clone();
    let mut merged = Store::merged(&base, &base, &reinserted);
    assert!(merged.reply_claims.is_none());
    assert_eq!(
        merged.claim_socket_reply_target("a", &endpoint, None, Some("m"), "original", false, "a"),
        TargetClaim::Gone
    );
}

// testRepliesArePrunedToLiveAgentsAndABoundedHistory.
#[test]
fn replies_are_pruned_to_live_agents_and_a_bounded_history() {
    let mut store = Store::default();
    let live = registration("live", target(THREAD));
    store.add(live.clone(), token("at_live"));
    let reply = |agent: &str, message: &str, sent: bool| Reply {
        agent_id: agent.into(),
        message_id: message.into(),
        destination: Destination::Dm(Payload {
            value: "alice".into(),
        }),
        claimed: sent.then_some(true),
        sender_name: None,
        sender_address: None,
        channel_id: None,
        routing_version: None,
    };
    let mut list = vec![
        reply(&live.agent_id, "pending", false),
        reply("gone", "orphan", false),
    ];
    list.extend((0..REMEMBERED_REPLIES + 3).map(|i| reply(&live.agent_id, &format!("m{i}"), true)));
    store.replies = Some(list);
    store.prune_replies();
    let ids: Vec<&str> = store
        .replies
        .as_ref()
        .unwrap()
        .iter()
        .map(|r| r.message_id.as_str())
        .collect();
    assert!(ids.contains(&"pending"));
    assert!(!ids.contains(&"orphan"));
    assert!(!ids.contains(&"m0"));
    let last = format!("m{}", REMEMBERED_REPLIES + 2);
    assert!(ids.contains(&last.as_str()));
    assert_eq!(ids.len(), REMEMBERED_REPLIES + 1);
}

// testPossibleInjectionKeepsManualAndAutomaticReplyOpportunity.
#[test]
fn a_possible_injection_keeps_manual_and_automatic_reply_opportunities() {
    let mut agent = registration("agent", target(THREAD));
    agent.agent_id = "a1".into();
    agent.reply_with_final_answer = Some(true);
    let mut store = Store {
        registrations: vec![agent.clone()],
        ..Store::default()
    };
    store.record_reply_opportunity(&delivery("m1", "dm"), &agent, true, PREFIX);
    store.record_reply_opportunity(&delivery("m1", "dm"), &agent, true, PREFIX);
    assert_eq!(
        store.reply_routes,
        Some(vec![ReplyRoute {
            agent_id: "a1".into(),
            message_id: "m1".into(),
            peer_name: Some("alice".into()),
            kind: Some("dm".into()),
            ..ReplyRoute::default()
        }])
    );
    let replies = store.replies.unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].routing_version, Some(1));
    assert_eq!(replies[0].claimed, None);
}

#[test]
fn a_reply_route_recorded_early_can_be_forgotten() {
    let mut agent = registration("agent", target(THREAD));
    agent.agent_id = "a1".into();
    let mut store = Store {
        registrations: vec![agent],
        ..Store::default()
    };
    store.record_reply_route("a1", "m1");
    store.record_reply_route("a1", "m2");
    store.forget_reply_route("a1", "m1");
    let left = store.reply_routes_for("a1");
    assert!(!left.contains("m1"));
    assert!(left.contains("m2"));
    store.forget_reply_route("a1", "m2");
    assert!(store.reply_routes.is_none());
}

#[test]
fn a_socket_reply_during_injection_claims_the_automatic_answer() {
    let mut agent = registration("agent", target("session"));
    agent.agent_id = "a1".into();
    agent.reply_with_final_answer = Some(true);
    let mut store = Store {
        registrations: vec![agent.clone()],
        ..Store::default()
    };
    store.record_reply_route("a1", "m1");
    assert!(store.claim_socket_reply("a1", &Endpoint::Name("alice".into()), Some("m1")));
    store.record_reply_opportunity(&delivery("m1", "dm"), &agent, true, PREFIX);
    let replies = store.replies.unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].message_id, "m1");
    assert_eq!(replies[0].claimed, Some(true));
}

#[test]
fn an_early_socket_reply_does_not_invent_an_automatic_answer_when_that_is_off() {
    let mut agent = registration("agent", target("session"));
    agent.agent_id = "a1".into();
    let mut store = Store {
        registrations: vec![agent],
        ..Store::default()
    };
    assert!(!store.claim_socket_reply("a1", &Endpoint::Name("alice".into()), Some("m1")));
    assert!(store.replies.is_none());
}

// testSocketHintsDefaultToManualAndExplicitFallbackIsSuppressed.
#[test]
fn socket_replies_default_to_manual_and_claim_the_fallback() {
    let mut agent = registration("agent", target("session"));
    agent.agent_id = "a1".into();
    let mut addressed = delivery("m1", "dm");
    addressed.sender_address = Some("alice@mac".into());
    let mut store = Store {
        registrations: vec![agent.clone()],
        ..Store::default()
    };
    store.record_reply_opportunity(&addressed, &agent, true, PREFIX);
    assert_eq!(store.replies, None);
    assert_eq!(store.reply_routes.as_ref().unwrap().len(), 1);
    let mut fallback = Store::default();
    fallback.record_reply_opportunity(&addressed, &agent, false, PREFIX);
    assert_eq!(fallback.replies.as_ref().unwrap().len(), 1);

    agent.reply_with_final_answer = Some(true);
    store.record_reply_opportunity(&addressed, &agent, true, PREFIX);
    assert!(!store.claim_socket_reply("other", &Endpoint::Name("alice".into()), Some("m1")));
    assert!(!store.claim_socket_reply("a1", &Endpoint::Address("alice@other".into()), None));
    assert!(store.claim_socket_reply("a1", &Endpoint::Address("alice@mac".into()), None));
    let restored = Store::decode(&store.encode(), PREFIX).unwrap().store;
    assert_eq!(restored.replies.unwrap()[0].claimed, Some(true));
    store.replies.as_mut().unwrap()[0].claimed = None;
    assert!(store.claim_socket_reply("a1", &Endpoint::Name("alice".into()), Some("m1")));
}

/// While a rename settles the old name still sends, but the answers it owes
/// already belong to the new agent: a socket send as the old name claims
/// them there.
#[test]
fn the_old_name_claims_answers_the_rename_moved() {
    let session = target("session");
    let mut old = registration("old", session.clone());
    old.agent_id = "a-old".into();
    old.reply_with_final_answer = Some(true);
    let mut store = Store::default();
    store.add(old.clone(), token("at_live_old"));
    store.record_reply_opportunity(&delivery("m1", "dm"), &old, true, PREFIX);
    store.record_reply_route("a-old", "m2");
    store.pre_queue_intents = Some(vec![ReplyClaim {
        agent_id: "a-old".into(),
        message_id: "m2".into(),
        owner: "rename-key".into(),
        journal_actor_id: Some("op-rename".into()),
    }]);
    let renamed = old.renamed("new", "a-new");
    store.remove("old");
    store.add(renamed, token("at_live_new"));
    store.rekey_replies("a-old", "a-new");

    let owner = store.reply_owner(&old).agent_id.clone();
    assert_eq!(owner, "a-new");
    assert!(store.reply_routes_for(&owner).contains("m1"));
    assert!(store.claim_socket_reply(&owner, &Endpoint::Name("alice".into()), Some("m1")));
    let mut reopened = Store::decode(&store.encode(), PREFIX).unwrap().store;
    assert_eq!(
        reopened.claim_socket_reply_target(
            &owner,
            &Endpoint::Name("alice".into()),
            Some("m2"),
            Some("m2"),
            "rename-key",
            true,
            "op-rename",
        ),
        TargetClaim::Claimed
    );
    assert_eq!(
        reopened.claim_socket_reply_target(
            "a-old",
            &Endpoint::Name("alice".into()),
            Some("m2"),
            Some("m2"),
            "rename-key",
            true,
            "op-rename",
        ),
        TargetClaim::Gone
    );
}

// testRepeatedPlainSendsDoNotClaimOlderTurns.
#[test]
fn repeated_plain_sends_do_not_claim_older_turns() {
    let mut agent = registration("agent", target("session"));
    agent.agent_id = "a1".into();
    agent.reply_with_final_answer = Some(true);
    let mut store = Store::default();
    for id in ["old-turn", "current-turn"] {
        store.record_reply_opportunity(&delivery(id, "dm"), &agent, true, PREFIX);
    }
    let alice = Endpoint::Name("alice".into());
    assert!(store.claim_socket_reply("a1", &alice, None));
    assert!(!store.claim_socket_reply("a1", &alice, None));
    let replies = store.replies.unwrap();
    assert_eq!(replies[0].claimed, None);
    assert_eq!(replies[1].claimed, Some(true));
}

// MARK: Formats and migration

// testAStoreSavedByTheFirstBuildStillLoads.
#[test]
fn a_store_saved_by_the_first_macos_build_still_loads() {
    let decoded = Store::decode(
        br#"{"injectedDeliveryIDs":["del_1"],"registrations":[{"agentID":"1","baseURL":"https://cast.agentrelay.com","name":"claude-x","registeredAt":"2026-09-23T04:53:00Z","target":{"id":"c635e116-20de-4d65-bd85-2547b35f0768","kind":"claude-terminal"},"title":"t"}],"tokens":{"claude-x":"at_live_x"}}"#,
        PREFIX,
    )
    .unwrap();
    let store = decoded.store;
    assert_eq!(store.registrations[0].name, "claude-x");
    assert_eq!(store.registrations[0].workspace_key, None);
    // The prefix it was reachable at until now is recorded, once.
    assert_eq!(
        store.registrations[0].machine_prefix.as_deref(),
        Some(PREFIX)
    );
    assert!(decoded.migrated);
    assert!(store.was_injected("del_1"));
    assert!(!Store::decode(&store.encode(), "other").unwrap().migrated);
}

// testASignInKeyStoredBy2026_09_5MovesToTheAccountSlot.
#[test]
fn a_sign_in_key_stored_by_2026_09_5_moves_to_the_account() {
    let decoded = Store::decode(
        br#"{"registrations":[],"tokens":{},"injectedDeliveryIDs":[],"workspaceKey":"rk_live_signin","workspaceKeySource":"your Agent Relay sign-in","workspaceBaseURL":"https://cast.agentrelay.com","archivedSessionKeys":["claude-cloud:session_019a7SvoqfvBg4Z6zbjanBat"]}"#,
        PREFIX,
    )
    .unwrap();
    assert!(decoded.migrated);
    assert!(decoded
        .store
        .complete_archived_keys()
        .contains("claude:cse_019a7SvoqfvBg4Z6zbjanBat"));
    let cloud = decoded.store.cloud.unwrap();
    assert_eq!(cloud.key, token("rk_live_signin"));
    assert_eq!(cloud.base_url, "https://cast.agentrelay.com");
    // A pasted key names no workspace and is dropped.
    let pasted = decode(r#"{"workspaceKey":"rk_live_pasted"}"#);
    assert_eq!(pasted.cloud, None);
    assert!(!String::from_utf8(pasted.encode())
        .unwrap()
        .contains("rk_live_pasted"));
}

// The Linux app kept a session's webhook and integration channel when a new
// agent replaced its registration; those belong to the earlier agent.
#[test]
fn a_linux_webhook_of_an_earlier_agent_is_not_attached() {
    let session = "727cce8d-8074-4ea3-94a0-dea144bf8747";
    let linux = json!({
        "registrations": [
            {"name": "claude-rd-1a2b", "agentID": "agent_new", "target": {"kind": "claude-terminal", "id": session},
             "title": "relay-desktop", "baseURL": "https://cast.agentrelay.com", "registeredAt": 1790683200,
             "workspaceKey": "rk_live_test0000", "machinePrefix": "linux-box"}
        ],
        "tokens": {"claude-rd-1a2b": "at_live_one"},
        "webhooks": {session: {"id": "hook_1", "url": "https://cast.agentrelay.com/v1/hooks/hook_1",
            "secret": "wh_live_s", "channel": "agent-webhook-x", "channel_id": "ch_hook", "agent_id": "agent_old"}},
        "integrations": {session: [{"provider": "github", "resource": "/github/repos/acme/api/**",
            "channel_id": "ch_events", "channel": "agent-events-agent_old"}]}
    });
    let store = Store::decode(linux.to_string().as_bytes(), PREFIX)
        .unwrap()
        .store;
    let claude = &store.registrations[0];
    assert_eq!(claude.webhook, None);
    assert_eq!(claude.integration_channel_id, None);
    assert_eq!(claude.integrations.as_ref().unwrap().len(), 1);
}

// A store the Linux app wrote: Unix-seconds dates, the account at the top
// level, webhooks, integrations and reply parents by session.
#[test]
fn a_linux_store_migrates_without_losing_an_agent() {
    let session = "727cce8d-8074-4ea3-94a0-dea144bf8747";
    let linux = json!({
        "registrations": [
            {"name": "claude-rd-1a2b", "agentID": "agent_1", "target": {"kind": "claude-terminal", "id": session},
             "title": "relay-desktop", "baseURL": "https://cast.agentrelay.com", "registeredAt": 1790683200.5,
             "workspaceKey": "rk_live_test0000", "machinePrefix": "linux-box", "addedBySession": true},
            {"name": "codex-old", "agentID": "agent_2", "target": {"kind": "codex", "id": THREAD},
             "title": "Codex", "baseURL": "https://cast.agentrelay.com", "registeredAt": 0,
             "workspaceKey": null, "addedBySession": false}
        ],
        "tokens": {"claude-rd-1a2b": "at_live_one", "codex-old": "at_live_two"},
        "workspaceKey": "rk_live_signin00",
        "workspaceID": "50587328-441d-4acb-b8f3-dbe1b3c5de99",
        "workspaceName": "Acme",
        "relayfileWorkspaceID": "rw_7ccfea89",
        "injectedDeliveryIDs": ["del_1"],
        "inDoubtDeliveryIDs": ["del_2"],
        "senders": {"cloud:50587328": {"name": "me", "token": "at_person", "base_url": "https://cast.agentrelay.com"}},
        "conversations": {"cloud:50587328": {"name:reviewer": {"conversation_id": "dm_1"}}},
        "replyParents": {session: ["m1", "m2"]},
        "allowSelfRegistration": true,
        "autoActivate": true,
        "agentLedDefaultsApplied": true,
        "webhooks": {session: {"id": "hook_1", "url": "https://cast.agentrelay.com/v1/hooks/hook_1",
            "secret": "wh_live_s", "channel": "agent-webhook-x", "channel_id": "ch_hook", "agent_id": "agent_1"}},
        "integrations": {session: [{"provider": "github", "resource": "/github/repos/acme/api/**",
            "channel_id": "ch_events", "channel": "agent-events-agent_1"}]}
    });
    let decoded = Store::decode(linux.to_string().as_bytes(), PREFIX).unwrap();
    assert!(decoded.migrated);
    let store = decoded.store;
    assert_eq!(store.registrations.len(), 2, "no agent is lost");
    assert_eq!(store.tokens.len(), 2);
    let claude = &store.registrations[0];
    assert_eq!(claude.registered_at, "2026-09-29T12:00:00Z");
    assert_eq!(claude.machine_prefix.as_deref(), Some("linux-box"));
    assert_eq!(claude.added_by_session, Some(true));
    let hook = claude.webhook.as_ref().unwrap();
    assert_eq!(
        (hook.id.as_str(), hook.channel_id.as_str()),
        ("hook_1", "ch_hook")
    );
    assert_eq!(hook.token, token("wh_live_s"));
    assert_eq!(claude.integration_channel_id.as_deref(), Some("ch_events"));
    let integration = &claude.integrations.as_ref().unwrap()[0];
    assert_eq!(
        integration.path_glob.as_deref(),
        Some("/github/repos/acme/api/**")
    );
    assert_eq!(integration.workspace_id, "rw_7ccfea89");
    assert_eq!(integration.ready, Some(true));
    let codex = &store.registrations[1];
    assert_eq!(codex.workspace_key, None);
    assert_eq!(codex.machine_prefix.as_deref(), Some(PREFIX));
    assert_eq!(
        store.reply_routes_for("agent_1"),
        ["m1".to_string(), "m2".to_string()].into()
    );
    // The sign-in's key is the account's workspace.
    let cloud = store.cloud.as_ref().unwrap();
    assert_eq!(cloud.key, token("rk_live_signin00"));
    assert_eq!(
        cloud.account_workspace_id.as_deref(),
        Some("50587328-441d-4acb-b8f3-dbe1b3c5de99")
    );
    assert_eq!(cloud.name.as_deref(), Some("Acme"));
    assert_eq!(cloud.relayfile_workspace_id.as_deref(), Some("rw_7ccfea89"));
    assert!(store.was_injected("del_1") && store.was_in_doubt("del_2"));
    assert!(store.auto_activates());
    // Written back once, in the one format, and read back unchanged.
    let encoded: Value = serde_json::from_slice(&store.encode()).unwrap();
    for gone in [
        "workspaceID",
        "workspaceName",
        "relayfileWorkspaceID",
        "senders",
        "conversations",
        "replyParents",
        "webhooks",
    ] {
        assert!(encoded.get(gone).is_none(), "{gone}");
    }
    let again = Store::decode(&store.encode(), "elsewhere").unwrap();
    assert!(!again.migrated);
    assert_eq!(again.store, store);
}

// The macOS app still decodes what the core writes: required keys are
// always present, optional ones are omitted, dates are ISO-8601 seconds
// and enum payloads keep Swift's `_0` form.
#[test]
fn the_format_stays_readable_by_the_macos_app() {
    let mut store = Store::default();
    store.add(
        registration("agent", target(THREAD)),
        token("at_live_agent"),
    );
    let reply =
        Reply::for_delivery(&delivery("m1", "dm"), &store.registrations[0], PREFIX).unwrap();
    store.replies = Some(vec![reply]);
    let encoded: Value = serde_json::from_slice(&store.encode()).unwrap();
    assert_eq!(
        encoded["registrations"][0]["registeredAt"],
        "1970-01-01T00:00:00Z"
    );
    assert_eq!(encoded["registrations"][0]["agentID"], "id-agent");
    assert_eq!(encoded["registrations"][0]["baseURL"], DEFAULT_BASE_URL);
    assert_eq!(encoded["tokens"]["agent"], "at_live_agent");
    assert_eq!(encoded["injectedDeliveryIDs"], json!([]));
    assert_eq!(
        encoded["replies"][0]["destination"],
        json!({"thread": {"_0": "m1"}})
    );
    assert!(encoded.get("workspaceKey").is_none());
    assert!(encoded["registrations"][0].get("webhook").is_none());
}

#[test]
fn a_future_session_kind_does_not_decode() {
    let undecodable = r#"{"registrations":[{"name":"x","agentID":"1","target":{"kind":"future-kind","id":"x"},"title":"t","baseURL":"https://cast.agentrelay.com","registeredAt":"2026-09-23T04:53:00Z"}],"tokens":{},"injectedDeliveryIDs":[]}"#;
    assert!(Store::decode(undecodable.as_bytes(), PREFIX).is_err());
    assert!(Store::decode(br#"{"registrations": 7}"#, PREFIX).is_err());
    assert!(Store::decode(b"[]", PREFIX).is_err());
}

#[test]
fn the_store_never_prints_a_token() {
    let mut store = Store::default();
    store.add(
        registration("agent", target(THREAD)),
        token("at_live_secret"),
    );
    let printed = format!("{store:?}");
    assert!(!printed.contains("at_live"), "{printed}");
    assert!(!printed.contains("rk_live"), "{printed}");
}

// MARK: Merge

// testMergeTakesEachSidesChanges.
#[test]
fn a_merge_takes_each_sides_changes() {
    let mut base = Store::default();
    base.add(fresh("both"), token("at_live_both"));
    base.record_injected("old");
    let mut ours = base.clone();
    ours.add(fresh("ours"), token("at_live_ours"));
    ours.cloud = Some(cloud());
    ours.record_injected("ours-delivery");
    let mut theirs = base.clone();
    theirs.add(fresh("theirs"), token("at_live_theirs"));
    theirs.remove("both");
    theirs.auto_activate = Some(true);
    theirs.record_injected("theirs-delivery");

    let merged = Store::merged(&base, &ours, &theirs);
    assert_eq!(
        merged
            .registrations
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>(),
        ["theirs", "ours"]
    );
    assert_eq!(
        merged.tokens,
        BTreeMap::from([
            ("theirs".into(), token("at_live_theirs")),
            ("ours".into(), token("at_live_ours"))
        ])
    );
    assert_eq!(merged.cloud, Some(cloud()));
    assert_eq!(merged.auto_activate, Some(true));
    assert_eq!(
        merged.injected_delivery_ids,
        ["old", "theirs-delivery", "ours-delivery"]
    );
}

// testMergePrefersOursWhenBothChangedOneEntry.
#[test]
fn a_merge_prefers_ours_when_both_changed_one_entry() {
    let mut base = Store::default();
    base.add(fresh("agent"), token("at_live_base"));
    let mut ours = base.clone();
    ours.tokens.insert("agent".into(), token("at_live_ours"));
    let mut theirs = base.clone();
    theirs
        .tokens
        .insert("agent".into(), token("at_live_theirs"));
    assert_eq!(
        Store::merged(&base, &ours, &theirs).tokens["agent"],
        token("at_live_ours")
    );
}

// testMergeKeepsOneRegistrationPerSessionAndQueuesTheOtherForCleanup.
#[test]
fn a_merge_keeps_one_registration_per_session_and_queues_the_other() {
    let session = target(THREAD);
    let base = Store::default();
    let mut ours = base.clone();
    ours.add(registration("ours", session.clone()), token("at_live_ours"));
    ours.agent_repositories
        .insert("id-ours".into(), "acme/web".into());
    let mut theirs = base.clone();
    theirs.add(registration("theirs", session), token("at_live_theirs"));
    theirs
        .agent_repositories
        .insert("id-theirs".into(), "acme/web".into());
    let merged = Store::merged(&base, &ours, &theirs);
    // Only the kept agent's repository label stays.
    assert_eq!(
        merged.agent_repositories.keys().collect::<Vec<_>>(),
        ["id-ours"]
    );
    assert_eq!(
        merged
            .registrations
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>(),
        ["ours"]
    );
    assert_eq!(merged.tokens.keys().collect::<Vec<_>>(), ["ours"]);
    assert_eq!(
        merged
            .pending_cleanups
            .unwrap()
            .iter()
            .map(|c| &c.name)
            .collect::<Vec<_>>(),
        ["theirs"]
    );
}

// testRemovalWinsOverAnEditOfTheSameAgentOnEitherSide.
#[test]
fn a_removal_wins_over_an_edit_on_either_side() {
    let mut base = Store::default();
    base.add(fresh("agent"), token("at_live_agent"));
    let mut edited = base.clone();
    let mut changed = edited.registrations[0].clone();
    changed.reply_with_final_answer = Some(false);
    edited.update(changed);
    let mut removed = base.clone();
    removed.remove("agent");
    for merged in [
        Store::merged(&base, &edited, &removed),
        Store::merged(&base, &removed, &edited),
    ] {
        assert!(merged.registrations.is_empty() && merged.tokens.is_empty());
    }
}

#[test]
fn a_name_added_here_survives_any_concurrent_writer() {
    let session = target(THREAD);
    let mut base = Store::default();
    base.add(registration("old", session.clone()), token("at_live_old"));
    base.add(fresh("other"), token("at_live_other"));
    // A rename here: the session's old name gives way to a new one.
    let mut ours = base.clone();
    ours.remove("old");
    ours.add(registration("new", session.clone()), token("at_live_new"));
    // Meanwhile another process removed every agent, then put the same
    // session on the relay under its own name.
    let mut theirs = Store::default();
    theirs.add(registration("theirs", session), token("at_live_theirs"));
    let merged = Store::merged(&base, &ours, &theirs);
    assert_eq!(
        merged
            .registrations
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>(),
        ["new"]
    );
    assert_eq!(merged.tokens["new"], token("at_live_new"));
}

// testMergeNeverQueuesAKeptAgentForRemoval.
#[test]
fn a_merge_never_queues_a_kept_agent_for_removal() {
    let mut base = Store::default();
    base.add(fresh("agent"), token("at_live_agent"));
    let mut ours = base.clone();
    let mut changed = ours.registrations[0].clone();
    changed.reply_with_final_answer = Some(false);
    ours.update(changed);
    let mut theirs = base.clone();
    for name in ["agent", "old-name"] {
        theirs.add_pending_cleanup(PendingCleanup {
            kind: CleanupKind::Agent,
            name: name.into(),
            base_url: DEFAULT_BASE_URL.into(),
            workspace_key: token("rk_live_other"),
        });
    }
    let merged = Store::merged(&base, &ours, &theirs);
    assert_eq!(
        merged
            .registrations
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>(),
        ["agent"]
    );
    assert_eq!(
        merged
            .pending_cleanups
            .unwrap()
            .iter()
            .map(|c| &c.name)
            .collect::<Vec<_>>(),
        ["old-name"]
    );
}

// testMergeCapsRememberedDeliveries.
#[test]
fn a_merge_caps_remembered_deliveries() {
    let base = Store::default();
    let (mut ours, mut theirs) = (base.clone(), base.clone());
    for index in 0..REMEMBERED_DELIVERIES {
        ours.record_injected(&format!("ours-{index}"));
        theirs.record_injected(&format!("theirs-{index}"));
        ours.record_in_doubt(&format!("ours-{index}"));
        theirs.record_in_doubt(&format!("theirs-{index}"));
    }
    let merged = Store::merged(&base, &ours, &theirs);
    assert_eq!(merged.injected_delivery_ids.len(), REMEMBERED_DELIVERIES);
    assert_eq!(merged.in_doubt_delivery_ids.len(), REMEMBERED_DELIVERIES);
    assert_eq!(
        merged.injected_delivery_ids.last().unwrap(),
        &format!("ours-{}", REMEMBERED_DELIVERIES - 1)
    );
}

// MARK: The file

struct Dir {
    _temp: tempfile::TempDir,
    path: PathBuf,
}

impl Dir {
    fn new() -> Dir {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("data/injectable-agents.json");
        Dir { _temp: temp, path }
    }

    fn file(&self) -> StoreFile {
        StoreFile::new(self.path.clone(), PREFIX)
    }

    fn on_disk(&self) -> Store {
        Store::decode(&fs::read(&self.path).unwrap(), PREFIX)
            .unwrap()
            .store
    }

    fn write(&self, store: &Store) {
        fs::create_dir_all(self.path.parent().unwrap()).unwrap();
        fs::write(&self.path, store.encode()).unwrap();
    }

    fn set_aside(&self) -> Vec<PathBuf> {
        fs::read_dir(self.path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("injectable-agents.json.unreadable-")
            })
            .collect()
    }

    #[cfg(unix)]
    fn chmod(&self, mode: u32) {
        fs::set_permissions(&self.path, fs::Permissions::from_mode(mode)).unwrap();
    }
}

/// Root reads a 0000 file, so an unreadable store cannot be staged.
#[cfg(unix)]
fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn with_cloud() -> Store {
    Store {
        cloud: Some(cloud()),
        ..Store::default()
    }
}

// testMissingStoreStartsEmptyWithoutError.
#[test]
fn a_missing_store_starts_empty_without_error() {
    let dir = Dir::new();
    let mut file = dir.file();
    let (store, error) = file.load();
    assert_eq!((store, error), (Store::default(), None));
    let saved = file.save(&with_cloud()).unwrap();
    assert_eq!(saved.cloud, Some(cloud()));
    assert_eq!(dir.on_disk().cloud, Some(cloud()));
    assert!(dir.set_aside().is_empty());
}

// testSavedStoreIsReadableByThisUserOnly.
#[cfg(unix)]
#[test]
fn the_saved_store_is_readable_by_this_user_only() {
    let dir = Dir::new();
    let mut file = dir.file();
    file.load();
    file.save(&with_cloud()).unwrap();
    let mode = fs::metadata(&dir.path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

// testSignInAfterUndecodableStoreKeepsTheOriginalAside.
#[test]
fn an_undecodable_store_is_kept_aside() {
    let dir = Dir::new();
    let mut original = Store::default();
    original.add(fresh("codex-cloud-51de"), token("at_live_token"));
    dir.write(&original);
    let mut json: Value = serde_json::from_slice(&fs::read(&dir.path).unwrap()).unwrap();
    json["registrations"][0]["target"] = json!({"kind": "future-kind", "id": "x"});
    let unreadable = serde_json::to_vec(&json).unwrap();
    fs::write(&dir.path, &unreadable).unwrap();

    let mut file = dir.file();
    let (store, error) = file.load();
    assert!(matches!(error, Some(StoreError::SetAside { .. })));
    assert!(store.registrations.is_empty());
    file.save(&with_cloud()).unwrap();
    let aside = dir.set_aside();
    assert_eq!(aside.len(), 1);
    assert_eq!(fs::read(&aside[0]).unwrap(), unreadable);
    assert_eq!(dir.on_disk().cloud, Some(cloud()));
}

// testUnreadableStoreBlocksSaves.
#[cfg(unix)]
#[test]
fn an_unreadable_store_blocks_saves() {
    if running_as_root() {
        return;
    }
    let dir = Dir::new();
    dir.write(&Store::default());
    dir.chmod(0o000);
    let mut file = dir.file();
    let (_, error) = file.load();
    assert!(matches!(error, Some(StoreError::Unreadable { .. })));
    assert!(file.save(&with_cloud()).is_err());
    dir.chmod(0o600);
    assert_eq!(dir.on_disk().cloud, None);
    assert!(dir.set_aside().is_empty());
}

// testStoreRewrittenUndecodablyByAnotherProcessIsNotOverwritten.
#[test]
fn a_store_another_process_rewrote_undecodably_is_not_overwritten() {
    let dir = Dir::new();
    let mut original = Store::default();
    original.add(fresh("kept"), token("at_live_kept"));
    dir.write(&original);
    let mut file = dir.file();
    file.load();
    let foreign = br#"{"registrations": 7}"#;
    fs::write(&dir.path, foreign).unwrap();
    assert!(matches!(
        file.save(&with_cloud()),
        Err(StoreError::ChangedUnreadable { .. })
    ));
    assert_eq!(fs::read(&dir.path).unwrap(), foreign);
}

// testSignInInOneProcessKeepsARegistrationMadeInAnother.
#[test]
fn a_change_in_one_process_keeps_a_registration_made_in_another() {
    let dir = Dir::new();
    let mut original = Store::default();
    original.add(fresh("kept"), token("at_live_kept"));
    dir.write(&original);

    let mut production = dir.file();
    let mut production_store = production.load().0;
    let mut development = dir.file();
    let mut development_store = development.load().0;

    production_store.add(fresh("codex-cloud-51de"), token("at_live_51de"));
    production_store = production.save(&production_store).unwrap();
    development_store.cloud = Some(cloud());
    let merged = development.save(&development_store).unwrap();

    assert_eq!(
        merged
            .registrations
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>(),
        ["kept", "codex-cloud-51de"]
    );
    assert_eq!(merged.tokens["codex-cloud-51de"], token("at_live_51de"));
    assert_eq!(merged.cloud, Some(cloud()));
    assert_eq!(dir.on_disk(), merged);
    // And the first process, saving again, keeps the sign-in.
    production_store.record_injected("delivery-1");
    assert_eq!(
        production.save(&production_store).unwrap().cloud,
        Some(cloud())
    );
    assert_eq!(dir.on_disk().cloud, Some(cloud()));
}

// testRemovalInOneProcessSurvivesTheOthersSave.
#[test]
fn a_removal_in_one_process_survives_the_others_save() {
    let dir = Dir::new();
    let mut original = Store::default();
    original.add(fresh("gone"), token("at_live_gone"));
    original.add(fresh("kept"), token("at_live_kept"));
    dir.write(&original);
    let (mut first, mut second) = (dir.file(), dir.file());
    let (mut first_store, mut second_store) = (first.load().0, second.load().0);
    first_store.remove("gone");
    first.save(&first_store).unwrap();
    second_store.record_injected("delivery-1");
    second.save(&second_store).unwrap();
    let merged = dir.on_disk();
    assert_eq!(
        merged
            .registrations
            .iter()
            .map(|r| &r.name)
            .collect::<Vec<_>>(),
        ["kept"]
    );
    assert!(!merged.tokens.contains_key("gone"));
    assert_eq!(merged.injected_delivery_ids, ["delivery-1"]);
}

// testConcurrentSavesFromManyProcessesLoseNothing.
#[test]
fn concurrent_saves_from_many_writers_lose_nothing() {
    let dir = Dir::new();
    dir.write(&Store::default());
    let writers: Vec<_> = (0..8)
        .map(|index| {
            let mut file = dir.file();
            let mut store = file.load().0;
            std::thread::spawn(move || {
                store.add(
                    fresh(&format!("agent-{index}")),
                    token(&format!("at_live_{index}")),
                );
                file.save(&store).unwrap();
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let names: HashSet<String> = dir
        .on_disk()
        .registrations
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(names, (0..8).map(|i| format!("agent-{i}")).collect());
}

#[test]
fn a_legacy_store_is_migrated_on_disk_once() {
    let dir = Dir::new();
    fs::create_dir_all(dir.path.parent().unwrap()).unwrap();
    fs::write(
        &dir.path,
        br#"{"registrations":[{"name":"claude-x","agentID":"1","target":{"kind":"claude-terminal","id":"c635e116-20de-4d65-bd85-2547b35f0768"},"title":"t","baseURL":"https://cast.agentrelay.com","registeredAt":1790683200,"workspaceKey":null}],"tokens":{"claude-x":"at_live_x"},"workspaceKey":null,"injectedDeliveryIDs":[]}"#,
    )
    .unwrap();
    let (store, error) = dir.file().load();
    assert_eq!(error, None);
    assert_eq!(store.registrations[0].registered_at, "2026-09-29T12:00:00Z");
    let on_disk: Value = serde_json::from_slice(&fs::read(&dir.path).unwrap()).unwrap();
    assert_eq!(
        on_disk["registrations"][0]["registeredAt"],
        "2026-09-29T12:00:00Z"
    );
    assert_eq!(on_disk["registrations"][0]["machinePrefix"], PREFIX);
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&dir.path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

// testFailedRemovalKeepsRegistrationAndTokenInMemoryAndOnDisk.
#[cfg(unix)]
#[test]
fn a_failed_save_leaves_memory_as_disk_has_it() {
    if running_as_root() {
        return;
    }
    let dir = Dir::new();
    let saved = fresh("self-added");
    let mut original = Store::default();
    original.add(saved.clone(), token("at_live_self"));
    dir.write(&original);
    let handle = StoreHandle::open(dir.path.clone(), PREFIX);
    dir.chmod(0o000);
    assert!(handle.update(|store| store.remove("self-added")).is_err());
    assert_eq!(
        handle.read(|s| s.registration_for(&saved.target).cloned()),
        Some(saved.clone())
    );
    assert_eq!(
        handle.read(|s| s.tokens.get("self-added").cloned()),
        Some(token("at_live_self"))
    );
    assert!(handle.error().is_some());
    dir.chmod(0o600);
    assert_eq!(dir.on_disk().registration_for(&saved.target), Some(&saved));
}

#[cfg(unix)]
#[test]
fn a_current_noop_does_not_rewrite_the_store_inode() {
    use std::os::unix::fs::MetadataExt;
    let dir = Dir::new();
    dir.write(&Store::default());
    let handle = StoreHandle::open(dir.path.clone(), PREFIX);
    let inode = fs::metadata(&dir.path).unwrap().ino();
    handle.update_current(|_| ()).unwrap();
    assert_eq!(
        fs::metadata(&dir.path).unwrap().ino(),
        inode,
        "no atomic replacement for an unchanged decision, including root"
    );
}

#[cfg(unix)]
#[test]
fn a_current_noop_persists_unsaved_remembered_changes() {
    use std::os::unix::fs::MetadataExt;
    let dir = Dir::new();
    dir.write(&Store::default());
    let handle = StoreHandle::open(dir.path.clone(), PREFIX);
    let original = fs::File::open(&dir.path).unwrap();
    let inode = original.metadata().unwrap().ino();
    handle.fail_writes(true);
    assert!(handle
        .remember(|store| store.record_injected("unsaved"))
        .is_err());
    handle.fail_writes(false);
    assert!(
        !dir.on_disk().was_injected("unsaved"),
        "fault must prevent durable publication"
    );
    assert!(
        handle.read(|s| s.was_injected("unsaved")),
        "actual failed remember retains memory"
    );
    assert_eq!(
        fs::metadata(&dir.path).unwrap().ino(),
        inode,
        "failed write did not replace inode"
    );
    handle.update_current(|_| ()).unwrap();
    assert!(
        dir.on_disk().was_injected("unsaved"),
        "latest merged decision still persists unsaved memory"
    );
    assert_ne!(fs::metadata(&dir.path).unwrap().ino(), inode);
}

#[cfg(unix)]
#[test]
fn a_remembered_record_stays_in_memory_until_it_can_be_saved() {
    if running_as_root() {
        return;
    }
    let dir = Dir::new();
    dir.write(&Store::default());
    let handle = StoreHandle::open(dir.path.clone(), PREFIX);
    dir.chmod(0o000);
    assert!(handle
        .remember(|store| store.record_injected("del_1"))
        .is_err());
    assert!(
        handle.read(|s| s.was_injected("del_1")),
        "never forgotten, so never injected twice"
    );
    dir.chmod(0o600);
    handle.flush().unwrap();
    assert!(dir.on_disk().was_injected("del_1"));
    assert_eq!(handle.error(), None);
}

#[cfg(unix)]
#[test]
fn a_migration_that_cannot_be_written_back_still_loads() {
    if running_as_root() {
        return;
    }
    let dir = Dir::new();
    fs::create_dir_all(dir.path.parent().unwrap()).unwrap();
    fs::write(
        &dir.path,
        br#"{"registrations":[{"name":"claude-x","agentID":"1","target":{"kind":"claude-terminal","id":"c635e116-20de-4d65-bd85-2547b35f0768"},"title":"t","baseURL":"https://cast.agentrelay.com","registeredAt":1790683200}],"tokens":{"claude-x":"at_live_x"},"injectedDeliveryIDs":[]}"#,
    )
    .unwrap();
    let parent = dir.path.parent().unwrap().to_path_buf();
    // The lock file exists; only writing the migrated store fails.
    fs::write(parent.join("injectable-agents.json.lock"), b"").unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();
    let handle = StoreHandle::open(dir.path.clone(), PREFIX);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        handle.read(|s| s.registrations.len()),
        1,
        "no agent goes offline"
    );
    assert!(handle.read(|s| s.tokens.contains_key("claude-x")));
    assert!(handle.error().is_some());
    handle.update(|s| s.auto_activate = Some(true)).unwrap();
    assert_eq!(handle.error(), None);
    assert_eq!(
        dir.on_disk().registrations[0].registered_at,
        "2026-09-29T12:00:00Z"
    );
}

#[test]
fn a_null_base_url_or_title_still_decodes() {
    let store = decode(
        r#"{"registrations":[{"name":"x","agentID":"1","target":{"kind":"codex","id":"01a0c221-6806-7210-af25-97e104b15049"},"title":null,"baseURL":"https://cast.agentrelay.com","registeredAt":"2026-09-23T04:53:00Z"}],"tokens":{},"injectedDeliveryIDs":[],"cloud":{"key":"rk_live_account00","baseURL":null}}"#,
    );
    assert_eq!(store.registrations[0].title, "");
    assert_eq!(store.cloud.unwrap().base_url, "");
}

#[test]
fn an_archived_registration_is_marked_and_recorded_once() {
    let mut store = Store {
        registrations: vec![registration("codex-api", target(THREAD))],
        ..Store::default()
    };
    assert!(store.mark_archived("codex-api", "other-desk", "2026-10-10T12:00:00Z"));
    assert!(!store.mark_archived("codex-api", PREFIX, "2026-10-10T12:05:00Z"));
    assert!(!store.mark_archived("nobody", PREFIX, "2026-10-10T12:05:00Z"));
    let registration = &store.registrations[0];
    assert_eq!(
        registration.archived_at.as_deref(),
        Some("2026-10-10T12:00:00Z")
    );
    assert_eq!(
        registration.missing_since.as_deref(),
        Some("2026-10-10T12:00:00Z")
    );
    let archived = store.archived_sessions.as_ref().unwrap();
    assert_eq!(archived.len(), 1);
    // The address is the one copied while it was on: its own prefix.
    assert_eq!(
        archived[0].address,
        format!("codex-api@{PREFIX}-id-codex-api")
    );
    assert_eq!(archived[0].target, target(THREAD));
    let round_trip = decode(&String::from_utf8(store.encode()).unwrap());
    assert_eq!(round_trip.archived_sessions, store.archived_sessions);
    assert_eq!(
        round_trip.registrations[0].archived_at,
        registration.archived_at
    );
}

#[test]
fn an_archived_claude_cloud_session_keeps_app_and_web_row_keys() {
    let id = "session_019a7SvoqfvBg4Z6zbjanBat";
    let web_id = "cse_019a7SvoqfvBg4Z6zbjanBat";
    let mut store = Store {
        registrations: vec![registration(
            "claude-web",
            Target::new(SessionKind::ClaudeCloud, id),
        )],
        ..Store::default()
    };
    assert!(store.mark_archived("claude-web", PREFIX, "2026-10-10T12:00:00Z"));
    let keys = store.complete_archived_keys();
    assert!(keys.contains(&format!("claude-cloud:{id}")));
    assert!(keys.contains(&format!("claude:{web_id}")));
    let decoded = decode(&String::from_utf8(store.encode()).unwrap());
    assert_eq!(decoded.complete_archived_keys(), keys);

    let legacy = serde_json::json!({
        "archivedSessionKeys": [format!("claude-cloud:{id}")]
    });
    let legacy = Store::decode(legacy.to_string().as_bytes(), PREFIX)
        .unwrap()
        .store;
    let first = legacy.complete_archived_keys();
    let second = legacy.complete_archived_keys();
    assert!(first.contains(&format!("claude:{web_id}")));
    assert!(std::sync::Arc::ptr_eq(&first, &second));
}

#[test]
fn archived_cursor_keys_survive_the_upload_identity_upgrade() {
    let target = Target::new(SessionKind::CursorCli, THREAD);
    let old_key = target.key();
    let upload_key = target.upload_key().unwrap();
    // This archive has fallen out of the bounded recent list, so only
    // its durable key can preserve its classification after the upgrade.
    let legacy = serde_json::json!({
        "archivedSessionKeys": [old_key, "codex:unrelated"]
    });
    let decoded = Store::decode(legacy.to_string().as_bytes(), PREFIX).unwrap();
    assert!(decoded.migrated);
    let keys = decoded.store.complete_archived_keys();
    assert!(keys.contains(&upload_key));
    assert!(keys.contains(&old_key));
    assert!(keys.contains("codex:unrelated"));
    assert_eq!(keys.len(), 3);
    let round_trip = Store::decode(&decoded.store.encode(), PREFIX).unwrap();
    assert_eq!(round_trip.store.complete_archived_keys(), keys);
}

#[test]
fn archived_records_merge_newest_first_and_stay_bounded() {
    let entry = |name: &str, at: &str| ArchivedSession {
        name: name.into(),
        address: format!("{name}@{PREFIX}-id"),
        target: target(&random_uuid()),
        title: name.into(),
        archived_at: at.into(),
    };
    let base = Store::default();
    let ours = Store {
        archived_sessions: Some(vec![entry("ours", "2026-10-10T12:00:00Z")]),
        ..Store::default()
    };
    let theirs = Store {
        archived_sessions: Some(vec![entry("theirs", "2026-10-10T13:00:00Z")]),
        ..Store::default()
    };
    let merged = Store::merged(&base, &ours, &theirs);
    let names: Vec<_> = merged
        .archived_sessions
        .unwrap()
        .into_iter()
        .map(|a| a.name)
        .collect();
    assert_eq!(names, ["theirs", "ours"]);

    let many: Vec<_> = (0..ARCHIVED_SESSIONS_KEPT + 5)
        .map(|i| {
            entry(
                &format!("a{i}"),
                &format!("2026-10-10T12:{:02}:00Z", i % 60),
            )
        })
        .collect();
    let ours = Store {
        archived_sessions: Some(many),
        ..Store::default()
    };
    let theirs = Store {
        archived_sessions: Some(vec![entry("newest", "2026-10-11T00:00:00Z")]),
        ..Store::default()
    };
    let merged = Store::merged(&base, &ours, &theirs)
        .archived_sessions
        .unwrap();
    assert_eq!(merged.len(), ARCHIVED_SESSIONS_KEPT);
    assert_eq!(merged[0].name, "newest");
}

#[test]
fn refused_deliveries_survive_restart_and_concurrent_store_writes() {
    let base = Store::default();
    let mut ours = base.clone();
    let mut theirs = base.clone();
    ours.record_refused("refused-a");
    theirs.record_refused("refused-b");
    let merged = Store::merged(&base, &ours, &theirs);
    let restored: Store = serde_json::from_slice(&serde_json::to_vec(&merged).unwrap()).unwrap();
    for id in ["refused-a", "refused-b"] {
        assert!(restored.was_refused(id));
        assert!(restored.was_handled(id));
        assert!(restored.was_injected(id)); // Legacy no-reinjection marker.
        assert!(restored.was_in_doubt(id)); // Legacy fail-only marker.
    }
    let legacy: Store = serde_json::from_str("{}").unwrap();
    assert!(!legacy.was_refused("refused-a"));
}

#[test]
fn an_older_store_writer_cannot_clear_refusals_by_omitting_the_field() {
    let mut base = Store::default();
    base.record_refused("refused-a");
    let ours = base.clone();
    let mut theirs = base.clone();
    theirs.refused_delivery_ids.clear();
    let merged = Store::merged(&base, &ours, &theirs);
    assert!(merged.was_refused("refused-a"));
    assert!(Store::merged(&base, &theirs, &ours).was_refused("refused-a"));
}

#[test]
fn refusal_merge_preserves_fifo_eviction_at_capacity() {
    let mut base = Store::default();
    for i in 0..REMEMBERED_DELIVERIES {
        base.record_refused(&format!("refused-{i}"));
    }
    let mut changed = base.clone();
    changed.record_refused("new-refusal");
    for merged in [
        Store::merged(&base, &changed, &base),
        Store::merged(&base, &base, &changed),
    ] {
        assert_eq!(merged.refused_delivery_ids, changed.refused_delivery_ids);
    }
    let mut legacy = base.clone();
    legacy.refused_delivery_ids.clear();
    for merged in [
        Store::merged(&base, &changed, &legacy),
        Store::merged(&base, &legacy, &changed),
    ] {
        assert_eq!(merged.refused_delivery_ids, changed.refused_delivery_ids);
    }
}

#[test]
fn pending_refusals_survive_legacy_omission_until_explicitly_settled() {
    let mut base = Store::default();
    base.queue_refusal("pending-refusal", "agent-1");
    for i in 0..REMEMBERED_DELIVERIES {
        base.record_refused(&format!("new-{i}"));
    }
    assert!(
        base.was_refused("pending-refusal"),
        "pending settlement cannot be evicted"
    );
    let restored: Store = serde_json::from_slice(&serde_json::to_vec(&base).unwrap()).unwrap();
    assert!(restored.has_pending_refusal("agent-1"));
    let mut legacy = base.clone();
    legacy.pending_refusal_settlements = None;
    assert!(Store::merged(&base, &base, &legacy).has_pending_refusal("agent-1"));
    assert!(Store::merged(&base, &legacy, &base).has_pending_refusal("agent-1"));
    let mut settled = base.clone();
    settled.settle_refusal("pending-refusal");
    for merged in [
        Store::merged(&base, &settled, &legacy),
        Store::merged(&base, &legacy, &settled),
    ] {
        assert!(!merged.has_pending_refusal("agent-1"));
    }
}

#[test]
fn a_legacy_save_after_shutdown_cannot_make_a_refusal_injectable() {
    let mut store = Store::default();
    store.queue_refusal("refused-before-shutdown", "agent-1");
    let mut legacy = serde_json::to_value(&store).unwrap();
    for field in [
        "refusedDeliveryIDs",
        "pendingRefusalSettlements",
        "inDoubtDeliveryIDs",
    ] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    let restarted: Store = serde_json::from_value(legacy).unwrap();
    assert!(restarted.was_handled("refused-before-shutdown"));
    assert!(
        restarted.was_refused("refused-before-shutdown"),
        "legacy fallback must fail, never acknowledge"
    );
}

#[test]
fn removing_an_agent_retires_its_pending_refusals_even_across_a_concurrent_save() {
    let mut base = Store::default();
    base.add(registration("one", target(THREAD)), token("at_1"));
    base.add(fresh("other"), token("at_other"));
    base.queue_refusal("refused-one", "id-one");
    base.queue_refusal("refused-other", "id-other");
    let mut removed = base.clone();
    removed.remove("one");
    assert!(!removed.has_pending_refusal("id-one"));
    assert!(removed.has_pending_refusal("id-other"));
    assert!(removed.was_handled("refused-one"));
    let mut concurrent = base.clone();
    concurrent.queue_refusal("concurrent-one", "id-one");
    for merged in [
        Store::merged(&base, &removed, &concurrent),
        Store::merged(&base, &concurrent, &removed),
    ] {
        assert!(!merged.has_pending_refusal("id-one"));
        assert!(merged.has_pending_refusal("id-other"));
        assert!(merged.was_handled("concurrent-one"));
    }
    let mut replaced = base.clone();
    replaced.add(registration("new-one", target(THREAD)), token("at_new"));
    assert!(!replaced.has_pending_refusal("id-one"));
    assert!(replaced.has_pending_refusal("id-other"));
}

#[test]
fn legacy_refusal_protection_has_its_own_full_history_window() {
    let mut store = Store::default();
    for i in 0..REMEMBERED_DELIVERIES {
        store.record_refused(&format!("refused-{i}"));
    }
    for i in 0..REMEMBERED_DELIVERIES {
        store.record_injected(&format!("delivered-{i}"));
    }
    let mut legacy = serde_json::to_value(&store).unwrap();
    for field in [
        "refusedDeliveryIDs",
        "pendingRefusalSettlements",
        "inDoubtDeliveryIDs",
    ] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    let restarted: Store = serde_json::from_value(legacy).unwrap();
    for i in 0..REMEMBERED_DELIVERIES {
        assert!(
            restarted.was_refused(&format!("refused-{i}")),
            "refusal {i} lost"
        );
        assert!(
            restarted.was_injected(&format!("refused-{i}")),
            "older injector needs the plain ID"
        );
        assert!(restarted.was_handled(&format!("delivered-{i}")));
    }
    assert!(store.injected_delivery_ids.len() <= REMEMBERED_DELIVERIES * 3);
}

#[test]
fn settled_and_retired_refusals_cannot_reappear_from_legacy_pending_markers() {
    let mut store = Store::default();
    store.queue_refusal("settled", "agent-one");
    store.queue_refusal("retired", "agent-two");
    store.record_injected("ordinary");
    assert_eq!(
        store
            .injected_delivery_ids
            .iter()
            .filter(|id| id.starts_with(PENDING_REFUSAL_MARKER))
            .count(),
        2
    );
    store.settle_refusal("settled");
    store.retire_refusals("agent-two");
    let mut legacy = serde_json::to_value(&store).unwrap();
    for field in [
        "refusedDeliveryIDs",
        "pendingRefusalSettlements",
        "inDoubtDeliveryIDs",
    ] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    let restarted = Store::decode(&serde_json::to_vec(&legacy).unwrap(), PREFIX)
        .unwrap()
        .store;
    assert!(!restarted.has_pending_refusal("agent-one"));
    assert!(!restarted.has_pending_refusal("agent-two"));
    assert!(restarted.was_refused("settled"));
    assert!(restarted.was_refused("retired"));
    assert!(restarted.was_injected("ordinary"));
    assert!(!restarted
        .injected_delivery_ids
        .iter()
        .any(|id| id.starts_with(PENDING_REFUSAL_MARKER)));
}

#[test]
fn refusal_reasons_survive_legacy_saves_and_old_journals_still_decode() {
    let mut store = Store::default();
    store.queue_refusal_with_reason("refused", "agent-one", Some("target session is unknown"));
    let mut legacy = serde_json::to_value(&store).unwrap();
    for field in [
        "refusedDeliveryIDs",
        "pendingRefusalSettlements",
        "inDoubtDeliveryIDs",
    ] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    let restarted = Store::decode(&serde_json::to_vec(&legacy).unwrap(), PREFIX)
        .unwrap()
        .store;
    assert_eq!(
        restarted.pending_refusal_settlements.unwrap()[0]
            .reason
            .as_deref(),
        Some("target session is unknown")
    );
    let old: PendingRefusal =
        serde_json::from_value(serde_json::json!({"deliveryID":"old", "agentID":"agent-one"}))
            .unwrap();
    assert_eq!(old.reason, None);
}

#[test]
fn merge_shortcuts_cannot_restore_retired_refusals_from_legacy_markers() {
    let mut base = Store::default();
    base.add(registration("one", target(THREAD)), token("at_1"));
    base.queue_refusal("refused-one", "id-one");
    // An older store writer removes the credential without understanding
    // the newer refusal journals or local compatibility marker.
    let mut removed = base.clone();
    removed.registrations.clear();
    removed.tokens.clear();
    for merged in [
        Store::merged(&base, &base, &removed),
        Store::merged(&base, &removed, &base),
        Store::merged(&base, &removed, &removed),
    ] {
        assert!(!merged.has_pending_refusal("id-one"));
        let mut legacy = serde_json::to_value(&merged).unwrap();
        for field in [
            "refusedDeliveryIDs",
            "pendingRefusalSettlements",
            "inDoubtDeliveryIDs",
        ] {
            legacy.as_object_mut().unwrap().remove(field);
        }
        let restarted = Store::decode(&serde_json::to_vec(&legacy).unwrap(), PREFIX)
            .unwrap()
            .store;
        assert!(
            !restarted.has_pending_refusal("id-one"),
            "retired work came back"
        );
        assert!(restarted.was_refused("refused-one"));
    }
}

// MARK: Auto-activation failure journal

#[test]
fn activation_blockers_record_and_clear_per_session() {
    let mut store = Store::default();
    let blocked = BTreeMap::from([
        ("devin:one".to_string(), "broker refused".to_string()),
        ("devin:two".to_string(), "writes paused".to_string()),
    ]);
    store.note_activation_outcomes(&[], &blocked, "2026-10-01T12:00:00Z");
    let failures = store.auto_activation_failures.clone().unwrap();
    assert_eq!(failures["devin:one"].message, "broker refused");
    assert_eq!(failures["devin:one"].at, "2026-10-01T12:00:00Z");

    // A repeated blocker keeps its first `at`; a cleared one is dropped.
    let again = BTreeMap::from([("devin:one".to_string(), "broker refused".to_string())]);
    store.note_activation_outcomes(&["devin:two".to_string()], &again, "2026-10-01T12:00:30Z");
    let failures = store.auto_activation_failures.clone().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures["devin:one"].at, "2026-10-01T12:00:00Z");

    // A changed blocker is a new event.
    let different = BTreeMap::from([("devin:one".to_string(), "different".to_string())]);
    store.note_activation_outcomes(&[], &different, "2026-10-01T12:01:00Z");
    assert_eq!(
        store.auto_activation_failures.as_ref().unwrap()["devin:one"].at,
        "2026-10-01T12:01:00Z"
    );

    // All clear keeps an explicit empty journal: `None` would read as
    // "never journaled" to a merge and let the blocker come back.
    store.note_activation_outcomes(&["devin:one".to_string()], &BTreeMap::new(), "now");
    assert_eq!(store.auto_activation_failures, Some(BTreeMap::new()));
}

#[test]
fn activation_blockers_for_an_already_registered_session_are_pruned() {
    let mut store = Store::default();
    store.add(registration("agent", target(THREAD)), token("at_live_x"));
    let blocked = BTreeMap::from([(target(THREAD).key(), "should not stick".to_string())]);
    store.note_activation_outcomes(&[], &blocked, "2026-10-01T12:00:00Z");
    assert_eq!(store.auto_activation_failures, Some(BTreeMap::new()));
}

#[test]
fn activation_blockers_stay_bounded() {
    let mut store = Store::default();
    for i in 0..(AUTO_ACTIVATION_FAILURES_KEPT + 5) {
        let blocked = BTreeMap::from([(format!("codex:{i:03}"), "blocked".to_string())]);
        store.note_activation_outcomes(&[], &blocked, &format!("t{i:03}"));
    }
    let failures = store.auto_activation_failures.unwrap();
    assert_eq!(failures.len(), AUTO_ACTIVATION_FAILURES_KEPT);
    assert!(!failures.contains_key("codex:000"));
    assert!(failures.contains_key("codex:024"));
}

#[test]
fn activation_failures_merge_and_decode_without_the_field() {
    let base = Store::default();
    let mut ours = base.clone();
    ours.auto_activation_failures = Some(BTreeMap::from([(
        "devin:one".to_string(),
        ActivationFailure {
            message: "paused".into(),
            at: "t1".into(),
        },
    )]));
    let mut theirs = base.clone();
    theirs.auto_activation_failures = Some(BTreeMap::from([(
        "devin:two".to_string(),
        ActivationFailure {
            message: "refused".into(),
            at: "t2".into(),
        },
    )]));
    let merged = Store::merged(&base, &ours, &theirs);
    let keys: Vec<_> = merged
        .auto_activation_failures
        .as_ref()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, ["devin:one", "devin:two"]);

    // A store written before the field existed still decodes.
    let mut legacy = serde_json::to_value(&merged).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("autoActivationFailures");
    let decoded = Store::decode(&serde_json::to_vec(&legacy).unwrap(), PREFIX)
        .unwrap()
        .store;
    assert_eq!(decoded.auto_activation_failures, None);
}

#[test]
fn merged_activation_failures_drop_registered_targets_and_stay_bounded() {
    // One process journaled the blocker while another registered the
    // session: the merge must not keep evidence the session is blocked.
    let base = Store::default();
    let mut ours = base.clone();
    ours.add(registration("agent", target(THREAD)), token("at_live_x"));
    let mut theirs = base.clone();
    theirs.auto_activation_failures = Some(BTreeMap::from([(
        target(THREAD).key(),
        ActivationFailure {
            message: "refused".into(),
            at: "t1".into(),
        },
    )]));
    let merged = Store::merged(&base, &ours, &theirs);
    assert_eq!(merged.auto_activation_failures, Some(BTreeMap::new()));

    // Two full journals merge into one bounded journal, not 2x the cap.
    let mut ours = Store::default();
    let mut theirs = Store::default();
    for i in 0..AUTO_ACTIVATION_FAILURES_KEPT {
        for (store, key) in [
            (&mut ours, format!("codex:ours-{i:03}")),
            (&mut theirs, format!("codex:theirs-{i:03}")),
        ] {
            store
                .auto_activation_failures
                .get_or_insert_with(BTreeMap::new)
                .insert(
                    key,
                    ActivationFailure {
                        message: "blocked".into(),
                        at: format!("t{i:03}"),
                    },
                );
        }
    }
    let merged = Store::merged(&Store::default(), &ours, &theirs);
    assert_eq!(
        merged.auto_activation_failures.as_ref().unwrap().len(),
        AUTO_ACTIVATION_FAILURES_KEPT
    );
}

// The saved copies a workspace-key rotation must follow: registrations keep
// the key they registered with, and pending cleanups keep the key they still
// owe Relaycast. When discovery verifies a replacement key to the same
// workspace, `Store::rotate_workspace_key` rewrites both so the superseded
// key lapsing cannot strand them.
#[test]
fn rotate_workspace_key_rewrites_saved_copies_for_the_origin() {
    let mut store = Store::default();
    let mut rotated = registration(
        "rotated",
        Target::new(SessionKind::Codex, "00000000-0000-4000-8000-000000000001"),
    );
    rotated.workspace_key = Some(Secret::new("rk_live_old"));
    let mut other_origin = registration(
        "other",
        Target::new(SessionKind::Codex, "00000000-0000-4000-8000-000000000002"),
    );
    other_origin.base_url = "https://other.example".into();
    other_origin.workspace_key = Some(Secret::new("rk_live_old"));
    let mut other_key = registration(
        "otherkey",
        Target::new(SessionKind::Codex, "00000000-0000-4000-8000-000000000003"),
    );
    other_key.workspace_key = Some(Secret::new("rk_live_elsewhere"));
    store.registrations = vec![rotated, other_origin, other_key];
    store.add_pending_cleanup(PendingCleanup {
        kind: CleanupKind::Agent,
        name: "stale".into(),
        base_url: DEFAULT_BASE_URL.into(),
        workspace_key: Secret::new("rk_live_old"),
    });
    store.add_pending_cleanup(PendingCleanup {
        kind: CleanupKind::Channel,
        name: "untouched".into(),
        base_url: DEFAULT_BASE_URL.into(),
        workspace_key: Secret::new("rk_live_elsewhere"),
    });

    let migrated = store.rotate_workspace_key(
        DEFAULT_BASE_URL,
        &Secret::new("rk_live_old"),
        &Secret::new("rk_live_new"),
        None,
    );

    assert_eq!(migrated, 2);
    assert_eq!(
        store.registrations[0].workspace_key,
        Some(Secret::new("rk_live_new"))
    );
    // Same key material on another origin is a different workspace's copy.
    assert_eq!(
        store.registrations[1].workspace_key,
        Some(Secret::new("rk_live_old"))
    );
    // A different key at the same origin is not this rotation's business.
    assert_eq!(
        store.registrations[2].workspace_key,
        Some(Secret::new("rk_live_elsewhere"))
    );
    let cleanups = store.pending_cleanups.as_ref().unwrap();
    assert_eq!(cleanups[0].workspace_key, Secret::new("rk_live_new"));
    assert_eq!(cleanups[1].workspace_key, Secret::new("rk_live_elsewhere"));
}

// Recorded rotations are owed work: another process's save must not drop
// one while settling the other, and they round-trip through the on-disk
// encoding.
#[test]
fn pending_key_migrations_survive_merges_and_encoding() {
    let mut ours = Store::default();
    for old_key in ["rk_live_older", "rk_live_old"] {
        ours.record_pending_key_migration(PendingKeyMigration {
            base_url: DEFAULT_BASE_URL.into(),
            old_key: Secret::new(old_key),
            workspace_id: "rw_one".into(),
        });
    }
    let merged = Store::merged(&Store::default(), &ours, &Store::default());
    let pending = merged.pending_key_migrations.clone().unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].old_key, Secret::new("rk_live_older"));

    let decoded = Store::decode(&serde_json::to_vec(&merged).unwrap(), PREFIX)
        .unwrap()
        .store;
    assert_eq!(decoded.pending_key_migrations, Some(pending.clone()));

    // A writer that cleared one debt wins that entry over the still-pending
    // side without touching the other.
    let mut cleared = merged.clone();
    cleared.clear_pending_key_migrations(&pending[..1]);
    let merged = Store::merged(&merged, &merged, &cleared);
    assert_eq!(
        merged.pending_key_migrations.unwrap(),
        vec![pending[1].clone()]
    );
}

// The single-slot encoding predates the list: a `pendingKeyMigration`
// written by an older build folds into the list on decode.
#[test]
fn a_legacy_pending_key_migration_decodes_into_the_list() {
    let legacy = serde_json::json!({
        "pendingKeyMigration": {
            "baseURL": DEFAULT_BASE_URL,
            "oldKey": "rk_live_old",
            "workspaceID": "rw_one"
        }
    });
    let decoded = Store::decode(&serde_json::to_vec(&legacy).unwrap(), PREFIX)
        .unwrap()
        .store;
    assert_eq!(
        decoded.pending_key_migrations,
        Some(vec![PendingKeyMigration {
            base_url: DEFAULT_BASE_URL.into(),
            old_key: Secret::new("rk_live_old"),
            workspace_id: "rw_one".into(),
        }])
    );
}

fn aliased(name: &str, alias: &str, target: Target) -> Registration {
    Registration {
        alias: Some(AgentAlias {
            name: alias.into(),
            agent_id: format!("id-{alias}"),
            token: token(&format!("at_{alias}")),
            registered_at: iso8601_from_seconds(0.0),
            gate: None,
        }),
        ..registration(name, target)
    }
}

// Every join_relay hint (SessionStart, DM, web and channel replies) links
// the registered address Desktop syncs to Cloud, never the alias's.
#[test]
fn a_renamed_registration_links_its_registered_address_but_is_named_by_its_alias() {
    let renamed = aliased("original", "nickname", target(THREAD));
    let link = renamed.link_address("mac-1");
    assert_eq!(link, renamed.direct_address("mac-1"));
    assert!(link.starts_with("original@"), "{link}");
    assert!(renamed.current_address("mac-1").starts_with("nickname@"));
    assert_eq!(renamed.display_name(), "nickname");
    // Delivery reads a renamed session through its alias view; the hint
    // still links the registered address, through the store.
    let mut store = Store::default();
    store.add(renamed.clone(), token("at_original"));
    let (view, _) = renamed.alias_credential().unwrap();
    assert!(view.direct_address("mac-1").starts_with("nickname@"));
    assert_eq!(store.link_address_for(&view, "mac-1"), link);
    // A session the store does not hold links its own address.
    let other = registration("loose", target("01a0c221-6806-7210-af25-97e104b15050"));
    assert_eq!(
        store.link_address_for(&other, "mac-1"),
        other.direct_address("mac-1")
    );
}

#[test]
fn an_alias_is_a_credential_of_its_own_and_holds_its_name() {
    let mut store = Store::default();
    let first = target(THREAD);
    let second = target("01a0c221-6806-7210-af25-97e104b15050");
    assert!(store.add(
        aliased("original", "nickname", first.clone()),
        token("at_original")
    ));
    let (view, alias_token) = store.credential_named("nickname").unwrap();
    assert_eq!(view.name, "nickname");
    assert_eq!(view.agent_id, "id-nickname");
    assert_eq!(view.target, first);
    assert_eq!(alias_token, token("at_nickname"));
    // Answers through the alias are the original agent's.
    assert_eq!(store.reply_owner(&view).name, "original");
    assert_eq!(
        store.credential_for_agent_id("id-nickname").unwrap().0.name,
        "nickname"
    );
    assert_eq!(store.credentials().len(), 2);
    assert_eq!(
        store.registration_answering("nickname").unwrap().name,
        "original"
    );
    // Another session cannot take the alias.
    assert!(!store.add(registration("nickname", second.clone()), token("at_other")));
    assert_eq!(
        store.name_holder("nickname", &second).unwrap().target,
        first
    );
}

#[test]
fn a_writer_without_the_field_does_not_wipe_the_journal() {
    // A store written before the field existed decodes as `None` — the
    // same shape as an explicit clear. Merging must treat that as "did
    // not touch", not as a wipe, or an older process would silently
    // erase every journaled blocker.
    let failure = || ActivationFailure {
        message: "blocked".into(),
        at: "t1".into(),
    };
    let mut base = Store::default();
    base.auto_activation_failures = Some(BTreeMap::from([("devin:held".to_string(), failure())]));
    let ours = base.clone(); // unchanged
    let mut theirs = base.clone();
    theirs.auto_activation_failures = None; // never journaled
    let merged = Store::merged(&base, &ours, &theirs);
    assert_eq!(
        merged.auto_activation_failures.as_ref().unwrap()["devin:held"],
        failure()
    );
}

#[test]
fn an_explicit_clear_survives_the_merge() {
    // The mirror image: a writer that journaled then cleared carries
    // `Some(empty)`, and that clear must reach a peer still holding the
    // blocker — a `None` clear would be mistaken for "never journaled".
    let mut base = Store::default();
    base.auto_activation_failures = Some(BTreeMap::from([(
        "devin:held".to_string(),
        ActivationFailure {
            message: "blocked".into(),
            at: "t1".into(),
        },
    )]));
    let mut ours = base.clone();
    ours.auto_activation_failures = Some(BTreeMap::new()); // cleared
    let theirs = base.clone(); // still holds the blocker
    let merged = Store::merged(&base, &ours, &theirs);
    assert_eq!(merged.auto_activation_failures, Some(BTreeMap::new()));
}

#[test]
fn an_alias_survives_the_store_round_trip_and_a_replacement_queues_its_removal() {
    let mut store = Store::default();
    let first = target(THREAD);
    assert!(store.add(
        aliased("original", "nickname", first.clone()),
        token("at_original")
    ));
    let decoded = Store::decode(&store.encode(), PREFIX).unwrap().store;
    assert_eq!(decoded.registrations[0].alias, store.registrations[0].alias);
    // Registering the session again without the alias releases it.
    assert!(store.add(registration("again", first), token("at_again")));
    let cleanups = store.pending_cleanups.clone().unwrap_or_default();
    assert!(
        cleanups.iter().any(|c| c.name == "nickname"),
        "{cleanups:?}"
    );
}

#[test]
fn concurrent_renames_queue_the_alias_the_merge_dropped() {
    let session = target(THREAD);
    let mut base = Store::default();
    assert!(base.add(
        registration("original", session.clone()),
        token("at_original")
    ));
    let renamed = |alias: &str| {
        let mut store = base.clone();
        let mut r = aliased("original", alias, session.clone());
        r.agent_id = "id-original".into();
        store.update(r);
        store
    };
    let (ours, theirs) = (renamed("first"), renamed("second"));
    let merged = Store::merged(&base, &ours, &theirs);
    let kept = merged.registrations[0].alias_name().unwrap().to_owned();
    let dropped = if kept == "first" { "second" } else { "first" };
    let cleanups = merged.pending_cleanups.clone().unwrap_or_default();
    assert!(cleanups.iter().any(|c| c.name == dropped), "{cleanups:?}");
    assert!(!cleanups.iter().any(|c| c.name == kept), "{cleanups:?}");
}

#[test]
fn a_full_activation_journal_keeps_its_blockers_instead_of_rotating() {
    let mut store = Store::default();
    let blocked: BTreeMap<String, String> = (0..25)
        .map(|i| {
            (
                format!("codex:{i:02}"),
                "At most 20 sessions are live.".to_string(),
            )
        })
        .collect();
    store.note_activation_outcomes(&[], &blocked, "2026-10-17T00:00:00Z");
    let first = store.auto_activation_failures.clone().unwrap();
    assert_eq!(first.len(), AUTO_ACTIVATION_FAILURES_KEPT);
    // The same blockers on the next pass change nothing.
    store.note_activation_outcomes(&[], &blocked, "2026-10-17T00:01:00Z");
    assert_eq!(store.auto_activation_failures.clone().unwrap(), first);
    // One no longer blocked makes room for one that still is.
    let gone = first.keys().next().unwrap().clone();
    let mut fewer = blocked.clone();
    fewer.remove(&gone);
    store.note_activation_outcomes(&[], &fewer, "2026-10-17T00:02:00Z");
    let after = store.auto_activation_failures.clone().unwrap();
    assert_eq!(after.len(), AUTO_ACTIVATION_FAILURES_KEPT);
    assert!(!after.contains_key(&gone));
}

#[test]
fn a_replaced_alias_forwards_and_is_held_until_its_day_is_up() {
    let mut store = Store::default();
    let first = target(THREAD);
    let second = target("01a0c221-6806-7210-af25-97e104b15050");
    let mut renamed = aliased("original", "current", first.clone());
    let retired = RetiredAlias {
        alias: AgentAlias {
            name: "earlier".into(),
            agent_id: "id-earlier".into(),
            token: token("at_earlier"),
            registered_at: iso8601_from_seconds(0.0),
            gate: None,
        },
        retired_at: "2026-10-17T00:00:00Z".into(),
    };
    renamed.retired_aliases = Some(vec![retired.clone()]);
    assert!(store.add(renamed, token("at_original")));
    let (view, earlier_token) = store.credential_named("earlier").unwrap();
    assert_eq!(
        (view.agent_id.as_str(), earlier_token),
        ("id-earlier", token("at_earlier"))
    );
    assert_eq!(store.credentials().len(), 3);
    assert_eq!(store.name_holder("earlier", &second).unwrap().target, first);
    let at = |stamp: &str| {
        chrono::DateTime::parse_from_rfc3339(stamp)
            .unwrap()
            .to_utc()
    };
    assert!(!retired.expired(at("2026-10-17T23:59:59Z")));
    assert!(retired.expired(at("2026-10-18T00:00:00Z")));
    let decoded = Store::decode(&store.encode(), PREFIX).unwrap().store;
    assert_eq!(
        decoded.registrations[0].retired_aliases,
        Some(vec![retired])
    );
}

#[test]
fn complete_archived_classification_survives_recent_list_trimming_and_store_merge() {
    let mut ours = Store::default();
    for n in 0..75 {
        let name = format!("archived-{n}");
        ours.registrations.push(registration(
            &name,
            target(&format!("00000000-0000-4000-8000-{n:012}")),
        ));
        assert!(ours.mark_archived(&name, PREFIX, "2026-10-10T12:00:00Z"));
    }
    assert_eq!(
        ours.archived_sessions.as_ref().unwrap().len(),
        ARCHIVED_SESSIONS_KEPT
    );
    assert_eq!(ours.complete_archived_keys().len(), 75);
    assert!(ours
        .complete_archived_keys()
        .contains("codex:00000000-0000-4000-8000-000000000000"));
    let decoded = decode(&String::from_utf8(ours.encode()).unwrap());
    assert_eq!(
        decoded.complete_archived_keys(),
        ours.complete_archived_keys()
    );
    let merged = Store::merged(&Store::default(), &decoded, &Store::default());
    assert_eq!(
        merged.complete_archived_keys(),
        ours.complete_archived_keys()
    );
    let shared = ours.complete_archived_keys();
    let mut unrelated = decoded.clone();
    unrelated.registrations[0].title = "Unrelated metadata update".into();
    let merged = Store::merged(&ours, &ours, &unrelated);
    assert!(
        std::sync::Arc::ptr_eq(&shared, &merged.complete_archived_keys()),
        "Unchanged archive contents must retain their immutable snapshot across normal saves"
    );
}

#[test]
fn copilot_alias_uses_its_owner_binding_and_cannot_borrow_a_replacement() {
    let mut store = Store::default();
    let session = Target::new(SessionKind::Copilot, THREAD);
    let owner = aliased("copilot-owner", "copilot-alias", session.clone());
    assert!(store.add(owner.clone(), token("at_original")));
    let (view, _) = store.credential_named("copilot-alias").unwrap();
    assert_ne!(view.agent_id, owner.agent_id);
    let routed = crate::relay::copilot::delivery_registration(&store, &view).unwrap();
    assert_eq!(routed.agent_id, owner.agent_id);
    assert_eq!(routed.registered_at, owner.registered_at);
    let mut reused = owner.clone();
    reused.registered_at = "2026-11-06T01:00:00Z".into();
    store.update(reused);
    assert!(
        crate::relay::copilot::delivery_registration(&store, &owner).is_none(),
        "the same remote agent ID still needs the same registration epoch"
    );
    assert!(store.add(registration("replacement", session), token("at_replaced")));
    assert!(crate::relay::copilot::delivery_registration(&store, &view).is_none());
    assert!(crate::relay::copilot::delivery_registration(&store, &owner).is_none());
}

#[cfg(unix)]
#[test]
fn an_existing_app_data_folder_open_to_others_is_made_private() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("app-data");
    std::fs::create_dir(&folder).unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    let handle = StoreHandle::open(folder.join("store.json"), PREFIX);
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&folder), 0o700);
    // Only the group and other bits go: an owner-read-only folder stays so.
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).unwrap();
    // The folder is not writable now, so the save fails (root ignores the
    // mode bits, so only a non-root run sees it fail).
    let saved = handle.update(|store| store.registrations.push(registration("a", target(THREAD))));
    if !running_as_root() {
        assert!(saved.is_err(), "a save into a read-only folder must fail");
    }
    assert_eq!(mode(&folder), 0o500);
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    // A private folder is left as it is.
    handle
        .update(|store| store.registrations.push(registration("b", target(THREAD))))
        .unwrap();
    assert!(folder.join("store.json").exists());
    assert_eq!(mode(&folder), 0o700);
}

// relay#2331: a reply parent keeps its own destination, and a socket send
// naming a recipient is judged against it, failing closed.
fn bound_store() -> Store {
    // Routes are kept only for a registered agent (`prune_reply_routes`).
    let mut agent = registration("agent", target(THREAD));
    agent.agent_id = "a1".into();
    Store {
        registrations: vec![agent],
        ..Store::default()
    }
}

fn dm_from_alice(id: &str, channel: Option<&str>) -> Delivery {
    let mut dm = delivery(id, "dm");
    dm.sender_id = Some("agent_alice".into());
    dm.sender_address = Some("alice@node-1".into());
    dm.channel_id = channel.map(str::to_string);
    dm
}

#[test]
fn a_dm_parent_is_only_a_direct_candidate_with_its_sender_id_and_conversation() {
    use crate::relay::links::Endpoint;
    let mut store = bound_store();
    store.record_reply_route_for("a1", &dm_from_alice("m1", Some("dmch_alice_me")));
    let route = store.reply_route("a1", "m1").unwrap();
    let candidate = ReplyBinding::DirectCandidate {
        peer_id: "agent_alice".into(),
        channel: "dmch_alice_me".into(),
    };
    assert_eq!(route.binding(&Endpoint::Name("alice".into())), candidate);
    assert_eq!(
        route.binding(&Endpoint::Address("alice@node-1".into())),
        candidate
    );
    for other in [
        Endpoint::Name("bob".into()),
        Endpoint::Address("alice@node-2".into()),
        Endpoint::Address("bob@node-1".into()),
        Endpoint::Name("alice2".into()),
    ] {
        assert_eq!(route.binding(&other), ReplyBinding::Mismatched, "{other:?}");
    }
    // `dm` covers groups: never direct before the conversation is confirmed.
    assert_eq!(route.destination(), "dm_conversation");

    // A DM in a non-1:1 channel (a group), or with no conversation or no
    // sender id recorded, cannot be confirmed direct.
    store.record_reply_route_for("a1", &dm_from_alice("g1", Some("gdm_team")));
    store.record_reply_route_for("a1", &dm_from_alice("g2", None));
    let mut no_id = dm_from_alice("g3", Some("dmch_alice_me"));
    no_id.sender_id = None;
    store.record_reply_route_for("a1", &no_id);
    for id in ["g1", "g2", "g3"] {
        assert_eq!(
            store
                .reply_route("a1", id)
                .unwrap()
                .binding(&Endpoint::Name("alice".into())),
            ReplyBinding::Unverifiable,
            "{id}"
        );
    }
}

#[test]
fn thread_parents_are_thread_replies_and_channel_posts_are_refused() {
    use crate::relay::links::Endpoint;
    let mut store = bound_store();
    let mut mention = delivery("m2", "mention");
    mention.channel_id = Some("ch_1".into());
    store.record_reply_route_for("a1", &mention);
    let route = store.reply_route("a1", "m2").unwrap();
    assert_eq!(
        route.binding(&Endpoint::Name("alice".into())),
        ReplyBinding::Thread
    );
    assert_eq!(
        route.binding(&Endpoint::Name("bob".into())),
        ReplyBinding::Mismatched
    );
    assert_eq!(route.destination(), "channel_thread");

    // A pushed thread reply names its sender but no address: an exact address
    // cannot be confirmed from a name, while the name still matches.
    let mut pushed = delivery("m3", "thread-reply");
    pushed.channel_id = Some("ch_1".into());
    store.record_reply_route_for("a1", &pushed);
    let route = store.reply_route("a1", "m3").unwrap();
    assert_eq!(
        route.binding(&Endpoint::Address("alice@node-2".into())),
        ReplyBinding::Unverifiable
    );
    assert_eq!(
        route.binding(&Endpoint::Name("alice".into())),
        ReplyBinding::Thread
    );
    assert_eq!(route.destination(), "parent_conversation");

    // A thread reply inside a DM conversation is a DM candidate.
    let mut dm_thread = dm_from_alice("m7", Some("dmch_alice_me"));
    dm_thread.reason = Some("thread-reply".into());
    store.record_reply_route_for("a1", &dm_thread);
    assert!(matches!(
        store
            .reply_route("a1", "m7")
            .unwrap()
            .binding(&Endpoint::Name("alice".into())),
        ReplyBinding::DirectCandidate { .. }
    ));

    // A plain channel post, even answered as its own poster, and a channel
    // thread root are refused as named replies.
    let mut post = delivery("m6", "message");
    post.channel_id = Some("ch_1".into());
    store.record_reply_route_for("a1", &post);
    store.record_channel_reply_route("a1", "root");
    for id in ["m6", "root"] {
        assert_eq!(
            store
                .reply_route("a1", id)
                .unwrap()
                .binding(&Endpoint::Name("alice".into())),
            ReplyBinding::Mismatched,
            "{id}"
        );
    }
    assert!(store.reply_routes_for("a1").contains("root"));
}

#[test]
fn unknown_parents_are_refused_and_old_stores_stay_readable() {
    use crate::relay::links::Endpoint;
    let mut store = bound_store();
    // An old saved route has only its agent and message.
    let old: ReplyRoute = serde_json::from_str(r#"{"agentID":"a1","messageID":"old"}"#).unwrap();
    store.reply_routes = Some(vec![old]);
    assert_eq!(
        store
            .reply_route("a1", "old")
            .unwrap()
            .binding(&Endpoint::Name("anyone".into())),
        ReplyBinding::Unrecorded
    );
    // A delivery that named no sender is unknown too.
    let mut anonymous = delivery("m4", "dm");
    anonymous.sender = None;
    store.record_reply_route_for("a1", &anonymous);
    assert_eq!(
        store
            .reply_route("a1", "m4")
            .unwrap()
            .binding(&Endpoint::Name("alice".into())),
        ReplyBinding::Unrecorded
    );
    // A later delivery naming the sender fills it in once (review: a
    // senderless route must not stay unchecked forever)...
    store.record_reply_route_for("a1", &dm_from_alice("m4", Some("dmch_alice_me")));
    let learned = store.reply_route("a1", "m4").unwrap();
    assert_eq!(learned.peer_id.as_deref(), Some("agent_alice"));
    assert_eq!(
        learned.binding(&Endpoint::Name("bob".into())),
        ReplyBinding::Mismatched
    );
    // ...and is never rewritten after.
    let mut mallory = dm_from_alice("m4", Some("dmch_mallory_me"));
    mallory.sender = Some("mallory".into());
    mallory.sender_id = Some("agent_mallory".into());
    store.record_reply_route_for("a1", &mallory);
    assert_eq!(store.reply_route("a1", "m4").unwrap(), learned);
    // A name-only DM route (no sender id, no conversation) completes from a
    // later delivery of the same parent, and replaying it changes nothing.
    let mut name_only = delivery("m8", "dm");
    name_only.sender_address = None;
    store.record_reply_route_for("a1", &name_only);
    assert_eq!(
        store
            .reply_route("a1", "m8")
            .unwrap()
            .binding(&Endpoint::Name("alice".into())),
        ReplyBinding::Unverifiable
    );
    let full = dm_from_alice("m8", Some("dmch_alice_me"));
    store.record_reply_route_for("a1", &full);
    store.record_reply_route_for("a1", &full);
    assert!(matches!(
        store
            .reply_route("a1", "m8")
            .unwrap()
            .binding(&Endpoint::Name("alice".into())),
        ReplyBinding::DirectCandidate { .. }
    ));
    // A senderless route of unknown reason learns both sender and kind.
    let mut blank = delivery("m9", "dm");
    blank.sender = None;
    blank.reason = None;
    store.record_reply_route_for("a1", &blank);
    store.record_reply_route_for("a1", &dm_from_alice("m9", Some("dmch_alice_me")));
    let route = store.reply_route("a1", "m9").unwrap();
    assert_eq!(route.kind.as_deref(), Some("dm"));
    assert_eq!(route.peer_id.as_deref(), Some("agent_alice"));
    // The completed route round-trips through its saved (serde) form.
    let reopened: ReplyRoute =
        serde_json::from_value(serde_json::to_value(&route).unwrap()).unwrap();
    assert_eq!(reopened, route);
    // A delivery with no reason is not assumed to be a DM.
    let mut unexplained = delivery("m5", "dm");
    unexplained.reason = None;
    store.record_reply_route_for("a1", &unexplained);
    assert_eq!(
        store.reply_route("a1", "m5").unwrap().destination(),
        "parent_conversation"
    );
    // A later delivery of the same parent fills its destination in once...
    store.record_reply_route_for("a1", &dm_from_alice("old", Some("dmch_alice_me")));
    let learned = store.reply_route("a1", "old").unwrap();
    assert_eq!(learned.peer_id.as_deref(), Some("agent_alice"));
    // ...and a recorded destination is never rewritten.
    let mut other = dm_from_alice("old", Some("dmch_mallory_me"));
    other.sender = Some("mallory".into());
    store.record_reply_route_for("a1", &other);
    store.record_reply_route("a1", "old");
    assert_eq!(store.reply_route("a1", "old").unwrap(), learned);
    // Old stores without the new fields keep their exact saved shape.
    let saved = serde_json::to_value(ReplyRoute {
        agent_id: "a1".into(),
        message_id: "m".into(),
        ..ReplyRoute::default()
    })
    .unwrap();
    assert_eq!(
        saved,
        serde_json::json!({"agentID": "a1", "messageID": "m"})
    );
}

#[test]
fn a_retired_pre_queue_intent_stays_retired_after_a_stale_owner_rekey() {
    let mut agent = fresh("old");
    agent.agent_id = "old-id".into();
    agent.reply_with_final_answer = Some(true);
    let mut base = Store::default();
    base.add(agent.clone(), token("test"));
    base.record_reply_route("old-id", "parent");
    base.pre_queue_intents = Some(vec![ReplyClaim {
        agent_id: "old-id".into(),
        message_id: "parent".into(),
        owner: "key".into(),
        journal_actor_id: Some("journal-actor".into()),
    }]);
    let move_to = |name: &str| {
        let mut moved = base.clone();
        moved.rekey_replies("old-id", name);
        moved.registrations[0].agent_id = name.into();
        moved
    };
    let mut retired = base.clone();
    assert!(retired.claim_socket_reply("old-id", &Endpoint::Name("alice".into()), Some("parent")));
    retired.retire_pre_queue_intents();
    for (ours, theirs) in [
        (move_to("new-id"), retired.clone()),
        (retired.clone(), move_to("new-id")),
    ] {
        let merged = Store::merged(&base, &ours, &theirs);
        let mut reopened = Store::decode(&merged.encode(), PREFIX).unwrap().store;
        assert!(reopened.pre_queue_intents.is_none());
        assert_eq!(
            reopened.claim_socket_reply_target(
                "new-id",
                &Endpoint::Name("alice".into()),
                Some("parent"),
                Some("parent"),
                "key",
                true,
                "journal-actor"
            ),
            TargetClaim::Gone
        );
    }
    let positive = Store::merged(&base, &move_to("new-id"), &base);
    assert_eq!(
        positive.pre_queue_intents.as_ref().unwrap()[0].agent_id,
        "new-id"
    );
    let conflict = Store::merged(&base, &move_to("new-id"), &move_to("other-id"));
    assert!(
        conflict.pre_queue_intents.is_none(),
        "conflicting owner moves authorize neither"
    );
    let mut independent = retired.clone();
    independent.pre_queue_intents = Some(vec![ReplyClaim {
        agent_id: "new-id".into(),
        message_id: "parent".into(),
        owner: "different-key".into(),
        journal_actor_id: Some("journal-actor".into()),
    }]);
    let unrelated = Store::merged(&base, &move_to("new-id"), &independent);
    assert_eq!(unrelated.pre_queue_intents.as_ref().unwrap().len(), 1);
    assert_eq!(
        unrelated.pre_queue_intents.as_ref().unwrap()[0].owner,
        "different-key"
    );
}

#[test]
fn an_explicit_owner_move_uses_current_disk_claims_before_rekeying() {
    for already_claimed in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("store.json");
        let initial = StoreHandle::open(path.clone(), PREFIX);
        let mut agent = fresh("old");
        agent.agent_id = "old-owner".into();
        agent.reply_with_final_answer = Some(true);
        initial
            .update(|s| {
                s.add(agent.clone(), token("test"));
                s.record_reply_opportunity(&delivery("42", "dm"), &agent, true, PREFIX);
            })
            .unwrap();
        let stale = StoreHandle::open(path.clone(), PREFIX);
        let winner = StoreHandle::open(path.clone(), PREFIX);
        if already_claimed {
            assert_eq!(
                winner
                    .update_current(|s| s.claim_socket_reply_target(
                        "old-owner",
                        &Endpoint::Name("alice".into()),
                        Some("42"),
                        Some("42"),
                        "winner",
                        false,
                        "actual-actor"
                    ))
                    .unwrap(),
                TargetClaim::Claimed
            );
        }
        stale
            .update_current(|s| {
                s.registrations[0].agent_id = "new-owner".into();
                s.rekey_replies("old-owner", "new-owner");
            })
            .unwrap();
        let reopened = StoreHandle::open(path, PREFIX);
        reopened.read(|s| {
            let row = &s.replies.as_ref().unwrap()[0];
            assert_eq!(row.agent_id, "new-owner");
            assert_eq!(row.claimed, already_claimed.then_some(true));
            if already_claimed {
                let owner = &s.reply_claims.as_ref().unwrap()[0];
                assert_eq!(owner.agent_id, "new-owner");
                assert_eq!(owner.owner, "winner");
                assert_eq!(owner.journal_actor_id.as_deref(), Some("actual-actor"));
            }
        });
    }
}
#[test]
fn only_a_remembered_unsent_automatic_answer_extends_its_owners_lifetime() {
    let owner = fresh("owner");
    let reply = Reply {
        agent_id: owner.agent_id.clone(),
        message_id: "42".into(),
        destination: Destination::thread("42"),
        claimed: None,
        sender_name: None,
        sender_address: None,
        channel_id: None,
        routing_version: Some(1),
    };
    let mut store = Store {
        replies: Some(vec![reply]),
        ..Store::default()
    };
    store.add(owner.clone(), token("at_owner"));
    assert!(store.owes_automatic_reply(&owner.agent_id));
    store.replies.as_mut().unwrap()[0].claimed = Some(true);
    assert!(!store.owes_automatic_reply(&owner.agent_id));
    store.automatic_reply_attempts = Some(vec![AutomaticReplyAttempt {
        agent_id: owner.agent_id.clone(),
        message_id: "42".into(),
        nonce: "own".into(),
        sender_agent_id: owner.agent_id.clone(),
        invocation_id: None,
        base_url: owner.base_url.clone(),
        target: owner.target.clone(),
        destination: Destination::thread("42"),
        text: "frozen".into(),
        request_key: "key".into(),
        may_have_sent: false,
    }]);
    assert!(store.owes_automatic_reply(&owner.agent_id));
    assert!(!store.owes_automatic_reply("unrelated"));
    store.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true;
    assert!(!store.owes_automatic_reply(&owner.agent_id));
    store.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = false;
    store.automatic_reply_attempts.as_mut().unwrap()[0].message_id = "other-parent".into();
    assert!(!store.owes_automatic_reply(&owner.agent_id));
    store.automatic_reply_attempts.as_mut().unwrap()[0].message_id = "42".into();
    store.replies = None;
    assert!(
        !store.owes_automatic_reply(&owner.agent_id),
        "an orphan attempt does not hold a launch"
    );
}

#[test]
fn a_current_store_decision_sees_only_its_handles_live_launch_binding() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("store.json");
    let handle = StoreHandle::open(path.clone(), PREFIX);
    let mut owner = fresh("launched");
    owner.spawn = Some(serde_json::from_value(serde_json::json!({
        "nodeID":"node", "nodeName":"host", "invocationID":"launch-one", "harness":"codex", "gateLaunch":true
    })).unwrap());
    handle
        .update(|s| s.add(owner.clone(), token("at_unused")))
        .unwrap();
    let other = StoreHandle::open(path.clone(), PREFIX);
    handle.launch_gates(|g| {
        g.0.insert(
            owner.name.clone(),
            LaunchGate {
                invocation_id: "launch-one".into(),
                gate_url: "https://gate.example".into(),
                agent_id: "live-actor".into(),
                token: token("rg_memory_only_first"),
                gate: GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                },
            },
        );
    });
    assert_eq!(
        handle
            .update_current(|s| {
                let (view, credential) = s.credential_named(&owner.name).unwrap();
                assert_eq!(view.base_url, "https://gate.example");
                assert!(credential.expose() == "rg_memory_only_first");
                s.registrations[0].title = "decision wrote this".into();
                s.launch_gate_of(&owner).map(|g| g.agent_id.clone())
            })
            .unwrap()
            .as_deref(),
        Some("live-actor")
    );
    handle.launch_gates(|g| {
        let bound = g.0.get_mut(&owner.name).unwrap();
        bound.agent_id = "rotated-actor".into();
        bound.token = token("rg_memory_only_second");
    });
    assert_eq!(
        handle
            .update_current(|s| s.launch_gate_of(&owner).map(|g| g.agent_id.clone()))
            .unwrap()
            .as_deref(),
        Some("rotated-actor")
    );
    assert!(other
        .update_current(|s| s.credential_named(&owner.name))
        .unwrap()
        .is_none());
    assert!(
        StoreHandle::open(path.clone(), PREFIX).read(|s| s.credential_named(&owner.name).is_none())
    );
    let bytes = std::fs::read_to_string(path).unwrap();
    assert!(
        bytes.contains("decision wrote this"),
        "the decision exercised an actual persistent write"
    );
    assert!(!bytes.contains("rg_memory_only"));
    assert!(!bytes.contains("launchGates"));
    assert!(!bytes.contains("rotated-actor"));
    assert_eq!(
        handle.read(|s| s.launch_gate_of(&owner).unwrap().agent_id.clone()),
        "rotated-actor"
    );
}

fn frozen_automatic(
    owner: &Registration,
    parent: &str,
    may_have_sent: bool,
) -> AutomaticReplyAttempt {
    AutomaticReplyAttempt {
        agent_id: owner.agent_id.clone(),
        message_id: parent.into(),
        nonce: format!("nonce-{parent}"),
        sender_agent_id: owner.agent_id.clone(),
        invocation_id: owner.spawn.as_ref().map(|s| s.invocation_id.clone()),
        base_url: owner.base_url.clone(),
        target: owner.target.clone(),
        destination: Destination::thread(parent),
        text: format!("answer-{parent}"),
        request_key: format!("key-{parent}"),
        may_have_sent,
    }
}

fn automatic_row(owner: &Registration, parent: &str, claimed: bool) -> Reply {
    Reply {
        agent_id: owner.agent_id.clone(),
        message_id: parent.into(),
        destination: Destination::thread(parent),
        claimed: claimed.then_some(true),
        sender_name: Some("alice".into()),
        sender_address: None,
        channel_id: None,
        routing_version: Some(1),
    }
}

#[test]
fn decoding_filters_invalid_legacy_duplicates_before_choosing_a_valid_reply() {
    let mut owner = fresh("decode-reply");
    owner.reply_with_final_answer = Some(true);
    owner.integration_channel_id = Some("C".into());
    for legacy_first in [false, true] {
        let mut store = Store::default();
        store.add(owner.clone(), token("at_fixture"));
        let modern = automatic_row(&owner, "parent", false);
        let mut invalid = modern.clone();
        invalid.routing_version = None;
        let mut secondary = modern.clone();
        secondary.channel_id = Some("C".into());
        store.replies = Some(if legacy_first {
            vec![invalid.clone(), modern.clone(), secondary.clone()]
        } else {
            vec![modern.clone(), invalid.clone(), secondary.clone()]
        });
        let decoded = Store::decode(&store.encode(), PREFIX).unwrap();
        assert!(decoded.migrated);
        assert_eq!(
            decoded.store.replies.as_ref().unwrap(),
            &vec![modern.clone()]
        );
        assert!(
            decoded
                .store
                .reply_parent_targets_integration(&owner, "parent"),
            "secondary channel evidence survives before filtering/dedup"
        );
        assert!(!decoded.store.owes_automatic_reply(&owner.agent_id));
        assert!(
            !Store::decode(&decoded.store.encode(), PREFIX)
                .unwrap()
                .migrated
        );
        // An already claimed legacy row is valid and retains first-row
        // precedence over a later modern duplicate.
        invalid.claimed = Some(true);
        store.replies = Some(vec![invalid.clone(), modern, secondary]);
        let decoded = Store::decode(&store.encode(), PREFIX).unwrap().store;
        assert_eq!(decoded.replies.as_ref().unwrap(), &vec![invalid]);
        assert!(decoded.reply_parent_targets_integration(&owner, "parent"));
    }
}

#[test]
fn known_reply_retirement_clears_only_its_automatic_reservation_on_full_and_fast_merges() {
    let owner = fresh("retired-automatic");
    let foreign = fresh("other-automatic");
    for full in [false, true] {
        for reverse in [false, true] {
            let mut base = Store::default();
            base.add(owner.clone(), token("at_fixture"));
            base.add(foreign.clone(), token("at_other"));
            let ours_attempt = frozen_automatic(&owner, "parent", true);
            let foreign_attempt = frozen_automatic(&foreign, "parent", false);
            let other_parent = frozen_automatic(&owner, "other-parent", false);
            base.replies = Some(vec![
                automatic_row(&owner, "parent", true),
                automatic_row(&foreign, "parent", true),
                automatic_row(&owner, "other-parent", true),
            ]);
            base.automatic_reply_attempts = Some(vec![
                ours_attempt.clone(),
                foreign_attempt.clone(),
                other_parent.clone(),
            ]);
            let mut retired = base.clone();
            retired
                .replies
                .as_mut()
                .unwrap()
                .retain(|r| r.agent_id != owner.agent_id || r.message_id != "parent");
            retired.auto_activate = Some(true);
            let mut other = base.clone();
            if full {
                other.auto_activate = Some(false);
            }
            let merged = if reverse {
                Store::merged(&base, &other, &retired)
            } else {
                Store::merged(&base, &retired, &other)
            };
            let kept = merged.automatic_reply_attempts.as_ref().unwrap();
            assert!(!kept.contains(&ours_attempt));
            assert!(kept.contains(&foreign_attempt) && kept.contains(&other_parent));
            assert!(!merged
                .replies
                .iter()
                .flatten()
                .any(|r| r.agent_id == owner.agent_id && r.message_id == "parent"));
            let mut unknown = base.clone();
            unknown.replies = None;
            let mut edited = unknown.clone();
            edited.auto_activate = Some(true);
            let mut unknown_other = unknown.clone();
            if full {
                unknown_other.auto_activate = Some(false);
            }
            let merged_unknown = if reverse {
                Store::merged(&unknown, &unknown_other, &edited)
            } else {
                Store::merged(&unknown, &edited, &unknown_other)
            };
            assert!(
                merged_unknown
                    .automatic_reply_attempts
                    .as_ref()
                    .unwrap()
                    .contains(&ours_attempt),
                "absence from every input cannot release an unknown reservation"
            );
        }
    }
}

#[test]
fn unfinished_automatic_work_is_not_counted_as_completed_history_across_both_http_phases() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("store.json");
    let handle = StoreHandle::open(path.clone(), PREFIX);
    let owner = fresh("worker");
    handle
        .update(|s| {
            s.add(owner.clone(), token("at_owner"));
            let mut rows = Vec::new();
            let mut attempts = Vec::new();
            for n in 0..REMEMBERED_REPLIES + 3 {
                let parent = format!("pending-{n}");
                rows.push(automatic_row(&owner, &parent, true));
                attempts.push(frozen_automatic(&owner, &parent, n % 2 == 1));
            }
            for n in 0..REMEMBERED_REPLIES + 2 {
                let parent = format!("sent-{n}");
                rows.push(automatic_row(&owner, &parent, true));
            }
            let mut unrelated = frozen_automatic(&owner, "sent-1", false);
            unrelated.agent_id = "another-owner".into();
            attempts.push(unrelated);
            attempts.push(frozen_automatic(&owner, "unremembered-parent", false));
            s.replies = Some(rows);
            s.automatic_reply_attempts = Some(attempts);
        })
        .unwrap();
    handle.update_current(Store::prune_replies).unwrap();
    StoreHandle::open(path, PREFIX).read(|s| {
        let rows = s.replies.as_ref().unwrap();
        assert_eq!(
            rows.iter()
                .filter(|r| r.message_id.starts_with("pending-"))
                .count(),
            REMEMBERED_REPLIES + 3
        );
        assert_eq!(
            rows.iter()
                .filter(|r| r.message_id.starts_with("sent-"))
                .count(),
            REMEMBERED_REPLIES
        );
        assert!(!rows
            .iter()
            .any(|r| r.message_id == "sent-0" || r.message_id == "sent-1"));
        let attempts = s.automatic_reply_attempts.as_ref().unwrap();
        assert_eq!(attempts.len(), REMEMBERED_REPLIES + 3);
        assert!(attempts
            .iter()
            .all(|a| a.agent_id == owner.agent_id && a.message_id.starts_with("pending-")));
        assert!(attempts.iter().any(|a| a.may_have_sent));
        assert!(attempts.iter().any(|a| !a.may_have_sent));
    });
}

#[test]
fn a_stale_injection_preserves_current_owned_claims_without_fabricating_rows() {
    for kind in ["protected", "automatic", "unclaimed"] {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("store.json");
        let owner = fresh("worker");
        let initial = StoreHandle::open(path.clone(), PREFIX);
        initial
            .update(|s| s.add(owner.clone(), token("at_owner")))
            .unwrap();
        let stale = StoreHandle::open(path.clone(), PREFIX);
        let winner = StoreHandle::open(path.clone(), PREFIX);
        winner
            .update_current(|s| {
                s.replies = Some(vec![automatic_row(&owner, "42", kind == "automatic")]);
                if kind == "protected" {
                    assert_eq!(
                        s.claim_socket_reply_target(
                            &owner.agent_id,
                            &Endpoint::Name("alice".into()),
                            Some("42"),
                            Some("42"),
                            "winner",
                            false,
                            "actual-actor"
                        ),
                        TargetClaim::Claimed
                    );
                } else if kind == "automatic" {
                    s.automatic_reply_attempts = Some(vec![frozen_automatic(&owner, "42", false)]);
                }
            })
            .unwrap();
        stale
            .update(|s| s.replies = Some(vec![automatic_row(&owner, "42", false)]))
            .unwrap();
        StoreHandle::open(path.clone(), PREFIX).read(|s| {
            let claimed = kind != "unclaimed";
            assert_eq!(
                s.replies.as_ref().unwrap()[0].claimed,
                claimed.then_some(true)
            );
            assert_eq!(
                s.socket_reply_target(&owner.agent_id, &Endpoint::Name("alice".into()), None),
                (!claimed).then(|| "42".into())
            );
            assert_eq!(s.owes_automatic_reply(&owner.agent_id), kind != "protected");
            if kind == "protected" {
                assert_eq!(s.reply_claims.as_ref().unwrap()[0].owner, "winner");
                assert_eq!(
                    s.reply_claims.as_ref().unwrap()[0]
                        .journal_actor_id
                        .as_deref(),
                    Some("actual-actor")
                );
            }
        });
        winner
            .update_current(|s| {
                s.replies = None;
            })
            .unwrap();
        assert!(
            StoreHandle::open(path, PREFIX).read(|s| s.replies.is_none()),
            "orphan ownership never fabricates an answer row"
        );
    }
}

#[test]
fn legacy_automatic_evidence_loss_never_restores_a_stale_unsent_phase() {
    for phase in [
        "pending-omission",
        "possible-http-omission",
        "completed",
        "row-omission",
    ] {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("store.json");
        let owner = fresh("worker");
        let initial = StoreHandle::open(path.clone(), PREFIX);
        initial
            .update(|s| {
                s.add(owner.clone(), token("at_owner"));
                s.replies = Some(vec![automatic_row(&owner, "42", true)]);
                s.automatic_reply_attempts = Some(vec![frozen_automatic(&owner, "42", false)]);
            })
            .unwrap();
        let stale = StoreHandle::open(path.clone(), PREFIX);
        let producer = StoreHandle::open(path.clone(), PREFIX);
        if phase != "pending-omission" {
            producer
                .update_current(|s| {
                    s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true
                })
                .unwrap();
        }
        if phase == "completed" {
            producer
                .update_current(|s| s.automatic_reply_attempts = None)
                .unwrap();
        } else {
            let mut legacy: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            legacy
                .as_object_mut()
                .unwrap()
                .remove("automaticReplyAttempts");
            if phase == "row-omission" {
                legacy.as_object_mut().unwrap().remove("replies");
            }
            std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        }
        stale
            .update(|s| s.registrations[0].title = "unrelated stale save".into())
            .unwrap();
        StoreHandle::open(path, PREFIX).read(|s| {
            assert!(
                s.automatic_reply_attempts.is_none(),
                "{phase}: never restore cached false after evidence loss"
            );
            assert!(!s.owes_automatic_reply(&owner.agent_id));
            if phase == "row-omission" {
                assert!(s.replies.is_none());
            } else {
                assert_eq!(s.replies.as_ref().unwrap()[0].claimed, Some(true));
            }
        });
    }
}

#[test]
fn both_merge_fastpaths_reconcile_persisted_protected_ownership() {
    let owner = fresh("worker");
    let mut inconsistent = Store::default();
    inconsistent.add(owner.clone(), token("at_owner"));
    inconsistent.replies = Some(vec![automatic_row(&owner, "42", false)]);
    inconsistent.reply_claims = Some(vec![ReplyClaim {
        agent_id: owner.agent_id.clone(),
        message_id: "42".into(),
        owner: "winner".into(),
        journal_actor_id: Some("actual-actor".into()),
    }]);
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("store.json");
    std::fs::write(&path, serde_json::to_vec(&inconsistent).unwrap()).unwrap();
    let handle = StoreHandle::open(path.clone(), PREFIX);
    handle
        .update_current(|s| {
            assert_eq!(s.replies.as_ref().unwrap()[0].claimed, Some(true));
            assert!(!s.owes_automatic_reply(&owner.agent_id));
            assert_eq!(
                s.socket_reply_target(&owner.agent_id, &Endpoint::Name("alice".into()), None),
                None
            );
        })
        .unwrap();
    assert_eq!(
        StoreHandle::open(path, PREFIX).read(|s| s.replies.as_ref().unwrap()[0].claimed),
        Some(true)
    );
    let mut base = inconsistent.clone();
    base.reply_claims = None;
    let repaired = Store::merged(&base, &inconsistent, &base);
    assert_eq!(repaired.replies.as_ref().unwrap()[0].claimed, Some(true));
    assert!(!repaired.owes_automatic_reply(&owner.agent_id));
}

#[test]
fn completed_automatic_claim_survives_stale_metadata_but_a_real_release_propagates() {
    let owner = fresh("worker");
    for initially_present in [false, true] {
        for reverse in [false, true] {
            let mut base = Store::default();
            base.add(owner.clone(), token("at_owner"));
            if initially_present {
                base.replies = Some(vec![automatic_row(&owner, "42", false)]);
            }
            let mut injected = base.clone();
            let mut stale_row = automatic_row(&owner, "42", false);
            stale_row.sender_address = Some("alice@host".into());
            injected.replies = Some(vec![stale_row]);
            let mut completed = base.clone();
            completed.replies = Some(vec![automatic_row(&owner, "42", true)]);
            assert!(
                completed.automatic_reply_attempts.is_none(),
                "completed HTTP leaves no phase record"
            );
            let merged = if reverse {
                Store::merged(&base, &completed, &injected)
            } else {
                Store::merged(&base, &injected, &completed)
            };
            assert_eq!(merged.replies.as_ref().unwrap()[0].claimed, Some(true));
            assert!(!merged.owes_automatic_reply(&owner.agent_id));
            if initially_present {
                let mut deleted = injected.clone();
                deleted.replies = None;
                assert!(
                    Store::merged(&base, &deleted, &completed).replies.is_none(),
                    "ownership cannot resurrect deleted membership"
                );
            }
        }
    }
    for reverse in [false, true] {
        let mut base = Store::default();
        base.add(owner.clone(), token("at_owner"));
        base.replies = Some(vec![automatic_row(&owner, "42", true)]);
        let mut released = base.clone();
        released.replies.as_mut().unwrap()[0].claimed = None;
        let mut metadata = base.clone();
        metadata.replies.as_mut().unwrap()[0].sender_address = Some("alice@host".into());
        let merged = if reverse {
            Store::merged(&base, &metadata, &released)
        } else {
            Store::merged(&base, &released, &metadata)
        };
        assert_ne!(merged.replies.as_ref().unwrap()[0].claimed, Some(true));
        assert!(merged.owes_automatic_reply(&owner.agent_id));
    }
}

#[test]
fn only_current_invocation_work_holds_a_launch_and_missing_volatile_authority_is_unknown() {
    let mut owner = fresh("worker");
    owner.reply_with_final_answer = Some(true);
    owner.spawn = Some(serde_json::from_value(serde_json::json!({"nodeID":"n", "nodeName":"h", "invocationID":"new", "harness":"codex", "gateLaunch":true})).unwrap());
    let mut store = Store::default();
    store.add(owner.clone(), token("at_unused"));
    store.replies = Some(vec![automatic_row(&owner, "42", true)]);
    let mut attempt = frozen_automatic(&owner, "42", false);
    attempt.invocation_id = Some("old".into());
    store.automatic_reply_attempts = Some(vec![attempt.clone()]);
    assert_eq!(
        store.automatic_attempt_scope(&attempt),
        AutomaticAttemptScope::Replaced
    );
    assert!(!store.owes_automatic_reply(&owner.agent_id));
    attempt.invocation_id = Some("new".into());
    attempt.base_url = "https://actual-gate.example".into();
    store.automatic_reply_attempts = Some(vec![attempt.clone()]);
    assert_eq!(
        store.automatic_attempt_scope(&attempt),
        AutomaticAttemptScope::Unknown
    );
    assert!(
        store.owes_automatic_reply(&owner.agent_id),
        "same invocation missing its volatile Gate is unknown, not replaced"
    );
    store.launch_gates.0.insert(
        owner.name.clone(),
        LaunchGate {
            invocation_id: "new".into(),
            gate_url: attempt.base_url.clone(),
            agent_id: attempt.sender_agent_id.clone(),
            token: token("rg_memory"),
            gate: GateEnrolment {
                recovery: None,
                expires_at: "2099-01-01T00:00:00Z".into(),
                renew_at: "2098-01-01T00:00:00Z".into(),
            },
        },
    );
    assert_eq!(
        store.automatic_attempt_scope(&attempt),
        AutomaticAttemptScope::Current
    );
    assert!(store.owes_automatic_reply(&owner.agent_id));
    // An unset projection bit does not invalidate genuinely current unsent
    // work, but neither may it override a known possible/ambiguous phase.
    let mut unclaimed_current = store.clone();
    unclaimed_current.replies.as_mut().unwrap()[0].claimed = None;
    assert!(unclaimed_current.owes_automatic_reply(&owner.agent_id));
    let mut possible = unclaimed_current.clone();
    possible.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true;
    assert!(!possible.owes_automatic_reply(&owner.agent_id));
    let mut ambiguous = unclaimed_current;
    let mut other = attempt.clone();
    other.nonce = "other-witness".into();
    other.may_have_sent = true;
    ambiguous
        .automatic_reply_attempts
        .as_mut()
        .unwrap()
        .push(other);
    let evidence = ambiguous.automatic_reply_attempts.clone();
    assert!(!ambiguous.owes_automatic_reply(&owner.agent_id));
    assert_eq!(ambiguous.automatic_reply_attempts, evidence);
    store.registrations[0].alias = Some(AgentAlias {
        name: "new-alias".into(),
        agent_id: "new-sender".into(),
        token: token("rg_alias"),
        registered_at: owner.registered_at.clone(),
        gate: None,
    });
    assert_eq!(
        store.automatic_attempt_scope(&attempt),
        AutomaticAttemptScope::AliasChanged
    );
    assert!(
        store.owes_automatic_reply(&owner.agent_id),
        "same-invocation alias requeue still needs its Gate"
    );
    store.registrations[0].spawn.as_mut().unwrap().invocation_id = "replacement".into();
    assert!(!store.owes_automatic_reply(&owner.agent_id));
    store.replies.as_mut().unwrap()[0].claimed = None;
    let old_witness = store.automatic_reply_attempts.clone();
    assert!(
        !store.owes_automatic_reply(&owner.agent_id),
        "an unset claimed projection cannot reauthorize a retained replaced invocation"
    );
    assert_eq!(
        store.automatic_reply_attempts, old_witness,
        "lifetime classification does not remove or rewrite frozen evidence"
    );
    // This is a separate legacy state: no retained frozen phase exists.
    // It preserves the established unclaimed-parent grace without adopting
    // the replaced invocation's old body or asserting it was never sent.
    store.automatic_reply_attempts = None;
    assert!(
        store.owes_automatic_reply(&owner.agent_id),
        "a genuinely unowned legacy unclaimed row retains existing grace"
    );
}

#[test]
fn a_second_handle_preserves_inflight_and_locally_refused_attempts_without_acquiring_replay_authority(
) {
    for memo_kind in ["none", "own", "foreign"] {
        let owner = fresh("worker");
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("store.json");
        let first = StoreHandle::open(path.clone(), PREFIX);
        first
            .update(|s| {
                s.add(owner.clone(), token("at_owner"));
                s.replies = Some(vec![automatic_row(&owner, "42", true)]);
                s.automatic_reply_attempts = Some(vec![frozen_automatic(&owner, "42", false)]);
            })
            .unwrap();
        // The actual pre-HTTP CAS changes false to true; retention must remain
        // correct if another handle prunes before this handle settles it.
        first
            .update_current(|s| {
                s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true
            })
            .unwrap();
        let attempt = first.read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].clone());
        if memo_kind != "none" {
            let mut memo = attempt.clone();
            if memo_kind == "foreign" {
                memo.nonce = "foreign".into();
            }
            first.automatic_reply_releases(|r| {
                r.0.push(AutomaticReplyRelease {
                    recovery: AutomaticReplyRecovery::RequeueRefused,
                    attempt: memo,
                    visible: false,
                })
            });
        }
        let second = StoreHandle::open(path.clone(), PREFIX);
        second
            .update_current(|s| {
                assert!(
                    s.automatic_reply_releases.0.is_empty(),
                    "no private refusal fact crosses handles"
                );
                for i in 0..=REMEMBERED_REPLIES {
                    s.replies.as_mut().unwrap().push(automatic_row(
                        &owner,
                        &format!("completed-{i}"),
                        true,
                    ));
                }
                s.prune_replies();
                assert!(s.replies.iter().flatten().any(|r| r.message_id == "42"));
                assert_eq!(
                    s.automatic_reply_attempts.as_ref().unwrap(),
                    &vec![attempt.clone()]
                );
                assert_eq!(
                    s.replies.as_ref().unwrap().len(),
                    REMEMBERED_REPLIES + 1,
                    "only completed history is capped"
                );
            })
            .unwrap();
        first.update_current(|_| {}).unwrap();
        first.settle_durable().unwrap();
        assert_eq!(
            first.read(|s| s.owes_automatic_reply(&owner.agent_id)),
            memo_kind == "own"
        );
        let reopened = StoreHandle::open(path.clone(), PREFIX);
        assert!(reopened.read(|s| s.automatic_reply_releases.0.is_empty()));
        assert_eq!(
            reopened.read(|s| s.automatic_reply_attempts.clone().unwrap()),
            vec![attempt.clone()]
        );
        assert!(
            !reopened.read(|s| s.owes_automatic_reply(&owner.agent_id)),
            "durable true alone grants neither replay nor launch lifetime"
        );
        assert!(!std::fs::read_to_string(path)
            .unwrap()
            .contains("automaticReplyReleases"));
    }
}

#[test]
fn plain_dm_selection_excludes_known_channel_work_but_keeps_unknown_routes_conservative() {
    let owner = fresh("worker");
    let endpoint = Endpoint::Name("alice".into());
    for (kind, channel, eligible) in [
        ("mention", Some("channel"), false),
        ("thread-reply", Some("channel"), false),
        ("dm", Some("gdm_team"), false),
        ("dm", Some("dmch_candidate"), true),
        // A literal non-DM channel ID is positive channel evidence even
        // when kind is unknown; it is not an absence sentinel.
        ("unknown", Some("unknown"), false),
        ("unknown", Some("ordinary-channel"), false),
        ("unknown", None, true),
    ] {
        let mut s = Store::default();
        s.add(owner.clone(), token("at_owner"));
        s.replies = Some(vec![automatic_row(&owner, "42", false)]);
        s.reply_routes = Some(vec![ReplyRoute {
            agent_id: owner.agent_id.clone(),
            message_id: "42".into(),
            kind: Some(kind.into()),
            channel_id: channel.map(str::to_string),
            peer_name: Some("alice".into()),
            ..Default::default()
        }]);
        assert_eq!(
            s.socket_reply_parent(&owner.agent_id, &endpoint, None)
                .is_some(),
            eligible,
            "{kind}/{channel:?}"
        );
        assert_eq!(
            s.socket_reply_target(&owner.agent_id, &endpoint, None)
                .is_some(),
            eligible
        );
        assert_eq!(
            s.socket_reply_parent(&owner.agent_id, &endpoint, Some("42")),
            Some("42".into()),
            "explicit parent always selects itself"
        );
        assert_eq!(
            s.claim_socket_reply(&owner.agent_id, &endpoint, None),
            eligible
        );
    }
}

#[test]
fn an_automatic_only_channel_row_does_not_reserve_a_private_send_through_partial_routes() {
    let owner = fresh("worker");
    let endpoint = Endpoint::Name("alice".into());
    for (channel, eligible) in [
        (Some("channel"), false),
        (Some("gdm_team"), false),
        (Some("dmch_candidate"), true),
        (None, true),
    ] {
        for route_kind in [None, Some("legacy"), Some("unknown")] {
            let mut s = Store::default();
            s.add(owner.clone(), token("at_owner"));
            let mut incoming = delivery("42", "dm");
            incoming.channel_id = channel.map(str::to_string);
            s.record_reply_opportunity(&incoming, &owner, false, PREFIX);
            assert!(s.reply_route(&owner.agent_id, "42").is_none());
            if let Some(kind) = route_kind {
                s.record_reply_route(&owner.agent_id, "42");
                if kind == "unknown" {
                    s.reply_routes.as_mut().unwrap()[0].kind = Some("unknown".into());
                }
            }
            assert_eq!(
                s.socket_reply_parent(&owner.agent_id, &endpoint, None)
                    .is_some(),
                eligible,
                "channel={channel:?}, route={route_kind:?}"
            );
            assert_eq!(
                s.socket_reply_target(&owner.agent_id, &endpoint, None)
                    .is_some(),
                eligible,
                "target channel={channel:?}, route={route_kind:?}"
            );
            assert_eq!(
                s.socket_reply_parent(&owner.agent_id, &endpoint, Some("42")),
                Some("42".into()),
                "explicit parent still selects itself"
            );
            assert_eq!(
                s.claim_socket_reply(&owner.agent_id, &endpoint, None),
                eligible
            );
            assert_eq!(
                s.replies.as_ref().unwrap()[0].claimed == Some(true),
                eligible
            );
        }
    }
}

#[test]
fn a_fixed_answer_cannot_be_claimed_through_a_different_explicit_parent() {
    let owner = fresh("worker");
    let endpoint = Endpoint::Name("alice".into());
    let mut s = Store::default();
    s.replies = Some(vec![automatic_row(&owner, "42", false)]);
    assert_eq!(
        s.claim_socket_reply_target(
            &owner.agent_id,
            &endpoint,
            Some("43"),
            Some("42"),
            "key",
            false,
            &owner.agent_id
        ),
        TargetClaim::Gone
    );
    assert_ne!(s.replies.as_ref().unwrap()[0].claimed, Some(true));
    assert_eq!(
        s.claim_socket_reply_target(
            &owner.agent_id,
            &endpoint,
            None,
            Some("42"),
            "key",
            false,
            &owner.agent_id
        ),
        TargetClaim::Claimed,
        "plain DM can still claim an earlier exact answer"
    );
}

#[test]
fn strict_store_settlement_flushes_without_truncating_persisted_attempts() {
    let dir = Dir::new();
    let owner = fresh("settlement-owner");
    let mut store = Store::default();
    store.add(owner.clone(), token("at_fixture"));
    store.automatic_reply_attempts = Some(vec![frozen_automatic(&owner, "durable-parent", true)]);
    dir.write(&store);
    let handle = StoreHandle::open(dir.path.clone(), PREFIX);
    // Opening may perform a normal metadata migration. Compare the exact
    // settled input bytes around the flush itself, not around construction.
    let before = fs::read(&dir.path).unwrap();
    #[cfg(unix)]
    let original = fs::File::open(&dir.path).unwrap();
    handle.settle_durable().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let held = original.metadata().unwrap();
        let current = fs::metadata(&dir.path).unwrap();
        assert_eq!(
            (current.dev(), current.ino()),
            (held.dev(), held.ino()),
            "strict settlement flushes the original inode rather than replacing identical JSON"
        );
    }
    assert_eq!(
        fs::read(&dir.path).unwrap(),
        before,
        "file flush must not truncate or replace JSON"
    );
    let reopened = StoreHandle::open(dir.path.clone(), PREFIX);
    assert_eq!(
        reopened.read(|s| s.automatic_reply_attempts.clone()),
        store.automatic_reply_attempts
    );
    assert!(reopened.error().is_none());
}

#[test]
fn cr15_quarantine_never_reconstructs_a_known_store_from_a_stale_handle() {
    for empty in [false, true] {
        for deciding in [false, true] {
            let dir = Dir::new();
            let mut initial = Store::default();
            if !empty {
                let mut owner = fresh("worker");
                owner.reply_with_final_answer = Some(true);
                initial.add(owner.clone(), token("at_owner"));
                initial.replies = Some(vec![automatic_row(&owner, "42", true)]);
                initial.automatic_reply_attempts =
                    Some(vec![frozen_automatic(&owner, "42", false)]);
            }
            dir.write(&initial);
            let stale = StoreHandle::open(dir.path.clone(), PREFIX);
            let before = stale.snapshot();
            let corrupt = b"not a decodable store";
            fs::write(&dir.path, corrupt).unwrap();
            let mut other = dir.file();
            assert!(matches!(other.load().1, Some(StoreError::SetAside { .. })));
            assert!(!dir.path.exists());
            let called = std::sync::atomic::AtomicBool::new(false);
            let result = if deciding {
                stale.update_current(|s| {
                    called.store(true, std::sync::atomic::Ordering::Relaxed);
                    s.cloud = Some(cloud());
                })
            } else {
                stale.update(|s| s.cloud = Some(cloud()))
            };
            assert!(
                matches!(result, Err(StoreError::Unreadable { .. })),
                "empty={empty}, deciding={deciding}"
            );
            assert!(
                !called.load(std::sync::atomic::Ordering::Relaxed),
                "no current-state decision from stale memory"
            );
            assert_eq!(
                stale.snapshot(),
                before,
                "failed ordinary save rolls back too"
            );
            assert!(
                !dir.path.exists(),
                "no stale credentials or unsent attempt reconstructed"
            );
            assert_eq!(dir.set_aside().len(), 1);
            assert_eq!(fs::read(&dir.set_aside()[0]).unwrap(), corrupt);
        }
    }
}

#[test]
fn cr15_first_creation_and_valid_independent_updates_still_work_but_deleted_saved_files_refuse() {
    let dir = Dir::new();
    let handle = StoreHandle::open(dir.path.clone(), PREFIX);
    handle.update_current(|s| s.cloud = Some(cloud())).unwrap();
    let other = StoreHandle::open(dir.path.clone(), PREFIX);
    other
        .update_current(|s| s.auto_activate = Some(true))
        .unwrap();
    handle
        .update_current(|s| assert_eq!(s.auto_activate, Some(true)))
        .unwrap();
    assert_eq!(dir.on_disk().cloud, Some(cloud()));
    // Even an explicitly saved empty file establishes presence. Baseline !=
    // default is not an adequate disappearance guard.
    let empty = Dir::new();
    let mut file = empty.file();
    file.save(&Store::default()).unwrap();
    fs::remove_file(&empty.path).unwrap();
    assert!(matches!(
        file.save(&Store::default()),
        Err(StoreError::Unreadable { .. })
    ));
    assert!(!empty.path.exists());
}

#[test]
fn cr15_terminal_cleanup_is_not_owed_but_real_rollback_and_refusal_recovery_are() {
    let mut owner = fresh("worker");
    owner.reply_with_final_answer = Some(true);
    for may_have_sent in [false, true] {
        for recovery in [
            AutomaticReplyRecovery::FinishTerminal,
            AutomaticReplyRecovery::RestoreUnsent,
            AutomaticReplyRecovery::RequeueRefused,
        ] {
            let mut store = Store::default();
            store.add(owner.clone(), token("at_owner"));
            store.replies = Some(vec![automatic_row(&owner, "42", true)]);
            let attempt = frozen_automatic(&owner, "42", may_have_sent);
            store.automatic_reply_attempts = Some(vec![attempt.clone()]);
            store
                .automatic_reply_releases
                .0
                .push(AutomaticReplyRelease {
                    attempt,
                    visible: false,
                    recovery: recovery.clone(),
                });
            assert_eq!(
                store.owes_automatic_reply(&owner.agent_id),
                recovery != AutomaticReplyRecovery::FinishTerminal
            );
            assert_eq!(
                store.automatic_reply_releases.0.len(),
                1,
                "owed check never consumes cleanup work"
            );
        }
    }
}

#[test]
fn cr15_same_file_quarantine_allows_a_fresh_replacement_without_reviving_other_handles() {
    let dir = Dir::new();
    let mut initial = Store::default();
    let owner = fresh("old-owner");
    initial.add(owner.clone(), token("at_old_owner"));
    dir.write(&initial);
    let mut file = dir.file();
    let (loaded, error) = file.load();
    assert!(error.is_none());
    assert!(loaded
        .registrations
        .iter()
        .any(|r| r.agent_id == owner.agent_id));
    let stale = StoreHandle::open(dir.path.clone(), PREFIX);
    let broken = b"corruption after this exact file instance loaded successfully";
    fs::write(&dir.path, broken).unwrap();
    let (mut replacement, error) = file.load();
    assert_eq!(
        replacement,
        Store::default(),
        "own quarantine explicitly returns an empty replacement"
    );
    assert!(matches!(error, Some(StoreError::SetAside { .. })));
    assert!(!dir.path.exists());
    assert!(stale
        .update_current(|_| panic!("a stale handle must not decide from cache"))
        .is_err());
    assert!(
        !dir.path.exists(),
        "other handle still cannot reconstruct old authority"
    );
    replacement.cloud = Some(cloud());
    file.save(&replacement)
        .expect("the handle that deliberately quarantined may create its fresh replacement");
    assert_eq!(dir.on_disk().cloud, Some(cloud()));
    assert!(
        dir.on_disk().registrations.is_empty(),
        "old bearer/registration not restored"
    );
    stale
        .update_current(|s| {
            assert!(
                s.registrations.is_empty(),
                "valid new authority replaces stale data"
            );
            assert_eq!(s.cloud, Some(cloud()));
        })
        .unwrap();
    assert_eq!(dir.set_aside().len(), 1);
    assert_eq!(fs::read(&dir.set_aside()[0]).unwrap(), broken);
    fs::remove_file(&dir.path).unwrap();
    assert!(
        file.save(&replacement).is_err(),
        "successful replacement restores the presence guard"
    );
    assert!(!dir.path.exists());
}

// Concurrent ownership and completed-history regression controls.
#[test]
fn b609_owned_requires_a_live_reply_while_a_fresh_exact_prequeue_intent_can_synthesize() {
    let mut owner = fresh("b609-live-owner");
    owner.reply_with_final_answer = Some(true);
    let endpoint = Endpoint::Name("alice".into());
    let mut live = Store::default();
    live.add(owner.clone(), token("at_fixture"));
    live.replies = Some(vec![automatic_row(&owner, "b609-live", false)]);
    let claim = |s: &mut Store| {
        s.claim_socket_reply_target(
            &owner.agent_id,
            &endpoint,
            Some("b609-live"),
            Some("b609-live"),
            "b609-key",
            false,
            &owner.agent_id,
        )
    };
    assert_eq!(claim(&mut live), TargetClaim::Claimed);
    assert_eq!(
        claim(&mut live),
        TargetClaim::Owned,
        "live own retry remains authorized"
    );
    let mut orphan = live.clone();
    orphan.replies = None;
    let claims_before = orphan.reply_claims.clone();
    assert_eq!(
        claim(&mut orphan),
        TargetClaim::Gone,
        "a retained own tuple is not a live answer"
    );
    assert!(
        orphan.replies.is_none(),
        "orphan retry cannot fabricate a row"
    );
    assert_eq!(
        orphan.reply_claims, claims_before,
        "outcome-only refusal preserves evidence"
    );
    assert!(!orphan.owes_automatic_reply(&owner.agent_id));

    let mut prequeue = Store::default();
    prequeue.add(owner.clone(), token("at_fixture"));
    prequeue.reply_routes = Some(vec![ReplyRoute {
        agent_id: owner.agent_id.clone(),
        message_id: "b609-prequeue".into(),
        ..ReplyRoute::default()
    }]);
    prequeue.pre_queue_intents = Some(vec![ReplyClaim {
        agent_id: owner.agent_id.clone(),
        message_id: "b609-prequeue".into(),
        owner: "b609-prequeue-key".into(),
        journal_actor_id: Some(owner.agent_id.clone()),
    }]);
    let prequeue_claim = |s: &mut Store| {
        s.claim_socket_reply_target(
            &owner.agent_id,
            &endpoint,
            Some("b609-prequeue"),
            Some("b609-prequeue"),
            "b609-prequeue-key",
            true,
            &owner.agent_id,
        )
    };
    assert!(prequeue.replies.is_none());
    assert_eq!(
        prequeue_claim(&mut prequeue),
        TargetClaim::Claimed,
        "one live exact intent may create its placeholder"
    );
    assert!(prequeue
        .replies
        .iter()
        .flatten()
        .any(|r| r.agent_id == owner.agent_id
            && r.message_id == "b609-prequeue"
            && r.claimed == Some(true)));
    assert_eq!(
        prequeue_claim(&mut prequeue),
        TargetClaim::Owned,
        "the newly live row supports its own retry"
    );
}

#[test]
fn b609_full_merges_preserve_distinct_actor_key_conflicts_and_authorize_neither_tuple() {
    let mut owner = fresh("b609-conflict-owner");
    owner.reply_with_final_answer = Some(true);
    let endpoint = Endpoint::Name("alice".into());
    for tuples in [
        [("same-key", "actor-a"), ("same-key", "actor-b")],
        [("key-a", "same-actor"), ("key-b", "same-actor")],
        [("key-a", "actor-a"), ("key-b", "actor-b")],
    ] {
        let mut base = Store::default();
        base.add(owner.clone(), token("at_fixture"));
        base.replies = Some(vec![automatic_row(&owner, "b609-conflict", false)]);
        let mut persisted = base.clone();
        persisted.reply_claims = Some(
            tuples
                .map(|(key, actor)| ReplyClaim {
                    agent_id: owner.agent_id.clone(),
                    message_id: "b609-conflict".into(),
                    owner: key.into(),
                    journal_actor_id: Some(actor.into()),
                })
                .to_vec(),
        );
        let mut conflicted = Store::decode(&persisted.encode(), PREFIX).unwrap().store;
        conflicted.registrations[0].title = "claim-side independent metadata".into();
        let mut unrelated = base.clone();
        unrelated.auto_activate = Some(true);
        unrelated.record_injected("b609-unrelated-delivery");
        assert_ne!(conflicted, base);
        assert_ne!(unrelated, base);
        assert_ne!(
            conflicted, unrelated,
            "both inputs force the full merge path"
        );
        let mut before_merge = conflicted.clone();
        for (key, actor) in tuples {
            assert_eq!(
                before_merge.claim_socket_reply_target(
                    &owner.agent_id,
                    &endpoint,
                    Some("b609-conflict"),
                    Some("b609-conflict"),
                    key,
                    false,
                    actor,
                ),
                TargetClaim::Taken,
                "decoded conflict is already refused before merge"
            );
        }
        let expected: std::collections::BTreeSet<_> = tuples
            .into_iter()
            .map(|(key, actor)| (key.to_string(), Some(actor.to_string())))
            .collect();
        for reverse in [false, true] {
            let merged = if reverse {
                Store::merged(&base, &unrelated, &conflicted)
            } else {
                Store::merged(&base, &conflicted, &unrelated)
            };
            let mut reopened = Store::decode(&merged.encode(), PREFIX).unwrap().store;
            let actual: std::collections::BTreeSet<_> = reopened
                .reply_claims
                .iter()
                .flatten()
                .filter(|c| c.agent_id == owner.agent_id && c.message_id == "b609-conflict")
                .map(|c| (c.owner.clone(), c.journal_actor_id.clone()))
                .collect();
            assert_eq!(
                actual, expected,
                "reverse={reverse}: no arbitrary winning tuple"
            );
            assert!(!reopened.owes_automatic_reply(&owner.agent_id));
            for (key, actor) in tuples {
                assert_eq!(
                    reopened.claim_socket_reply_target(
                        &owner.agent_id,
                        &endpoint,
                        Some("b609-conflict"),
                        Some("b609-conflict"),
                        key,
                        false,
                        actor,
                    ),
                    TargetClaim::Taken,
                    "reverse={reverse}: conflict cannot become Owned"
                );
            }
            assert_eq!(
                reopened.claim_socket_reply_target(
                    &owner.agent_id,
                    &endpoint,
                    Some("b609-conflict"),
                    Some("b609-conflict"),
                    "third-key",
                    false,
                    "third-actor",
                ),
                TargetClaim::Taken
            );
        }
    }
}

#[test]
fn b609_uncontested_claim_survives_full_merge_directions_and_an_unrelated_stale_save() {
    let mut owner = fresh("b609-uncontested-owner");
    owner.reply_with_final_answer = Some(true);
    let endpoint = Endpoint::Name("alice".into());
    let mut base = Store::default();
    base.add(owner.clone(), token("at_fixture"));
    base.replies = Some(vec![automatic_row(&owner, "b609-uncontested", false)]);
    let claim = |s: &mut Store| {
        s.claim_socket_reply_target(
            &owner.agent_id,
            &endpoint,
            Some("b609-uncontested"),
            Some("b609-uncontested"),
            "only-key",
            false,
            "only-actor",
        )
    };
    let mut claimed = base.clone();
    assert_eq!(claim(&mut claimed), TargetClaim::Claimed);
    claimed.registrations[0].title = "claim-side metadata".into();
    let mut unrelated = base.clone();
    unrelated.auto_activate = Some(true);
    unrelated.record_injected("b609-save-control");
    for reverse in [false, true] {
        let merged = if reverse {
            Store::merged(&base, &unrelated, &claimed)
        } else {
            Store::merged(&base, &claimed, &unrelated)
        };
        let mut reopened = Store::decode(&merged.encode(), PREFIX).unwrap().store;
        assert_eq!(reopened.reply_claims.as_ref().unwrap().len(), 1);
        assert_eq!(
            claim(&mut reopened),
            TargetClaim::Owned,
            "reverse={reverse}: no blanket refusal"
        );
        assert!(!reopened.owes_automatic_reply(&owner.agent_id));
    }
    let dir = Dir::new();
    dir.write(&base);
    let stale = StoreHandle::open(dir.path.clone(), PREFIX);
    let winner = StoreHandle::open(dir.path.clone(), PREFIX);
    assert_eq!(winner.update_current(claim).unwrap(), TargetClaim::Claimed);
    stale
        .update(|s| {
            s.auto_activate = Some(true);
            s.registrations[0].title = "unrelated stale save".into();
        })
        .unwrap();
    let current = StoreHandle::open(dir.path.clone(), PREFIX);
    assert_eq!(current.update_current(claim).unwrap(), TargetClaim::Owned);
    current.read(|s| assert_eq!(s.reply_claims.as_ref().unwrap().len(), 1));
}

#[test]
fn b609_completed_history_deletion_beats_stale_reply_metadata_and_claim_flips_in_both_directions() {
    let mut owner = fresh("b609-pruned-owner");
    owner.reply_with_final_answer = Some(true);
    let endpoint = Endpoint::Name("alice".into());
    for (baseline_claimed, stale_claimed) in
        [(false, false), (false, true), (true, true), (true, false)]
    {
        let mut base = Store::default();
        base.add(owner.clone(), token("at_fixture"));
        base.replies = Some(vec![automatic_row(&owner, "b609-pruned", baseline_claimed)]);
        let mut stale = base.clone();
        let stale_row = &mut stale.replies.as_mut().unwrap()[0];
        stale_row.sender_address = Some("alice@stale-metadata".into());
        stale_row.claimed = stale_claimed.then_some(true);
        let mut completed = base.clone();
        completed.replies.as_mut().unwrap()[0].claimed = Some(true);
        assert!(completed.automatic_reply_attempts.is_none());
        assert!(completed.reply_claims.is_none());
        for n in 0..=REMEMBERED_REPLIES {
            completed.replies.as_mut().unwrap().push(automatic_row(
                &owner,
                &format!("b609-newer-{n}"),
                true,
            ));
        }
        completed.prune_replies();
        assert!(
            !completed
                .replies
                .iter()
                .flatten()
                .any(|r| r.message_id == "b609-pruned"),
            "actual completed-history pruning removed the baseline row"
        );
        assert!(!completed.owes_automatic_reply(&owner.agent_id));
        for reverse in [false, true] {
            let merged = if reverse {
                Store::merged(&base, &completed, &stale)
            } else {
                Store::merged(&base, &stale, &completed)
            };
            let mut reopened = Store::decode(&merged.encode(), PREFIX).unwrap().store;
            assert!(!reopened.replies.iter().flatten().any(|r| r.agent_id == owner.agent_id && r.message_id == "b609-pruned"),
                "baseline={baseline_claimed},stale={stale_claimed},reverse={reverse}: deleted membership wins");
            assert!(
                !reopened.owes_automatic_reply(&owner.agent_id),
                "stale metadata never reopens completed work"
            );
            assert_eq!(
                reopened.claim_socket_reply_target(
                    &owner.agent_id,
                    &endpoint,
                    Some("b609-pruned"),
                    Some("b609-pruned"),
                    "old-operation",
                    false,
                    &owner.agent_id,
                ),
                TargetClaim::Gone,
                "a forgotten original stays recovery-only"
            );
            reopened.prune_replies();
            assert!(!reopened
                .replies
                .iter()
                .flatten()
                .any(|r| r.message_id == "b609-pruned"));
        }
    }
}

#[test]
fn b609_real_releases_remain_eligible_when_both_sides_retain_the_reply() {
    let mut owner = fresh("b609-release-owner");
    owner.reply_with_final_answer = Some(true);
    for both_release in [false, true] {
        let mut base = Store::default();
        base.add(owner.clone(), token("at_fixture"));
        base.replies = Some(vec![automatic_row(&owner, "b609-release", true)]);
        let mut released = base.clone();
        released.replies.as_mut().unwrap()[0].claimed = None;
        released.replies.as_mut().unwrap()[0].sender_address = Some("alice@released".into());
        let mut retained = base.clone();
        retained.replies.as_mut().unwrap()[0].sender_address = Some("alice@other-retained".into());
        if both_release {
            retained.replies.as_mut().unwrap()[0].claimed = None;
        }
        for reverse in [false, true] {
            let merged = if reverse {
                Store::merged(&base, &retained, &released)
            } else {
                Store::merged(&base, &released, &retained)
            };
            let reopened = Store::decode(&merged.encode(), PREFIX).unwrap().store;
            let row = reopened
                .replies
                .iter()
                .flatten()
                .find(|r| r.message_id == "b609-release")
                .expect("both sides kept the row");
            assert_ne!(
                row.claimed,
                Some(true),
                "both_release={both_release},reverse={reverse}: genuine release survives"
            );
            assert!(reopened.owes_automatic_reply(&owner.agent_id));
        }
    }
}

#[test]
fn b609_independent_new_reply_rows_survive_both_full_merge_directions() {
    let mut owner = fresh("b609-independent-owner");
    owner.reply_with_final_answer = Some(true);
    let mut base = Store::default();
    base.add(owner.clone(), token("at_fixture"));
    assert!(base.replies.is_none());
    let mut left = base.clone();
    left.replies = Some(vec![automatic_row(&owner, "b609-new-left", false)]);
    let mut right = base.clone();
    right.replies = Some(vec![automatic_row(&owner, "b609-new-right", false)]);
    for reverse in [false, true] {
        let merged = if reverse {
            Store::merged(&base, &right, &left)
        } else {
            Store::merged(&base, &left, &right)
        };
        let reopened = Store::decode(&merged.encode(), PREFIX).unwrap().store;
        let ids: std::collections::BTreeSet<_> = reopened
            .replies
            .iter()
            .flatten()
            .map(|r| r.message_id.as_str())
            .collect();
        assert_eq!(
            ids,
            std::collections::BTreeSet::from(["b609-new-left", "b609-new-right"]),
            "reverse={reverse}: deletion precedence does not drop new independent work"
        );
        assert!(reopened.owes_automatic_reply(&owner.agent_id));
    }
}

#[test]
fn b609_known_conflict_survives_selective_legacy_omission_until_row_retirement() {
    let owner = fresh("known-conflict");
    let endpoint = Endpoint::Name("alice".into());
    for legacy_actor in [false, true] {
        let mut base = Store::default();
        base.add(owner.clone(), token("at_fixture"));
        base.replies = Some(vec![automatic_row(&owner, "conflicted", true)]);
        let a = ReplyClaim {
            agent_id: owner.agent_id.clone(),
            message_id: "conflicted".into(),
            owner: "key-a".into(),
            journal_actor_id: Some("actor-a".into()),
        };
        let b = ReplyClaim {
            owner: if legacy_actor {
                "key-a".into()
            } else {
                "key-b".into()
            },
            journal_actor_id: if legacy_actor {
                None
            } else {
                Some("actor-b".into())
            },
            ..a.clone()
        };
        base.reply_claims = Some(vec![a.clone(), b.clone()]);
        for fast in [false, true] {
            for reverse in [false, true] {
                let mut ours = base.clone();
                if !fast {
                    ours.registrations[0].title = "unrelated metadata".into();
                }
                let mut theirs = base.clone();
                theirs.auto_activate = Some(true);
                theirs.reply_claims = Some(vec![a.clone()]);
                let mut merged = if reverse {
                    Store::merged(&base, &theirs, &ours)
                } else {
                    Store::merged(&base, &ours, &theirs)
                };
                let claims = merged.reply_claims.as_ref().unwrap();
                assert!(
                    claims.contains(&a) && claims.contains(&b),
                    "fast={fast},reverse={reverse}: no implicit conflict resolution"
                );
                assert_ne!(
                    merged.claim_socket_reply_target(
                        &owner.agent_id,
                        &endpoint,
                        Some("conflicted"),
                        Some("conflicted"),
                        "key-a",
                        false,
                        "actor-a"
                    ),
                    TargetClaim::Owned
                );
                merged.replies = None;
                merged.prune_replies();
                assert!(
                    merged.reply_claims.is_none(),
                    "actual row retirement clears conflict evidence"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_read_probe_excludes_sibling_io_but_counts_explicit_scoped_updates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.json");
    let ours = StoreHandle::open(path.clone(), PREFIX);
    let other = StoreHandle::open(path.clone(), PREFIX);
    let probe = StoreReadProbe::new(&path);
    let (start, started) = tokio::sync::oneshot::channel();
    let (done, finished) = tokio::sync::oneshot::channel();
    let sibling = tokio::spawn(async move {
        started.await.unwrap();
        other
            .update_current(|s| s.registrations.push(fresh("sibling")))
            .unwrap();
        done.send(()).unwrap();
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        probe.observe(async {
            start.send(()).unwrap();
            finished.await.unwrap();
            assert_eq!(
                probe.count(),
                0,
                "same-path sibling I/O is outside the measured future"
            );
            ours.update_current(|s| assert!(s.registrations.iter().any(|r| r.name == "sibling")))
                .unwrap();
            assert_eq!(
                probe.count(),
                1,
                "the scoped update reads and adopts actual sibling state"
            );
            ours.update_current(|_| ()).unwrap();
            assert_eq!(
                probe.count(),
                2,
                "an accidental second synchronous reload stays visible"
            );
        }),
    )
    .await
    .unwrap();
    sibling.await.unwrap();
    ours.update_current(|_| ()).unwrap();
    assert_eq!(probe.count(), 2, "scope ends after observe returns");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_read_probe_nested_scope_restores_outer_and_filters_other_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.json");
    let other_path = dir.path().join("other.json");
    let store = StoreHandle::open(path.clone(), PREFIX);
    let other = StoreHandle::open(other_path, PREFIX);
    let outer = StoreReadProbe::new(&path);
    let inner = StoreReadProbe::new(&path);
    outer
        .observe(async {
            store.update_current(|_| ()).unwrap();
            inner
                .observe(async {
                    tokio::task::yield_now().await;
                    store.update_current(|_| ()).unwrap();
                    other.update_current(|_| ()).unwrap();
                })
                .await;
            assert_eq!(
                (outer.count(), inner.count()),
                (1, 1),
                "inner is an exclusive scoped observation"
            );
            tokio::task::yield_now().await;
            store.update_current(|_| ()).unwrap();
        })
        .await;
    assert_eq!(
        (outer.count(), inner.count()),
        (2, 1),
        "outer scope is restored after inner exit"
    );
}

// 2065: volatile-only success, ordinary-save preservation and a REAL failed write.
#[test]
fn new18_deciding_success_adopts_volatile_changes_but_failed_save_rolls_them_back() {
    let dir = Dir::new();
    let handle = StoreHandle::open(dir.path.clone(), PREFIX);
    let owner = fresh("new18-volatile");
    handle
        .update(|s| s.add(owner.clone(), token("at_fixture")))
        .unwrap();
    let gate = LaunchGate {
        invocation_id: "new18-invocation".into(),
        gate_url: "https://gate.fixture.invalid".into(),
        agent_id: "new18-only-memory-actor".into(),
        token: token("rg_new18_only_memory"),
        gate: GateEnrolment {
            recovery: None,
            expires_at: "2099-01-01T00:00:00Z".into(),
            renew_at: "2098-01-01T00:00:00Z".into(),
        },
    };
    let attempt = frozen_automatic(&owner, "new18-volatile-parent", true);
    let seed = || {
        handle.launch_gates(|g| {
            g.0.insert(owner.name.clone(), gate.clone());
        });
        handle.automatic_reply_releases(|r| {
            r.0.push(AutomaticReplyRelease {
                attempt: attempt.clone(),
                visible: true,
                recovery: AutomaticReplyRecovery::FinishTerminal,
            })
        });
    };
    seed();
    // Settle ordinary first-read migration before measuring a volatile-only
    // decision; migration itself is a real persistent change.
    handle.update_current(|_| ()).unwrap();
    let disk_before = fs::read(&dir.path).unwrap();
    #[cfg(unix)]
    let original_identity = {
        use std::os::unix::fs::MetadataExt;
        let held = fs::File::open(&dir.path).unwrap();
        let identity = (
            held.metadata().unwrap().dev(),
            held.metadata().unwrap().ino(),
        );
        (held, identity)
    };
    let called = std::sync::atomic::AtomicBool::new(false);
    handle
        .update_current(|s| {
            called.store(true, std::sync::atomic::Ordering::SeqCst);
            assert!(s.launch_gates.0.contains_key(&owner.name));
            assert_eq!(s.automatic_reply_releases.0.len(), 1);
            s.launch_gates.0.clear();
            s.automatic_reply_releases.0.clear();
        })
        .unwrap();
    assert!(called.load(std::sync::atomic::Ordering::SeqCst));
    handle.read(|s| {
        assert!(s.launch_gates.0.is_empty());
        assert!(s.automatic_reply_releases.0.is_empty());
    });
    assert_eq!(
        fs::read(&dir.path).unwrap(),
        disk_before,
        "volatile-only success does not rewrite persistent authority"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let after = fs::metadata(&dir.path).unwrap();
        assert_eq!(
            (after.dev(), after.ino()),
            original_identity.1,
            "volatile-only success makes no identical-byte atomic replacement"
        );
    }

    seed();
    handle
        .update(|s| s.registrations[0].title = "ordinary persistent save".into())
        .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let persisted = fs::metadata(&dir.path).unwrap();
        assert_ne!(
            (persisted.dev(), persisted.ino()),
            original_identity.1,
            "real persistent change proves the held-identity witness detects rename"
        );
    }
    handle.read(|s| {
        assert!(s.launch_gates.0.get(&owner.name) == Some(&gate));
        assert_eq!(s.automatic_reply_releases.0[0].attempt, attempt);
    });
    let before_failed_write = fs::read(&dir.path).unwrap();
    handle.fail_writes(true);
    let hit = std::sync::atomic::AtomicBool::new(false);
    let failed = handle.update_current(|s| {
        hit.store(true, std::sync::atomic::Ordering::SeqCst);
        s.launch_gates.0.clear();
        s.automatic_reply_releases.0.clear();
        // Force actual persistence; a volatile-only closure may skip write.
        s.registrations[0].title = "this must fail to persist".into();
    });
    handle.fail_writes(false);
    assert!(hit.load(std::sync::atomic::Ordering::SeqCst));
    assert!(failed.is_err());
    handle.read(|s| {
        assert_eq!(s.registrations[0].title, "ordinary persistent save");
        assert!(s.launch_gates.0.get(&owner.name) == Some(&gate));
        assert_eq!(s.automatic_reply_releases.0.len(), 1);
        assert_eq!(s.automatic_reply_releases.0[0].attempt, attempt);
    });
    assert_eq!(fs::read(&dir.path).unwrap(), before_failed_write);
    handle
        .update_current(|s| {
            s.launch_gates.0.clear();
            s.automatic_reply_releases.0.clear();
            s.registrations[0].title = "successful deciding write".into();
        })
        .unwrap();
    handle.read(|s| {
        assert!(s.launch_gates.0.is_empty());
        assert!(s.automatic_reply_releases.0.is_empty());
    });
    let reopened = StoreHandle::open(dir.path.clone(), PREFIX);
    reopened.read(|s| {
        assert_eq!(s.registrations[0].title, "successful deciding write");
        assert!(s.launch_gates.0.is_empty());
        assert!(s.automatic_reply_releases.0.is_empty());
    });
    let bytes = fs::read_to_string(&dir.path).unwrap();
    assert!(!bytes.contains("rg_new18_only_memory"));
    assert!(!bytes.contains("new18-only-memory-actor"));
    assert!(!bytes.contains("launchGates"));
    assert!(!bytes.contains("automaticReplyReleases"));
}

// 2057: exact owner+parent membership, phase retention and unchanged history cap.
#[test]
fn new18_prune_index_preserves_each_live_identity_without_deduplicating_claims() {
    let mut a = fresh("new18-a");
    a.reply_with_final_answer = Some(true);
    let mut b = fresh("new18-b");
    b.reply_with_final_answer = Some(true);
    let mut s = Store::default();
    s.add(a.clone(), token("at_a_fixture"));
    s.add(b.clone(), token("at_b_fixture"));
    let n = REMEMBERED_REPLIES + 3;
    let mut rows = Vec::new();
    let mut attempts = Vec::new();
    for i in 0..n {
        let parent = format!("new18-pending-{i}");
        rows.push(automatic_row(&a, &parent, true));
        attempts.push(frozen_automatic(&a, &parent, i % 2 == 0));
        rows.push(automatic_row(&a, &format!("new18-completed-{i}"), true));
    }
    rows.push(automatic_row(&a, "shared", true));
    attempts.push(frozen_automatic(&a, "shared", false));
    rows.push(automatic_row(&b, "b-live", true));
    attempts.push(frozen_automatic(&b, "b-live", true));
    // Same parent, different owner: A's row never keeps B's orphan evidence.
    attempts.push(frozen_automatic(&b, "shared", false));
    attempts.push(frozen_automatic(&a, "absent", true));
    s.replies = Some(rows);
    s.automatic_reply_attempts = Some(attempts);
    let claim = |owner: &Registration, parent: &str, key: &str, actor: Option<&str>| ReplyClaim {
        agent_id: owner.agent_id.clone(),
        message_id: parent.into(),
        owner: key.into(),
        journal_actor_id: actor.map(str::to_string),
    };
    s.reply_claims = Some(vec![
        claim(&a, "shared", "one", Some("actor-one")),
        claim(&a, "shared", "two", Some("actor-two")),
        claim(&a, "shared", "legacy", None),
        claim(&b, "b-live", "b-valid", Some("actor-b")),
        claim(&b, "shared", "b-orphan", Some("actor-b")),
        claim(&a, "absent", "absent", Some("actor-a")),
    ]);
    s.prune_replies();
    let kept = s.automatic_reply_attempts.as_ref().unwrap();
    assert_eq!(kept.len(), n + 2);
    assert!(kept.iter().any(|x| x.may_have_sent));
    assert!(kept.iter().any(|x| !x.may_have_sent));
    assert!(!kept
        .iter()
        .any(|x| x.agent_id == b.agent_id && x.message_id == "shared"));
    assert!(!kept.iter().any(|x| x.message_id == "absent"));
    let keys: std::collections::BTreeSet<_> = s
        .reply_claims
        .as_ref()
        .unwrap()
        .iter()
        .map(|x| x.owner.as_str())
        .collect();
    assert_eq!(
        keys,
        std::collections::BTreeSet::from(["one", "two", "legacy", "b-valid"])
    );
    let rows = s.replies.as_ref().unwrap();
    assert_eq!(
        rows.iter()
            .filter(|x| x.message_id.starts_with("new18-completed-"))
            .count(),
        REMEMBERED_REPLIES
    );
    assert!(!rows.iter().any(|x| x.message_id == "new18-completed-0"));
    assert!(!rows.iter().any(|x| x.message_id == "new18-completed-1"));
    assert!(!rows.iter().any(|x| x.message_id == "new18-completed-2"));
}

// 2083: inputs deliberately contain duplicate rows with opposing claim bits.
#[test]
fn new18_reply_reconciliation_indexes_keep_first_match_and_owner_scope() {
    let mut a = fresh("new18-index-a");
    a.reply_with_final_answer = Some(true);
    let mut b = fresh("new18-index-b");
    b.reply_with_final_answer = Some(true);
    // Explicit expected three-way semantics, rather than timing/comparison counts.
    for (base_first, ours_first, theirs_first, expected) in [
        (false, false, true, true),
        (true, false, true, false),
        (false, true, false, true),
    ] {
        let mut base = Store::default();
        base.add(a.clone(), token("at_a"));
        base.add(b.clone(), token("at_b"));
        base.replies = Some(vec![
            automatic_row(&a, "same", base_first),
            automatic_row(&a, "same", !base_first),
            automatic_row(&b, "same", true),
        ]);
        let mut ours = base.clone();
        let mut theirs = base.clone();
        for (side, first, address) in [
            (&mut ours, ours_first, "alice@ours"),
            (&mut theirs, theirs_first, "alice@theirs"),
        ] {
            let rows = side.replies.as_mut().unwrap();
            rows[0].claimed = first.then_some(true);
            rows[1].claimed = (!first).then_some(true);
            rows[0].sender_address = Some(address.into());
        }
        assert_ne!(ours, base);
        assert_ne!(theirs, base);
        let merged = Store::merged(&base, &ours, &theirs);
        let a_row = merged
            .replies
            .as_ref()
            .unwrap()
            .iter()
            .find(|x| x.agent_id == a.agent_id && x.message_id == "same")
            .unwrap();
        assert_eq!(a_row.claimed == Some(true), expected);
        let b_row = merged
            .replies
            .as_ref()
            .unwrap()
            .iter()
            .find(|x| x.agent_id == b.agent_id && x.message_id == "same")
            .unwrap();
        assert_eq!(
            b_row.claimed,
            Some(true),
            "same message id under B is independent"
        );
    }
}

// 2098: no merge path may turn invalid duplicate evidence into synthesis authority.
#[test]
fn new18_duplicate_intents_stay_non_authorizing_through_legacy_dedup_and_known_rekey() {
    let mut owner = fresh("new18-intents");
    owner.agent_id = "old-owner".into();
    owner.reply_with_final_answer = Some(true);
    let endpoint = Endpoint::Name("alice".into());
    let mut base = Store::default();
    base.add(owner.clone(), token("at_fixture"));
    for parent in ["bad-parent", "independent-parent"] {
        base.record_reply_route("old-owner", parent);
    }
    let bad = ReplyClaim {
        agent_id: "old-owner".into(),
        message_id: "bad-parent".into(),
        owner: "bad-key".into(),
        journal_actor_id: Some("immutable-actor".into()),
    };
    let other = ReplyClaim {
        agent_id: "old-owner".into(),
        message_id: "independent-parent".into(),
        owner: "independent-key".into(),
        journal_actor_id: Some("immutable-actor".into()),
    };
    base.pre_queue_intents = Some(vec![bad.clone(), bad, other]);
    let claim = |s: &mut Store, agent: &str, parent: &str, key: &str| {
        s.claim_socket_reply_target(
            agent,
            &endpoint,
            Some(parent),
            Some(parent),
            key,
            true,
            "immutable-actor",
        )
    };
    assert_eq!(
        claim(&mut base.clone(), "old-owner", "bad-parent", "bad-key"),
        TargetClaim::Gone
    );
    for moved in [false, true] {
        for full in [false, true] {
            for reverse in [false, true] {
                let mut ours = base.clone();
                let agent = if moved { "new-owner" } else { "old-owner" };
                if moved {
                    ours.rekey_replies("old-owner", agent);
                    ours.registrations[0].agent_id = agent.into();
                }
                // Model the legacy writer that deduplicates only this invalid tuple.
                let mut seen_bad = false;
                ours.pre_queue_intents.as_mut().unwrap().retain(|x| {
                    if x.message_id != "bad-parent" {
                        return true;
                    }
                    if seen_bad {
                        false
                    } else {
                        seen_bad = true;
                        true
                    }
                });
                let mut theirs = base.clone();
                if full {
                    ours.registrations[0].title = "ours unrelated edit".into();
                    theirs.auto_activate = Some(true);
                }
                let merged = if reverse {
                    Store::merged(&base, &theirs, &ours)
                } else {
                    Store::merged(&base, &ours, &theirs)
                };
                let mut reopened = Store::decode(&merged.encode(), PREFIX).unwrap().store;
                assert_eq!(claim(&mut reopened, agent, "bad-parent", "bad-key"), TargetClaim::Gone,
            "moved={moved},full={full},reverse={reverse}: duplicate-invalid operation cannot authorize");
                assert!(!reopened
                    .replies
                    .iter()
                    .flatten()
                    .any(|x| x.message_id == "bad-parent"));
                assert_eq!(
                    claim(
                        &mut reopened,
                        agent,
                        "independent-parent",
                        "independent-key"
                    ),
                    TargetClaim::Claimed,
                    "an unrelated valid operation is not retired with the duplicate"
                );
                assert_eq!(
                    claim(
                        &mut reopened,
                        agent,
                        "independent-parent",
                        "independent-key"
                    ),
                    TargetClaim::Owned
                );
            }
        }
    }
    // Genuine single intent remains a positive across a known owner move.
    let mut single = base.clone();
    single
        .pre_queue_intents
        .as_mut()
        .unwrap()
        .retain(|x| x.message_id != "bad-parent");
    let mut moved = single.clone();
    moved.rekey_replies("old-owner", "new-owner");
    moved.registrations[0].agent_id = "new-owner".into();
    let mut positive = Store::merged(&single, &moved, &single);
    assert_eq!(
        claim(
            &mut positive,
            "new-owner",
            "independent-parent",
            "independent-key"
        ),
        TargetClaim::Claimed
    );
}

#[test]
fn cr19_known_group_route_never_consumes_or_reserves_a_plain_private_dm() {
    let owner = fresh("cr19-group");
    for kind in [None, Some("unknown"), Some("dm"), Some("thread-reply")] {
        for (channel, eligible) in [(Some("gdm_group"), false), (Some("dmch_pair"), true)] {
            let mut s = Store::default();
            s.add(owner.clone(), token("at_fixture"));
            let mut row = automatic_row(&owner, "42", false);
            row.sender_name = Some("alice".into());
            row.sender_address = Some("alice@desk".into());
            row.channel_id = None; // Partial old row: known group evidence is route-only.
            s.replies = Some(vec![row]);
            s.reply_routes = Some(vec![ReplyRoute {
                agent_id: owner.agent_id.clone(),
                message_id: "42".into(),
                kind: kind.map(str::to_string),
                channel_id: channel.map(str::to_string),
                peer_name: Some("alice".into()),
                peer_address: Some("alice@desk".into()),
                ..Default::default()
            }]);
            for endpoint in [
                Endpoint::Name("alice".into()),
                Endpoint::Address("alice@desk".into()),
            ] {
                assert_eq!(
                    s.socket_reply_parent(&owner.agent_id, &endpoint, None)
                        .is_some(),
                    eligible,
                    "kind={kind:?},channel={channel:?}"
                );
                assert_eq!(
                    s.socket_reply_target(&owner.agent_id, &endpoint, None)
                        .is_some(),
                    eligible
                );
                let mut claimed = s.clone();
                assert_eq!(
                    claimed.claim_socket_reply(&owner.agent_id, &endpoint, None),
                    eligible
                );
                assert_eq!(
                    claimed.replies.as_ref().unwrap()[0].claimed == Some(true),
                    eligible
                );
                let mut reserved = s.clone();
                reserved.automatic_reply_attempts =
                    Some(vec![frozen_automatic(&owner, "42", false)]);
                assert_eq!(
                    reserved.socket_reply_reserved(&owner.agent_id, &endpoint, None),
                    eligible
                );
                assert_eq!(s.socket_reply_parent(&owner.agent_id, &endpoint, Some("42")), Some("42".into()),
                    "explicit parent is still selected; real route authorization is a separate check");
            }
        }
    }
}

#[test]
fn cr19_a_valid_explicit_reload_clears_only_its_old_missing_file_block() {
    for deciding in [false, true] {
        let dir = Dir::new();
        let old = fresh("cr19-old");
        let mut initial = Store::default();
        initial.add(old.clone(), token("at_old"));
        dir.write(&initial);
        let mut file = dir.file();
        assert!(file.load().1.is_none());
        fs::remove_file(&dir.path).unwrap();
        let (missing, error) = file.load();
        assert!(error.is_some());
        assert!(missing.registrations.is_empty());
        assert!(file.save(&initial).is_err());
        let mut called = false;
        assert!(file
            .save_deciding(&initial, |_| {
                called = true;
            })
            .is_err());
        assert!(!called);
        assert!(
            !dir.path.exists(),
            "blocked handle never rebuilds old authority"
        );

        let replacement = fresh("cr19-current");
        let mut authoritative = Store::default();
        authoritative.add(replacement.clone(), token("at_current"));
        dir.write(&authoritative);
        let (mut loaded, error) = file.load();
        assert!(error.is_none());
        assert_eq!(loaded.registrations.len(), 1);
        assert_eq!(loaded.registrations[0].agent_id, replacement.agent_id);
        assert!(!loaded
            .registrations
            .iter()
            .any(|r| r.agent_id == old.agent_id));
        if deciding {
            let (saved, observed) = file
                .save_deciding(&loaded, |s| {
                    assert_eq!(s.registrations[0].agent_id, replacement.agent_id);
                    s.registrations[0].title = "current-after-reload".into();
                    s.registrations[0].agent_id.clone()
                })
                .unwrap();
            assert_eq!(observed, replacement.agent_id);
            loaded = saved;
        } else {
            loaded.registrations[0].title = "current-after-reload".into();
            loaded = file.save(&loaded).unwrap();
        }
        assert_eq!(dir.on_disk().registrations[0].title, "current-after-reload");
        assert_eq!(
            dir.on_disk().registrations[0].agent_id,
            replacement.agent_id
        );
        fs::remove_file(&dir.path).unwrap();
        assert!(
            file.save(&loaded).is_err(),
            "successful reload does not disable presence guard"
        );
        assert!(!dir.path.exists());
    }
}

#[test]
fn cr19_duplicate_reply_first_match_is_independent_of_merge_shortcut() {
    let mut owner = fresh("cr19-first");
    owner.reply_with_final_answer = Some(true);
    let mut other = fresh("cr19-other");
    other.reply_with_final_answer = Some(true);
    for first_claimed in [false, true] {
        let mut base = Store::default();
        base.add(owner.clone(), token("at_first"));
        base.add(other.clone(), token("at_other"));
        let mut first = automatic_row(&owner, "same", first_claimed);
        first.sender_address = Some("first@desk".into());
        let mut duplicate = automatic_row(&owner, "same", !first_claimed);
        duplicate.sender_address = Some("second@desk".into());
        base.replies = Some(vec![first, duplicate, automatic_row(&other, "same", false)]);
        for full in [false, true] {
            for reverse in [false, true] {
                let mut ours = base.clone();
                let mut theirs = base.clone();
                ours.auto_activate = Some(true);
                if full {
                    theirs.auto_activate = Some(false);
                }
                assert_ne!(ours, base);
                assert_eq!(theirs == base, !full);
                let merged = if reverse {
                    Store::merged(&base, &theirs, &ours)
                } else {
                    Store::merged(&base, &ours, &theirs)
                };
                let rows = merged.replies.as_ref().unwrap();
                assert_eq!(rows.len(), 2, "full={full}/reverse={reverse}");
                let kept = rows.iter().find(|r| r.agent_id == owner.agent_id).unwrap();
                assert_eq!(kept.sender_address.as_deref(), Some("first@desk"));
                assert_eq!(kept.claimed == Some(true), first_claimed);
                assert_eq!(merged.owes_automatic_reply(&owner.agent_id), !first_claimed);
                assert!(
                    merged.owes_automatic_reply(&other.agent_id),
                    "same parent under other owner is independent"
                );
            }
        }
    }
}

// Successful quarantine restores fresh authority only for its owning handle.
#[test]
fn cr4_successful_own_quarantine_clears_a_prior_missing_block_only_for_that_handle() {
    for deciding in [false, true] {
        let dir = Dir::new();
        let owner = fresh("cr4-old-owner");
        let mut initial = Store::default();
        initial.add(owner.clone(), token("at_old_fixture"));
        dir.write(&initial);
        let mut own = dir.file();
        let mut other = dir.file();
        assert!(own.load().1.is_none());
        assert!(other.load().1.is_none());
        let stale = StoreHandle::open(dir.path.clone(), PREFIX);
        fs::remove_file(&dir.path).unwrap();
        for _ in 0..2 {
            assert!(matches!(own.load().1, Some(StoreError::Unreadable { .. })));
            assert!(own.blocked.is_some());
            assert!(own
                .observed_present
                .load(std::sync::atomic::Ordering::Relaxed));
            assert!(own.save(&initial).is_err());
            assert!(
                !dir.path.exists(),
                "repeated missing never authorizes stale reconstruction"
            );
        }
        assert!(other.load().1.is_some());
        let broken = b"corrupt bytes after known-file disappearance";
        fs::write(&dir.path, broken).unwrap();
        let (mut empty, error) = own.load();
        assert_eq!(empty, Store::default());
        let aside = match error {
            Some(StoreError::SetAside { aside }) => aside,
            _ => panic!("own successful quarantine returns its explicit fresh store"),
        };
        assert_eq!(fs::read(&aside).unwrap(), broken);
        assert!(!dir.path.exists());
        assert!(own.blocked.is_none());
        assert!(!own
            .observed_present
            .load(std::sync::atomic::Ordering::Relaxed));
        assert!(
            other.blocked.is_some(),
            "other handle's old block was not reset"
        );
        assert!(other.save(&initial).is_err());
        let mut other_called = false;
        assert!(other
            .save_deciding(&initial, |_| {
                other_called = true;
            })
            .is_err());
        assert!(!other_called);
        let mut stale_called = false;
        assert!(stale
            .update_current(|_| {
                stale_called = true;
            })
            .is_err());
        assert!(!stale_called);
        assert!(!dir.path.exists());

        empty.cloud = Some(cloud());
        if deciding {
            own.save_deciding(&empty, |current| {
                assert!(current.registrations.is_empty());
                current.cloud = empty.cloud.clone();
            })
            .unwrap();
        } else {
            own.save(&empty).unwrap();
        }
        assert_eq!(dir.on_disk().cloud, Some(cloud()));
        assert!(
            dir.on_disk().registrations.is_empty(),
            "old credential identity not revived"
        );
        assert!(own
            .observed_present
            .load(std::sync::atomic::Ordering::Relaxed));
        fs::remove_file(&dir.path).unwrap();
        assert!(own.load().1.is_some());
        assert!(own.save(&empty).is_err());
        let mut called = false;
        assert!(own
            .save_deciding(&empty, |_| {
                called = true;
            })
            .is_err());
        assert!(!called);
        assert!(
            !dir.path.exists(),
            "new successful publication reinstates presence guard"
        );
    }
}

#[cfg(unix)]
#[test]
fn cr4_a_real_failed_quarantine_preserves_presence_baseline_and_write_block() {
    use std::os::unix::ffi::OsStrExt;
    let home = tempfile::tempdir().unwrap();
    let c_dir = std::ffi::CString::new(home.path().as_os_str().as_bytes()).unwrap();
    // Read-only filesystem capability query. The source+lock basenames fit;
    // the quarantine suffix then exceeds the same real NAME_MAX bound.
    let bound = unsafe { libc::pathconf(c_dir.as_ptr(), libc::_PC_NAME_MAX) };
    assert!(
        (64..=1024).contains(&bound),
        "fixture needs a finite supported filename limit"
    );
    let name = "q".repeat(bound as usize - ".lock".len());
    let path = home.path().join(&name);
    let mut initial = Store::default();
    let owner = fresh("cr4-known-owner");
    initial.add(owner.clone(), token("at_old_fixture"));
    fs::write(&path, initial.encode()).unwrap();
    let mut file = StoreFile::new(path.clone(), PREFIX);
    assert!(file.load().1.is_none());
    fs::remove_file(&path).unwrap();
    assert!(file.load().1.is_some());
    assert!(file.blocked.is_some());
    let broken = b"real corrupt file whose quarantine destination is over NAME_MAX";
    fs::write(&path, broken).unwrap();
    let (_, error) = file.load();
    assert!(
        matches!(error, Some(StoreError::Unreadable { .. })),
        "actual rename failure is not successful SetAside"
    );
    assert_eq!(
        fs::read(&path).unwrap(),
        broken,
        "failed quarantine never removed corrupt original"
    );
    assert!(file.blocked.is_some());
    assert!(file
        .observed_present
        .load(std::sync::atomic::Ordering::Relaxed));
    assert!(
        file.baseline
            .registrations
            .iter()
            .any(|r| r.agent_id == owner.agent_id),
        "failed quarantine does not claim a fresh empty baseline"
    );
    assert!(file.save(&initial).is_err());
    let mut called = false;
    assert!(file
        .save_deciding(&initial, |_| {
            called = true;
        })
        .is_err());
    assert!(!called);
    assert_eq!(fs::read(&path).unwrap(), broken);
    fs::remove_file(&path).unwrap();
    assert!(file.load().1.is_some());
    assert!(file.save(&initial).is_err());
    assert!(
        !path.exists(),
        "failed-quarantine handle cannot reconstruct after repeated missing"
    );
}

#[test]
fn a_protected_owner_survives_other_handle_cap_and_settlement_checks_the_current_file() {
    let dir = Dir::new();
    let first = StoreHandle::open(dir.path.clone(), PREFIX);
    let mut owner = fresh("protected-cap");
    owner.reply_with_final_answer = Some(true);
    let actor = owner.agent_id.clone();
    let endpoint = Endpoint::Name("alice".into());
    first
        .update_current(|s| {
            s.add(owner.clone(), token("at_protected"));
            s.replies = Some(vec![automatic_row(&owner, "42", false)]);
        })
        .unwrap();
    assert_eq!(
        first
            .update_current(|s| s.claim_socket_reply_target(
                &actor,
                &endpoint,
                None,
                Some("42"),
                "protected-key",
                false,
                &actor,
            ))
            .unwrap(),
        TargetClaim::Claimed
    );
    let other = StoreHandle::open(dir.path.clone(), PREFIX);
    other
        .update_current(|s| {
            let rows = s.replies.as_mut().unwrap();
            for n in 0..REMEMBERED_REPLIES + 8 {
                rows.push(automatic_row(&owner, &format!("done-{n}"), true));
            }
            s.prune_replies();
        })
        .unwrap();
    let current = dir.on_disk();
    assert!(current
        .replies
        .iter()
        .flatten()
        .any(|r| r.message_id == "42"));
    assert_eq!(
        current
            .replies
            .iter()
            .flatten()
            .filter(|r| r.message_id.starts_with("done-"))
            .count(),
        REMEMBERED_REPLIES,
        "only completed history is capped, not protected ownership"
    );
    assert!(first
        .settle_protected_reply_claim(&actor, "42", "protected-key", &actor)
        .unwrap());
    assert!(!first
        .settle_protected_reply_claim(&actor, "42", "protected-key", "other-actor")
        .unwrap());
    for claimed in [None, Some(false)] {
        other
            .update_current(|s| {
                s.replies
                    .as_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|r| r.agent_id == actor && r.message_id == "42")
                    .unwrap()
                    .claimed = claimed;
                s.registrations
                    .iter_mut()
                    .find(|r| r.agent_id == actor)
                    .unwrap()
                    .reply_with_final_answer = Some(false);
                s.prune_replies(); // projected bit/policy-off cannot retire a known protected owner
            })
            .unwrap();
        let mut durable = dir.on_disk();
        assert_eq!(
            durable
                .replies
                .as_ref()
                .unwrap()
                .iter()
                .find(|r| r.agent_id == actor && r.message_id == "42")
                .unwrap()
                .claimed,
            claimed,
            "the real saved projection is unset, not normalized before this check"
        );
        assert_eq!(
            durable.claim_socket_reply_target(
                &actor,
                &endpoint,
                None,
                Some("42"),
                "protected-key",
                false,
                &actor
            ),
            TargetClaim::Owned,
            "same known owner/actor keeps existing Owned semantics independent of bit"
        );
        assert_eq!(
            durable.claim_socket_reply_target(
                &actor,
                &endpoint,
                None,
                Some("42"),
                "other-key",
                false,
                &actor
            ),
            TargetClaim::Taken
        );
        assert_eq!(
            durable.claim_socket_reply_target(
                &actor,
                &endpoint,
                None,
                Some("42"),
                "protected-key",
                false,
                "other-actor"
            ),
            TargetClaim::Taken
        );
        assert!(
            first
                .settle_protected_reply_claim(&actor, "42", "protected-key", &actor)
                .unwrap(),
            "strict durable settlement must not contradict successful exact Owned CAS"
        );
        assert!(!first
            .settle_protected_reply_claim(&actor, "42", "other-key", &actor)
            .unwrap());
        assert!(!first
            .settle_protected_reply_claim(&actor, "42", "protected-key", "other-actor")
            .unwrap());
    }
    other
        .update_current(|s| {
            s.reply_claims = None;
            s.replies
                .as_mut()
                .unwrap()
                .iter_mut()
                .find(|r| r.agent_id == actor && r.message_id == "42")
                .unwrap()
                .claimed = Some(true);
        })
        .unwrap();
    let ownerless = dir.on_disk();
    assert!(ownerless.reply_claims.is_none());
    assert_eq!(
        ownerless
            .replies
            .as_ref()
            .unwrap()
            .iter()
            .find(|r| r.agent_id == actor && r.message_id == "42")
            .unwrap()
            .claimed,
        Some(true)
    );
    assert!(
        !first
            .settle_protected_reply_claim(&actor, "42", "protected-key", &actor)
            .unwrap(),
        "a claimed bit without its known durable owner cannot settle"
    );
    other
        .update_current(|s| {
            s.reply_claims = Some(vec![ReplyClaim {
                agent_id: actor.clone(),
                message_id: "42".into(),
                owner: "protected-key".into(),
                journal_actor_id: Some(actor.clone()),
            }])
        })
        .unwrap();
    assert!(first
        .settle_protected_reply_claim(&actor, "42", "protected-key", &actor)
        .unwrap());
    other
        .update_current(|s| {
            s.reply_claims.as_mut().unwrap().push(ReplyClaim {
                agent_id: actor.clone(),
                message_id: "42".into(),
                owner: "foreign-key".into(),
                journal_actor_id: Some("foreign-actor".into()),
            })
        })
        .unwrap();
    assert!(
        !first
            .settle_protected_reply_claim(&actor, "42", "protected-key", &actor)
            .unwrap(),
        "old cached ownership cannot settle a conflicting durable claim"
    );
    other
        .update_current(|s| {
            s.replies.as_mut().unwrap().retain(|r| r.message_id != "42");
            s.prune_replies();
        })
        .unwrap();
    assert!(
        !first
            .settle_protected_reply_claim(&actor, "42", "protected-key", &actor)
            .unwrap(),
        "explicit durable row retirement is Gone, not stale owned permission"
    );
    let reopened = StoreHandle::open(dir.path.clone(), PREFIX);
    assert!(!reopened
        .settle_protected_reply_claim(&actor, "42", "protected-key", &actor)
        .unwrap());
    fs::write(&dir.path, b"corrupt current protected claim").unwrap();
    assert!(first
        .settle_protected_reply_claim(&actor, "42", "protected-key", &actor)
        .is_err());
}

#[test]
fn owed_scope_index_keeps_exact_parent_integration_exclusion_and_other_owners_separate() {
    for phase in [
        "current",
        "wrong-origin",
        "integration",
        "duplicate-integration",
        "other-owner-integration",
        "unknown-credential",
    ] {
        let mut owner = fresh("owed-index");
        owner.reply_with_final_answer = Some(true);
        owner.integration_channel_id = Some("provider-channel".into());
        let mut store = Store::default();
        store.add(owner.clone(), token("at_fixture"));
        let mut row = automatic_row(&owner, "42", true);
        let mut attempt = frozen_automatic(&owner, "42", false);
        match phase {
            "wrong-origin" => attempt.base_url = "https://old.invalid".into(),
            "integration" => row.channel_id = Some("provider-channel".into()),
            "unknown-credential" => {
                store.tokens.remove(&owner.name);
            }
            _ => {}
        }
        store.replies = Some(vec![row.clone()]);
        if phase == "duplicate-integration" || phase == "other-owner-integration" {
            let mut integration = row.clone();
            integration.channel_id = Some("provider-channel".into());
            if phase == "other-owner-integration" {
                integration.agent_id = "another-owner".into();
            }
            store.replies.as_mut().unwrap().push(integration);
        }
        store.automatic_reply_attempts = Some(vec![attempt.clone()]);
        assert_eq!(
            store.owes_automatic_reply(&owner.agent_id),
            !matches!(
                phase,
                "wrong-origin" | "integration" | "duplicate-integration"
            ),
            "{phase}"
        );
        assert_eq!(
            store.automatic_attempt_scope(&attempt),
            match phase {
                "wrong-origin" | "integration" | "duplicate-integration" =>
                    AutomaticAttemptScope::Replaced,
                "unknown-credential" => AutomaticAttemptScope::Unknown,
                _ => AutomaticAttemptScope::Current,
            }
        );
    }
}

#[test]
fn cr_current_protected_owner_vetoes_owed_work_without_a_claimed_bit() {
    for claimed in [None, Some(false)] {
        for claim_kind in ["none", "other-owner", "exact"] {
            let mut owner = fresh("owed-owner");
            owner.reply_with_final_answer = Some(true);
            let mut s = Store::default();
            s.add(owner.clone(), token("at_fixture"));
            let mut row = crate::relay::spawn::report_back::owed(&owner.agent_id, "42", "alice");
            row.claimed = claimed;
            s.replies = Some(vec![row]);
            if claim_kind != "none" {
                s.reply_claims = Some(vec![ReplyClaim {
                    agent_id: if claim_kind == "exact" {
                        owner.agent_id.clone()
                    } else {
                        "unrelated-owner".into()
                    },
                    message_id: "42".into(),
                    owner: "protected-operation".into(),
                    journal_actor_id: Some(owner.agent_id.clone()),
                }]);
            }
            // Actual deserialize: do not first normalize the redundant row bit.
            let decoded: Store = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
            assert_eq!(decoded.replies.as_ref().unwrap()[0].claimed, claimed);
            assert_eq!(
                decoded.owes_automatic_reply(&owner.agent_id),
                claim_kind != "exact"
            );
            let dir = Dir::new();
            dir.write(&decoded);
            let handle = StoreHandle::open(dir.path.clone(), PREFIX);
            assert_eq!(
                handle.read(|s| s.owes_automatic_reply(&owner.agent_id)),
                claim_kind != "exact"
            );
            handle.update_current(|_| ()).unwrap();
            assert_eq!(
                handle.read(|s| s.owes_automatic_reply(&owner.agent_id)),
                claim_kind != "exact"
            );
        }
    }
}

#[test]
fn b66_unclaimed_integration_rows_do_not_extend_automatic_lifetime() {
    for phase in [
        "integration",
        "ordinary-channel",
        "ordinary-dm",
        "protected",
        "other-owner",
    ] {
        let mut owner = fresh("b66-owed");
        owner.reply_with_final_answer = Some(true);
        owner.integration_channel_id = Some("integration-C".into());
        let mut row = automatic_row(&owner, "parent", false);
        row.channel_id = match phase {
            "integration" | "protected" => Some("integration-C".into()),
            "ordinary-channel" => Some("ordinary-D".into()),
            _ => None,
        };
        if phase == "ordinary-dm" {
            row.destination = Destination::Dm(Payload {
                value: "alice".into(),
            });
        }
        if phase == "other-owner" {
            row.agent_id = "foreign-owner".into();
        }
        let mut store = Store::default();
        store.add(owner.clone(), token("at_fixture"));
        store.replies = Some(vec![row]);
        if phase == "protected" {
            store.reply_claims = Some(vec![ReplyClaim {
                agent_id: owner.agent_id.clone(),
                message_id: "parent".into(),
                owner: "protected-key".into(),
                journal_actor_id: Some("journal".into()),
            }]);
        }
        assert_eq!(
            store.owes_automatic_reply(&owner.agent_id),
            matches!(phase, "ordinary-channel" | "ordinary-dm"),
            "{phase}: actual unclaimed owed predicate"
        );
        if phase == "integration" {
            store.registrations[0].integration_channel_id = Some("retargeted-D".into());
            assert!(
                store.owes_automatic_reply(&owner.agent_id),
                "fresh retarget makes ordinary C work eligible again"
            );
        }
    }
}

#[test]
fn b66_automatic_conflicts_survive_full_fast_and_legacy_subset_merges_without_a_winner() {
    for variant in [
        "different-nonce",
        "same-nonce-different-body",
        "exact-duplicate",
    ] {
        for path in ["full", "ours-fast", "theirs-fast", "legacy-subset"] {
            for reverse in [false, true] {
                let mut owner = fresh("b66-conflicts");
                owner.reply_with_final_answer = Some(true);
                let first = frozen_automatic(&owner, "parent", true);
                let mut second = first.clone();
                if variant == "different-nonce" {
                    second.nonce = "other-nonce".into();
                    second.may_have_sent = false;
                }
                if variant == "same-nonce-different-body" {
                    second.text = "independent frozen body".into();
                    second.request_key = "independent-key".into();
                }
                let mut base = Store::default();
                base.add(owner.clone(), token("at_fixture"));
                base.replies = Some(vec![automatic_row(&owner, "parent", true)]);
                base.automatic_reply_attempts = Some(vec![first.clone(), second.clone()]);
                let mut ours = base.clone();
                let mut theirs = base.clone();
                if path != "ours-fast" {
                    ours.allow_self_registration = Some(false);
                }
                if path != "theirs-fast" {
                    theirs.show_relay_messages = Some(false);
                }
                if path == "legacy-subset" {
                    ours.automatic_reply_attempts = Some(vec![first.clone()]);
                }
                let merged = if reverse {
                    Store::merged(&base, &theirs, &ours)
                } else {
                    Store::merged(&base, &ours, &theirs)
                };
                let list = merged.automatic_reply_attempts.as_ref().unwrap();
                assert_eq!(
                    list.len(),
                    2,
                    "{variant}/{path}/{reverse}: no ambiguous parent becomes unique"
                );
                assert!(list.contains(&first) && list.contains(&second));
                assert!(merged.replies.as_ref().unwrap()[0].claimed == Some(true));
                let mut retired = base.clone();
                retired.replies = None;
                retired.automatic_reply_attempts = None;
                let ended = Store::merged(&base, &retired, &base);
                assert!(
                    ended.replies.is_none() && ended.automatic_reply_attempts.is_none(),
                    "explicit exact row retirement is not resurrected"
                );
            }
        }
    }
    let mut owner = fresh("b66-single");
    owner.reply_with_final_answer = Some(true);
    let false_attempt = frozen_automatic(&owner, "single", false);
    let mut true_attempt = false_attempt.clone();
    true_attempt.may_have_sent = true;
    let mut base = Store::default();
    base.add(owner.clone(), token("at_fixture"));
    base.replies = Some(vec![automatic_row(&owner, "single", true)]);
    base.automatic_reply_attempts = Some(vec![false_attempt]);
    let mut ours = base.clone();
    ours.allow_self_registration = Some(false);
    let mut theirs = base.clone();
    theirs.show_relay_messages = Some(false);
    theirs.automatic_reply_attempts = Some(vec![true_attempt.clone()]);
    assert_eq!(
        Store::merged(&base, &ours, &theirs).automatic_reply_attempts,
        Some(vec![true_attempt]),
        "ordinary single phase advance remains unique"
    );
    theirs.automatic_reply_attempts = None;
    assert!(
        Store::merged(&base, &ours, &theirs)
            .automatic_reply_attempts
            .is_none(),
        "ordinary single terminal cleanup still propagates"
    );
}

#[cfg(unix)]
#[test]
fn b66_actual_handle_full_merge_keeps_conflicting_witnesses_and_strict_settlement_refuses() {
    let dir = Dir::new();
    let mut owner = fresh("b66-durable-conflict");
    owner.reply_with_final_answer = Some(true);
    let first = frozen_automatic(&owner, "parent", true);
    let mut other = first.clone();
    other.nonce = "other-nonce".into();
    other.text = "different possible body".into();
    let mut base = Store::default();
    base.add(owner.clone(), token("at_fixture"));
    base.replies = Some(vec![automatic_row(&owner, "parent", true)]);
    base.automatic_reply_attempts = Some(vec![first.clone(), other.clone()]);
    dir.write(&base);
    let a = StoreHandle::open(dir.path.clone(), PREFIX);
    let b = StoreHandle::open(dir.path.clone(), PREFIX);
    a.update(|s| s.allow_self_registration = Some(false))
        .unwrap();
    b.update(|s| s.show_relay_messages = Some(false)).unwrap();
    assert_eq!(
        dir.on_disk()
            .automatic_reply_attempts
            .as_ref()
            .unwrap()
            .len(),
        2,
        "actual two-handle full merge preserves both possible witnesses"
    );
    assert!(
        !b.settle_automatic_reply_attempt(&first).unwrap(),
        "duplicate ambiguity cannot grant the exact current-file pre-HTTP fence"
    );
    let reopened = StoreHandle::open(dir.path.clone(), PREFIX);
    assert_eq!(
        reopened.read(|s| s.automatic_reply_attempts.as_ref().unwrap().len()),
        2
    );
}

#[test]
fn b66_conflict_restoration_preserves_first_seen_three_witness_order() {
    let mut owner = fresh("b66-ordered-conflicts");
    owner.reply_with_final_answer = Some(true);
    let first = frozen_automatic(&owner, "parent", true);
    let mut second = first.clone();
    second.nonce = "second".into();
    let mut third = first.clone();
    third.nonce = "third".into();
    let expected = vec![first.clone(), second, third];
    let mut base = Store::default();
    base.add(owner.clone(), token("at_fixture"));
    base.replies = Some(vec![automatic_row(&owner, "parent", true)]);
    base.automatic_reply_attempts = Some(expected.clone());
    let mut legacy = base.clone();
    legacy.automatic_reply_attempts = Some(vec![first]);
    legacy.allow_self_registration = Some(false);
    let mut other = base.clone();
    other.show_relay_messages = Some(false);
    for _ in 0..16 {
        for reverse in [false, true] {
            let merged = if reverse {
                Store::merged(&base, &other, &legacy)
            } else {
                Store::merged(&base, &legacy, &other)
            };
            assert_eq!(
                merged.automatic_reply_attempts.as_ref(),
                Some(&expected),
                "all conflicting evidence remains in stable first-seen input order"
            );
        }
    }
}

#[test]
fn duplicate_integration_veto_survives_fast_and_full_merge_without_routing_election() {
    for path in ["ours-fast", "theirs-fast", "full"] {
        for other_owner in [false, true] {
            for claimed in [false, true] {
                let mut owner = fresh("integration-merge");
                owner.reply_with_final_answer = Some(true);
                owner.integration_channel_id = Some("provider-channel".into());
                let mut base = Store::default();
                base.add(owner.clone(), token("at_fixture"));
                let first = automatic_row(&owner, "42", claimed);
                let mut positive = first.clone();
                positive.channel_id = Some("provider-channel".into());
                positive.sender_name = Some("different-secondary-routing-metadata".into());
                if other_owner {
                    positive.agent_id = "other-owner".into();
                }
                base.replies = Some(vec![first.clone(), positive.clone()]);
                let attempt = frozen_automatic(&owner, "42", false);
                if claimed {
                    base.automatic_reply_attempts = Some(vec![attempt.clone()]);
                }
                assert_eq!(base.owes_automatic_reply(&owner.agent_id), other_owner);
                let mut ours = base.clone();
                let mut theirs = base.clone();
                match path {
                    "ours-fast" => theirs.registrations[0].title = "theirs".into(),
                    "theirs-fast" => ours.registrations[0].title = "ours".into(),
                    _ => {
                        ours.registrations[0].title = "ours".into();
                        theirs.registrations[0].missing_since = Some("2026-12-03T00:00:00Z".into());
                    }
                }
                let merged = Store::merged(&base, &ours, &theirs);
                assert_eq!(
                    merged.replies.as_ref().unwrap()[0],
                    first,
                    "{path}: original first routing row is unchanged"
                );
                assert_eq!(
                    merged.owes_automatic_reply(&owner.agent_id),
                    other_owner,
                    "{path}/claimed={claimed}: positive veto remains exact-owner scoped"
                );
                if !other_owner {
                    assert!(
                        merged
                            .reply_channel_evidence
                            .iter()
                            .flatten()
                            .any(|e| e.agent_id == owner.agent_id
                                && e.message_id == "42"
                                && e.channel_id == "provider-channel"),
                        "existing channel fact is retained without a second routable row"
                    );
                    assert_eq!(
                        merged.automatic_attempt_scope(&attempt),
                        AutomaticAttemptScope::Replaced
                    );
                }
                let mut retired = ours.clone();
                retired.replies = None;
                let gone = Store::merged(&base, &retired, &theirs);
                assert!(
                    gone.replies.is_none(),
                    "{path}: no parent resurrected by negative evidence"
                );
            }
        }
    }
}

#[test]
fn n6_channel_facts_survive_retarget_legacy_omission_and_parent_group_pruning() {
    for path in ["ours-fast", "theirs-fast", "full"] {
        for reverse in [false, true] {
            let mut owner = fresh("n6-history");
            owner.reply_with_final_answer = Some(true);
            owner.integration_channel_id = Some("C".into());
            let primary = automatic_row(&owner, "parent", false);
            let mut channel = primary.clone();
            channel.channel_id = Some("C".into());
            channel.sender_name = Some("must-not-be-elected".into());
            let mut base = Store::default();
            base.add(owner.clone(), token("at_fixture"));
            base.replies = Some(vec![primary.clone(), channel]);
            let mut ours = base.clone();
            let mut theirs = base.clone();
            match path {
                "ours-fast" => theirs.allow_self_registration = Some(false),
                "theirs-fast" => ours.allow_self_registration = Some(false),
                _ => {
                    ours.allow_self_registration = Some(false);
                    theirs.show_relay_messages = Some(false);
                }
            }
            let mut merged = if reverse {
                Store::merged(&base, &theirs, &ours)
            } else {
                Store::merged(&base, &ours, &theirs)
            };
            assert_eq!(merged.replies.as_ref().unwrap(), &vec![primary.clone()]);
            assert!(merged.reply_parent_targets_integration(&merged.registrations[0], "parent"));
            let wire = merged.encode();
            assert!(String::from_utf8_lossy(&wire).contains("replyChannelEvidence"));
            let decoded = Store::decode(&wire, PREFIX).unwrap().store;
            assert_eq!(
                decoded.reply_channel_evidence,
                merged.reply_channel_evidence
            );
            merged.registrations[0].integration_channel_id = Some("D".into());
            let mut omitted = merged.clone();
            omitted.reply_channel_evidence = None;
            let after_legacy = Store::merged(&merged, &omitted, &merged);
            assert!(!after_legacy
                .reply_parent_targets_integration(&after_legacy.registrations[0], "parent"));
            assert!(
                after_legacy.owes_automatic_reply(&owner.agent_id),
                "ordinary at D, but history is not routing work"
            );
            let mut back = after_legacy;
            back.registrations[0].integration_channel_id = Some("C".into());
            assert!(back.reply_parent_targets_integration(&back.registrations[0], "parent"));
            assert!(!back.owes_automatic_reply(&owner.agent_id));
            assert_eq!(back.replies.as_ref().unwrap(), &vec![primary.clone()]);
            // Same message under another owner is not evidence for this owner.
            let mut foreign = back.clone();
            foreign.reply_channel_evidence.as_mut().unwrap()[0].agent_id = "foreign".into();
            assert!(!foreign.reply_parent_targets_integration(&foreign.registrations[0], "parent"));
            let mut retired = back.clone();
            retired.replies = None;
            let gone = Store::merged(&back, &retired, &back);
            assert!(gone.replies.is_none() && gone.reply_channel_evidence.is_none());
            let mut orphan = back.clone();
            orphan.replies = None;
            let decoded = Store::decode(&orphan.encode(), PREFIX).unwrap().store;
            assert!(
                decoded.reply_channel_evidence.is_none(),
                "load trims facts without exact parent"
            );
        }
    }
    let legacy = Store::default();
    assert!(!String::from_utf8_lossy(&legacy.encode()).contains("replyChannelEvidence"));
    assert!(Store::decode(&legacy.encode(), PREFIX)
        .unwrap()
        .store
        .reply_channel_evidence
        .is_none());
    let mut owner = fresh("n6-cap");
    owner.reply_with_final_answer = Some(true);
    let mut store = Store::default();
    store.add(owner.clone(), token("at_fixture"));
    let mut rows = Vec::new();
    for i in 0..=REMEMBERED_REPLIES {
        let primary = automatic_row(&owner, &format!("cap-{i}"), true);
        let mut secondary = primary.clone();
        secondary.channel_id = Some("C".into());
        rows.push(primary);
        rows.push(secondary);
    }
    store.replies = Some(rows);
    store.prune_replies();
    assert_eq!(store.replies.as_ref().unwrap().len(), REMEMBERED_REPLIES);
    assert!(
        store
            .replies
            .iter()
            .flatten()
            .all(|r| r.channel_id.is_none()),
        "cap never promotes a secondary fact into a route"
    );
    assert!(!store
        .replies
        .iter()
        .flatten()
        .any(|r| r.message_id == "cap-0"));
    assert!(!store
        .reply_channel_evidence
        .iter()
        .flatten()
        .any(|e| e.message_id == "cap-0"));
    assert_eq!(
        store.reply_channel_evidence.as_ref().unwrap().len(),
        REMEMBERED_REPLIES
    );
}

#[test]
fn n6_unfinished_attempt_retention_and_owed_uniqueness_do_not_depend_on_claimed_projection() {
    for claimed in [false, true] {
        for variant in [
            "unsent",
            "possible",
            "conflicting",
            "foreign-only",
            "unbacked",
        ] {
            let mut owner = fresh("n6-owed");
            owner.reply_with_final_answer = Some(true);
            let mut s = Store::default();
            s.add(owner.clone(), token("at_fixture"));
            s.replies = Some(vec![automatic_row(&owner, "parent", claimed)]);
            let first = frozen_automatic(&owner, "parent", variant == "possible");
            s.automatic_reply_attempts = match variant {
                "unbacked" => None,
                "conflicting" => {
                    let mut second = first.clone();
                    second.nonce = "other".into();
                    second.may_have_sent = true;
                    Some(vec![first.clone(), second])
                }
                "foreign-only" => {
                    let mut foreign = first.clone();
                    foreign.agent_id = "foreign".into();
                    Some(vec![foreign])
                }
                _ => Some(vec![first.clone()]),
            };
            assert_eq!(
                s.owes_automatic_reply(&owner.agent_id),
                variant == "unsent" || (!claimed && matches!(variant, "unbacked" | "foreign-only")),
                "{variant}/{claimed}"
            );
            s.registrations[0].reply_with_final_answer = Some(false);
            let original_attempts = s.automatic_reply_attempts.clone();
            s.prune_replies();
            let should_keep = claimed || matches!(variant, "unsent" | "possible" | "conflicting");
            assert_eq!(
                s.replies.is_some(),
                should_keep,
                "{variant}/{claimed}: final-off retains every actual unfinished witness"
            );
            if matches!(variant, "unsent" | "possible" | "conflicting") {
                assert_eq!(s.automatic_reply_attempts, original_attempts,
                    "every retained conflicting occurrence, including possible-send, survives pruning");
            }
            assert!(!s.owes_automatic_reply(&owner.agent_id));
        }
    }
}

#[test]
fn n6_plain_dm_inference_refuses_positive_channel_even_with_unknown_route() {
    for source in ["route", "row", "fact", "none", "dm"] {
        let owner = fresh("n6-dm");
        let mut s = Store::default();
        s.add(owner.clone(), token("at_fixture"));
        let mut row = automatic_row(&owner, "parent", false);
        if source == "row" {
            row.channel_id = Some("ordinary".into());
        }
        s.replies = Some(vec![row]);
        let route: ReplyRoute=serde_json::from_value(serde_json::json!({"agentID":owner.agent_id,"messageID":"parent","kind":"unknown",
            "channelID":if source=="route" {Some("ordinary")} else if source=="dm" {Some("dmch_fixture")} else {None}})).unwrap();
        s.reply_routes = Some(vec![route]);
        if source == "fact" {
            s.reply_channel_evidence = Some(vec![ReplyChannelEvidence {
                agent_id: owner.agent_id.clone(),
                message_id: "parent".into(),
                channel_id: "ordinary".into(),
            }]);
        }
        assert_eq!(
            s.socket_reply_parent(&owner.agent_id, &Endpoint::Name("alice".into()), None)
                .is_some(),
            matches!(source, "none" | "dm"),
            "{source}"
        );
        assert_eq!(
            s.socket_reply_parent(
                &owner.agent_id,
                &Endpoint::Name("alice".into()),
                Some("parent")
            )
            .as_deref(),
            Some("parent"),
            "explicit parent compatibility"
        );
    }
}

#[test]
fn n6_direct_prune_never_promotes_secondary_claimed_projection_to_parent_lifetime() {
    for primary_claimed in [false, true] {
        let mut owner = fresh("n6-primary-prune");
        owner.reply_with_final_answer = Some(false);
        let mut s = Store::default();
        s.add(owner.clone(), token("at_fixture"));
        let first = automatic_row(&owner, "parent", primary_claimed);
        let mut secondary = first.clone();
        secondary.claimed = (!primary_claimed).then_some(true);
        secondary.channel_id = Some("C".into());
        s.replies = Some(vec![first.clone(), secondary]);
        s.prune_replies();
        assert_eq!(s.replies.is_some(), primary_claimed);
        if primary_claimed {
            assert_eq!(s.replies.as_ref().unwrap(), &vec![first]);
            assert_eq!(s.reply_channel_evidence.as_ref().unwrap().len(), 1);
        } else {
            assert!(s.reply_channel_evidence.is_none());
        }
    }
    for may_have_sent in [false, true] {
        let mut owner = fresh("n6-backed-prune");
        owner.reply_with_final_answer = Some(false);
        let mut s = Store::default();
        s.add(owner.clone(), token("at_fixture"));
        let first = automatic_row(&owner, "parent", false);
        let mut secondary = first.clone();
        secondary.claimed = Some(true);
        secondary.channel_id = Some("C".into());
        let attempt = frozen_automatic(&owner, "parent", may_have_sent);
        s.replies = Some(vec![first.clone(), secondary]);
        s.automatic_reply_attempts = Some(vec![attempt.clone()]);
        s.prune_replies();
        assert_eq!(s.replies, Some(vec![first]));
        assert_eq!(s.automatic_reply_attempts, Some(vec![attempt]));
    }
}

#[test]
fn n6_conflict_occurrences_keep_interleaving_across_legacy_subset_merges() {
    let mut owner = fresh("n6-occurrences");
    owner.reply_with_final_answer = Some(true);
    let first = frozen_automatic(&owner, "parent", true);
    let mut second = first.clone();
    second.nonce = "second".into();
    let mut third = first.clone();
    third.nonce = "third".into();
    let expected = vec![first.clone(), second.clone(), first.clone(), third];
    let mut base = Store::default();
    base.add(owner.clone(), token("at_fixture"));
    base.replies = Some(vec![automatic_row(&owner, "parent", true)]);
    base.automatic_reply_attempts = Some(expected.clone());
    for retained in [
        vec![first.clone()],
        vec![second.clone()],
        vec![first.clone(), first.clone()],
    ] {
        for path in ["ours-fast", "theirs-fast", "full"] {
            let mut legacy = base.clone();
            legacy.automatic_reply_attempts = Some(retained.clone());
            let mut other = base.clone();
            if path == "ours-fast" {
                legacy = base.clone();
                other.automatic_reply_attempts = Some(retained.clone());
            }
            if path == "full" {
                legacy.allow_self_registration = Some(false);
                other.show_relay_messages = Some(false);
            }
            for reverse in [false, true] {
                let merged = if reverse {
                    Store::merged(&base, &other, &legacy)
                } else {
                    Store::merged(&base, &legacy, &other)
                };
                assert_eq!(
                    merged.automatic_reply_attempts.as_ref(),
                    Some(&expected),
                    "{path}/{reverse}: no grouped occurrence reorder"
                );
                assert!(!merged.owes_automatic_reply(&owner.agent_id));
            }
        }
    }
    let mut gone = base.clone();
    gone.replies = None;
    gone.automatic_reply_attempts = None;
    assert!(Store::merged(&base, &gone, &base)
        .automatic_reply_attempts
        .is_none());
}

#[cfg(unix)]
#[test]
fn n6_protected_settlement_checks_exact_route_in_the_current_locked_file() {
    for phase in ["unchanged", "revoked", "changed", "foreign-owner"] {
        let dir = Dir::new();
        let owner = fresh("n6-protected-route");
        let actor = owner.agent_id.clone();
        let mut store = Store::default();
        store.add(owner.clone(), token("at_fixture"));
        store.replies = Some(vec![automatic_row(&owner, "parent", false)]);
        store.reply_claims = Some(vec![ReplyClaim {
            agent_id: actor.clone(),
            message_id: "parent".into(),
            owner: "protected-key".into(),
            journal_actor_id: Some(actor.clone()),
        }]);
        let route = ReplyRoute {
            agent_id: actor.clone(),
            message_id: "parent".into(),
            peer_name: Some("alice".into()),
            peer_id: Some("alice-id".into()),
            kind: Some("dm".into()),
            channel_id: Some("dmch_fixture".into()),
            ..Default::default()
        };
        store.reply_routes = Some(vec![route.clone()]);
        dir.write(&store);
        let claimant = StoreHandle::open(dir.path.clone(), PREFIX);
        assert!(
            claimant
                .settle_protected_reply_claim_on_route(
                    &actor,
                    "parent",
                    "protected-key",
                    &actor,
                    Some(&route),
                    false,
                )
                .unwrap(),
            "initial exact route and known owner, including unclaimed projection"
        );
        let independent = StoreHandle::open(dir.path.clone(), PREFIX);
        independent
            .update_current(|s| match phase {
                "revoked" => s.reply_routes = None,
                "changed" => {
                    s.reply_routes.as_mut().unwrap()[0].channel_id = Some("different".into())
                }
                "foreign-owner" => s.reply_routes.as_mut().unwrap()[0].agent_id = "foreign".into(),
                _ => s.allow_self_registration = Some(false),
            })
            .unwrap();
        assert_eq!(
            claimant
                .settle_protected_reply_claim_on_route(
                    &actor,
                    "parent",
                    "protected-key",
                    &actor,
                    Some(&route),
                    false,
                )
                .unwrap(),
            phase == "unchanged",
            "{phase}: cached claim cannot settle changed route"
        );
        assert!(
            claimant
                .settle_protected_reply_claim(&actor, "parent", "protected-key", &actor)
                .unwrap(),
            "outcome-only ownership settlement is unchanged"
        );
        let reopened = StoreHandle::open(dir.path.clone(), PREFIX);
        assert_eq!(
            reopened.read(|s| s.reply_claims.clone()),
            store.reply_claims,
            "no owner stolen or fabricated"
        );
    }
}

#[test]
fn n6_primary_unclaimed_does_not_enter_completed_cap_and_deletion_beats_metadata_edit() {
    let mut owner = fresh("n6-cap-primary");
    owner.reply_with_final_answer = Some(true);
    let mut s = Store::default();
    s.add(owner.clone(), token("at_fixture"));
    let first = automatic_row(&owner, "pending-primary", false);
    let mut secondary = first.clone();
    secondary.claimed = Some(true);
    secondary.channel_id = Some("C".into());
    let mut rows = vec![first.clone(), secondary];
    for i in 0..=REMEMBERED_REPLIES {
        rows.push(automatic_row(&owner, &format!("completed-{i}"), true));
    }
    s.replies = Some(rows);
    s.prune_replies();
    assert_eq!(
        s.replies.as_ref().unwrap()[0],
        first,
        "secondary claimed cannot turn live primary into completed cap entry"
    );
    assert_eq!(s.replies.as_ref().unwrap().len(), REMEMBERED_REPLIES + 1);
    assert!(s
        .reply_channel_evidence
        .iter()
        .flatten()
        .any(|e| e.agent_id == owner.agent_id
            && e.message_id == "pending-primary"
            && e.channel_id == "C"));
    let mut edited = s.clone();
    edited.replies.as_mut().unwrap()[0].sender_name = Some("new metadata".into());
    let mut retired = s.clone();
    retired
        .replies
        .as_mut()
        .unwrap()
        .retain(|r| r.message_id != "pending-primary");
    for reverse in [false, true] {
        let merged = if reverse {
            Store::merged(&s, &retired, &edited)
        } else {
            Store::merged(&s, &edited, &retired)
        };
        assert!(!merged
            .replies
            .iter()
            .flatten()
            .any(|r| r.message_id == "pending-primary"));
        assert!(!merged
            .reply_channel_evidence
            .iter()
            .flatten()
            .any(|e| e.message_id == "pending-primary"));
    }
}

#[test]
fn n6_singleton_branch_channel_facts_survive_fast_full_and_foreign_owner_merges() {
    for path in ["new-full", "ours-fast", "theirs-fast", "existing-full"] {
        for reverse in [false, true] {
            for foreign in [false, true] {
                let mut owner = fresh("n6-singleton");
                owner.reply_with_final_answer = Some(true);
                owner.integration_channel_id = Some("C".into());
                let primary = automatic_row(&owner, "parent", false);
                let mut positive = primary.clone();
                positive.channel_id = Some("C".into());
                positive.sender_name = Some("independent-positive-sender".into());
                if foreign {
                    positive.agent_id = "foreign-owner".into();
                }
                let mut base = Store::default();
                base.add(owner.clone(), token("at_fixture"));
                if path != "new-full" {
                    base.replies = Some(vec![primary.clone()]);
                }
                let mut ours = base.clone();
                let mut theirs = base.clone();
                if path == "new-full" {
                    ours.replies = Some(vec![primary.clone()]);
                    theirs.replies = Some(vec![positive.clone()]);
                } else if path == "theirs-fast" {
                    ours.replies = Some(vec![positive.clone()]);
                } else {
                    theirs.replies = Some(vec![positive.clone()]);
                    if path == "existing-full" {
                        ours.allow_self_registration = Some(false);
                        theirs.show_relay_messages = Some(false);
                    }
                }
                for input in [&base, &ours, &theirs] {
                    let mut seen = std::collections::HashSet::new();
                    assert!(
                        input
                            .replies
                            .iter()
                            .flatten()
                            .all(|r| seen.insert((r.agent_id.clone(), r.message_id.clone()))),
                        "no input contains duplicate owner/parent rows: {path}/{reverse}/{foreign}"
                    );
                    assert!(
                        input.replies.iter().flatten().count() <= 1,
                        "actual discriminating singleton inputs"
                    );
                }
                let merged = if reverse {
                    Store::merged(&base, &theirs, &ours)
                } else {
                    Store::merged(&base, &ours, &theirs)
                };
                let own: Vec<_> = merged
                    .replies
                    .iter()
                    .flatten()
                    .filter(|r| r.agent_id == owner.agent_id)
                    .collect();
                if foreign && path != "new-full" {
                    // Replacing a baseline owner row with another owner's row
                    // retires the old parent; facts cannot recreate it.
                    assert!(own.is_empty());
                    assert!(!merged
                        .reply_channel_evidence
                        .iter()
                        .flatten()
                        .any(|e| e.agent_id == owner.agent_id));
                    continue;
                }
                assert_eq!(own.len(), 1);
                let expected = if foreign || (path == "new-full" && !reverse) {
                    &primary
                } else {
                    &positive
                };
                assert_eq!(
                    own[0], expected,
                    "the generic first routing row is not replaced by fact restoration"
                );
                assert_eq!(
                    merged.reply_parent_targets_integration(&merged.registrations[0], "parent"),
                    !foreign
                );
                assert_eq!(merged.owes_automatic_reply(&owner.agent_id), foreign);
                if !foreign {
                    assert!(merged
                        .reply_channel_evidence
                        .iter()
                        .flatten()
                        .any(|e| e.agent_id == owner.agent_id
                            && e.message_id == "parent"
                            && e.channel_id == "C"));
                    let mut retargeted = merged.clone();
                    retargeted.registrations[0].integration_channel_id = Some("D".into());
                    assert!(!retargeted
                        .reply_parent_targets_integration(&retargeted.registrations[0], "parent"));
                    retargeted.registrations[0].integration_channel_id = Some("C".into());
                    assert!(retargeted
                        .reply_parent_targets_integration(&retargeted.registrations[0], "parent"));
                }
            }
        }
    }
}

#[test]
fn n10_claim_conflicts_on_any_merge_input_survive_omission_until_parent_retirement() {
    let owner = fresh("n10-conflict");
    let foreign = fresh("n10-foreign");
    let endpoint = Endpoint::Name("alice".into());
    for actor_conflict in [false, true] {
        let mut base = Store::default();
        base.add(owner.clone(), token("at_fixture"));
        base.add(foreign.clone(), token("at_foreign"));
        base.replies = Some(vec![automatic_row(&owner, "parent", true)]);
        let a = ReplyClaim {
            agent_id: owner.agent_id.clone(),
            message_id: "parent".into(),
            owner: "key-a".into(),
            journal_actor_id: Some("actor-a".into()),
        };
        let b = ReplyClaim {
            owner: if actor_conflict { "key-a" } else { "key-b" }.into(),
            journal_actor_id: if actor_conflict {
                None
            } else {
                Some("actor-b".into())
            },
            ..a.clone()
        };
        base.reply_claims = Some(vec![a.clone()]);
        for path in ["fast", "full-omission", "full-title"] {
            for reverse in [false, true] {
                let mut omitted = base.clone();
                if path != "fast" {
                    omitted.reply_claims = None;
                }
                if path == "full-title" {
                    omitted.registrations[0].title = "legacy title".into();
                }
                let mut conflict = base.clone();
                conflict.reply_claims = Some(vec![a.clone(), b.clone()]);
                let merge = |x: &Store, y: &Store| {
                    if reverse {
                        Store::merged(&base, y, x)
                    } else {
                        Store::merged(&base, x, y)
                    }
                };
                let mut merged = merge(&omitted, &conflict);
                let claims = merged.reply_claims.as_ref().unwrap();
                assert!(
                    claims.contains(&a) && claims.contains(&b),
                    "path={path}/reverse={reverse}/actor={actor_conflict}"
                );
                assert_ne!(
                    merged.claim_socket_reply_target(
                        &owner.agent_id,
                        &endpoint,
                        Some("parent"),
                        Some("parent"),
                        "key-b",
                        false,
                        "actor-b"
                    ),
                    TargetClaim::Owned
                );
                assert_ne!(
                    merged.claim_socket_reply_target(
                        &owner.agent_id,
                        &endpoint,
                        Some("parent"),
                        Some("parent"),
                        "key-a",
                        false,
                        "actor-a"
                    ),
                    TargetClaim::Owned
                );
                let mut retired = omitted.clone();
                retired.replies = None;
                let retired_result = merge(&retired, &conflict);
                assert!(
                    retired_result.replies.is_none(),
                    "parent was retired, not revived"
                );
                assert!(
                    retired_result.reply_claims.is_none(),
                    "actual parent retirement removes already-merged witnesses"
                );
                // These hit both early-clone paths: exactly one side is base.
                let fast_retired = merge(&base, &retired);
                assert!(fast_retired.replies.is_none());
                assert!(
                    fast_retired.reply_claims.is_none(),
                    "fast clone retirement removes known-parent claims"
                );
                // Unknown orphan evidence has no recognized parent to retire.
                let mut unknown = conflict.clone();
                unknown.replies = None;
                let mut unknown_baseline = base.clone();
                unknown_baseline.replies = None;
                let unknown_result = if reverse {
                    Store::merged(&unknown_baseline, &unknown, &unknown_baseline)
                } else {
                    Store::merged(&unknown_baseline, &unknown_baseline, &unknown)
                };
                assert!(unknown_result.replies.is_none());
                assert!(
                    unknown_result
                        .reply_claims
                        .as_ref()
                        .is_some_and(|claims| claims.contains(&a) && claims.contains(&b)),
                    "absence on every input is not authority to retire unknown orphan evidence"
                );
                // Same message on another owner and another message on this
                // owner remain live and retain their exact ownership records.
                let mut scoped_base = base.clone();
                scoped_base.replies.as_mut().unwrap().extend([
                    automatic_row(&foreign, "parent", true),
                    automatic_row(&owner, "other-parent", true),
                ]);
                let foreign_claim = ReplyClaim {
                    agent_id: foreign.agent_id.clone(),
                    ..a.clone()
                };
                let other_parent_claim = ReplyClaim {
                    message_id: "other-parent".into(),
                    ..a.clone()
                };
                scoped_base
                    .reply_claims
                    .as_mut()
                    .unwrap()
                    .extend([foreign_claim.clone(), other_parent_claim.clone()]);
                let mut scoped_retired = scoped_base.clone();
                scoped_retired
                    .replies
                    .as_mut()
                    .unwrap()
                    .retain(|r| r.agent_id != owner.agent_id || r.message_id != "parent");
                let mut scoped_conflict = scoped_base.clone();
                scoped_conflict
                    .reply_claims
                    .as_mut()
                    .unwrap()
                    .push(b.clone());
                let scoped = if reverse {
                    Store::merged(&scoped_base, &scoped_conflict, &scoped_retired)
                } else {
                    Store::merged(&scoped_base, &scoped_retired, &scoped_conflict)
                };
                let kept = scoped.reply_claims.as_ref().unwrap();
                assert!(!kept
                    .iter()
                    .any(|c| c.agent_id == owner.agent_id && c.message_id == "parent"));
                assert!(
                    kept.contains(&foreign_claim) && kept.contains(&other_parent_claim),
                    "retirement is exact owner+parent, not actor/key or message alone"
                );
                let mut single = base.clone();
                single.registrations[0].title = "other edit".into();
                if path != "fast" {
                    assert!(
                        merge(&omitted, &single).reply_claims.is_none(),
                        "uncontested omitted claim is not restored"
                    );
                }
                let mut unrelated = base.clone();
                unrelated.reply_claims = Some(vec![ReplyClaim {
                    agent_id: foreign.agent_id.clone(),
                    ..b.clone()
                }]);
                let isolated = merge(&omitted, &unrelated);
                assert!(
                    isolated
                        .reply_claims
                        .iter()
                        .flatten()
                        .all(|c| c.agent_id != owner.agent_id),
                    "foreign owner cannot create a same-parent conflict"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn n10_automatic_store_accessors_yield_runtime_while_the_actual_inner_lock_is_held() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    for settle in [false, true] {
        let dir = Arc::new(Dir::new());
        let handle = Arc::new(StoreHandle::open(dir.path.clone(), PREFIX));
        handle
            .update_current(|s| s.auto_activate = Some(true))
            .unwrap();
        let ticked = Arc::new(AtomicBool::new(false));
        let entered_at_tick = Arc::new(AtomicUsize::new(0));
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let owner = handle.clone();
        let calls = handle.clone();
        let tick = ticked.clone();
        struct Controller(Option<std::thread::JoinHandle<(bool, bool)>>);
        impl Drop for Controller {
            fn drop(&mut self) {
                if let Some(thread) = self.0.take() {
                    let _ = thread.join();
                }
            }
        }
        let fixture = dir.clone();
        let mut controller = Controller(Some(std::thread::spawn(move || {
            let _fixture = fixture;
            let _lock = owner.inner.lock().unwrap();
            let _ = held_tx.send(());
            let until = Instant::now() + Duration::from_secs(3);
            while calls.automatic_lock_waits.load(Ordering::SeqCst) < 2 && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            let both = calls.automatic_lock_waits.load(Ordering::SeqCst) == 2;
            let until = Instant::now() + Duration::from_secs(2);
            while !tick.load(Ordering::SeqCst) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            (both, tick.load(Ordering::SeqCst)) // observations precede releasing the real mutex
        })));
        let acquired = held_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        let mut workers = Vec::new();
        for _ in 0..2 {
            let h = handle.clone();
            let fixture = dir.clone();
            workers.push(tokio::spawn(async move {
                let _fixture = fixture;
                if settle {
                    h.settle_durable().unwrap();
                } else {
                    h.automatic_reply_releases(|_| ());
                }
            }));
        }
        let tick_calls = handle.clone();
        let tick_snapshot = entered_at_tick.clone();
        let tick_deadline = Instant::now() + Duration::from_secs(6);
        let ticker = tokio::spawn(async move {
            while tick_calls.automatic_lock_waits.load(Ordering::SeqCst) < 2
                && Instant::now() < tick_deadline
            {
                tokio::task::yield_now().await;
            }
            if tick_calls.automatic_lock_waits.load(Ordering::SeqCst) != 2 {
                return; // missing real stage is a failed witness, never a hung controller
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
            tick_snapshot.store(
                tick_calls.automatic_lock_waits.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
            ticked.store(true, Ordering::SeqCst);
        });
        let mut outcomes = Vec::new();
        for worker in workers {
            outcomes.push(worker.await);
        }
        let tick_result = ticker.await;
        let witness = controller.0.take().unwrap().join();
        // Assert only after every owned task and the finite controller joined.
        // Each accessor/controller also retains its own fixture Arc on unwind.
        assert!(acquired);
        assert!(outcomes.iter().all(|result| result.is_ok()) && tick_result.is_ok());
        assert_eq!(
            entered_at_tick.load(Ordering::SeqCst),
            2,
            "the timer ran after both actual accessor mutex attempts returned WouldBlock, while the owner still held it"
        );
        let witness = witness.unwrap();
        assert!(witness.0&&witness.1,"settle={settle}: runtime timer must run while both real accessor calls wait: {witness:?}");
    }
}

#[test]
fn n31_current_read_callback_holds_physical_lock_and_refuses_unreadable_disk_without_cache_adoption(
) {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("store.json");
    let handle = StoreHandle::open(path.clone(), PREFIX);
    handle
        .update_current(|s| s.accept_spawns = Some(true))
        .unwrap();
    let other = StoreHandle::open(path.clone(), PREFIX);
    other
        .update_current(|s| s.accept_spawns = Some(false))
        .unwrap();
    let current_bytes = std::fs::read(&path).unwrap();
    let mut lock_path = path.clone().into_os_string();
    lock_path.push(".lock");
    let contender = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(PathBuf::from(lock_path))
        .unwrap();
    let observed = handle.try_read_current(|store| {
        let conflict = match fs2::FileExt::try_lock_exclusive(&contender) {
            Err(error) => error.raw_os_error() == fs2::lock_contended_error().raw_os_error(),
            Ok(()) => {
                let _ = fs2::FileExt::unlock(&contender);
                false
            }
        };
        (store.accept_spawns, conflict)
    });
    let unlocked_after_return = fs2::FileExt::try_lock_exclusive(&contender).is_ok();
    let _ = fs2::FileExt::unlock(&contender);
    let unchanged_bytes = std::fs::read(&path).unwrap() == current_bytes;
    let cached = handle.read(|store| store.accept_spawns);
    // Unlike StoreFile::load, a scoped current read must not quarantine an
    // undecodable file or invoke publication against the last cached row.
    std::fs::write(&path, b"not-json\n").unwrap();
    let called = std::cell::Cell::new(false);
    let refusal = handle.try_read_current(|_| called.set(true));
    let invalid_bytes_preserved = std::fs::read(&path).unwrap() == b"not-json\n";
    std::fs::write(&path, &current_bytes).unwrap();
    drop(contender);

    assert!(matches!(observed, Ok((Some(false), true))));
    assert!(unlocked_after_return && unchanged_bytes);
    assert_eq!(
        cached,
        Some(true),
        "read does not manufacture cached/volatile progress"
    );
    assert!(refusal.is_err() && !called.get() && invalid_bytes_preserved);
}

#[test]
fn n32_pending_exact_requester_cancellation_is_not_owed_and_keeps_cleanup() {
    let mut owner = fresh("cancelled-worker");
    owner.reply_with_final_answer = Some(true);
    let reply = automatic_row(&owner, "42", true);
    let attempt = frozen_automatic(&owner, "42", false);
    let mut store = Store::default();
    store.add(owner.clone(), token("at_owner"));
    store.replies = Some(vec![reply.clone()]);
    store.automatic_reply_attempts = Some(vec![attempt.clone()]);
    assert!(
        store.owes_automatic_reply(&owner.agent_id),
        "known-unsent with no cancellation remains owed"
    );
    let recovery = AutomaticReplyRecovery::CancelRequester(Box::new(AutomaticReplyCancellation {
        reply,
        registration: owner.clone(),
        sender_identity: (
            attempt.sender_agent_id.clone(),
            attempt.invocation_id.clone(),
        ),
    }));
    store
        .automatic_reply_releases
        .0
        .push(AutomaticReplyRelease {
            attempt: attempt.clone(),
            visible: false,
            recovery,
        });
    let releases = |s: &Store| {
        s.automatic_reply_releases
            .0
            .iter()
            .map(|release| {
                (
                    release.attempt.clone(),
                    release.visible,
                    release.recovery.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let saved = releases(&store);
    assert!(!store.owes_automatic_reply(&owner.agent_id));
    assert_eq!(
        releases(&store),
        saved,
        "owed checks never consume retryable cancellation cleanup"
    );
    assert_eq!(
        store.automatic_reply_attempts.as_ref().unwrap(),
        &[attempt.clone()]
    );
    store.automatic_reply_releases.0[0]
        .attempt
        .request_key
        .push_str("-different");
    assert!(
        store.owes_automatic_reply(&owner.agent_id),
        "a different frozen attempt cannot cancel this one"
    );
}

#[test]
fn n32_route_channel_fact_survives_late_completion_and_eviction_without_becoming_a_route() {
    for foreign in [false, true] {
        let mut owner = fresh("route-fact-owner");
        owner.reply_with_final_answer = Some(true);
        let mut store = Store::default();
        store.add(owner.clone(), token("at_fixture"));
        let other = fresh("route-fact-foreign");
        store.add(other.clone(), token("at_other"));
        store.replies = Some(vec![automatic_row(&owner, "parent", false)]);
        let route_owner = if foreign { &other } else { &owner };
        store.record_reply_route(&route_owner.agent_id, "parent");
        assert!(store.owes_automatic_reply(&owner.agent_id));
        store.upsert_reply_route(ReplyRoute {
            agent_id: route_owner.agent_id.clone(),
            message_id: "parent".into(),
            kind: Some("dm".into()),
            channel_id: Some("gdm_team".into()),
            ..Default::default()
        });
        for i in 0..=REMEMBERED_REPLIES {
            store.record_reply_route(&route_owner.agent_id, &format!("new-{i}"));
        }
        assert!(store.reply_route(&route_owner.agent_id, "parent").is_none());
        assert!(store.replies.as_ref().unwrap()[0].channel_id.is_none());
        assert_eq!(
            store.socket_reply_parent(&owner.agent_id, &Endpoint::Name("alice".into()), None),
            foreign.then(|| "parent".to_string())
        );
        assert_eq!(
            store.socket_reply_parent(
                &owner.agent_id,
                &Endpoint::Name("alice".into()),
                Some("parent")
            ),
            Some("parent".into()),
            "channel facts never invent or erase an explicit parent route"
        );
        let facts: Vec<_> = store.reply_channel_evidence.iter().flatten().collect();
        assert_eq!(facts.len(), if foreign { 0 } else { 1 });
        let decoded = Store::decode(&store.encode(), PREFIX).unwrap().store;
        assert_eq!(
            decoded.socket_reply_parent(&owner.agent_id, &Endpoint::Name("alice".into()), None),
            foreign.then(|| "parent".to_string())
        );
        for full in [false, true] {
            let mut legacy = decoded.clone();
            legacy.reply_channel_evidence = None;
            let mut changed = decoded.clone();
            if full {
                legacy.show_relay_messages = Some(false);
                changed.allow_self_registration = Some(false);
            }
            let merged = Store::merged(&decoded, &legacy, &changed);
            assert_eq!(
                merged.socket_reply_parent(&owner.agent_id, &Endpoint::Name("alice".into()), None),
                foreign.then(|| "parent".to_string())
            );
        }
        let mut retired = decoded.clone();
        retired.replies = None;
        let merged = Store::merged(&decoded, &retired, &decoded);
        assert!(merged.replies.is_none() && merged.reply_channel_evidence.is_none());
    }
}

#[test]
fn n32_many_conflicted_parents_preserve_positions_occurrences_and_full_claim_tuples() {
    let mut owner = fresh("many-conflicts");
    owner.reply_with_final_answer = Some(true);
    let mut base = Store::default();
    base.add(owner.clone(), token("at_fixture"));
    let mut attempts = Vec::new();
    let mut claims = Vec::new();
    let mut rows = Vec::new();
    for i in 0..32 {
        let parent = format!("parent-{i}");
        rows.push(automatic_row(&owner, &parent, true));
        let a = frozen_automatic(&owner, &parent, true);
        let mut b = a.clone();
        b.nonce = "B".into();
        let mut c = a.clone();
        c.nonce = "C".into();
        attempts.extend([a.clone(), b, a, c]);
        let first = ReplyClaim {
            agent_id: owner.agent_id.clone(),
            message_id: parent,
            owner: "key".into(),
            journal_actor_id: Some("actor".into()),
        };
        claims.extend([
            first.clone(),
            ReplyClaim {
                journal_actor_id: None,
                ..first
            },
        ]);
    }
    base.replies = Some(rows);
    base.automatic_reply_attempts = Some(attempts.clone());
    base.reply_claims = Some(claims.clone());
    let mut legacy = base.clone();
    legacy.automatic_reply_attempts = Some(attempts.iter().step_by(4).cloned().collect());
    legacy.reply_claims = Some(claims.iter().step_by(2).cloned().collect());
    for full in [false, true] {
        let mut ours = legacy.clone();
        let mut theirs = base.clone();
        if full {
            ours.show_relay_messages = Some(false);
            theirs.allow_self_registration = Some(false);
        }
        let merged = Store::merged(&base, &ours, &theirs);
        assert_eq!(merged.automatic_reply_attempts.as_ref(), Some(&attempts));
        let expected_claims: Vec<_> = claims
            .iter()
            .step_by(2)
            .chain(claims.iter().skip(1).step_by(2))
            .cloned()
            .collect();
        assert_eq!(
            merged.reply_claims.as_ref(),
            Some(&expected_claims),
            "retain existing first-owner positions; append missing witnesses in input order"
        );
        assert!(!merged.owes_automatic_reply(&owner.agent_id));
    }
}

#[cfg(unix)]
#[test]
fn n7_frozen_plain_dm_rechecks_channel_evidence_in_the_claiming_store() {
    for source in ["row", "fact", "route", "kind", "none", "dm", "foreign"] {
        for existing_claim in [false, true] {
            let dir = Dir::new();
            let owner = fresh("n7-frozen-dm");
            let actor = owner.agent_id.clone();
            let endpoint = Endpoint::Name("alice".into());
            let mut initial = Store::default();
            initial.add(owner.clone(), token("at_fixture"));
            initial.replies = Some(vec![automatic_row(&owner, "parent", false)]);
            if source == "foreign" {
                let foreign = fresh("other-actor");
                initial.add(foreign.clone(), token("at_foreign_fixture"));
                initial
                    .replies
                    .as_mut()
                    .unwrap()
                    .push(automatic_row(&foreign, "parent", false));
            }
            dir.write(&initial);
            let claimant = StoreHandle::open(dir.path.clone(), PREFIX);
            let frozen = claimant.read(|s| s.socket_reply_target(&actor, &endpoint, None));
            assert_eq!(frozen.as_deref(), Some("parent"));
            if existing_claim {
                assert_eq!(
                    claimant
                        .update_current(|s| s.claim_socket_reply_target(
                            &actor,
                            &endpoint,
                            None,
                            frozen.as_deref(),
                            "original-key",
                            false,
                            &actor
                        ))
                        .unwrap(),
                    TargetClaim::Claimed
                );
            }
            let independent = StoreHandle::open(dir.path.clone(), PREFIX);
            independent
                .update_current(|s| match source {
                    "row" => s.replies.as_mut().unwrap()[0].channel_id = Some("channel".into()),
                    "fact" | "foreign" => {
                        s.reply_channel_evidence = Some(vec![ReplyChannelEvidence {
                            agent_id: if source == "foreign" {
                                initial
                                    .registrations
                                    .iter()
                                    .find(|r| r.name == "other-actor")
                                    .unwrap()
                                    .agent_id
                                    .clone()
                            } else {
                                actor.clone()
                            },
                            message_id: "parent".into(),
                            channel_id: "channel".into(),
                        }])
                    }
                    "route" | "kind" | "dm" => {
                        s.reply_routes = Some(vec![ReplyRoute {
                            agent_id: actor.clone(),
                            message_id: "parent".into(),
                            kind: Some(
                                if source == "kind" {
                                    "mention"
                                } else {
                                    "unknown"
                                }
                                .into(),
                            ),
                            channel_id: if source == "route" {
                                Some("channel".into())
                            } else if source == "dm" {
                                Some("dmch_fixture".into())
                            } else {
                                None
                            },
                            ..Default::default()
                        }])
                    }
                    _ => (),
                })
                .unwrap();
            let baseline = StoreHandle::open(dir.path.clone(), PREFIX);
            let before = baseline.read(Clone::clone);
            if source == "foreign" {
                let foreign_id = &initial
                    .registrations
                    .iter()
                    .find(|r| r.name == "other-actor")
                    .unwrap()
                    .agent_id;
                assert!(before
                    .reply_channel_evidence
                    .iter()
                    .flatten()
                    .any(|e| e.agent_id == *foreign_id
                        && e.message_id == "parent"
                        && e.channel_id == "channel"));
            }
            let excluded = matches!(source, "row" | "fact" | "route" | "kind");
            let expected = if excluded {
                TargetClaim::Gone
            } else if existing_claim {
                TargetClaim::Owned
            } else {
                TargetClaim::Claimed
            };
            assert_eq!(
                claimant
                    .update_current(|s| s.claim_socket_reply_target(
                        &actor,
                        &endpoint,
                        None,
                        frozen.as_deref(),
                        "original-key",
                        false,
                        &actor
                    ))
                    .unwrap(),
                expected,
                "{source}/{existing_claim}"
            );
            let reopened = StoreHandle::open(dir.path.clone(), PREFIX);
            reopened.read(|s| {
                if excluded {
                    assert_eq!(
                        s.replies, before.replies,
                        "channel veto preserves the complete existing row"
                    );
                    assert_eq!(
                        s.reply_claims, before.reply_claims,
                        "no new owner fabricated"
                    );
                } else {
                    assert_eq!(s.replies.as_ref().unwrap()[0].claimed, Some(true));
                    assert_eq!(s.reply_claims.as_ref().unwrap().len(), 1);
                }
                assert_eq!(s.reply_routes, before.reply_routes);
                assert_eq!(s.reply_channel_evidence, before.reply_channel_evidence);
            });
        }
    }
}

#[cfg(unix)]
#[test]
fn n7_current_noop_preserves_interleaved_parent_witnesses_without_replacing_inode() {
    use std::os::unix::fs::MetadataExt;
    let dir = Dir::new();
    let mut owner = fresh("n7-interleaved");
    owner.reply_with_final_answer = Some(true);
    let mut initial = Store::default();
    initial.add(owner.clone(), token("at_fixture"));
    initial.replies = Some(vec![
        automatic_row(&owner, "P", true),
        automatic_row(&owner, "Q", true),
    ]);
    let a = frozen_automatic(&owner, "P", true);
    let x = frozen_automatic(&owner, "Q", true);
    let mut b = a.clone();
    b.nonce = "second-P-witness".into();
    let expected = vec![a.clone(), x, b, a];
    initial.automatic_reply_attempts = Some(expected.clone());
    dir.write(&initial);
    let handle = StoreHandle::open(dir.path.clone(), PREFIX);
    let before = fs::read(&dir.path).unwrap();
    let inode = fs::metadata(&dir.path).unwrap().ino();
    handle.update_current(|_| ()).unwrap();
    let after = StoreHandle::open(dir.path.clone(), PREFIX);
    assert_eq!(
        after.read(|s| s.automatic_reply_attempts.clone()),
        Some(expected)
    );
    assert_eq!(fs::read(&dir.path).unwrap(), before);
    assert_eq!(fs::metadata(&dir.path).unwrap().ino(), inode);
}

#[test]
fn n35_decode_preserves_exact_owned_legacy_rows_without_resurrecting_absent_rows() {
    for phase in [
        "owned",
        "false-bit",
        "no-claim",
        "legacy-claim",
        "foreign-parent",
        "foreign-owner",
        "public-route",
        "no-peer",
        "absent",
    ] {
        let owner = fresh("n35-legacy-owner");
        let actor = owner.agent_id.clone();
        let mut store = Store::default();
        store.add(owner.clone(), token("fixture"));
        let mut row = automatic_row(&owner, "parent", false);
        row.routing_version = None;
        row.claimed = (phase == "false-bit").then_some(false);
        store.replies = (phase != "absent").then(|| vec![row.clone()]);
        let claim = ReplyClaim {
            agent_id: if phase == "foreign-owner" {
                "other-owner".into()
            } else {
                actor.clone()
            },
            message_id: if phase == "foreign-parent" {
                "other-parent".into()
            } else {
                "parent".into()
            },
            owner: "original-key".into(),
            journal_actor_id: (phase != "legacy-claim").then(|| actor.clone()),
        };
        store.reply_claims = (phase != "no-claim").then(|| vec![claim]);
        store.reply_routes = Some(vec![ReplyRoute {
            agent_id: actor.clone(),
            message_id: "parent".into(),
            kind: Some("dm".into()),
            peer_id: (phase != "no-peer").then(|| "exact-peer".into()),
            channel_id: Some(
                if phase == "public-route" {
                    "channel"
                } else {
                    "dmch_fixture"
                }
                .into(),
            ),
            ..Default::default()
        }]);
        let expected_claims = store.reply_claims.clone();
        let expected_routes = store.reply_routes.clone();
        let decoded = Store::decode(&store.encode(), PREFIX).unwrap().store;
        let expected = matches!(phase, "owned" | "false-bit").then(|| vec![row.clone()]);
        assert_eq!(
            decoded.replies, expected,
            "{phase}: only exact owned existing rows survive"
        );
        assert_eq!(decoded.reply_claims, expected_claims);
        assert_eq!(decoded.reply_routes, expected_routes);
        let dir = Dir::new();
        dir.write(&store);
        let reopened = StoreHandle::open(dir.path.clone(), PREFIX);
        assert_eq!(
            reopened.read(|s| s.replies.clone()),
            expected,
            "{phase}: real handle decode"
        );
    }
}

#[test]
fn n35_unsettled_release_memos_reserve_only_their_exact_owner_and_parent() {
    let owner = fresh("n35-memo-owner");
    let actor = owner.agent_id.clone();
    let row = automatic_row(&owner, "parent", false);
    let attempt = AutomaticReplyAttempt {
        agent_id: actor.clone(),
        message_id: "parent".into(),
        nonce: "nonce".into(),
        sender_agent_id: actor.clone(),
        invocation_id: None,
        base_url: owner.base_url.clone(),
        target: owner.target.clone(),
        destination: row.destination.clone(),
        text: "frozen".into(),
        request_key: "original-key".into(),
        may_have_sent: false,
    };
    let cancelled = AutomaticReplyRecovery::CancelRequester(Box::new(AutomaticReplyCancellation {
        reply: row.clone(),
        registration: owner.clone(),
        sender_identity: (actor.clone(), None),
    }));
    for recovery in [
        AutomaticReplyRecovery::RestoreUnsent,
        AutomaticReplyRecovery::RequeueRefused,
        AutomaticReplyRecovery::FinishTerminal,
        cancelled,
    ] {
        let mut store = Store::default();
        store.add(owner.clone(), token("fixture"));
        store.replies = Some(vec![row.clone()]);
        store
            .automatic_reply_releases
            .0
            .push(AutomaticReplyRelease {
                attempt: attempt.clone(),
                visible: false,
                recovery,
            });
        assert!(
            store.automatic_reply_attempts.is_none(),
            "attempt absence is not release completion"
        );
        assert!(store.socket_reply_reserved(
            &actor,
            &Endpoint::Name("alice".into()),
            Some("parent")
        ));
        assert!(store.automatic_reply_reserved_for_parent(&actor, Some("parent")));
        assert!(!store.automatic_reply_reserved_for_parent("foreign-owner", Some("parent")));
        assert!(!store.automatic_reply_reserved_for_parent(&actor, Some("foreign-parent")));
        store.automatic_reply_releases.0.clear();
        assert!(!store.automatic_reply_reserved_for_parent(&actor, Some("parent")));
    }
}

#[test]
fn n35_cancellable_current_update_settles_before_actual_mutex_or_flock_unlock() {
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};
    for memory in [true, false] {
        let dir = Dir::new();
        let owner = fresh("cancellable-current-owner");
        let mut initial = Store::default();
        initial.add(owner, token("fixture"));
        dir.write(&initial);
        let handle = Arc::new(StoreHandle::open(dir.path.clone(), PREFIX));
        let original_bytes = fs::read(&dir.path).unwrap();
        // Open applies normal decode/migration state (for example the desktop
        // sync source ID). Cancellation must preserve that actual starting
        // memory, as well as the separately captured complete on-disk bytes.
        let original_memory = handle.read(Clone::clone);
        let memory_lock = memory.then(|| handle.inner.lock().unwrap());
        let mut lock_path = dir.path.clone().into_os_string();
        lock_path.push(".lock");
        let file_lock = (!memory).then(|| {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(PathBuf::from(lock_path))
                .unwrap();
            fs2::FileExt::lock_exclusive(&file).unwrap();
            file
        });
        let cancelled = Arc::new(AtomicBool::new(false));
        // First predicate exit wins: a late controller cannot relabel a
        // failsafe completion as caller cancellation after the fact.
        let exit_cause = Arc::new(AtomicUsize::new(0));
        let polls = Arc::new(AtomicUsize::new(0));
        let callbacks = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = {
            let handle = handle.clone();
            let cancelled = cancelled.clone();
            let exit_cause = exit_cause.clone();
            let polls = polls.clone();
            let callbacks = callbacks.clone();
            std::thread::spawn(move || {
                let failsafe = Instant::now() + Duration::from_secs(3);
                let result = handle.update_current_while(
                    || {
                        polls.fetch_add(1, Ordering::SeqCst);
                        let cause = if cancelled.load(Ordering::SeqCst) {
                            1
                        } else if Instant::now() >= failsafe {
                            2
                        } else {
                            0
                        };
                        if cause != 0 {
                            let _ = exit_cause.compare_exchange(
                                0,
                                cause,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            );
                        }
                        cause == 0
                    },
                    |s| {
                        callbacks.fetch_add(1, Ordering::SeqCst);
                        s.registrations[0].title = "must not run".into();
                        17
                    },
                );
                let _ = tx.send(result);
            })
        };
        // Repeated predicates while a real lock is held distinguish acquisition
        // polling from merely cancelling before this worker starts.
        let until = Instant::now() + Duration::from_secs(2);
        while polls.load(Ordering::SeqCst) < 8 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        let contended = polls.load(Ordering::SeqCst) >= 8;
        cancelled.store(true, Ordering::SeqCst);
        let before_unlock = rx.recv_timeout(Duration::from_secs(1));
        let unchanged_while_held = fs::read(&dir.path).ok().as_ref() == Some(&original_bytes);
        // Cleanup always precedes assertions, including the old blocking
        // implementation's failure to answer before this release.
        drop(memory_lock);
        drop(file_lock);
        let joined = worker.join();
        assert!(joined.is_ok(), "owned lock waiter joined");
        assert!(
            contended,
            "actual acquisition was contended: memory={memory}"
        );
        assert!(
            matches!(before_unlock, Ok(Ok(None))),
            "cancelled before unlock: memory={memory}"
        );
        assert_eq!(exit_cause.load(Ordering::SeqCst), 1,
            "only actual caller cancellation, never the safety timeout, satisfies this witness: memory={memory}");
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        assert!(unchanged_while_held);
        assert_eq!(fs::read(&dir.path).unwrap(), original_bytes);
        assert_eq!(handle.read(Clone::clone), original_memory);
        assert_eq!(
            handle
                .update_current_while(
                    || true,
                    |s| {
                        s.registrations[0].title = "positive saved".into();
                        17
                    }
                )
                .unwrap(),
            Some(17)
        );
        assert_eq!(
            StoreHandle::open(dir.path.clone(), PREFIX).read(|s| s.registrations[0].title.clone()),
            "positive saved"
        );
    }
}

#[tokio::test]
async fn n35_actual_core_claim_checks_explicit_intent_and_live_target_before_admission() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    for phase in [
        "explicit-intent",
        "target-removed",
        "retiring-alias",
        "same-target-without-alias",
        "positive",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (core, _push) = crate::relay::daemon::lifecycle_probe::core(
            temp.path(),
            crate::relay::daemon::Plugins::default(),
        );
        let mut captured = fresh("current-claim-owner");
        captured.reply_with_final_answer = Some(false);
        if matches!(phase, "retiring-alias" | "same-target-without-alias") {
            captured.name = "old-name".into();
            captured.agent_id = "old-actor".into();
        }
        let mut canonical = captured.clone();
        if matches!(phase, "retiring-alias" | "same-target-without-alias") {
            canonical.name = "new-name".into();
            canonical.agent_id = "new-actor".into();
        }
        if phase == "retiring-alias" {
            canonical.retired_aliases = Some(vec![RetiredAlias {
                alias: AgentAlias {
                    name: captured.name.clone(),
                    agent_id: captured.agent_id.clone(),
                    token: token("retiring-alias-fixture"),
                    registered_at: captured.registered_at.clone(),
                    gate: None,
                },
                retired_at: iso8601_now(),
            }]);
        }
        core.store
            .update_current(|s| {
                s.add(canonical.clone(), token("fixture"));
                if phase == "explicit-intent" {
                    s.reply_routes = Some(vec![ReplyRoute {
                        agent_id: canonical.agent_id.clone(),
                        message_id: "parent".into(),
                        kind: Some("dm".into()),
                        peer_id: Some("exact-peer".into()),
                        channel_id: Some("dmch_fixture".into()),
                        ..Default::default()
                    }]);
                    s.pre_queue_intents = Some(vec![ReplyClaim {
                        agent_id: canonical.agent_id.clone(),
                        message_id: "parent".into(),
                        owner: "original-protected-key".into(),
                        journal_actor_id: None,
                    }]);
                }
            })
            .unwrap();
        let before = core.store.read(|s| s.clone());
        if phase == "retiring-alias" {
            let holder = before
                .registration_answering(&captured.name)
                .expect("real saved alias holder");
            assert_eq!(holder.name, canonical.name);
            assert!(holder
                .retired()
                .any(|a| a.name == captured.name && a.agent_id == captured.agent_id));
            assert!(
                before.credential_named(&captured.name).is_some(),
                "saved alias has its real credential view"
            );
        } else if phase == "same-target-without-alias" {
            assert!(
                before.registration_answering(&captured.name).is_none(),
                "same-target replacement has no saved captured-name lineage"
            );
        }
        let selector_absent = before
            .socket_reply_target(
                &canonical.agent_id,
                &Endpoint::Name("peer".into()),
                Some("parent"),
            )
            .is_none();
        if phase == "target-removed" {
            // Keep the live registration in the Core handle's cache while
            // another handle removes it from the actual current file.
            let independent = StoreHandle::open(core.store.path(), &core.machine_prefix);
            independent
                .update_current(|s| s.remove(&canonical.name))
                .unwrap();
            assert!(core
                .store
                .read(|s| s.registration_named(&canonical.name).is_some()));
        }
        let admitted = AtomicUsize::new(0);
        let result = core.claim_socket_reply_for_waiting_request(
            &captured,
            &Endpoint::Name("peer".into()),
            Some("parent"),
            None,
            || true,
            || {
                admitted.fetch_add(1, Ordering::SeqCst);
                true
            },
        );
        let after = core.store.read(|s| s.clone());
        core.stop().await;
        if matches!(
            phase,
            "explicit-intent" | "target-removed" | "same-target-without-alias"
        ) {
            assert!(
                matches!(result, Err(ref e) if e.data.kind == crate::relay::protocol::ErrorKind::Conflict),
                "{phase}: fresh refusal"
            );
            assert_eq!(
                admitted.load(Ordering::SeqCst),
                0,
                "{phase}: no admission callback"
            );
            if phase == "target-removed" {
                let mut expected = before.clone();
                expected.remove(&canonical.name);
                assert_eq!(
                    after, expected,
                    "fresh refusal preserves the independently removed Store"
                );
            } else {
                assert_eq!(after, before, "{phase}: full Store unchanged");
            }
            assert!(
                selector_absent,
                "explicit parent must veto even when selector is absent"
            );
        } else {
            assert!(
                matches!(result, Ok(true)),
                "{phase}: live canonical target admits"
            );
            assert_eq!(admitted.load(Ordering::SeqCst), 1);
        }
    }
}

#[cfg(unix)]
#[test]
fn current_implicit_dm_settlement_keeps_late_nonprivate_evidence_and_recovery_owner() {
    for kind in ["channel", "mention", "message"] {
        let dir = Dir::new();
        let owner = fresh("strict-private-parent");
        let actor = owner.agent_id.clone();
        let mut store = Store::default();
        store.add(owner.clone(), token("at_fixture"));
        store.replies = Some(vec![automatic_row(&owner, "parent", false)]);
        store.reply_claims = Some(vec![ReplyClaim {
            agent_id: actor.clone(),
            message_id: "parent".into(),
            owner: "protected-key".into(),
            journal_actor_id: Some(actor.clone()),
        }]);
        dir.write(&store);
        let claimant = StoreHandle::open(dir.path.clone(), PREFIX);
        assert!(claimant
            .settle_protected_reply_claim_on_route(
                &actor,
                "parent",
                "protected-key",
                &actor,
                None,
                true
            )
            .unwrap());
        let independent = StoreHandle::open(dir.path.clone(), PREFIX);
        independent
            .update_current(|s| {
                s.reply_routes = Some(vec![ReplyRoute {
                    agent_id: actor.clone(),
                    message_id: "parent".into(),
                    kind: Some(kind.into()),
                    ..Default::default()
                }]);
            })
            .unwrap();
        assert!(
            !claimant
                .settle_protected_reply_claim_on_route(
                    &actor,
                    "parent",
                    "protected-key",
                    &actor,
                    None,
                    true
                )
                .unwrap(),
            "{kind}: initial implicit DM cannot settle channel work"
        );
        assert!(
            claimant
                .settle_protected_reply_claim(&actor, "parent", "protected-key", &actor)
                .unwrap(),
            "exact outcome-only recovery remains possible"
        );
        let reopened = StoreHandle::open(dir.path.clone(), PREFIX);
        assert_eq!(
            reopened.read(|s| s.reply_claims.clone()),
            store.reply_claims,
            "no ownership evidence was erased"
        );
    }
}

#[test]
fn kind_only_nonprivate_parent_fact_survives_route_eviction_without_creating_a_route() {
    use crate::relay::links::Endpoint;
    for kind in ["channel", "mention", "message"] {
        let mut owner = fresh("kind-only-parent");
        owner.integration_channel_id = Some("configured-integration-channel".into());
        let mut store = Store::default();
        let actor = owner.agent_id.clone();
        store.add(owner.clone(), token("at_fixture"));
        let mut row = automatic_row(&owner, "parent", false);
        row.sender_name = Some("alice".into());
        row.channel_id = None;
        store.replies = Some(vec![row]);
        assert_eq!(
            store.socket_reply_parent(&actor, &Endpoint::Name("alice".into()), None),
            Some("parent".into()),
            "unknown remains conservative"
        );
        store.reply_routes = Some(vec![ReplyRoute {
            agent_id: actor.clone(),
            message_id: "parent".into(),
            kind: Some(kind.into()),
            ..Default::default()
        }]);
        store.remember_reply_channel_evidence(&[]);
        store.reply_routes = None;
        let decoded: Store = serde_json::from_value(serde_json::to_value(&store).unwrap()).unwrap();
        assert!(
            decoded
                .socket_reply_parent(&actor, &Endpoint::Name("alice".into()), None)
                .is_none(),
            "{kind}: private DM cannot consume channel answer after eviction"
        );
        assert!(
            decoded.reply_route(&actor, "parent").is_none(),
            "non-routable fact grants no destination"
        );
        assert_eq!(
            owner.integration_channel_id.as_deref(),
            Some("configured-integration-channel")
        );
        assert!(
            !decoded.reply_parent_targets_integration(&owner, "parent"),
            "{kind}: kind-only marker cannot authorize a real integration"
        );
        let mut matching = decoded.clone();
        matching.reply_routes = Some(vec![ReplyRoute {
            agent_id: actor.clone(),
            message_id: "parent".into(),
            kind: Some(kind.into()),
            channel_id: owner.integration_channel_id.clone(),
            ..Default::default()
        }]);
        matching.remember_reply_channel_evidence(&[]);
        matching.reply_routes = None;
        assert!(
            matching.reply_parent_targets_integration(&owner, "parent"),
            "actual exact channel evidence veto remains effective"
        );
    }
}

#[test]
fn n41_channel_kind_markers_never_match_an_empty_integration_identifier() {
    use crate::relay::links::Endpoint;
    for integration in [None, Some(""), Some("integration-C")] {
        for evidence in [None, Some("integration-C"), Some("integration-D")] {
            for row_channel in [None, Some(""), Some("integration-C")] {
                let mut owner = fresh("n41-integration-marker-owner");
                owner.integration_channel_id = integration.map(str::to_string);
                let actor = owner.agent_id.clone();
                let mut s = Store::default();
                s.add(owner.clone(), token("fixture"));
                let mut reply = automatic_row(&owner, "parent", false);
                reply.channel_id = row_channel.map(str::to_string);
                s.replies = Some(vec![reply.clone()]);
                s.reply_routes = Some(vec![ReplyRoute {
                    agent_id: actor.clone(),
                    message_id: "parent".into(),
                    kind: Some("mention".into()),
                    channel_id: evidence.map(str::to_string),
                    ..Default::default()
                }]);
                s.remember_reply_channel_evidence(&[]);
                s.reply_routes = None;
                let decoded: Store =
                    serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
                let integration_match = integration == Some("integration-C")
                    && (evidence == Some("integration-C") || row_channel == Some("integration-C"));
                assert_eq!(
                    reply.targets_integration(&owner),
                    integration == Some("integration-C") && row_channel == Some("integration-C")
                );
                assert_eq!(
                    decoded.reply_parent_targets_integration(&owner, "parent"),
                    integration_match
                );
                assert_eq!(decoded.owes_automatic_reply(&actor),!integration_match,
                    "integration={integration:?} fact={evidence:?} row={row_channel:?}: grace matches exact nonempty integration evidence");
                assert!(
                    decoded
                        .socket_reply_parent(&actor, &Endpoint::Name("alice".into()), None)
                        .is_none(),
                    "kind-only empty marker still vetoes private-DM route inference"
                );
                assert!(
                    decoded.reply_route(&actor, "parent").is_none(),
                    "classification never invents a route"
                );
            }
        }
    }
}

#[test]
fn n42_cancellable_readonly_history_settles_before_actual_mutex_or_flock_unlock() {
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};
    for memory in [true, false] {
        let dir = Dir::new();
        let owner = fresh("cancellable-current-owner");
        let mut initial = Store::default();
        initial.add(owner, token("fixture"));
        dir.write(&initial);
        let handle = Arc::new(StoreHandle::open(dir.path.clone(), PREFIX));
        let original_bytes = fs::read(&dir.path).unwrap();
        // Open applies normal decode/migration state (for example the desktop
        // sync source ID). Cancellation must preserve that actual starting
        // memory, as well as the separately captured complete on-disk bytes.
        let original_memory = handle.read(Clone::clone);
        let memory_lock = memory.then(|| handle.inner.lock().unwrap());
        let mut lock_path = dir.path.clone().into_os_string();
        lock_path.push(".lock");
        let file_lock = (!memory).then(|| {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(PathBuf::from(lock_path))
                .unwrap();
            fs2::FileExt::lock_exclusive(&file).unwrap();
            file
        });
        let cancelled = Arc::new(AtomicBool::new(false));
        // First predicate exit wins: a late controller cannot relabel a
        // failsafe completion as caller cancellation after the fact.
        let exit_cause = Arc::new(AtomicUsize::new(0));
        let polls = Arc::new(AtomicUsize::new(0));
        let callbacks = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = {
            let handle = handle.clone();
            let cancelled = cancelled.clone();
            let exit_cause = exit_cause.clone();
            let polls = polls.clone();
            let callbacks = callbacks.clone();
            std::thread::spawn(move || {
                let failsafe = Instant::now() + Duration::from_secs(3);
                let result = handle.read_current_while(
                    || {
                        polls.fetch_add(1, Ordering::SeqCst);
                        let cause = if cancelled.load(Ordering::SeqCst) {
                            1
                        } else if Instant::now() >= failsafe {
                            2
                        } else {
                            0
                        };
                        if cause != 0 {
                            let _ = exit_cause.compare_exchange(
                                0,
                                cause,
                                Ordering::SeqCst,
                                Ordering::SeqCst,
                            );
                        }
                        cause == 0
                    },
                    |s| {
                        callbacks.fetch_add(1, Ordering::SeqCst);
                        s.clone()
                    },
                );
                let _ = tx.send(result);
            })
        };
        // Repeated predicates while a real lock is held distinguish acquisition
        // polling from merely cancelling before this worker starts.
        let until = Instant::now() + Duration::from_secs(2);
        while polls.load(Ordering::SeqCst) < 8 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        let contended = polls.load(Ordering::SeqCst) >= 8;
        cancelled.store(true, Ordering::SeqCst);
        let before_unlock = rx.recv_timeout(Duration::from_secs(1));
        let unchanged_while_held = fs::read(&dir.path).ok().as_ref() == Some(&original_bytes);
        // Cleanup always precedes assertions, including the old blocking
        // implementation's failure to answer before this release.
        drop(memory_lock);
        drop(file_lock);
        let joined = worker.join();
        assert!(joined.is_ok(), "owned lock waiter joined");
        assert!(
            contended,
            "actual acquisition was contended: memory={memory}"
        );
        assert!(
            matches!(before_unlock, Ok(Ok(None))),
            "cancelled before unlock: memory={memory}"
        );
        assert_eq!(exit_cause.load(Ordering::SeqCst), 1,
            "only actual caller cancellation, never the safety timeout, satisfies this witness: memory={memory}");
        assert_eq!(callbacks.load(Ordering::SeqCst), 0);
        assert!(unchanged_while_held);
        assert_eq!(fs::read(&dir.path).unwrap(), original_bytes);
        assert_eq!(handle.read(Clone::clone), original_memory);
        let other = StoreHandle::open(dir.path.clone(), PREFIX);
        other
            .update_current(|s| s.registrations[0].title = "fresh disk only".into())
            .unwrap();
        let saved = fs::read(&dir.path).unwrap();
        let fresh = handle
            .read_current_while(|| true, Clone::clone)
            .unwrap()
            .unwrap();
        assert_eq!(fresh.registrations[0].title, "fresh disk only");
        assert_eq!(
            handle.read(Clone::clone),
            original_memory,
            "readonly callback never adopts decoded state into cache"
        );
        assert_eq!(
            fs::read(&dir.path).unwrap(),
            saved,
            "no merge/save or quarantine during read"
        );
    }
}

#[tokio::test]
async fn n43_known_upload_reuse_refuses_lost_history_without_claiming_a_new_answer() {
    use crate::relay::store::ordinary_fallbacks::{History, Scope, Uploaded};
    use sha2::{Digest, Sha256};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let temp = tempfile::tempdir().unwrap();
    let (core, _push) = crate::relay::daemon::lifecycle_probe::core(
        temp.path(),
        crate::relay::daemon::Plugins::default(),
    );
    let mut owner = fresh("known-upload-owner");
    owner.reply_with_final_answer = Some(true);
    let credential = token("known-upload-fixture");
    let parent = "newer-automatic-parent";
    let key = "probe-send-v1-lost-upload-history";
    core.store
        .update_current(|s| {
            s.add(owner.clone(), credential.clone());
            s.replies = Some(vec![automatic_row(&owner, parent, false)]);
            s.reply_routes = Some(vec![ReplyRoute {
                agent_id: owner.agent_id.clone(),
                message_id: parent.into(),
                kind: Some("dm".into()),
                peer_id: Some("exact-peer".into()),
                channel_id: Some("dmch_fixture".into()),
                ..Default::default()
            }]);
        })
        .unwrap();
    let fingerprints = vec![format!(
        "{:x}",
        Sha256::digest(b"actual prior bytes and metadata")
    )];
    let ids = vec!["file-known-original".to_owned()];
    let operation = serde_json::json!({"sender_target":owner.target,"channel":null,"endpoint":{"name":"alice"},
        "parent":null,"verified_reply_route":null,"text":"known original operation","attachments":ids,"owner_approval":null});
    let scope = Scope::for_send(&owner.agent_id, &owner.base_url, key, &operation).unwrap();
    // No daemon supervisors run on this actual lifecycle-probe Core. Only the
    // independent real Store writer sees history, so neither Core cache nor
    // baseline can restore it after the explicit whole-file omission below.
    let independent = StoreHandle::open(core.store.path(), &core.machine_prefix);
    independent
        .update_current(|s| {
            s.ordinary_fallback_history
                .get_or_insert_with(History::default)
                .begin_with_uploaded(
                    scope.clone(),
                    false,
                    Some(Uploaded {
                        fingerprints: fingerprints.clone(),
                        file_ids: ids.clone(),
                    }),
                )
        })
        .unwrap()
        .unwrap();
    let saved_history = independent.read(|s| s.ordinary_fallback_history.clone());
    let observed = core
        .store
        .read_current_while(
            || true,
            |s| {
                s.ordinary_fallback_history
                    .as_ref()
                    .unwrap()
                    .uploaded_retry_for(&owner.agent_id, &owner.base_url, key, &fingerprints)
            },
        )
        .unwrap()
        .unwrap()
        .unwrap();
    let cache_was_absent = core.store.read(|s| s.ordinary_fallback_history.is_none());
    let mut omitted: serde_json::Value =
        serde_json::from_slice(&fs::read(core.store.path()).unwrap()).unwrap();
    omitted
        .as_object_mut()
        .unwrap()
        .remove("ordinaryFallbackHistory");
    // Conditional legacy/external whole-file rewrite, not a normal merged
    // Store writer. It grants no permission to restore or trust lost evidence.
    fs::write(core.store.path(), serde_json::to_vec(&omitted).unwrap()).unwrap();
    let before = StoreHandle::open(core.store.path(), &core.machine_prefix).snapshot();
    let admitted = AtomicUsize::new(0);
    let refused = core.claim_socket_reply_for_dispatch_with_history(
        &owner,
        &Endpoint::Name("alice".into()),
        None,
        None,
        || true,
        || {
            admitted.fetch_add(1, Ordering::SeqCst);
            true
        },
        Some(scope.clone()),
        Some(&credential),
        true,
    );
    let after = StoreHandle::open(core.store.path(), &core.machine_prefix).snapshot();
    independent
        .update_current(|s| s.ordinary_fallback_history = saved_history.clone())
        .unwrap();
    let restored = StoreHandle::open(core.store.path(), &core.machine_prefix).snapshot();
    let retried = core.claim_socket_reply_for_dispatch_with_history(
        &owner,
        &Endpoint::Name("alice".into()),
        None,
        None,
        || true,
        || {
            admitted.fetch_add(1, Ordering::SeqCst);
            true
        },
        Some(scope.clone()),
        Some(&credential),
        true,
    );
    let final_state = StoreHandle::open(core.store.path(), &core.machine_prefix).snapshot();
    core.stop().await;
    assert!(
        cache_was_absent,
        "actual readonly observation did not adopt History"
    );
    let (observed_ids, observed_scope) = observed.expect("actual fresh uploaded retry data");
    assert_eq!(observed_ids, ids);
    assert_eq!(observed_scope, scope);
    assert!(before.ordinary_fallback_history.is_none());
    assert!(before.owes_automatic_reply(&owner.agent_id));
    assert_eq!(
        before.socket_reply_target(&owner.agent_id, &Endpoint::Name("alice".into()), None),
        Some(parent.into()),
        "real new opportunity was selectable"
    );
    assert!(
        matches!(refused,Err(ref e) if e.data.kind==crate::relay::protocol::ErrorKind::Conflict)
    );
    assert_eq!(
        after, before,
        "lost evidence refusal preserves the complete actual Store"
    );
    assert!(matches!(retried, Ok((true, Some(_)))));
    assert_eq!(
        admitted.load(Ordering::SeqCst),
        1,
        "only restored retry reached admission; refused operation could not start dispatcher"
    );
    assert_eq!(final_state.replies, restored.replies);
    assert_eq!(final_state.reply_routes, restored.reply_routes);
    assert_eq!(final_state.reply_claims, restored.reply_claims);
    assert_eq!(
        final_state.automatic_reply_attempts,
        restored.automatic_reply_attempts
    );
    assert!(
        final_state.owes_automatic_reply(&owner.agent_id),
        "restored exact retry still cannot claim the newer answer"
    );
    assert!(
        final_state.ordinary_fallback_history != restored.ordinary_fallback_history,
        "actual retry Start persisted"
    );
}

#[test]
fn n44_empty_integration_id_keeps_real_reply_opportunities_and_nonempty_vetoes() {
    let mut owner = registration("worker", target(THREAD));
    owner.integration_channel_id = Some(String::new());
    let mut incoming = delivery("empty-channel-parent", "dm");
    incoming.channel_id = Some(String::new());
    assert!(Reply::for_delivery(&incoming, &owner, PREFIX).is_some());
    incoming.sender = Some("__relay_webhook__".into());
    assert!(Reply::for_delivery(&incoming, &owner, PREFIX).is_none());
    incoming.sender = Some("alice".into());
    owner.integration_channel_id = Some("provider-C".into());
    incoming.channel_id = Some("provider-C".into());
    assert!(Reply::for_delivery(&incoming, &owner, PREFIX).is_none());
    incoming.channel_id = Some("private-D".into());
    assert!(Reply::for_delivery(&incoming, &owner, PREFIX).is_some());
}

#[test]
fn n45_history_settlement_requires_the_exact_open_event_and_retains_unknown_publication() {
    use crate::relay::store::ordinary_fallbacks::{History, Prior, Scope};
    const KEY: &str = "strict-history-start";
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("store.json");
    let handle = StoreHandle::open(path.clone(), PREFIX);
    let scope = Scope::for_send(
        "actor",
        "https://one.invalid",
        KEY,
        &json!({"text":"same operation"}),
    )
    .unwrap();
    let attempt = handle
        .update_current(|s| {
            s.ordinary_fallback_history
                .get_or_insert_with(History::default)
                .begin(scope.clone(), false)
                .unwrap()
                .unwrap()
        })
        .unwrap();
    let visible = fs::read(&path).unwrap();
    let memory = handle.snapshot();
    assert!(handle.settle_ordinary_history_start(&attempt).unwrap());
    handle.fail_ordinary_history_settlement(true);
    let failed = handle.settle_ordinary_history_start(&attempt);
    handle.fail_ordinary_history_settlement(false);
    let after_fault = fs::read(&path).unwrap();
    let reopened = StoreHandle::open(path.clone(), PREFIX).snapshot();
    assert!(matches!(failed, Err(StoreError::Write { .. })));
    assert_eq!(
        after_fault, visible,
        "actual post-rename file survives strict directory-settlement error"
    );
    assert!(
        handle.snapshot() == memory
            && reopened.ordinary_fallback_history == memory.ordinary_fallback_history
    );
    assert_eq!(
        reopened
            .ordinary_fallback_history
            .as_ref()
            .unwrap()
            .prior("actor", KEY),
        Ok(Prior::PossiblySent)
    );
    assert!(
        handle.settle_ordinary_history_start(&attempt).unwrap(),
        "healthy strict settlement may retry"
    );
    for phase in [
        "missing",
        "omitted",
        "closed",
        "different-operation",
        "same-generation-conflict",
        "malformed",
    ] {
        fs::write(&path, &visible).unwrap();
        let mut changed = memory.clone();
        match phase {
            "missing" => fs::remove_file(&path).unwrap(),
            "malformed" => fs::write(&path, b"not JSON").unwrap(),
            _ => {
                match phase {
                    "omitted" => changed.ordinary_fallback_history = None,
                    "closed" => changed
                        .ordinary_fallback_history
                        .as_mut()
                        .unwrap()
                        .not_written(&attempt)
                        .unwrap(),
                    "different-operation" => {
                        let mut history = History::default();
                        history
                            .begin(
                                Scope::for_send(
                                    "actor",
                                    "https://one.invalid",
                                    KEY,
                                    &json!({"text":"replacement"}),
                                )
                                .unwrap(),
                                false,
                            )
                            .unwrap();
                        changed.ordinary_fallback_history = Some(history);
                    }
                    _ => {
                        let mut value = serde_json::to_value(
                            changed.ordinary_fallback_history.as_ref().unwrap(),
                        )
                        .unwrap();
                        let events = value["records"]
                            .as_object_mut()
                            .unwrap()
                            .values_mut()
                            .next()
                            .unwrap()
                            .as_array_mut()
                            .unwrap();
                        let mut conflict = events[0].clone();
                        conflict["scope"]["operationSha256"] = json!("b".repeat(64));
                        events.push(conflict);
                        changed.ordinary_fallback_history =
                            Some(serde_json::from_value(value).unwrap());
                    }
                }
                fs::write(&path, changed.encode()).unwrap();
            }
        }
        let before = fs::read(&path).ok();
        let result = handle.settle_ordinary_history_start(&attempt);
        assert!(
            match phase {
                "missing" => matches!(&result, Err(StoreError::Unreadable { path: actual, reason })
                    if actual == &path && reason == "previously observed store is missing"),
                "malformed" =>
                    matches!(&result, Err(StoreError::ChangedUnreadable { path: actual }) if actual == &path),
                _ => matches!(result, Ok(false)),
            },
            "{phase}: fresh file cannot confirm original Start"
        );
        assert!(
            handle.snapshot() == memory,
            "{phase}: no unknown/current-file authority adopted into memory"
        );
        assert_eq!(
            fs::read(&path).ok(),
            before,
            "{phase}: no rollback, restoration or quarantine"
        );
    }
    fs::write(&path, &visible).unwrap();
    assert!(handle.settle_ordinary_history_start(&attempt).unwrap());
}

#[test]
fn n45_history_settlement_cancellation_finishes_before_held_store_locks_release() {
    use crate::relay::store::ordinary_fallbacks::{History, Scope};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};
    for memory_lock in [true, false] {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("store.json");
        let handle = Arc::new(StoreHandle::open(path.clone(), PREFIX));
        let attempt = handle
            .update_current(|s| {
                s.ordinary_fallback_history
                    .get_or_insert_with(History::default)
                    .begin(
                        Scope::for_send(
                            "actor",
                            "https://one.invalid",
                            "cancelled-settlement",
                            &json!({"text":"same"}),
                        )
                        .unwrap(),
                        false,
                    )
                    .unwrap()
                    .unwrap()
            })
            .unwrap();
        let bytes = fs::read(&path).unwrap();
        let snapshot = handle.snapshot();
        let held_memory = memory_lock.then(|| handle.inner.lock().unwrap());
        let held_file = (!memory_lock).then(|| {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path.with_extension("json.lock"))
                .unwrap();
            fs2::FileExt::lock_exclusive(&file).unwrap();
            file
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let polls = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = {
            let handle = handle.clone();
            let cancel = cancel.clone();
            let polls = polls.clone();
            std::thread::spawn(move || {
                let end = Instant::now() + Duration::from_secs(3);
                let result = handle.settle_ordinary_history_start_while(&attempt, || {
                    polls.fetch_add(1, Ordering::SeqCst);
                    !cancel.load(Ordering::SeqCst) && Instant::now() < end
                });
                let _ = tx.send(result);
            })
        };
        let end = Instant::now() + Duration::from_secs(2);
        while polls.load(Ordering::SeqCst) < 8 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        let contended = polls.load(Ordering::SeqCst) >= 8;
        cancel.store(true, Ordering::SeqCst);
        let before_unlock = rx.recv_timeout(Duration::from_secs(1));
        let held_unchanged = fs::read(&path).ok().as_ref() == Some(&bytes);
        drop(held_memory);
        drop(held_file);
        let joined = worker.join();
        assert!(joined.is_ok() && contended && held_unchanged);
        assert!(
            matches!(before_unlock, Ok(Ok(None))),
            "actual contended acquisition cancels before unlock: memory={memory_lock}"
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(handle.snapshot() == snapshot);
    }
}

#[test]
fn n47_requester_cancellation_only_suppresses_its_current_registration_and_sender() {
    let mut owner = fresh("cancelled-scope-worker");
    owner.reply_with_final_answer = Some(true);
    let row = automatic_row(&owner, "parent", true);
    let attempt = frozen_automatic(&owner, "parent", false);
    let mut baseline = Store::default();
    baseline.add(owner.clone(), token("fixture"));
    baseline.replies = Some(vec![row.clone()]);
    baseline.automatic_reply_attempts = Some(vec![attempt.clone()]);
    baseline
        .automatic_reply_releases
        .0
        .push(AutomaticReplyRelease {
            attempt: attempt.clone(),
            visible: false,
            recovery: AutomaticReplyRecovery::CancelRequester(Box::new(
                AutomaticReplyCancellation {
                    reply: row,
                    registration: owner.clone(),
                    sender_identity: (
                        attempt.sender_agent_id.clone(),
                        attempt.invocation_id.clone(),
                    ),
                },
            )),
        });
    assert!(!baseline.owes_automatic_reply(&owner.agent_id));
    for phase in [
        "alias",
        "metadata",
        "possible",
        "terminal",
        "foreign-memo",
        "policy",
        "replacement",
        "unknown-credentials",
    ] {
        let mut store = baseline.clone();
        match phase {
            "alias" | "possible" | "terminal" => {
                store.registrations[0].alias = Some(AgentAlias {
                    name: "renamed".into(),
                    agent_id: "new-sender".into(),
                    token: token("fixture-alias"),
                    registered_at: owner.registered_at.clone(),
                    gate: None,
                });
                if phase == "possible" {
                    store.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true;
                    store.automatic_reply_releases.0[0].attempt.may_have_sent = true;
                }
                if phase == "terminal" {
                    store.automatic_reply_releases.0[0].recovery =
                        AutomaticReplyRecovery::FinishTerminal;
                }
            }
            "replacement" => store.registrations[0].target = target("replacement"),
            "metadata" => store.registrations[0].title = "current metadata".into(),
            "foreign-memo" => store.automatic_reply_releases.0[0]
                .attempt
                .request_key
                .push_str("-other"),
            "unknown-credentials" => {
                store.tokens.remove(&owner.name);
            }
            "policy" => store.registrations[0].reply_with_final_answer = Some(false),
            _ => unreachable!(),
        }
        let attempts = store.automatic_reply_attempts.clone();
        let memos = store.automatic_reply_releases.0.clone();
        assert_eq!(
            store.owes_automatic_reply(&owner.agent_id),
            matches!(phase, "alias" | "metadata" | "foreign-memo"),
            "{phase}"
        );
        assert_eq!(store.automatic_reply_attempts, attempts);
        assert_eq!(store.automatic_reply_releases.0.len(), memos.len());
        for (actual, expected) in store.automatic_reply_releases.0.iter().zip(memos.iter()) {
            assert_eq!(actual.attempt, expected.attempt);
            assert_eq!(actual.recovery, expected.recovery);
            assert_eq!(actual.visible, expected.visible);
        }
    }
}
