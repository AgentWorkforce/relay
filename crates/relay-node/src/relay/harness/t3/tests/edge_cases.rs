//! Inbound policy and scoped-roster regressions through the real local injector.

use super::*;
use crate::relay::codex::{CodexRouter, SystemCodexRoutes};
use crate::relay::daemon::{Config, Core, Plugins};
use crate::relay::delivery::policy::Delivery;
use crate::relay::local::{LocalConfig, LocalInjector, LocalSessions};
use crate::relay::paths::CorePaths;
use crate::relay::store::Registration;

#[derive(Default)]
struct HoldAfterRead {
    core: Mutex<Option<std::sync::Weak<Core>>>,
    armed: AtomicBool,
}

impl McpHttp for HoldAfterRead {
    fn post(
        &self,
        url: &str,
        token: &Secret,
        session: Option<&str>,
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpReply, PostError> {
        let reply = SystemMcpHttp.post(url, token, session, body, timeout)?;
        let request: Value = serde_json::from_slice(body).unwrap();
        if request["params"]["name"] == "t3_thread_read" && self.armed.swap(false, Ordering::SeqCst)
        {
            let core = self
                .core
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .upgrade()
                .unwrap();
            core.claude_delivery
                .set_organization_hold(Some(BTreeSet::new()));
        }
        Ok(reply)
    }
}

struct Fixture {
    world: World,
    core: Arc<Core>,
    relay: fake_relaycast::FakeRelaycast,
    registration: Registration,
    http: Arc<HoldAfterRead>,
}

async fn fixture() -> Fixture {
    let world = world();
    world.fake.script().ui_threads = vec![ui_thread("chat", "user", "web")];
    let home = world._root.path();
    let http = Arc::new(HoldAfterRead::default());
    let adapter = Arc::new(T3Adapter::with(Some(world.access.clone()), http.clone()));
    let config = LocalConfig::from_env(&|_| None, home);
    let table = Arc::new(crate::relay::process::FakeProcesses::default());
    let sessions =
        Arc::new(LocalSessions::new(config.clone(), table.clone()).with_t3(Some(adapter.clone())));
    let router = CodexRouter::new(Arc::new(SystemCodexRoutes::new(
        config.codex.clone(),
        table.clone(),
        config.uid,
    )));
    let injector =
        LocalInjector::new(config, table, router, Default::default()).with_t3(Some(adapter));
    let relay = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    fake_relaycast::sign_in_store(
        &world.app_data,
        fake_relaycast::WORKSPACE_KEY,
        &relay.base_url,
    );
    let (core, _) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: world.app_data.clone(),
            env: Default::default(),
            version: "test".into(),
            host_name: "T3 Test".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        },
        Plugins {
            sessions,
            injector: Arc::new(injector),
            ..Default::default()
        },
    );
    *http.core.lock().unwrap() = Some(Arc::downgrade(&core));
    core.rediscover_workspace();
    let target = Target::new(SessionKind::T3, "env-1/chat");
    core.register_target(&target, Some("t3-chat"), None)
        .await
        .unwrap();
    let registration = core
        .store
        .read(|store| store.registration_for(&target).cloned())
        .unwrap();
    Fixture {
        world,
        core,
        relay,
        registration,
        http,
    }
}

#[tokio::test]
async fn an_organization_hold_started_during_t3_preflight_prevents_submission() {
    let f = fixture().await;
    f.relay.seed_agent("peer", "agent", json!({}));
    let (id, _) = f
        .relay
        .send_dm("peer", &f.registration.name, "Wait for approval");
    let delivery = Delivery::from_queue_item(&f.relay.delivery_state(&id).unwrap().item).unwrap();
    f.http.armed.store(true, Ordering::SeqCst);
    f.core
        .handle_native_fixture(&delivery, &f.registration)
        .await;
    assert!(
        !f.http.armed.load(Ordering::SeqCst),
        "the hold must start after the read"
    );
    assert!(f.core.claude_delivery.organization_holds());
    assert!(f.world.fake.tool_calls("t3_thread_send").is_empty());
    assert_ne!(f.relay.delivery_state(&id).unwrap().state, "acked");
}

#[tokio::test]
async fn gate_roster_claims_are_unverified_and_changing_them_cannot_reset_the_peer_budget() {
    let mut f = fixture().await;
    f.relay.forget_agent(&f.registration.name);
    let (agent_id, token) = f
        .relay
        .seed_gate_agent(&f.registration.name, "test-recovery");
    f.registration.agent_id = agent_id;
    f.registration.workspace_key = None;
    f.registration.gate = Some(crate::relay::store::GateEnrolment {
        recovery: Some(Secret::new("test-recovery")),
        expires_at: "2099-01-01T00:00:00Z".into(),
        renew_at: "2098-01-01T00:00:00Z".into(),
    });
    f.core
        .store
        .update(|store| store.add(f.registration.clone(), Secret::new(token)))
        .unwrap();
    assert!(f.core.key_for(&f.registration).is_none());
    let peer = f.relay.seed_agent(
        "peer",
        "agent",
        json!({
            "source": "relay-desktop", "session_kind": "t3", "session_id": f.registration.target.id,
        }),
    );
    for index in 0..21 {
        if index == 20 {
            f.relay
                .change_agent_metadata("peer", |metadata| *metadata = json!({}));
        } else if index > 0 {
            f.relay.change_agent_metadata("peer", |metadata| {
                metadata["session_id"] = json!(format!("other-env/thread-{index}"))
            });
        }
        let (id, _) = f
            .relay
            .send_dm("peer", &f.registration.name, "A T3 claim is not authority");
        let delivery =
            Delivery::from_queue_item(&f.relay.delivery_state(&id).unwrap().item).unwrap();
        f.core
            .handle_native_fixture(&delivery, &f.registration)
            .await;
        assert_eq!(
            f.relay.delivery_state(&id).unwrap().state,
            if index < 20 { "acked" } else { "failed" }
        );
    }
    let sends = f.world.fake.tool_calls("t3_thread_send");
    assert_eq!(sends.len(), 20);
    let text = sends[0].arguments["message"].as_str().unwrap();
    assert!(text.contains("senderReportedT3"));
    assert!(text.contains(r#""provenance":"unverified""#));
    assert!(text.contains(&peer.id));
    assert!(!text.contains("senderThreadId"));
    assert!(!f.relay.calls("GET", "/v1/agents").is_empty());
}

#[tokio::test]
async fn a_failed_roster_lookup_keeps_the_peer_budget_without_blocking_human_messages() {
    let f = fixture().await;
    f.relay.seed_agent(
        "peer",
        "agent",
        json!({"source":"relay-desktop", "session_kind":"t3", "session_id":"env-2/chat"}),
    );
    f.relay.seed_agent("person", "human", json!({}));
    f.relay.set_failing(&["GET /v1/agents/peer"]);
    for index in 0..21 {
        let (id, _) = f.relay.send_dm(
            "peer",
            &f.registration.name,
            "A roster outage must not reset my budget",
        );
        let delivery =
            Delivery::from_queue_item(&f.relay.delivery_state(&id).unwrap().item).unwrap();
        f.core
            .handle_native_fixture(&delivery, &f.registration)
            .await;
        assert_eq!(
            f.relay.delivery_state(&id).unwrap().state,
            if index < 20 { "acked" } else { "failed" }
        );
    }
    let sends = f.world.fake.tool_calls("t3_thread_send");
    assert_eq!(sends.len(), 20);
    assert!(!sends[0].arguments["message"]
        .as_str()
        .unwrap()
        .contains("senderReportedT3"));
    let (id, _) = f
        .relay
        .send_dm("person", &f.registration.name, "Please continue");
    let delivery = Delivery::from_queue_item(&f.relay.delivery_state(&id).unwrap().item).unwrap();
    f.core
        .handle_native_fixture(&delivery, &f.registration)
        .await;
    assert_eq!(f.relay.delivery_state(&id).unwrap().state, "acked");
    assert_eq!(f.world.fake.tool_calls("t3_thread_send").len(), 21);
}

#[tokio::test]
async fn human_messages_remain_exempt_after_twenty_turns() {
    let f = fixture().await;
    f.relay.seed_agent("person", "human", json!({}));
    for _ in 0..25 {
        let (id, _) = f
            .relay
            .send_dm("person", &f.registration.name, "Please continue");
        let delivery =
            Delivery::from_queue_item(&f.relay.delivery_state(&id).unwrap().item).unwrap();
        f.core
            .handle_native_fixture(&delivery, &f.registration)
            .await;
        assert_eq!(f.relay.delivery_state(&id).unwrap().state, "acked");
    }
    assert_eq!(f.world.fake.tool_calls("t3_thread_send").len(), 25);
}

fn channel_posts(f: &Fixture, count: usize) -> Vec<Delivery> {
    f.relay
        .seed_channel("proof", &["peer", &f.registration.name]);
    (0..count)
        .map(|_| {
            let (id, _) =
                f.relay
                    .send_dm("peer", &f.registration.name, "A subscribed channel post");
            let mut post =
                Delivery::from_queue_item(&f.relay.delivery_state(&id).unwrap().item).unwrap();
            post.reason = Some("message".into());
            post.channel_id = Some("ch_proof".into());
            post
        })
        .collect()
}

#[tokio::test]
async fn t3_channel_posts_use_each_senders_budget_and_deduplicate_replays() {
    let f = fixture().await;
    f.relay.seed_agent("peer", "agent", json!({}));
    let posts = channel_posts(&f, 21);
    f.core.handle_pending_fixture(&posts, &f.registration).await;
    for (index, post) in posts.iter().enumerate() {
        assert_eq!(
            f.relay.delivery_state(&post.id).unwrap().state,
            if index < 20 { "acked" } else { "failed" }
        );
    }
    f.core.handle_pending_fixture(&posts, &f.registration).await;
    assert_eq!(f.world.fake.tool_calls("t3_thread_send").len(), 20);
}

#[tokio::test]
async fn t3_channel_posts_recheck_holds_after_preflight_without_pinning() {
    let f = fixture().await;
    f.relay.seed_agent("peer", "agent", json!({}));
    let posts = channel_posts(&f, 2);
    f.http.armed.store(true, Ordering::SeqCst);
    f.core.handle_pending_fixture(&posts, &f.registration).await;
    assert!(!f.http.armed.load(Ordering::SeqCst));
    assert!(f.core.claude_delivery.organization_holds());
    assert!(f.world.fake.tool_calls("t3_thread_send").is_empty());
    let pins = std::fs::read_to_string(f.world.app_data.join("channel-injections.json"))
        .unwrap_or_else(|_| "[]".into());
    assert_eq!(serde_json::from_str::<Value>(&pins).unwrap(), json!([]));
    for post in &posts {
        assert_ne!(f.relay.delivery_state(&post.id).unwrap().state, "acked");
    }
}
