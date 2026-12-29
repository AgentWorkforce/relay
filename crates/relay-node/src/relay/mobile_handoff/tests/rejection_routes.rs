//! Exercise the authenticated ack and normal delivery routes, rather than
//! relying only on the journal and capability predicates in isolation.
use super::*;
use crate::relay::delivery::session_text::InputSource;
use crate::relay::inject::Injector;
use crate::relay::local::{LocalConfig, LocalSessions};
use crate::relay::process::{FakeProcess, FakeProcesses};
use std::sync::Mutex;

#[derive(Default)]
struct Inbox(Mutex<Vec<String>>);
impl Injector for Inbox {
    fn inject(&self, _: &Target, _: &str, text: &str) -> InjectOutcome {
        self.0.lock().unwrap().push(text.into());
        InjectOutcome::Delivered
    }
    fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
        None
    }
}

struct Fixture {
    _home: tempfile::TempDir,
    _server: fake_relaycast::FakeRelaycast,
    core: Arc<Core>,
    registration: Registration,
    delivery: Delivery,
    inbox: Arc<Inbox>,
}

async fn fixture(sdk: bool) -> Fixture {
    fixture_with_gate(sdk, false).await.0
}

async fn fixture_with_gate(sdk: bool, guarded: bool) -> (Fixture, Option<impl Fn(bool, u64)>) {
    let server = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let owner = server.seed_agent("owner", "human", json!({}));
    let agent = server.seed_agent("claude-route-test", "agent", json!({}));
    let home = tempfile::tempdir().unwrap();
    let mut config = fixture_config(home.path());
    let registration: Registration = serde_json::from_value(json!({
        "name":agent.name,"agentID":agent.id,"target":{"kind":"claude-terminal", "id":"00000000-0000-4000-8000-000000000011"},
        "title":"Claude","baseURL":server.base_url,"workspaceKey":fake_relaycast::WORKSPACE_KEY,
        "registeredAt":"2026-10-24T00:00:00Z"
    })).unwrap();
    let gate = guarded.then(|| crate::relay::incumbent::test_gate(&mut config, &registration));
    let sessions: Arc<dyn SessionDirectory> = if sdk {
        let local = LocalConfig::from_env(&|_| None, home.path());
        std::fs::create_dir_all(local.claude.registry()).unwrap();
        std::fs::write(
            local.claude.registry().join("4100.json"),
            json!({
                "sessionId":registration.target.id,"pid":4100,"procStart":100,
                "messagingSocketPath":"/synthetic/claude.sock","kind":"interactive",
                "entrypoint":"sdk-cli","peerProtocol":1
            })
            .to_string(),
        )
        .unwrap();
        let table = Arc::new(FakeProcesses::default());
        table.insert(
            4100,
            FakeProcess {
                uid: local.uid,
                start: 100,
                arguments: vec!["claude".into(), "--input-format=stream-json".into()],
                ..Default::default()
            },
        );
        Arc::new(LocalSessions::new(local, table))
    } else {
        Arc::new(Directory(
            DiscoveredSession {
                target: registration.target.clone(),
                title: "Claude".into(),
                directory: None,
                updated_at_ms: None,
                host: None,
                live: true,
                holder: None,
            },
            Arc::new(Mutex::new(Some(Runtime {
                pid: 4100,
                start: 100,
                idle: true,
            }))),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            home.path().join(".claude"),
        ))
    };
    let inbox = Arc::new(Inbox::default());
    let (core, _) = Core::with_plugins(
        config,
        Plugins {
            cloud: Arc::new(SignedIn {
                base: server.base_url.clone(),
                owner: owner.id.clone(),
            }),
            sessions,
            injector: inbox.clone(),
            ..Plugins::default()
        },
    );
    core.store
        .update(|store| {
            store.cloud = Some(CloudWorkspace {
                key: Secret::new(fake_relaycast::WORKSPACE_KEY),
                base_url: server.base_url.clone(),
                ..Default::default()
            });
            store.mobile_claude_handoff = Some(true);
            store.add(registration.clone(), Secret::new(agent.token));
        })
        .unwrap();
    std::thread::scope(|scope| scope.spawn(|| core.rediscover_workspace()).join().unwrap());
    core.hub.update(|status| status.spawn = None);
    core.person_identity(false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while core.status().spawn.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    core.hub.update(|status| {
        status.spawn = Some(crate::relay::state::SpawnStatus {
            claim: Some(crate::relay::state::SpawnClaim {
                state: crate::relay::state::SpawnClaimState::Claimed,
                note: None,
            }),
            ..Default::default()
        })
    });
    core.install_mobile_claude_plugin().unwrap();
    let delivery = Delivery {
        id: "route-delivery".into(),
        message_id: "route-message".into(),
        sender: Some(owner.name),
        sender_id: Some(owner.id),
        reason: Some("dm".into()),
        text: Some("Continue".into()),
        ..Default::default()
    };
    (
        Fixture {
            _home: home,
            _server: server,
            core,
            registration,
            delivery,
            inbox,
        },
        gate,
    )
}

#[tokio::test]
async fn incumbent_pause_records_existing_lease_but_defers_answer_until_resume() {
    let (f, gate) = fixture_with_gate(false, true).await;
    let gate = gate.unwrap();
    gate(false, 1);
    let bridge = Outbound::new(f.core.clone(), Arc::new(NoDirect));
    let uid = crate::relay::peer::current_uid();
    assert!(matches!(
        f.core
            .deliver_mobile_owner(&f.registration, &f.delivery, "Continue")
            .await,
        InjectOutcome::Waiting(_)
    ));
    let poll = request("poll", json!({"version":"2.1.310"}));
    let submit = bridge.handle(4100, uid, &poll).await.unwrap();
    assert_eq!(submit["action"], "submit");
    gate(true, 2);
    let ack = request(
        "ack",
        json!({"lease_id":submit["lease_id"],"outcome":"started"}),
    );
    assert!(bridge.handle(4102, uid, &ack).await.is_err());
    assert_eq!(
        bridge.handle(4100, uid, &ack).await.unwrap(),
        json!({"accepted":true})
    );
    assert!(bridge.handle(4100, uid, &ack).await.is_err());
    let answer = request(
        "result",
        json!({"control_token":submit["control_token"],"turn_id":"turn-1","text":"Done","reason":"answer"}),
    );
    for req in [&poll, &answer] {
        assert_eq!(
            bridge.handle(4100, uid, req).await.unwrap_err().code,
            "registration_held"
        );
    }
    let sent = || {
        f._server
            .requests()
            .iter()
            .filter(|r| r.method == "POST" && r.body["text"] == "Done")
            .count()
    };
    assert_eq!(sent(), 0);
    gate(false, 3);
    assert_eq!(
        bridge.handle(4100, uid, &answer).await.unwrap(),
        json!({"accepted":true})
    );
    assert_eq!(sent(), 1);
}

#[tokio::test]
async fn failed_ack_persists_reason_revokes_provisional_control_and_never_falls_back() {
    let f = fixture(false).await;
    let bridge = Outbound::new(f.core.clone(), Arc::new(NoDirect));
    let uid = crate::relay::peer::current_uid();
    assert!(matches!(
        f.core
            .deliver_mobile_owner(&f.registration, &f.delivery, "Continue")
            .await,
        InjectOutcome::Waiting(_)
    ));
    let poll = request("poll", json!({"version":"2.1.310"}));
    let submit = bridge.handle(4100, uid, &poll).await.unwrap();
    assert_eq!(submit["refusal_codes"], true);
    let binding = f
        .core
        .mobile_handoff_binding(&f.registration)
        .await
        .unwrap();
    let runtime = Runtime {
        pid: 4100,
        start: 100,
        idle: true,
    };
    let token = submit["control_token"].as_str().unwrap();
    assert!(f
        .core
        .mobile_handoff_control_valid(&binding, &runtime, token, false));
    bridge
        .handle(
            4100,
            uid,
            &request(
                "ack",
                json!({
                    "lease_id":submit["lease_id"],"outcome":"failed","refusal":"stopped"
                }),
            ),
        )
        .await
        .unwrap();
    assert!(!f
        .core
        .mobile_handoff_control_valid(&binding, &runtime, token, false));
    let persisted = journal::edit(&f.core.config.app_data_dir, |queue| {
        Ok((
            queue.previous(
                &binding.scope,
                &f.delivery.id,
                true,
                crate::relay::state::now_ms(),
            ),
            queue.notice(&binding.scope),
        ))
    })
    .unwrap();
    assert_eq!(
        persisted,
        (
            Some(journal::Outcome::Refused(Refusal::Stopped)),
            Refusal::Stopped.notice()
        )
    );
    assert_eq!(
        f.core
            .deliver_session_text(
                &f.registration,
                &f.delivery,
                "Continue".into(),
                InputSource::Owner
            )
            .await,
        InjectOutcome::Refused(Refusal::Stopped.notice().into())
    );
    assert!(f.inbox.0.lock().unwrap().is_empty());
    assert_eq!(
        bridge.handle(4100, uid, &poll).await.unwrap(),
        json!({"action":null})
    );
}

#[tokio::test]
async fn sdk_owners_wait_for_native_input_while_peers_keep_the_inbox() {
    let f = fixture(true).await;
    for (round, enabled) in [true, false, true].into_iter().enumerate() {
        f.core
            .store
            .update(|store| store.mobile_claude_handoff = Some(enabled))
            .unwrap();
        f.core.refresh_mobile_claude_plugin();
        assert!(!f.core.mobile_handoff_enabled(&f.registration));
        for (index, source) in [InputSource::Peer, InputSource::Owner, InputSource::Teammate]
            .into_iter()
            .enumerate()
        {
            let mut delivery = f.delivery.clone();
            delivery.id = format!("sdk-{round}-{index}");
            let outcome = f
                .core
                .deliver_session_text(&f.registration, &delivery, "SDK inbox".into(), source)
                .await;
            if source == InputSource::Owner {
                assert!(
                    matches!(outcome, InjectOutcome::Refused(reason) if reason.contains("unsupported"))
                );
            } else {
                assert_eq!(outcome, InjectOutcome::Delivered);
            }
        }
    }
    assert_eq!(f.inbox.0.lock().unwrap().len(), 6);
    assert!(
        !f.core
            .config
            .app_data_dir
            .join("mobile-claude-handoff/queue.json")
            .exists()
            || !f.core.mobile_handoff_pending(&f.registration).unwrap()
    );
}

#[tokio::test]
async fn mobile_owner_lookup_failure_waits_without_enqueuing_or_permanent_refusal() {
    let f = fixture(false).await;
    let (_, _, source) = f
        .core
        .session_text(&f.registration, (&f.delivery, None), false, false)
        .await;
    assert_eq!(source, InputSource::Owner);
    f._server.set_failing(&["GET /v1/agents/owner"]);
    assert!(matches!(
        f.core
            .deliver_mobile_owner(&f.registration, &f.delivery, "continue")
            .await,
        InjectOutcome::Waiting(_)
    ));
    assert!(!f.core.mobile_handoff_pending(&f.registration).unwrap());
    assert!(!f.core.store.read(|s| s.was_refused(&f.delivery.id)));
    assert!(f.inbox.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn host_owned_owner_dm_takes_the_inbox_and_later_peers_still_work() {
    for entrypoint in ["sdk-cli", "claude-desktop"] {
        let f = fixture(true).await;
        rewrite_entrypoint(&f, entrypoint);
        let (owner, later) = owner_and_peer(&f, "owner via inbox");
        f.core.handle_native_fixture(&owner, &f.registration).await;
        f.core.handle_native_fixture(&later, &f.registration).await;
        assert_eq!(
            f._server.delivery_state(&owner.id).unwrap().state,
            "acked",
            "{entrypoint}"
        );
        assert_eq!(
            f._server.delivery_state(&later.id).unwrap().state,
            "acked",
            "{entrypoint}"
        );
        assert!(!f.core.native_input_selected(&f.registration, &owner));
        let inbox = f.inbox.0.lock().unwrap();
        assert_eq!(inbox.len(), 2, "{entrypoint}");
        // A peer's framing, never unattributed owner input.
        assert!(inbox[0].contains("owner via inbox") && inbox[0] != "owner via inbox");
        assert!(inbox[1].contains("peer still works"));
    }
}

#[tokio::test]
async fn selected_owner_delivery_never_falls_back_to_the_inbox() {
    let f = fixture(true).await;
    let (owner, later) = owner_and_peer(&f, "owner already selected");
    assert!(f.core.pin_native_input(&f.registration, &owner));
    f.core.handle_native_fixture(&owner, &f.registration).await;
    f.core.handle_native_fixture(&later, &f.registration).await;
    assert_eq!(f._server.delivery_state(&owner.id).unwrap().state, "failed");
    assert_eq!(f._server.delivery_state(&later.id).unwrap().state, "acked");
    let inbox = f.inbox.0.lock().unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(!inbox[0].contains("owner already selected"));
}

#[tokio::test]
async fn a_declared_managed_headless_channel_keeps_the_owner_off_the_inbox() {
    let f = fixture(true).await;
    let descriptor = f.core.managed_headless_descriptor_path(&f.registration);
    std::fs::create_dir_all(descriptor.parent().unwrap()).unwrap();
    std::fs::write(&descriptor, "{}").unwrap();
    assert!(f.core.managed_headless_declared(&f.registration));
    let (owner, _) = owner_and_peer(&f, "owner for the managed channel");
    f.core.handle_native_fixture(&owner, &f.registration).await;
    assert_ne!(f._server.delivery_state(&owner.id).unwrap().state, "acked");
    assert!(f.inbox.0.lock().unwrap().is_empty());
}

#[test]
fn only_positive_evidence_says_a_host_owns_claude_input() {
    let table = FakeProcesses::default();
    let session = |pid: i32, entrypoint: &str| {
        crate::relay::claude::TerminalSession::decode(
            json!({
                "sessionId":"00000000-0000-4000-8000-000000000012","pid":pid,
                "messagingSocketPath":"/synthetic/claude.sock","kind":"interactive",
                "entrypoint":entrypoint,"peerProtocol":1
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap()
    };
    for (pid, arguments) in [
        (1, vec!["claude", "--input-format", "stream-json"]),
        (2, vec!["claude", "--input-format=json"]),
        (3, vec!["claude", "-p", "hi"]),
        (4, vec!["claude"]),
        (5, vec![]),
    ] {
        table.insert(
            pid,
            FakeProcess {
                arguments: arguments.into_iter().map(String::from).collect(),
                ..Default::default()
            },
        );
    }
    let owns =
        |pid, entrypoint| crate::relay::claude::host_owns_input(&table, &session(pid, entrypoint));
    assert!(owns(1, "claude-desktop"));
    assert!(owns(2, "cli"));
    assert!(owns(3, "cli"));
    assert!(!owns(4, "cli"));
    // An unreadable command line or no terminal is not evidence.
    assert!(!owns(5, "cli"));
    assert!(owns(5, "sdk-ts"));
}

fn rewrite_entrypoint(f: &Fixture, entrypoint: &str) {
    let local = LocalConfig::from_env(&|_| None, f._home.path());
    std::fs::write(
        local.claude.registry().join("4100.json"),
        json!({
            "sessionId":f.registration.target.id,"pid":4100,"procStart":100,
            "messagingSocketPath":"/synthetic/claude.sock","kind":"interactive",
            "entrypoint":entrypoint,"peerProtocol":1
        })
        .to_string(),
    )
    .unwrap();
}

/// The owner's DM and a later teammate's DM, both queued on Relaycast.
fn owner_and_peer(f: &Fixture, owner_text: &str) -> (Delivery, Delivery) {
    let peer = f._server.seed_agent("teammate", "agent", json!({}));
    let (id, message) = f
        ._server
        .queue(&f.registration.name, "dm", None, "owner", owner_text);
    let mut owner = f.delivery.clone();
    owner.id = id;
    owner.message_id = message;
    owner.text = Some(owner_text.into());
    owner.created_at_ms = Some(1);
    let (peer_id, peer_message) = f._server.queue(
        &f.registration.name,
        "dm",
        None,
        "teammate",
        "peer still works",
    );
    let mut later = owner.clone();
    later.id = peer_id;
    later.message_id = peer_message;
    later.sender_id = Some(peer.id);
    later.sender = Some(peer.name);
    later.text = Some("peer still works".into());
    later.created_at_ms = Some(2);
    (owner, later)
}
