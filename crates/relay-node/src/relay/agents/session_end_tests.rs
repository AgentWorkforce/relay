//! Which registrations heartbeat and which leave once their session ends:
//! an ended session's channel closes at once, and an automatic or spawned
//! registration leaves after the grace period; a brief miss and an idle
//! session keep theirs; a hand-added one stays registered without a
//! channel until its session runs again.

use super::*;
use crate::relay::store::{Registration, Store, Target};

const THREAD: &str = "01a0c221-6806-7210-af25-97e104b15049";

fn at(text: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

fn registration(name: &str, n: u8) -> Registration {
    serde_json::from_value(serde_json::json!({
        "name": name,
        "agentID": format!("agent-{name}"),
        "target": {"kind": "codex", "id": format!("{}{n:02}", &THREAD[..34])},
        "baseURL": "https://cast.agentrelay.com",
        "registeredAt": "2026-10-01T12:00:00Z",
    }))
    .unwrap()
}

fn automatic(name: &str, n: u8) -> Registration {
    Registration {
        auto_activated: Some(true),
        ..registration(name, n)
    }
}

fn spawned(name: &str, n: u8) -> Registration {
    Registration {
        spawn: Some(
            serde_json::from_value::<crate::relay::store::SpawnOrigin>(serde_json::json!({
                "nodeID": "node_1", "nodeName": "desk-desktop",
                "invocationID": format!("inv_{name}"), "harness": "codex",
            }))
            .unwrap(),
        ),
        ..registration(name, n)
    }
}

fn hand_added(name: &str, n: u8, by_session: bool) -> Registration {
    Registration {
        added_by_session: Some(by_session),
        ..registration(name, n)
    }
}

fn targets(store: &Store) -> HashSet<Target> {
    store
        .registrations
        .iter()
        .map(|r| r.target.clone())
        .collect()
}

fn heartbeating(store: &Store) -> Vec<String> {
    store
        .registrations
        .iter()
        .filter(|r| heartbeats(r))
        .map(|r| r.name.clone())
        .collect()
}

#[test]
fn an_ended_session_stops_heartbeating_at_once_and_leaves_after_the_grace() {
    let mut store = Store {
        registrations: vec![automatic("auto", 1), spawned("spawned", 2)],
        ..Store::default()
    };
    let none = HashSet::new();
    // Both sessions end: neither heartbeats any more, neither leaves yet.
    assert!(reconcile_lifecycle(&mut store, &none, &none, at("2026-10-01T12:00:00Z")).is_empty());
    assert!(heartbeating(&store).is_empty());
    assert!(present_registration_names(&store).is_empty());
    // Within the grace period, still kept.
    assert!(reconcile_lifecycle(&mut store, &none, &none, at("2026-10-01T12:04:59Z")).is_empty());
    // Past it, both leave.
    assert_eq!(
        reconcile_lifecycle(&mut store, &none, &none, at("2026-10-01T12:05:00Z")),
        ["auto", "spawned"]
    );
}

#[test]
fn a_brief_miss_keeps_the_registration_and_its_channel_comes_back() {
    let mut store = Store {
        registrations: vec![automatic("auto", 1), spawned("spawned", 2)],
        ..Store::default()
    };
    let none = HashSet::new();
    reconcile_lifecycle(&mut store, &none, &none, at("2026-10-01T12:00:00Z"));
    // A restart or sleep: back within the grace period.
    let all = targets(&store);
    assert!(reconcile_lifecycle(&mut store, &all, &all, at("2026-10-01T12:04:00Z")).is_empty());
    assert_eq!(
        heartbeating(&store),
        ["auto"],
        "a spawned agent's channel is its node's"
    );
    assert!(store
        .registrations
        .iter()
        .all(|r| r.missing_since.is_none()));
    // A later end starts the grace period again.
    assert!(reconcile_lifecycle(&mut store, &none, &none, at("2026-10-01T12:06:00Z")).is_empty());
}

#[test]
fn an_idle_session_is_still_running_and_stays() {
    // Discovery lists an idle session as live (a Claude Code prompt waiting
    // for input, a Codex thread between turns): nothing ends.
    let mut store = Store {
        registrations: vec![automatic("auto", 1), hand_added("manual", 2, false)],
        ..Store::default()
    };
    let live = targets(&store);
    for minute in ["12:00", "12:30", "18:00"] {
        let now = at(&format!("2026-10-01T{minute}:00Z"));
        assert!(reconcile_lifecycle(&mut store, &live, &live, now).is_empty());
    }
    assert_eq!(heartbeating(&store), ["auto", "manual"]);
}

#[test]
fn a_hand_added_agent_stays_registered_without_a_channel_until_its_session_runs() {
    let mut store = Store {
        registrations: vec![hand_added("manual", 1, false), hand_added("self", 2, true)],
        ..Store::default()
    };
    let none = HashSet::new();
    assert!(reconcile_lifecycle(&mut store, &none, &none, at("2026-10-01T12:00:00Z")).is_empty());
    // Weeks later: still registered, name and queue kept, never heartbeated.
    assert!(reconcile_lifecycle(&mut store, &none, &none, at("2026-10-30T12:00:00Z")).is_empty());
    assert_eq!(store.registrations.len(), 2);
    assert!(heartbeating(&store).is_empty());
    // Its session runs again: back on the relay at once.
    let live = targets(&store);
    reconcile_lifecycle(&mut store, &none, &live, at("2026-10-30T12:01:00Z"));
    assert_eq!(heartbeating(&store), ["manual", "self"]);
}

#[test]
fn only_automatic_and_spawned_agents_leave_by_themselves() {
    assert!(leaves_after_grace(&automatic("a", 1)));
    assert!(leaves_after_grace(&spawned("s", 2)));
    assert!(!leaves_after_grace(&hand_added("m", 3, false)));
    assert!(!leaves_after_grace(&hand_added("b", 4, true)));
}

#[tokio::test]
async fn an_unregistered_agent_leaves_the_push_status() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::relay::daemon::Config {
        paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock")).unwrap(),
        home: temp.path().into(),
        app_data_dir: temp.path().join("app-data"),
        env: std::collections::BTreeMap::new(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: std::time::Duration::from_secs(3600),
        push_timing: crate::relay::push::PushTiming::default(),
        delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
    };
    let (core, _signals) = Core::new(config);
    core.store
        .update(|store| store.registrations.push(spawned("node-mirrored", 1)))
        .unwrap();
    core.hub.update(|status| {
        for name in ["gone", "released", "node-mirrored"] {
            status.push.insert(name.into(), PushState::Live);
        }
    });
    // An unregistered agent's last state must not read as connected; a
    // spawned one still registered keeps what its node mirrors.
    core.forget_stale_push(Vec::new());
    let push = core.hub.snapshot().push;
    assert_eq!(push.keys().collect::<Vec<_>>(), ["node-mirrored"]);
    // Every channel sync sweeps: with no node running here, the spawned
    // agent's mirrored state goes too.
    core.hub.update(|status| {
        status.push.insert("gone".into(), PushState::Live);
    });
    core.sync_agents().await;
    assert!(core.hub.snapshot().push.is_empty());
}

#[tokio::test]
async fn a_spawned_agent_this_core_has_not_seen_end_is_not_due() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::relay::daemon::Config {
        paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock")).unwrap(),
        home: temp.path().into(),
        app_data_dir: temp.path().join("app-data"),
        env: std::collections::BTreeMap::new(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: std::time::Duration::from_secs(3600),
        push_timing: crate::relay::push::PushTiming::default(),
        delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
    };
    let (core, _signals) = Core::new(config);
    core.store
        .update(|store| {
            store.registrations.push(spawned("unseen", 1));
            store.registrations.push(automatic("auto", 2));
        })
        .unwrap();
    let due = core.settled_leavers(vec!["unseen".into(), "auto".into()]);
    assert_eq!(due, ["auto"]);
}

#[tokio::test]
async fn an_ended_agent_waits_for_the_final_answer_it_owes_for_up_to_an_hour() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::relay::daemon::Config {
        paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock")).unwrap(),
        home: temp.path().into(),
        app_data_dir: temp.path().join("app-data"),
        env: std::collections::BTreeMap::new(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: std::time::Duration::from_secs(3600),
        push_timing: crate::relay::push::PushTiming::default(),
        delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
    };
    let (core, _signals) = Core::new(config);
    let recently = (chrono::Utc::now() - chrono::Duration::minutes(10))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string();
    core.store
        .update(|store| {
            let mut owing = automatic("owing", 1);
            owing.missing_since = Some(recently.clone());
            let mut stale = automatic("stale", 2);
            stale.missing_since = Some("2026-01-01T00:00:00Z".into());
            for agent in ["agent-owing", "agent-stale"] {
                store.replies.get_or_insert_with(Vec::new).push(
                    serde_json::from_value(serde_json::json!({
                        "agentID": agent, "messageID": "m1", "routingVersion": 1,
                        "destination": {"thread": {"_0": "m1"}},
                    }))
                    .unwrap(),
                );
            }
            store.registrations.extend([owing, stale]);
        })
        .unwrap();
    // The owed answer holds one gone ten minutes; one gone for longer than
    // an hour leaves anyway.
    let due = core.settled_leavers(vec!["owing".into(), "stale".into()]);
    assert_eq!(due, ["stale"]);
}
#[test]
fn a_frozen_unsent_answer_keeps_only_the_existing_one_hour_grace() {
    use crate::relay::store::{AutomaticReplyAttempt, Destination, Reply};
    let now = at("2026-12-02T12:00:00Z");
    let mut owner = automatic("pending", 1);
    owner.missing_since = Some("2026-12-02T11:50:00Z".into());
    let mut store = Store {
        replies: Some(vec![Reply {
            agent_id: owner.agent_id.clone(),
            message_id: "42".into(),
            destination: Destination::thread("42"),
            claimed: Some(true),
            sender_name: None,
            sender_address: None,
            channel_id: None,
            routing_version: Some(1),
        }]),
        automatic_reply_attempts: Some(vec![AutomaticReplyAttempt {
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
        }]),
        ..Store::default()
    };
    assert!(
        !awaits_reply(&store, &owner, now),
        "an absent current owner cannot hold a launch"
    );
    store.add(
        owner.clone(),
        crate::relay::workspace::Secret::new("at_grace_fixture"),
    );
    assert!(awaits_reply(&store, &owner, now));
    owner.missing_since = Some("2026-12-02T11:00:00Z".into());
    assert!(
        !awaits_reply(&store, &owner, now),
        "the existing one-hour bound is unchanged"
    );
    owner.missing_since = Some("2026-12-02T11:50:00Z".into());
    store.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true;
    assert!(
        !awaits_reply(&store, &owner, now),
        "a possibly sent answer does not defer cleanup"
    );
}

#[tokio::test]
async fn new18_roster_adopts_other_handle_unsent_state_and_keeps_unknown_work_closed() {
    use crate::relay::store::{AutomaticReplyAttempt, Destination, Reply, StoreHandle};
    use crate::relay::workspace::Secret;
    let temp = tempfile::tempdir().unwrap();
    let config = crate::relay::daemon::Config {
        paths: crate::relay::paths::CorePaths::for_socket(temp.path().join("core.sock")).unwrap(),
        home: temp.path().into(),
        app_data_dir: temp.path().join("app-data"),
        env: std::collections::BTreeMap::new(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: std::time::Duration::from_secs(3600),
        push_timing: crate::relay::push::PushTiming::default(),
        delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
    };
    let (core, _signals) = Core::new(config);
    let mut owner = automatic("new18-owing", 1);
    owner.reply_with_final_answer = Some(true);
    owner.missing_since = Some((chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339());
    let attempt = AutomaticReplyAttempt {
        agent_id: owner.agent_id.clone(),
        message_id: "new18-owed".into(),
        nonce: "new18-nonce".into(),
        sender_agent_id: owner.agent_id.clone(),
        invocation_id: None,
        base_url: owner.base_url.clone(),
        target: owner.target.clone(),
        destination: Destination::thread("new18-owed"),
        text: "frozen answer".into(),
        request_key: "new18-automatic-key".into(),
        may_have_sent: true,
    };
    core.store
        .update_current(|s| {
            s.add(owner.clone(), Secret::new("at_grace_fixture"));
            s.replies = Some(vec![Reply {
                agent_id: owner.agent_id.clone(),
                message_id: "new18-owed".into(),
                destination: Destination::thread("new18-owed"),
                claimed: Some(true),
                sender_name: Some("alice".into()),
                sender_address: None,
                channel_id: None,
                routing_version: Some(1),
            }]);
            s.automatic_reply_attempts = Some(vec![attempt]);
        })
        .unwrap();
    let other = StoreHandle::open(core.store.path(), "test");
    other
        .update_current(|s| s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = false)
        .unwrap();
    assert!(other.read(|s| s.owes_automatic_reply(&owner.agent_id)));
    core.store.update(|_| ()).unwrap();
    assert!(
        !core.store.read(|s| s.owes_automatic_reply(&owner.agent_id)),
        "ordinary no-op leaves the original handle genuinely stale"
    );
    assert!(
        core.settled_leavers(vec![owner.name.clone()]).is_empty(),
        "fresh owed state keeps the ended agent inside its one-hour grace"
    );
    assert!(core.store.read(|s| s.owes_automatic_reply(&owner.agent_id)));

    other
        .update_current(|s| s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true)
        .unwrap();
    assert_eq!(
        core.settled_leavers(vec![owner.name.clone()]),
        [owner.name.clone()],
        "possible HTTP with no local recovery memo does not gain an owed hold"
    );
    other
        .update_current(|s| {
            s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = false;
            s.registrations[0].missing_since =
                Some((chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339());
        })
        .unwrap();
    assert_eq!(
        core.settled_leavers(vec![owner.name.clone()]),
        [owner.name.clone()],
        "an unsent body does not extend the existing one-hour maximum"
    );
    let good = std::fs::read(core.store.path()).unwrap();
    std::fs::write(core.store.path(), b"not a readable current Store").unwrap();
    assert!(
        core.settled_leavers(vec![owner.name.clone()]).is_empty(),
        "failed fresh adoption does not authorize cleanup even from a previously removable cache"
    );
    std::fs::write(core.store.path(), good).unwrap();
    assert_eq!(core.settled_leavers(vec![owner.name.clone()]), [owner.name]);
}

// UNEXECUTED Reviewer-B-authored addition for agents/session_end_tests.rs.
#[tokio::test]
async fn cr19_an_empty_due_pass_never_reads_or_rewrites_the_store() {
    let home = tempfile::tempdir().unwrap();
    let config = crate::relay::daemon::Config {
        paths: crate::relay::paths::CorePaths::for_socket(home.path().join("core.sock")).unwrap(),
        home: home.path().into(),
        app_data_dir: home.path().join("app-data"),
        env: std::collections::BTreeMap::new(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: std::time::Duration::from_secs(3600),
        push_timing: crate::relay::push::PushTiming::default(),
        delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
    };
    let path = config
        .app_data_dir
        .join(crate::relay::app_store::STORE_FILE);
    let (core, _signals) = Core::new(config);
    let before = std::fs::read(&path).unwrap();
    let probe = crate::relay::store::StoreReadProbe::new(&path);
    let due = probe
        .observe(async { core.settled_leavers(Vec::new()) })
        .await;
    assert!(due.is_empty());
    assert_eq!(probe.count(), 0);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    // Nonempty candidates must still read fresh state, not use the new early return.
    std::fs::write(&path, b"not current Store authority").unwrap();
    let fault_probe = crate::relay::store::StoreReadProbe::new(&path);
    let due = fault_probe
        .observe(async { core.settled_leavers(vec!["gone".into()]) })
        .await;
    assert!(
        due.is_empty(),
        "unknown current state cannot justify a leaver"
    );
    assert_eq!(fault_probe.count(), 1);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"not current Store authority"
    );
}

// UNEXECUTED addition INSIDE agents/session_end_tests.rs.
#[test]
fn cr19_current_due_keeps_live_manual_unseen_and_recent_owed_registrations() {
    let now = at("2026-12-02T12:00:00Z");
    let mut s = Store::default();
    let mut r = automatic("due", 1);
    let ended = std::collections::HashSet::new();
    assert!(!current_removal_due(&s, &r, &ended, now));
    r.missing_since = Some("2026-12-02T11:55:01Z".into());
    assert!(!current_removal_due(&s, &r, &ended, now));
    r.missing_since = Some("2026-12-02T11:55:00Z".into());
    assert!(current_removal_due(&s, &r, &ended, now));
    r.missing_since = Some("2026-12-02T11:50:00Z".into());
    s.registrations.push(r.clone());
    s.replies = Some(vec![serde_json::from_value(serde_json::json!({
        "agentID":r.agent_id,"messageID":"42","routingVersion":1,
        "destination":{"thread":{"_0":"42"}}
    }))
    .unwrap()]);
    assert!(!current_removal_due(&s, &r, &ended, now));
    r.missing_since = Some("2026-12-02T11:00:00Z".into());
    assert!(
        current_removal_due(&s, &r, &ended, now),
        "existing one-hour bound unchanged"
    );
    r.missing_since = None;
    assert!(
        !current_removal_due(&s, &r, &ended, now),
        "revived registration is not due"
    );
    let mut manual = hand_added("manual", 2, false);
    manual.missing_since = Some("2026-01-01T00:00:00Z".into());
    assert!(!current_removal_due(&s, &manual, &ended, now));
    manual.archived_at = Some("2026-12-02T11:59:00Z".into());
    assert!(
        current_removal_due(&s, &manual, &ended, now),
        "real archive cleanup stays eligible"
    );
    let mut spawn = spawned("spawned", 3);
    spawn.missing_since = Some("2026-01-01T00:00:00Z".into());
    assert!(!current_removal_due(&s, &spawn, &ended, now));
    assert!(current_removal_due(
        &s,
        &spawn,
        &std::collections::HashSet::from([spawn.name.clone()]),
        now
    ));
}
