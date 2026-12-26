use super::{
    eventually, eventually_for, json, session, signed_in, Arc, DeliveryTiming, Duration, Harness,
    SessionKind, ANTIGRAVITY, CLAUDE, CODEX, PERSON,
};
use agent_relay_node::relay::{
    local_methods::discovered_sessions, people::identity_hash, sdk_gaps, state::Verification,
    store::Target, workspace::Secret,
};
use serde_json::Value;
use std::sync::atomic::Ordering;

const NAME: &str = "codex-incumbent";
const RECOVER: &str = "/v1/agents/codex-incumbent/desktop-owner-recovery";

async fn incumbent() -> Harness {
    ownerless(Harness::signed_in().await).await
}

/// Registers the Codex chat, then drops its owner from Relaycast.
async fn ownerless(harness: Harness) -> Harness {
    ownerless_registration(harness, "codex", CODEX, NAME).await
}

async fn ownerless_registration(harness: Harness, kind: &str, id: &str, name: &str) -> Harness {
    let cloud = harness.cloud.as_ref().unwrap();
    let workspace_id = cloud
        .account
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .workspace_id
        .clone();
    harness
        .core
        .store
        .update(|store| {
            store.cloud.as_mut().unwrap().account_workspace_id = Some(workspace_id);
        })
        .unwrap();
    let mut client = harness.client().await;
    harness.register(&mut client, kind, id, Some(name)).await;
    harness.fake.change_agent_metadata(name, drop_owner);
    harness
}

#[tokio::test]
async fn restores_a_historically_owned_antigravity_chat_without_claiming_an_unproven_one() {
    const NAME: &str = "antigravity-incumbent";
    const RECOVER: &str = "/v1/agents/antigravity-incumbent/desktop-owner-recovery";
    let harness = Harness::signed_in().await;
    harness.sessions.0.lock().unwrap().push(session(
        SessionKind::Antigravity,
        ANTIGRAVITY,
        "/Users/me/Projects/Relay Desktop",
    ));
    let harness = ownerless_registration(harness, "antigravity", ANTIGRAVITY, NAME).await;
    let original = harness.fake.agent(NAME).unwrap();
    let (_, old_message_id) = harness.fake.send_dm(PERSON, NAME, "prior message");

    let cloud = harness.cloud.as_ref().unwrap();
    let account = cloud.account.lock().unwrap().take().unwrap();
    harness.core.credit_agents().await;
    assert!(harness.fake.calls("POST", RECOVER).is_empty());
    *cloud.account.lock().unwrap() = Some(account);
    harness.fake.change_agent_metadata(NAME, |metadata| {
        metadata["session_kind"] = json!("codex");
    });
    harness.core.credit_agents().await;
    assert!(harness.fake.calls("POST", RECOVER).is_empty());
    harness.fake.change_agent_metadata(NAME, |metadata| {
        metadata["session_kind"] = json!("antigravity");
    });
    harness.core.credit_agents().await;
    let calls = harness.fake.calls("POST", RECOVER);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body["expected_session_kind"], "antigravity");
    let recovered = harness.fake.agent(NAME).unwrap();
    assert_eq!(recovered.id, original.id);
    assert_eq!(recovered.address, original.address);
    assert_eq!(recovered.metadata["owner_hash"], identity_hash("user-1"));
    assert_eq!(recovered.metadata["session_id"], ANTIGRAVITY);

    let agent = sdk_gaps::http(&harness.fake.base_url, &Secret::new(original.token)).unwrap();
    let conversations = sdk_gaps::dm_conversations(&agent).await.unwrap();
    let conversation_id = conversations[0]["id"].as_str().unwrap();
    let history = sdk_gaps::dm_messages(&agent, conversation_id, 10, None)
        .await
        .unwrap();
    assert!(history
        .iter()
        .any(|message| message["id"] == old_message_id));
    assert_eq!(harness.fake.calls("POST", "/v1/agents").len(), 1);

    // Losing the independent owner record must never make a new claim.
    harness.fake.change_agent_metadata(NAME, drop_owner);
    harness
        .core
        .store
        .update(|store| store.agent_owners.remove(&original.id))
        .unwrap();
    harness.core.credit_agents().await;
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 1);
    assert!(harness.fake.agent(NAME).unwrap().metadata["owner_hash"].is_null());
    harness.stop().await;
}

fn drop_owner(metadata: &mut Value) {
    let metadata = metadata.as_object_mut().unwrap();
    for field in ["owner_hash", "cloud_user_id", "cloud_workspace_id"] {
        metadata.remove(field);
    }
}

#[tokio::test]
async fn a_cleared_claude_chat_requires_its_original_published_binding() {
    const NAME: &str = "claude-cleared-incumbent";
    const RECOVER: &str = "/v1/agents/claude-cleared-incumbent/desktop-owner-recovery";
    const SUCCESSOR: &str = "2926d663-97e5-49f6-8fc3-7d3b7239b612";
    let harness =
        ownerless_registration(Harness::signed_in().await, "claude-terminal", CLAUDE, NAME).await;
    let original = harness.fake.agent(NAME).unwrap();
    let (_, old_message_id) = harness.fake.send_dm(PERSON, NAME, "prior message");
    harness.sessions.0.lock().unwrap()[1].target =
        Target::new(SessionKind::ClaudeTerminal, SUCCESSOR);
    harness
        .core
        .store
        .update(|store| {
            let mut row = store.registration_named(NAME).unwrap().clone();
            row.target = Target::new(SessionKind::ClaudeTerminal, SUCCESSOR);
            row.cleared = Some(100);
            // A legacy row already moved by /clear cannot prove its predecessor.
            store.update(row);
        })
        .unwrap();
    harness.core.credit_agents().await;
    assert!(harness.fake.calls("POST", RECOVER).is_empty());

    harness
        .core
        .store
        .update(|store| {
            let mut row = store.registration_named(NAME).unwrap().clone();
            row.registered_target = Some(Target::new(SessionKind::ClaudeTerminal, CLAUDE));
            store.update(row);
        })
        .unwrap();
    harness.core.credit_agents().await;
    eventually("cleared Claude owner recovered", || {
        harness.fake.agent(NAME).unwrap().metadata["owner_hash"] == identity_hash("user-1")
    })
    .await;
    let calls = harness.fake.calls("POST", RECOVER);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].body["expected_session_id"], CLAUDE);
    assert_eq!(calls[0].body["expected_session_kind"], "claude-terminal");
    let recovered = harness.fake.agent(NAME).unwrap();
    assert_eq!(recovered.id, original.id);
    assert_eq!(recovered.address, original.address);
    assert_eq!(recovered.metadata["owner_hash"], identity_hash("user-1"));
    let agent = sdk_gaps::http(&harness.fake.base_url, &Secret::new(original.token)).unwrap();
    let conversations = sdk_gaps::dm_conversations(&agent).await.unwrap();
    let conversation_id = conversations[0]["id"].as_str().unwrap();
    let history = sdk_gaps::dm_messages(&agent, conversation_id, 10, None)
        .await
        .unwrap();
    assert!(history
        .iter()
        .any(|message| message["id"] == old_message_id));
    harness.stop().await;
}

#[tokio::test]
async fn a_missing_claude_registration_recovers_after_following_clear() {
    const NAME: &str = "claude-reopened-after-clear";
    const RECOVER: &str = "/v1/agents/claude-reopened-after-clear/desktop-owner-recovery";
    const SUCCESSOR: &str = "d756a00e-3806-4ce3-930b-fbf6e03e3661";
    let harness =
        ownerless_registration(Harness::signed_in().await, "claude-terminal", CLAUDE, NAME).await;
    let original = harness.fake.agent(NAME).unwrap();
    let old = Target::new(SessionKind::ClaudeTerminal, CLAUDE);
    let new = Target::new(SessionKind::ClaudeTerminal, SUCCESSOR);
    harness
        .core
        .store
        .update(|store| {
            let mut row = store.registration_named(NAME).unwrap().clone();
            row.missing_since = Some("2026-01-01T00:00:00Z".into());
            store.update(row);
        })
        .unwrap();
    harness.sessions.0.lock().unwrap()[1].target = new.clone();
    harness
        .sessions
        .18
        .lock()
        .unwrap()
        .push((old.clone(), new.clone(), 100));

    harness.core.poll_once().await;
    eventually("moved Claude owner recovered", || {
        harness.fake.agent(NAME).unwrap().metadata["owner_hash"] == identity_hash("user-1")
    })
    .await;
    assert_eq!(harness.fake.agent(NAME).unwrap().id, original.id);
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 1);
    let row = harness
        .core
        .store
        .read(|store| store.registration_named(NAME).unwrap().clone());
    assert_eq!(row.target, new);
    assert_eq!(row.registered_target, Some(old));
    assert!(row.missing_since.is_none());
    harness.stop().await;
}

#[tokio::test]
async fn restores_a_historical_owner_and_keeps_the_existing_address_and_history() {
    let harness = incumbent().await;
    let original = harness.fake.agent(NAME).unwrap();
    let (_, old_message_id) = harness.fake.send_dm(PERSON, NAME, "prior message");
    let agent =
        sdk_gaps::http(&harness.fake.base_url, &Secret::new(original.token.clone())).unwrap();
    // Read the same authority Cloud uses, through this exact agent token.
    let authenticated = || agent.get::<Value>("/v1/agent", None, None);
    assert!(authenticated().await.unwrap()["metadata"]["owner_hash"].is_null());

    let cloud = harness.cloud.as_ref().unwrap();
    let owner = cloud.account.lock().unwrap().take().unwrap();
    harness.core.credit_agents().await;
    assert!(harness.fake.calls("POST", RECOVER).is_empty());

    *cloud.account.lock().unwrap() = Some(owner);
    harness.core.credit_agents().await;
    harness.core.credit_agents().await;
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 1);
    let recovered = authenticated().await.unwrap();
    assert_eq!(recovered["metadata"]["owner_hash"], identity_hash("user-1"));
    assert_eq!(recovered["id"], original.id);
    assert_eq!(recovered["address"], original.address);
    assert_eq!(recovered["metadata"]["session_id"], CODEX);
    let conversations = sdk_gaps::dm_conversations(&agent).await.unwrap();
    let conversation_id = conversations[0]["id"].as_str().unwrap();
    let history = sdk_gaps::dm_messages(&agent, conversation_id, 10, None)
        .await
        .unwrap();
    assert!(history
        .iter()
        .any(|message| message["id"] == old_message_id));
    assert_eq!(harness.fake.calls("POST", "/v1/agents").len(), 1);
    harness.stop().await;
}

#[tokio::test]
async fn discovery_recovers_a_retained_codex_chat_that_reopens_after_sign_in() {
    let harness = incumbent().await;
    let original = harness.fake.agent(NAME).unwrap();
    let cloud = harness.cloud.as_ref().unwrap();
    let owner = cloud.account.lock().unwrap().take().unwrap();
    harness.sessions.0.lock().unwrap()[0].live = false;
    harness.core.poll_once().await;
    assert!(harness.store()["registrations"][0]["missingSince"].is_string());

    *cloud.account.lock().unwrap() = Some(owner);
    harness.core.credit_agents().await;
    assert!(harness.fake.calls("POST", RECOVER).is_empty());

    harness.sessions.0.lock().unwrap()[0].live = true;
    harness.core.poll_once().await;
    eventually("reopened session owner recovered", || {
        harness.fake.agent(NAME).unwrap().metadata["owner_hash"] == identity_hash("user-1")
    })
    .await;
    assert_eq!(harness.fake.agent(NAME).unwrap().id, original.id);
    assert_eq!(harness.fake.calls("POST", "/v1/agents").len(), 1);
    harness.stop().await;
}

/// Wait for the separate discovery watch to publish this pass's new title.
async fn discover(harness: &Harness, title: &str) {
    harness.sessions.0.lock().unwrap()[0].title = title.into();
    eventually_for(
        "discovery to publish the new title",
        Duration::from_secs(12),
        || {
            discovered_sessions(&harness.core)
                .iter()
                .any(|row| row.target.id == CODEX && row.title == title)
        },
    )
    .await;
    harness.core.poll_once().await;
}

#[tokio::test]
async fn a_recovery_that_failed_is_tried_again_on_later_discovery_passes() {
    let harness = incumbent().await;
    let original = harness.fake.agent(NAME).unwrap();

    // The lookup fails, then the recovery itself: neither is final.
    harness.fake.set_failing(&["GET /v1/agent"]);
    harness.core.credit_agents().await;
    assert!(!harness.fake.calls("GET", "/v1/agent").is_empty());
    assert!(harness.fake.calls("POST", RECOVER).is_empty());
    harness.fake.set_failing(&[&format!("POST {RECOVER}")]);
    discover(&harness, "second pass").await;
    eventually("recovery attempted", || {
        !harness.fake.calls("POST", RECOVER).is_empty()
    })
    .await;
    // Waits for the attempt above, then fails to the end once more.
    harness.core.credit_agents().await;
    assert!(harness.fake.agent(NAME).unwrap().metadata["owner_hash"].is_null());

    harness.fake.set_failing(&[]);
    discover(&harness, "later pass").await;
    eventually("failed owner recovery to be retried", || {
        harness.fake.agent(NAME).unwrap().metadata["owner_hash"] == identity_hash("user-1")
    })
    .await;
    assert_eq!(harness.fake.agent(NAME).unwrap().id, original.id);

    // Settled: later passes leave Relaycast alone.
    let attempts = harness.fake.calls("POST", RECOVER).len();
    discover(&harness, "settled").await;
    discover(&harness, "still settled").await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), attempts);
    harness.stop().await;
}

#[tokio::test]
async fn a_refused_recovery_is_not_repeated_until_something_changes() {
    let harness = incumbent().await;
    harness.fake.set_api_error(
        &format!("POST {RECOVER}"),
        Some((409, "desktop_owner_conflict")),
    );
    harness.core.credit_agents().await;
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 1);

    discover(&harness, "second pass").await;
    discover(&harness, "third pass").await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 1);
    harness.stop().await;
}

#[tokio::test]
async fn a_refused_agent_token_leaves_the_workspace_verified() {
    let harness = incumbent().await;
    let mut client = harness.client().await;
    client.ok("workspace.verify", json!({})).await;
    harness
        .fake
        .set_api_error("GET /v1/agent", Some((401, "agent_token_invalid")));

    harness.core.credit_agents().await;
    assert_eq!(harness.fake.calls("GET", "/v1/agent").len(), 1);
    assert!(harness.fake.calls("POST", RECOVER).is_empty());
    let status = client.ok("status.get", json!({})).await;
    assert_eq!(status["workspace"]["verification"], "verified", "{status}");
    harness.stop().await;
}

/// The row has no owner hash, but still names someone or somewhere else.
#[tokio::test]
async fn never_overwrites_a_row_that_names_another_person_or_workspace() {
    let harness = incumbent().await;
    for (field, other) in [
        ("cloud_user_id", "other-owner"),
        ("cloud_workspace_id", "other-workspace"),
    ] {
        harness.fake.change_agent_metadata(NAME, |metadata| {
            metadata[field] = json!(other);
        });
        let reads = harness.fake.calls("GET", "/v1/agent").len();
        harness.core.credit_agents().await;
        assert!(harness.fake.calls("GET", "/v1/agent").len() > reads);
        // Refused here, without leaving it to Relaycast's own check.
        assert!(harness.fake.calls("POST", RECOVER).is_empty(), "{field}");
        let metadata = harness.fake.agent(NAME).unwrap().metadata;
        assert_eq!(metadata[field], other);
        assert!(metadata["owner_hash"].is_null());
        harness.fake.change_agent_metadata(NAME, |metadata| {
            metadata.as_object_mut().unwrap().remove(field);
        });
    }
    // The same row without the conflict is recovered.
    harness.core.credit_agents().await;
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 1);
    harness.stop().await;
}

#[tokio::test]
async fn what_changes_while_relaycast_is_asked_stops_the_recovery() {
    type Change = fn(&Harness, &str);
    let changes: [(&str, Change); 6] = [
        ("the account", |harness, _| {
            let cloud = harness.cloud.as_ref().unwrap();
            cloud.account.lock().unwrap().as_mut().unwrap().user_id = Some("other-owner".into());
        }),
        ("the sign-in", |harness, _| {
            let cloud = harness.cloud.as_ref().unwrap();
            cloud.sync_generation.fetch_add(1, Ordering::SeqCst);
        }),
        ("the saved owner", |harness, agent_id| {
            harness
                .core
                .store
                .update(|store| store.agent_owners.remove(agent_id))
                .unwrap();
        }),
        ("the agent token", |harness, _| {
            harness
                .core
                .store
                .update(|store| store.tokens.insert(NAME.into(), Secret::new("at_live_new")))
                .unwrap();
        }),
        ("the workspace check", |harness, _| {
            harness.core.hub().update(|status| {
                status.workspace.verification = Verification::Unreachable;
            });
        }),
        ("the active workspace", |harness, _| {
            let saved = harness
                .core
                .store
                .read(|store| store.cloud.clone().unwrap());
            harness
                .core
                .store
                .update(|store| {
                    let cloud = store.cloud.as_mut().unwrap();
                    cloud.key = Secret::new("rk_test_22222222222222222222");
                    cloud.workspace_id = Some("rw_other_fixture".into());
                })
                .unwrap();
            harness.core.rediscover_workspace();
            // Restore the saved binding without rediscovering again. The
            // original recovery candidate is unchanged, so the active
            // workspace check must stop the pending write.
            harness
                .core
                .store
                .update(|store| store.cloud = Some(saved))
                .unwrap();
            assert_eq!(
                harness.core.workspace().unwrap().workspace_id.as_deref(),
                Some("rw_other_fixture")
            );
        }),
    ];
    for (what, change) in changes {
        let harness = incumbent().await;
        let agent_id = harness.fake.agent(NAME).unwrap().id;
        let release = harness.fake.hold("GET /v1/agent");
        let core = harness.core.clone();
        let recovering = tokio::spawn(async move { core.credit_agents().await });
        eventually("the agent being read", || {
            harness.fake.held("GET /v1/agent") == 1
        })
        .await;
        change(&harness, &agent_id);
        // Any later attempt waits here, so only the first one is judged.
        let _later = harness.fake.hold("GET /v1/agent");
        release.send(true).unwrap();
        recovering.await.unwrap();
        assert!(harness.fake.calls("POST", RECOVER).is_empty(), "{what}");
        assert!(harness.fake.agent(NAME).unwrap().metadata["owner_hash"].is_null());
        harness.stop().await;
    }
}

/// A prefix-only change can make the saved address foreign while an older
/// recovery is reading Relaycast. That attempt must neither write the old
/// address nor leave an unprovable row queued for another try.
#[tokio::test]
async fn a_prefix_change_during_lookup_settles_a_foreign_row() {
    let harness = incumbent().await;
    let release = harness.fake.hold("GET /v1/agent");
    let core = harness.core.clone();
    let recovering = tokio::spawn(async move { core.credit_agents().await });
    eventually("the agent being read", || {
        harness.fake.held("GET /v1/agent") == 1
    })
    .await;

    harness
        .core
        .store
        .update(|store| {
            let row = store.registration_named(NAME).unwrap().clone();
            let mut foreign = row.clone();
            foreign.machine_prefix = Some("foreign-desk".into());
            assert_ne!(
                row.direct_address(&harness.core.machine_prefix),
                foreign.direct_address(&harness.core.machine_prefix)
            );
            store.update(foreign);
        })
        .unwrap();
    release.send(true).unwrap();
    recovering.await.unwrap();
    assert!(harness.fake.calls("POST", RECOVER).is_empty());
    assert!(harness.fake.agent(NAME).unwrap().metadata["owner_hash"].is_null());

    let reads = harness.fake.calls("GET", "/v1/agent").len();
    harness.core.credit_agents().await;
    assert_eq!(harness.fake.calls("GET", "/v1/agent").len(), reads);
    harness.stop().await;
}

/// A chat that ends while Relaycast is slow to answer its recovery still
/// shows as ended, and the pass that publishes it is not held up.
#[tokio::test]
async fn a_slow_owner_lookup_does_not_hold_up_presence() {
    let harness = incumbent().await;
    let release = harness.fake.hold("GET /v1/agent");
    let core = harness.core.clone();
    let recovering = tokio::spawn(async move { core.credit_agents().await });
    eventually("the agent being read", || {
        harness.fake.held("GET /v1/agent") == 1
    })
    .await;
    assert_eq!(harness.fake.agent(NAME).unwrap().status, "active");

    harness.sessions.0.lock().unwrap()[0].live = false;
    eventually_for(
        "discovery to publish the ended session",
        Duration::from_secs(12),
        || {
            discovered_sessions(&harness.core)
                .iter()
                .any(|row| row.target.id == CODEX && !row.live)
        },
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), harness.core.poll_once())
        .await
        .expect("the pass waited for the owner lookup");
    assert_eq!(harness.fake.agent(NAME).unwrap().status, "idle");

    // The chat has ended: its recovery stops before the write.
    release.send(true).unwrap();
    recovering.await.unwrap();
    assert!(harness.fake.calls("POST", RECOVER).is_empty());
    harness.stop().await;
}

/// The account hears of a change at once, and again when an owner came back.
#[tokio::test]
async fn the_account_does_not_wait_for_owner_recovery() {
    let harness = Harness::start_with_usage(
        |fake| Some(signed_in(fake)),
        |_, _| {},
        DeliveryTiming::default(),
        Some(Arc::default()),
    )
    .await;
    let harness = ownerless(harness).await;
    let changes = || harness.agents_changed.load(Ordering::SeqCst);
    let before = changes();
    let release = harness.fake.hold("GET /v1/agent");
    let core = harness.core.clone();
    let recovering = tokio::spawn(async move { core.credit_agents().await });
    eventually("the agent being read", || {
        harness.fake.held("GET /v1/agent") == 1
    })
    .await;
    assert_eq!(changes(), before + 1);

    release.send(true).unwrap();
    recovering.await.unwrap();
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 1);
    assert_eq!(changes(), before + 2);

    // Nothing left to recover: only the account's own change is reported.
    harness.core.credit_agents().await;
    assert_eq!(changes(), before + 3);
    harness.stop().await;
}

/// A slow recovery does not hold back the news of one that is done.
#[tokio::test]
async fn the_account_hears_of_each_recovery_as_it_is_done() {
    const SECOND: &str = "0199aaaa-bbbb-7ccc-8ddd-00000000beef";
    const RECOVER_SECOND: &str = "POST /v1/agents/codex-second/desktop-owner-recovery";
    let harness = Harness::start_with_usage(
        |fake| Some(signed_in(fake)),
        |_, _| {},
        DeliveryTiming::default(),
        Some(Arc::default()),
    )
    .await;
    let harness = ownerless(harness).await;
    let another = session(SessionKind::Codex, SECOND, "/Users/me/Projects/second");
    harness.sessions.0.lock().unwrap().push(another);
    let mut client = harness.client().await;
    harness
        .register(&mut client, "codex", SECOND, Some("codex-second"))
        .await;
    harness
        .fake
        .change_agent_metadata("codex-second", drop_owner);

    let changes = || harness.agents_changed.load(Ordering::SeqCst);
    let before = changes();
    let release = harness.fake.hold(RECOVER_SECOND);
    let core = harness.core.clone();
    let recovering = tokio::spawn(async move { core.credit_agents().await });
    eventually("the second recovery being asked for", || {
        harness.fake.held(RECOVER_SECOND) == 1
    })
    .await;
    assert_eq!(changes(), before + 2);

    release.send(true).unwrap();
    recovering.await.unwrap();
    assert_eq!(changes(), before + 3);
    harness.stop().await;
}

/// A queued retry is for the agent it was started for, not for whichever
/// agent has its name by then.
#[tokio::test]
async fn a_queued_retry_does_not_pass_to_a_successor() {
    let harness = incumbent().await;
    harness.fake.set_failing(&["GET /v1/agent"]);
    harness.core.credit_agents().await;
    harness.fake.set_failing(&[]);
    harness
        .core
        .store
        .update(|store| {
            let mut successor = store.registration_named(NAME).unwrap().clone();
            let owner = store.agent_owners[&successor.agent_id].clone();
            successor.agent_id = "successor-agent".into();
            store.agent_owners.insert(successor.agent_id.clone(), owner);
            store.update(successor);
        })
        .unwrap();

    let reads = harness.fake.calls("GET", "/v1/agent").len();
    discover(&harness, "second pass").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(harness.fake.calls("GET", "/v1/agent").len(), reads);
    harness.stop().await;
}

/// An attempt that decides the recovery also ends the retry an earlier,
/// undecided one left behind.
#[tokio::test]
async fn a_decided_recovery_is_not_tried_again() {
    let harness = incumbent().await;
    harness.fake.set_failing(&["GET /v1/agent"]);
    harness.core.credit_agents().await;
    harness.fake.set_failing(&[]);
    harness.core.credit_agents().await;
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 1);

    let reads = harness.fake.calls("GET", "/v1/agent").len();
    discover(&harness, "second pass").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(harness.fake.calls("GET", "/v1/agent").len(), reads);
    harness.stop().await;
}

#[tokio::test]
async fn a_receipt_for_another_agent_is_not_reported_as_a_recovery() {
    let harness = incumbent().await;
    let mut client = harness.client().await;
    client
        .ok("subscribe", json!({"topics": ["activity"]}))
        .await;
    harness
        .fake
        .set_recovery_receipt_agent(Some("agent_someone_else"));
    harness.core.credit_agents().await;
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 1);

    // A truthful receipt afterwards is reported, once.
    harness.fake.set_recovery_receipt_agent(None);
    harness.fake.change_agent_metadata(NAME, |metadata| {
        metadata.as_object_mut().unwrap().remove("owner_hash");
    });
    harness.core.credit_agents().await;
    assert_eq!(harness.fake.calls("POST", RECOVER).len(), 2);
    let restored = |events: &[Value]| {
        events
            .iter()
            .filter(|event| event.to_string().contains("Restored the registered owner"))
            .count()
    };
    for _ in 0..100 {
        client.ok("status.get", json!({})).await;
        if restored(&client.events) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(restored(&client.events), 1);
    harness.stop().await;
}

#[tokio::test]
async fn refuses_unproven_or_conflicting_owner_and_mismatched_machine_or_workspace() {
    let harness = incumbent().await;
    let cloud = harness.cloud.as_ref().unwrap();
    let owner = cloud.account.lock().unwrap().clone().unwrap();
    let mut other_account = owner.clone();
    other_account.user_id = Some("other-owner".into());
    *cloud.account.lock().unwrap() = Some(other_account);
    harness.core.credit_agents().await;

    let mut other_workspace = owner.clone();
    other_workspace.workspace_id = "other-workspace".into();
    *cloud.account.lock().unwrap() = Some(other_workspace);
    harness.core.credit_agents().await;
    *cloud.account.lock().unwrap() = Some(owner);

    let original = harness.fake.agent(NAME).unwrap();
    harness.fake.change_agent_metadata(NAME, |metadata| {
        metadata["owner_hash"] = json!(identity_hash("other-owner"));
    });
    harness.core.credit_agents().await;
    assert_eq!(
        harness.fake.agent(NAME).unwrap().metadata["owner_hash"],
        identity_hash("other-owner")
    );
    harness.fake.change_agent_metadata(NAME, |metadata| {
        metadata.as_object_mut().unwrap().remove("owner_hash");
    });

    let machine = harness
        .core
        .store
        .update(|store| {
            store
                .registrations
                .iter_mut()
                .find(|row| row.name == NAME)
                .unwrap()
                .machine_prefix
                .replace("different-machine".into())
        })
        .unwrap();
    harness.core.credit_agents().await;
    harness
        .core
        .store
        .update(|store| {
            store
                .registrations
                .iter_mut()
                .find(|row| row.name == NAME)
                .unwrap()
                .machine_prefix = machine;
            store.agent_owners.remove(&original.id);
        })
        .unwrap();
    harness.core.credit_agents().await;

    assert!(harness.fake.calls("POST", RECOVER).is_empty());
    assert!(harness.fake.agent(NAME).unwrap().metadata["owner_hash"].is_null());
    assert_eq!(harness.fake.calls("POST", "/v1/agents").len(), 1);
    harness.stop().await;
}
