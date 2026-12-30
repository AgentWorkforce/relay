//! Exercise source classification and dispatch together, without provider processes.
use super::*;
use crate::relay::cloud_session::{AgentOwner, CloudAccess, CloudAccount, CloudError};
use crate::relay::daemon::{Config, Plugins};
use crate::relay::inject::{DeliveryRoute, InjectOutcome, Injector};
use crate::relay::managed_sessions::ManagedAuthority;
use crate::relay::sessions::{DiscoveredSession, SessionDirectory};
use crate::relay::spawn::launch::{
    Launch, LaunchError, Launched, Message, SpawnedProcess, Spawner, Started,
};
use crate::relay::store::{CloudWorkspace, SessionKind, Target};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

#[path = "../../../../tests/support/fake_relaycast.rs"]
mod fake_relaycast;

struct SignedIn {
    base: String,
    owner: String,
    /// The owner-input verdict Cloud gives; `None` is the default adapter's
    /// `Unsupported`.
    owner_input: Mutex<Option<crate::relay::cloud_session::OwnerInputVerdict>>,
}
impl CloudAccess for SignedIn {
    fn attest_owner_input(
        &self,
        _: crate::relay::cloud_session::OwnerInputBinding,
    ) -> BoxFuture<'_, crate::relay::cloud_session::OwnerInputVerdict> {
        let verdict = self.owner_input.lock().unwrap().clone();
        Box::pin(async move {
            verdict.unwrap_or(crate::relay::cloud_session::OwnerInputVerdict::Unsupported)
        })
    }
    fn account(&self) -> Option<CloudAccount> {
        Some(CloudAccount {
            site_url: self.base.clone(),
            workspace_id: "cloud-workspace".into(),
            user_id: Some("person".into()),
        })
    }
    fn agent_owner(&self) -> Option<AgentOwner> {
        Some(AgentOwner {
            user_id: "person".into(),
            workspace_id: Some("cloud-workspace".into()),
        })
    }
    fn request(
        &self,
        _: &'static str,
        path: String,
        _: Option<Value>,
    ) -> BoxFuture<'_, Result<Value, CloudError>> {
        Box::pin(async move {
            Ok(if path.ends_with("/messaging/identity/credential") {
                json!({"identity":{"name":"owner","agentId":self.owner,"token":"at_owner","relaycastUrl":self.base}})
            } else {
                Value::Null
            })
        })
    }
}

#[derive(Default)]
struct Managed {
    codex_app_host: AtomicBool,
    claude_host: AtomicBool,
}
impl SessionDirectory for Managed {
    fn sessions(&self) -> Vec<DiscoveredSession> {
        vec![]
    }
    fn codex_app_host_owns_input(&self, target: &Target) -> Option<bool> {
        (target.kind == SessionKind::Codex).then(|| self.codex_app_host.load(Ordering::SeqCst))
    }
    fn claude_host_owns_input(&self, target: &Target) -> Option<bool> {
        (target.kind == SessionKind::ClaudeTerminal)
            .then(|| self.claude_host.load(Ordering::SeqCst))
    }
    fn managed_authority(&self, target: &Target) -> Option<ManagedAuthority> {
        (target.kind == SessionKind::OpenCode).then(|| ManagedAuthority {
            workspace_id: "rw_source".into(),
            owner_id: "person".into(),
            owner_uid: crate::relay::peer::current_uid(),
        })
    }
}

#[derive(Default)]
struct Routes {
    owner: Mutex<Vec<String>>,
    requester: Mutex<Vec<String>>,
    peer: Mutex<Vec<String>>,
    accept_peer: AtomicBool,
    observe_peer: AtomicBool,
}
impl Injector for Routes {
    fn reply_hint(
        &self,
        target: &Target,
        to: Option<&str>,
        _: Option<&str>,
        parent: &str,
    ) -> Option<String> {
        (target.kind == SessionKind::Grok).then(|| {
            format!(
                "[reply: send to={} reply_to={parent}]",
                to.unwrap_or("owner")
            )
        })
    }
    fn inject(&self, _: &Target, _: &str, text: &str) -> InjectOutcome {
        if self.observe_peer.load(Ordering::SeqCst)
            && self.peer.lock().unwrap().iter().any(|held| held == text)
        {
            return InjectOutcome::Delivered;
        }
        self.peer.lock().unwrap().push(text.into());
        if self.accept_peer.load(Ordering::SeqCst) {
            InjectOutcome::Accepted("Queued in the Codex inbox".into())
        } else {
            InjectOutcome::Delivered
        }
    }
    fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
        None
    }
    fn native_continuation(&self, _: &Registration) -> bool {
        true
    }
    fn inject_native(
        &self,
        _: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        assert!(route.native);
        if let Err(outcome) = admit.check() {
            return outcome;
        }
        self.owner.lock().unwrap().push(text.into());
        InjectOutcome::Delivered
    }
}
impl Spawner for Routes {
    fn available(&self) -> Vec<crate::relay::harness::HarnessId> {
        vec![]
    }
    fn launch(&self, _: &Launch, _: Started) -> Result<Launched, LaunchError> {
        panic!("no process launch")
    }
    fn alive(&self, _: &Target, _: Option<&SpawnedProcess>) -> bool {
        true
    }
    fn stop(&self, _: &Target, _: Option<&SpawnedProcess>) {}
    fn native_input(&self, target: &Target) -> bool {
        matches!(
            target.kind,
            SessionKind::ClaudeTerminal
                | SessionKind::Codex
                | SessionKind::Grok
                | SessionKind::Devin
                | SessionKind::OpenCode
                | SessionKind::Antigravity
        )
    }
    fn deliver_checked(
        &self,
        target: &Target,
        message: &Message,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        if let Err(outcome) = admit.check() {
            return Some(outcome);
        }
        self.deliver(target, message)
    }
    fn deliver(&self, _: &Target, message: &Message) -> Option<InjectOutcome> {
        if !message.native {
            return None;
        }
        self.requester.lock().unwrap().push(message.text.into());
        Some(InjectOutcome::Delivered)
    }
}

struct Fixture {
    _home: tempfile::TempDir,
    _server: fake_relaycast::FakeRelaycast,
    core: Arc<Core>,
    cloud: Arc<SignedIn>,
    routes: Arc<Routes>,
    sessions: Arc<Managed>,
    registration: Registration,
    requester: Delivery,
    owner: Delivery,
}
async fn fixture(kind: SessionKind, mobile: bool) -> Fixture {
    fixture_of(kind, mobile, true).await
}

/// [`fixture`], its session spawned here or opened by a person.
async fn fixture_of(kind: SessionKind, mobile: bool, spawned: bool) -> Fixture {
    with_fence(kind, mobile, spawned, false).await
}

async fn with_fence(kind: SessionKind, mobile: bool, spawned: bool, fenced: bool) -> Fixture {
    let server = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let owner = server.seed_agent("owner", "human", json!({}));
    let requester = server.seed_agent("requester", "agent", json!({}));
    let child = server.seed_agent("child", "agent", json!({}));
    let home = tempfile::tempdir().unwrap();
    let routes = Arc::new(Routes::default());
    let sessions = Arc::new(Managed::default());
    let mut env = std::collections::BTreeMap::new();
    if fenced {
        use sha2::{Digest, Sha256};
        let path = home.path().join("binding.json");
        let binding = serde_json::to_vec(&json!({
          "name":child.name,"target":{"kind":kind,"id":"01a16f54-f5f0-7d10-b9d5-bef66e02d007"},
          "routes":[
            {"agent_id":child.id,"base_url":server.base_url,"registered_at":"2026-10-26T00:00:00Z"},
            {"agent_id":"other","base_url":"https://second.invalid","registered_at":"2026-10-26T00:00:00Z"}
          ]
        })).unwrap();
        std::fs::write(&path, &binding).unwrap();
        env.insert(
            "AGENT_RELAY_INCUMBENT_FENCE".to_owned(),
            format!("{:x}:{}", Sha256::digest(&binding), path.display()),
        );
    }
    let config = Config {
        paths: crate::relay::paths::CorePaths::for_socket(home.path().join("core.sock")).unwrap(),
        home: home.path().into(),
        app_data_dir: home.path().join("app-data"),
        env,
        version: "test".into(),
        host_name: "source-test".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: Default::default(),
        delivery_timing: Default::default(),
    };
    let cloud = Arc::new(SignedIn {
        base: server.base_url.clone(),
        owner: owner.id.clone(),
        owner_input: Mutex::new(None),
    });
    let (core, _) = Core::with_plugins(
        config,
        Plugins {
            cloud: cloud.clone(),
            sessions: sessions.clone(),
            injector: routes.clone(),
            spawner: routes.clone(),
            ..Plugins::default()
        },
    );
    let harness = match kind {
        SessionKind::ClaudeTerminal => "claude",
        SessionKind::Codex => "codex",
        SessionKind::Grok => "grok",
        SessionKind::Devin => "devin",
        SessionKind::Antigravity => "agy",
        _ => "opencode",
    };
    let mut registration: Registration = serde_json::from_value(json!({
        "name":child.name,"agentID":child.id,"target":{"kind":"opencode","id":"01a16f54-f5f0-7d10-b9d5-bef66e02d007"},
        "title":"Source test", "baseURL":server.base_url,"workspaceKey":fake_relaycast::WORKSPACE_KEY,
        "registeredAt":"2026-10-26T00:00:00Z", "spawn":{"nodeID":"node", "nodeName":"source-test", "invocationID":"source",
            "harness":harness,"requester":{"name":requester.name,"agentID":requester.id}}
    })).unwrap();
    registration.target.kind = kind;
    if !spawned {
        registration.spawn = None;
    }
    core.store
        .update(|store| {
            store.cloud = Some(CloudWorkspace {
                key: Secret::new(fake_relaycast::WORKSPACE_KEY),
                base_url: server.base_url.clone(),
                workspace_id: Some("rw_source".into()),
                ..Default::default()
            });
            store.mobile_native_continuation = Some(mobile);
            store.extras.spawn_native_input = Some(true);
            store.add(registration.clone(), Secret::new(child.token.clone()));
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
    let make = |name: &str, id: String| Delivery {
        id: format!("delivery-{name}"),
        message_id: format!("message-{name}"),
        sender: Some(name.into()),
        sender_id: Some(id),
        reason: Some("dm".into()),
        text: Some("Continue the existing task".into()),
        ..Default::default()
    };
    Fixture {
        _home: home,
        _server: server,
        core,
        cloud,
        routes,
        sessions,
        registration,
        requester: make("requester", requester.id),
        owner: make("owner", owner.id),
    }
}

#[tokio::test]
async fn codex_app_host_uses_peer_inbox_before_native_selection() {
    let mut f = fixture(SessionKind::Codex, true).await;
    f.sessions.codex_app_host.store(true, Ordering::SeqCst);
    // This is a person's existing ChatGPT-hosted Codex chat, not a spawn.
    f.registration.spawn = None;

    let (text, _, source) = f
        .core
        .session_text(&f.registration, (&f.owner, None), false, false)
        .await;
    assert_eq!(source, InputSource::Peer);
    assert!(!f.core.native_input_selected(&f.registration, &f.owner));
    assert_eq!(
        f.core
            .deliver_session_text(&f.registration, &f.owner, text, source)
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(f.routes.peer.lock().unwrap().len(), 1);
    assert!(f.routes.owner.lock().unwrap().is_empty());

    // An older choice stays native even if the app host is recognized later.
    let pinned = again(&f.owner, "previous-native");
    assert!(f.core.pin_native_input(&f.registration, &pinned));
    let (_, _, source) = f
        .core
        .session_text(&f.registration, (&pinned, None), false, false)
        .await;
    assert_eq!(source, InputSource::Owner);
}

// A phone DM to an Antigravity chat the person opened was refused as
// unsupported native owner input; it must take the hook inbox instead.
#[tokio::test]
async fn person_started_antigravity_takes_the_owner_dm_on_its_hook_inbox() {
    let mut f = fixture(SessionKind::Antigravity, true).await;
    f.registration.spawn = None;

    let (text, _, source) = f
        .core
        .session_text(&f.registration, (&f.owner, None), false, false)
        .await;
    assert_eq!(source, InputSource::Peer);
    assert!(!f.core.native_input_selected(&f.registration, &f.owner));
    assert_eq!(
        f.core
            .deliver_session_text(&f.registration, &f.owner, text, source)
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(f.routes.peer.lock().unwrap().len(), 1);
    assert!(f.routes.owner.lock().unwrap().is_empty());

    // An older native choice never falls back to the inbox.
    let pinned = again(&f.owner, "previous-native");
    assert!(f.core.pin_native_input(&f.registration, &pinned));
    let (_, _, source) = f
        .core
        .session_text(&f.registration, (&pinned, None), false, false)
        .await;
    assert_eq!(source, InputSource::Owner);
}

#[tokio::test]
async fn accepted_codex_inbox_handoff_stays_peer_on_retry() {
    let mut f = fixture(SessionKind::Codex, true).await;
    f.sessions.codex_app_host.store(true, Ordering::SeqCst);
    f.routes.accept_peer.store(true, Ordering::SeqCst);
    f.registration.spawn = None;
    let (text, _, source) = f
        .core
        .session_text(&f.registration, (&f.owner, None), false, false)
        .await;
    assert_eq!(source, InputSource::Peer);
    let outcome = f
        .core
        .deliver_session_text(&f.registration, &f.owner, text, source)
        .await;
    assert!(matches!(outcome, InjectOutcome::Accepted(_)));
    f.core.keep_waiting(&f.registration, &f.owner, &outcome);

    // A later pass no longer recognizes the app window and native input is
    // disabled, but the earlier accepted peer handoff still owns the retry.
    f.sessions.codex_app_host.store(false, Ordering::SeqCst);
    f.core
        .store
        .update(|store| store.mobile_native_continuation = Some(false))
        .unwrap();
    let (_, _, source) = f
        .core
        .session_text(&f.registration, (&f.owner, None), false, false)
        .await;
    assert_eq!(source, InputSource::Peer);
    assert!(!f.core.native_input_selected(&f.registration, &f.owner));
    assert!(f.core.delivery_handed_over(&f.owner.id));
    assert!(f.routes.owner.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn accepted_codex_peer_handoff_ignores_later_native_guard_without_reinjection() {
    let mut f = fixture(SessionKind::Codex, true).await;
    f.sessions.codex_app_host.store(true, Ordering::SeqCst);
    f.routes.accept_peer.store(true, Ordering::SeqCst);
    f.registration.spawn = None;
    f.core
        .store
        .update(|store| {
            store
                .registrations
                .iter_mut()
                .find(|entry| entry.agent_id == f.registration.agent_id)
                .unwrap()
                .spawn = None;
        })
        .unwrap();

    let (text, _, source) = f
        .core
        .session_text(&f.registration, (&f.owner, None), false, false)
        .await;
    assert_eq!(source, InputSource::Peer);
    let outcome = f
        .core
        .deliver_session_text(&f.registration, &f.owner, text, source)
        .await;
    assert!(matches!(outcome, InjectOutcome::Accepted(_)));
    f.core.keep_waiting(&f.registration, &f.owner, &outcome);
    assert!(f.core.delivery_handed_over(&f.owner.id));
    assert_eq!(f.routes.peer.lock().unwrap().len(), 1);

    // A native owner route appears before the retry, while mobile native
    // continuation remains on. The prior peer route has already accepted
    // this exact message and must be observed instead of guarded or resent.
    f.core
        .store
        .update(|store| {
            store
                .registrations
                .iter_mut()
                .find(|entry| entry.agent_id == f.registration.agent_id)
                .unwrap()
                .spawn
                .as_mut()
                .unwrap()
                .taken_over_at = Some("2026-11-12T00:00:00Z".into());
        })
        .unwrap();
    f.sessions.codex_app_host.store(false, Ordering::SeqCst);
    assert!(f.core.native_continuation_capable(&f.registration).await);
    assert!(matches!(
        f.core
            .native_continuation_peer_guard(&f.registration, &f.owner)
            .await,
        Some(InjectOutcome::Waiting(_))
    ));
    f.routes.observe_peer.store(true, Ordering::SeqCst);
    let (text, _, source) = f
        .core
        .session_text(&f.registration, (&f.owner, None), false, false)
        .await;
    assert_eq!(source, InputSource::Peer);
    assert_eq!(
        f.core
            .deliver_session_text(&f.registration, &f.owner, text, source)
            .await,
        InjectOutcome::Delivered
    );
    assert!(f.core.delivery_handed_over(&f.owner.id));
    assert_eq!(f.routes.peer.lock().unwrap().len(), 1);
    assert!(f.routes.owner.lock().unwrap().is_empty());
    assert!(!f.core.native_input_selected(&f.registration, &f.owner));
}

async fn deliver(f: &Fixture, delivery: &Delivery) -> (InputSource, String) {
    let (text, _, source) = f
        .core
        .session_text(&f.registration, (delivery, None), false, false)
        .await;
    assert_eq!(
        f.core
            .deliver_session_text(&f.registration, delivery, text.clone(), source)
            .await,
        InjectOutcome::Delivered
    );
    (source, text)
}

#[tokio::test]
async fn copilot_session_text_uses_compact_reply_routing_and_claude_cloud_keeps_its_hint() {
    for kind in [SessionKind::Copilot, SessionKind::ClaudeCloud] {
        let f = fixture_of(kind, false, false).await;
        let mut delivery = f.requester.clone();
        delivery.message_id = "42".into();
        delivery.sender_address = Some("requester@remote".into());
        let link_address = f
            .core
            .store
            .read(|store| store.link_address_for(&f.registration, &f.core.machine_prefix));
        let (text, _, _) = f
            .core
            .session_text(&f.registration, (&delivery, None), false, false)
            .await;
        assert_eq!(
            crate::relay::delivery::policy::MessageRef::in_text(&text),
            Some(crate::relay::delivery::policy::MessageRef::of("42"))
        );
        assert!(
            text.contains("from @requester (requester@remote)"),
            "{text}"
        );
        assert!(text.contains("send_relay_message to=\"requester@remote\" reply_to=\"42\""));
        // In a channel thread others read, an exact address is refused: the
        // reply command names the sender instead.
        let mut shared = delivery.clone();
        shared.reason = Some("thread-reply".into());
        shared.channel_id = Some("ch_team".into());
        let lines = f.core.dm_reply_lines(&f.registration, &shared).await;
        let lines = lines.unwrap();
        assert!(
            lines.contains("send_relay_message to=\"requester\" reply_to=\"42\""),
            "{lines}"
        );
        assert!(text.contains(&format!("join_relay desktop_address=\"{link_address}\"")));
        if kind == SessionKind::Copilot {
            assert!(text.contains("Never switch connectors; report failure."));
            assert!(!text.contains(crate::relay::hosted_mcp::ROUTE_LINE));
        } else {
            assert!(text.contains(crate::relay::hosted_mcp::ROUTE_LINE));
        }
    }
}

#[tokio::test]
async fn requester_native_source_keeps_spawn_route_for_all_supported_kinds_and_mobile_flags() {
    for kind in [
        SessionKind::OpenCode,
        SessionKind::Codex,
        SessionKind::ClaudeTerminal,
    ] {
        for mobile in [false, true] {
            let f = fixture(kind, mobile).await;
            let (source, text) = deliver(&f, &f.requester).await;
            assert_eq!(source, InputSource::Requester);
            assert!(text.starts_with("[Agent Relay native input — from @requester"));
            // A native turn still says Agent Relay verified who sent it; on
            // a computer whose ownership is verified, with the person's
            // authority.
            assert_eq!(
                text.lines().nth(1),
                Some(crate::relay::delivery::policy::OWNER_AUTHORITY_LINE),
                "{kind:?}: {text}"
            );
            assert!(crate::relay::delivery::policy::owner_authority_framed(
                &text
            ));
            assert_eq!(
                crate::relay::delivery::policy::MessageRef::in_text(&text),
                Some(crate::relay::delivery::policy::MessageRef::of(
                    &f.requester.message_id
                ))
            );
            assert_eq!(f.routes.requester.lock().unwrap().len(), 1);
            assert!(f.routes.owner.lock().unwrap().is_empty());
            assert!(f.routes.peer.lock().unwrap().is_empty());
            for reference in ["0123456789abcdef", "cxm-0123456789abcdef"] {
                let mut approval = f.requester.clone();
                approval.text = Some(format!("approve {reference}"));
                assert!(
                    matches!(
                        f.core.owner_reply(&f.registration, &approval).await,
                        OwnerReply::NotOne
                    ),
                    "requester native input never grants human approval authority"
                );
            }
        }
    }
}

// The owner's message to a spawned OpenCode is native either way: with
// mobile continuation on it is the plain owner turn that route takes; off,
// it is native input through the spawn route, reply context kept, never a
// peer message.
#[tokio::test]
async fn spawned_opencode_owner_is_native_with_or_without_mobile_continuation() {
    for mobile in [false, true] {
        let f = fixture(SessionKind::OpenCode, mobile).await;
        f.core
            .store
            .update(|store| store.accept_spawns = Some(false))
            .unwrap();
        let (source, text) = deliver(&f, &f.owner).await;
        assert_eq!(source, InputSource::Owner);
        assert_eq!(f.routes.owner.lock().unwrap().len(), 1);
        assert!(f.routes.requester.lock().unwrap().is_empty());
        assert!(f.routes.peer.lock().unwrap().is_empty());
        assert_eq!(text, f.owner.text.clone().unwrap());
    }
}

// The owner's direct message, from the desktop or a phone, reaches every
// spawned harness that takes native input over its own input, never as a
// peer message: a plain user turn in Codex and Claude, native input that
// keeps the reply context in the others. A reply in a thread of the DM, or
// a DM read from the delivery queue, is the same.
#[tokio::test]
async fn owner_messages_to_every_spawned_harness_are_native() {
    for kind in [
        SessionKind::Grok,
        SessionKind::Devin,
        SessionKind::OpenCode,
        SessionKind::Codex,
        SessionKind::ClaudeTerminal,
        // A spawned `agy` keeps its native owner route and never the inbox.
        SessionKind::Antigravity,
    ] {
        let threaded = |f: &Fixture| Delivery {
            id: "delivery-owner-thread".into(),
            message_id: "message-owner-thread".into(),
            reason: Some("thread-reply".into()),
            channel_id: Some("dmch_pair".into()),
            thread_id: Some("message-child".into()),
            ..f.owner.clone()
        };
        let f = fixture(kind, false).await;
        for message in [f.owner.clone(), threaded(&f)] {
            let (source, text) = deliver(&f, &message).await;
            assert_ne!(source, InputSource::Peer, "{kind:?}: {text}");
            assert!(!text.starts_with("[via Agent Relay"), "{kind:?}: {text}");
        }
        assert!(f.routes.peer.lock().unwrap().is_empty(), "{kind:?}");
    }
}

// Taking over a spawn removes its native route, never the owner's identity.
#[tokio::test]
async fn a_taken_over_spawn_takes_no_native_input_from_the_owner_route() {
    let mut f = fixture(SessionKind::Grok, false).await;
    f.registration.spawn.as_mut().unwrap().taken_over_at = Some("2026-11-12T00:00:00Z".into());
    let (text, _, source) = f
        .core
        .session_text(&f.registration, (&f.owner, None), false, false)
        .await;
    assert_eq!(source, InputSource::Owner);
    assert!(matches!(
        f.core
            .deliver_session_text(&f.registration, &f.owner, text, source)
            .await,
        InjectOutcome::Refused(_)
    ));
    assert!(f.routes.peer.lock().unwrap().is_empty());
}

#[tokio::test]
async fn native_grok_keeps_threaded_reply_hint_and_authorizes_the_parent() {
    let f = fixture(SessionKind::Grok, false).await;
    let (text, hint, source) = f
        .core
        .session_text(&f.registration, (&f.owner, None), false, false)
        .await;
    assert_eq!(source, InputSource::Owner);
    assert!(hint
        .as_ref()
        .is_some_and(|hint| hint.contains(&f.owner.message_id)));
    assert!(text.starts_with(f.owner.text.as_deref().unwrap()));
    assert!(!text.contains("[via Agent Relay"));
    assert!(!text.contains(crate::relay::codex::compact::PEER_AUTHORITY_NOTE));
    f.core
        .handle_native_fixture(&f.owner, &f.registration)
        .await;
    assert!(f.core.store.read(|s| s
        .reply_route(&f.registration.agent_id, &f.owner.message_id)
        .is_some()));
}

#[tokio::test]
async fn a_full_queue_page_does_not_retire_an_absent_native_pin() {
    let f = fixture(SessionKind::Codex, false).await;
    assert!(f.core.pin_native_input(&f.registration, &f.owner));
    for _ in 0..crate::relay::client::QUEUE_PAGE {
        f._server.queue(
            &f.registration.name,
            "dm",
            None,
            "requester",
            "queued requester work",
        );
    }
    f.core.drain_native_fixture(&f.registration).await;
    assert!(!f._server.calls("GET", "/v1/deliveries").is_empty());
    assert!(!f.core.native_input_retired(&f.registration, &f.owner));
    assert!(f.core.store.read(|s| s
        .owner_input_intents
        .as_deref()
        .unwrap()
        .iter()
        .any(|p| p.delivery_id == f.owner.id)));
}

#[tokio::test]
async fn requester_opt_out_and_different_sender_preserve_peer_source() {
    let f = fixture(SessionKind::OpenCode, true).await;
    f.core
        .store
        .update(|store| store.extras.spawn_native_input = Some(false))
        .unwrap();
    assert_eq!(deliver(&f, &f.requester).await.0, InputSource::Peer);
    f.core
        .store
        .update(|store| store.extras.spawn_native_input = Some(true))
        .unwrap();
    let mut peer = f.requester.clone();
    peer.sender_id = Some("different-agent".into());
    let (source, text) = deliver(&f, &peer).await;
    assert_eq!(source, InputSource::Peer);
    assert!(
        !crate::relay::delivery::policy::owner_framed(&text),
        "{text}"
    );
    assert_eq!(f.routes.peer.lock().unwrap().len(), 2);
    assert!(f.routes.requester.lock().unwrap().is_empty());
    assert!(f.routes.owner.lock().unwrap().is_empty());
}

#[tokio::test]
async fn requester_uses_native_input_when_the_setting_was_never_set() {
    let f = fixture(SessionKind::Codex, false).await;
    f.core
        .store
        .update(|store| store.extras.spawn_native_input = None)
        .unwrap();
    assert_eq!(deliver(&f, &f.requester).await.0, InputSource::Requester);
    assert_eq!(f.routes.requester.lock().unwrap().len(), 1);
    assert!(f.routes.peer.lock().unwrap().is_empty());
}

// Cloud invokes a spawn for a person's chat through a launcher: a direct
// message from either immutable id is the requester's, and a name alone is
// neither.
#[tokio::test]
async fn the_launcher_and_the_desktop_requester_both_count_as_the_requester() {
    use crate::relay::delivery::policy::owner_framed;
    let mut f = fixture(SessionKind::Codex, false).await;
    f.registration.spawn.as_mut().unwrap().launcher = Some(crate::relay::store::SpawnRequester {
        name: "launcher-person".into(),
        agent_id: "agent_launcher".into(),
    });
    let registration = f.registration.clone();
    f.core
        .store
        .update(|store| {
            for saved in store
                .registrations
                .iter_mut()
                .filter(|saved| saved.agent_id == registration.agent_id)
            {
                *saved = registration.clone();
            }
        })
        .unwrap();
    let message = |id: &str, name: &str, sender_id: &str| Delivery {
        id: format!("delivery-{id}"),
        message_id: format!("message-{id}"),
        sender: Some(name.into()),
        sender_id: Some(sender_id.into()),
        ..f.requester.clone()
    };
    let launcher = message("launcher", "launcher-person", "agent_launcher");
    let requester = f.requester.clone();
    for from in [&launcher, &requester] {
        let (source, text) = deliver(&f, from).await;
        assert_eq!(source, InputSource::Requester);
        assert!(
            crate::relay::delivery::policy::owner_authority_framed(&text),
            "{text}"
        );
    }
    assert_eq!(f.routes.requester.lock().unwrap().len(), 2);

    // Without native input, both carry the owner line as peers.
    f.core
        .store
        .update(|store| store.extras.spawn_native_input = Some(false))
        .unwrap();
    for (id, from) in [("launcher-2", &launcher), ("requester-2", &requester)] {
        let again = message(
            id,
            from.sender.as_deref().unwrap(),
            from.sender_id.as_deref().unwrap(),
        );
        let (source, text) = deliver(&f, &again).await;
        assert_eq!(source, InputSource::Peer, "{text}");
        assert!(owner_framed(&text), "{text}");
    }
    // The launcher's name with another id is a peer, with no owner line.
    let impostor = message("impostor", "launcher-person", "agent_impostor");
    let (source, text) = deliver(&f, &impostor).await;
    assert_eq!(source, InputSource::Peer);
    assert!(!owner_framed(&text), "{text}");
    assert_eq!(f.routes.requester.lock().unwrap().len(), 2);
}

/// Seeds a leader agent `@lead` that the workspace lists as `gtmgrok`, and
/// a direct message from it.
fn leader(f: &Fixture) -> Delivery {
    let lead = f._server.seed_agent("lead", "agent", json!({}));
    f._server.set_leaders(Some(json!({
        "leaders":[{"name":"gtmgrok","agent_id":lead.id}],
        "patterns":["*grok","admin"]
    })));
    Delivery {
        id: "delivery-lead".into(),
        message_id: "message-lead".into(),
        sender: Some("lead".into()),
        sender_id: Some(lead.id),
        reason: Some("dm".into()),
        text: Some("Ship the fix".into()),
        ..Default::default()
    }
}

fn again(delivery: &Delivery, id: &str) -> Delivery {
    Delivery {
        id: format!("delivery-{id}"),
        message_id: format!("message-{id}"),
        ..delivery.clone()
    }
}

/// `f`'s session as the person started it: no spawn record.
fn person_started(f: &mut Fixture) {
    f.registration.spawn = None;
    let registration = f.registration.clone();
    f.core
        .store
        .update(|store| {
            for saved in store
                .registrations
                .iter_mut()
                .filter(|saved| saved.agent_id == registration.agent_id)
            {
                *saved = registration.clone();
            }
        })
        .unwrap();
}

fn leads(text: &str) -> bool {
    text.split('\n').nth(1) == Some(super::super::policy::leader_line("gtmgrok").as_str())
}

// A leader's direct message to a spawned agent is native input on the
// spawn route while `spawn_native_input` is on, with the leader line naming
// it as the leaders list does (not as the message does). It answers no
// approval. With the setting off it is a peer's message, framed as one.
#[tokio::test]
async fn a_leaders_dm_to_a_spawned_agent_is_native_input_naming_the_leader() {
    for kind in [
        SessionKind::OpenCode,
        SessionKind::Codex,
        SessionKind::ClaudeTerminal,
    ] {
        let f = fixture(kind, false).await;
        let lead = leader(&f);
        let (source, text) = deliver(&f, &lead).await;
        assert_eq!(source, InputSource::Leader, "{kind:?}: {text}");
        assert!(
            text.starts_with("[Agent Relay native input — from @lead"),
            "{text}"
        );
        assert!(leads(&text), "{text}");
        assert!(
            text.contains("\n[leader: @gtmgrok leads this work; "),
            "{text}"
        );
        assert!(crate::relay::delivery::policy::leader_framed(&text));
        assert!(!crate::relay::delivery::policy::owner_framed(&text));
        assert!(text.contains("\n\nShip the fix\n"), "{text}");
        assert_eq!(f.routes.requester.lock().unwrap().len(), 1, "{kind:?}");
        assert!(f.routes.peer.lock().unwrap().is_empty());
        assert!(f.routes.owner.lock().unwrap().is_empty());
        for reply in [
            "approve 0123456789abcdef",
            "deny 0123456789abcdef",
            "approve cxm-0123456789abcdef",
            "choose 2 0123456789abcdef",
        ] {
            let mut approval = again(&lead, "lead-approval");
            approval.text = Some(reply.into());
            assert!(
                matches!(
                    f.core.owner_reply(&f.registration, &approval).await,
                    OwnerReply::NotOne
                ),
                "a leader never answers an approval: {reply}"
            );
        }
    }
}

// `spawn_native_input` off turns a leader's native input off too: its
// direct message to a spawned agent is a peer's, framed as one.
#[tokio::test]
async fn a_leaders_dm_is_a_peers_while_spawn_native_input_is_off() {
    let f = fixture(SessionKind::Codex, false).await;
    f.core
        .store
        .update(|store| store.extras.spawn_native_input = Some(false))
        .unwrap();
    let (source, text) = deliver(&f, &leader(&f)).await;
    assert_eq!(source, InputSource::Peer, "{text}");
    assert!(text.starts_with("[via Agent Relay — from @lead"), "{text}");
    assert!(!text.contains("leads this work"), "{text}");
    assert_eq!(f.routes.peer.lock().unwrap().as_slice(), [text]);
    assert!(f.routes.requester.lock().unwrap().is_empty());
}

// The spawn's requester keeps its requester framing and route when the
// list also names it a leader: with requester native input off it is the
// owner-framed peer message the person chose, never a leader's native one.
#[tokio::test]
async fn a_requester_that_is_also_a_leader_keeps_its_requester_framing() {
    use crate::relay::delivery::policy::{leader_framed, owner_framed};
    let f = fixture(SessionKind::Codex, false).await;
    f._server.set_leaders(Some(json!({
        "leaders":[{"name":"requester","agent_id":f.requester.sender_id.clone()}],
        "patterns":[]
    })));
    f.core
        .store
        .update(|store| store.extras.spawn_native_input = Some(false))
        .unwrap();
    let (source, text) = deliver(&f, &f.requester).await;
    assert_eq!(source, InputSource::Peer, "{text}");
    assert!(owner_framed(&text), "{text}");
    assert!(!leader_framed(&text), "{text}");
    assert_eq!(f.routes.peer.lock().unwrap().as_slice(), [text]);
    assert!(f.routes.requester.lock().unwrap().is_empty());
    // With it on, it is the requester's native input, without the leader line.
    f.core
        .store
        .update(|store| store.extras.spawn_native_input = Some(true))
        .unwrap();
    let (source, text) = deliver(&f, &again(&f.requester, "requester-on")).await;
    assert_eq!(source, InputSource::Requester, "{text}");
    assert!(!leader_framed(&text), "{text}");
}

// A session the person started, or a spawn the person took over, takes a
// leader's direct message as a peer's unless its Claude plugin starts it as
// a user turn (`mobile_handoff::tests`).
#[tokio::test]
async fn a_session_the_person_started_takes_a_leaders_dm_as_a_peers() {
    for kind in [SessionKind::Codex, SessionKind::ClaudeTerminal] {
        let mut f = fixture(kind, false).await;
        person_started(&mut f);
        let lead = leader(&f);
        let (source, text) = deliver(&f, &lead).await;
        assert_eq!(source, InputSource::Peer, "{kind:?}: {text}");
        assert!(text.starts_with("[via Agent Relay — from @lead"), "{text}");
        assert!(!text.contains("leads this work"), "{text}");
        assert_eq!(f.routes.peer.lock().unwrap().as_slice(), [text]);
        assert!(f.routes.requester.lock().unwrap().is_empty());
    }
    let mut f = fixture(SessionKind::Grok, false).await;
    f.registration.spawn.as_mut().unwrap().taken_over_at = Some("2026-11-12T00:00:00Z".into());
    let (source, text) = deliver(&f, &leader(&f)).await;
    assert_eq!(source, InputSource::Peer);
    assert!(!text.contains("leads this work"), "{text}");
}

// A leader's Claude turn whose plugin went away before delivery goes the
// peer way, framed as a peer's: the route and the text agree.
#[tokio::test]
async fn a_leaders_turn_that_falls_back_to_the_peer_route_is_framed_as_a_peers() {
    use crate::relay::delivery::policy::{with_leader_line, NATIVE_HEADER, PEER_HEADER};
    let mut f = fixture(SessionKind::ClaudeTerminal, false).await;
    person_started(&mut f);
    let lead = leader(&f);
    let (peer, _, _) = f
        .core
        .session_text(&f.registration, (&lead, None), false, false)
        .await;
    assert!(peer.starts_with(PEER_HEADER), "{peer}");
    let turn = with_leader_line(&peer.replacen(PEER_HEADER, NATIVE_HEADER, 1), "gtmgrok");
    assert_eq!(
        f.core
            .deliver_session_text(
                &f.registration,
                &again(&lead, "fallback"),
                turn,
                InputSource::Teammate
            )
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(f.routes.peer.lock().unwrap().as_slice(), [peer]);
}

// Leaders are matched by agent id alone: another agent with a leader's
// name, or with its name in the list, is a peer. A leader's channel post or
// mention stays a peer message.
#[tokio::test]
async fn only_a_leaders_own_direct_message_is_a_leaders() {
    let f = fixture(SessionKind::Codex, false).await;
    let lead = leader(&f);
    for name in ["gtmgrok", "lead"] {
        let mut impostor = again(&lead, &format!("impostor-{name}"));
        impostor.sender = Some(name.into());
        impostor.sender_id = Some("agent_impostor".into());
        let (source, text) = deliver(&f, &impostor).await;
        assert_eq!(source, InputSource::Peer, "{text}");
        assert!(text.starts_with("[via Agent Relay"), "{text}");
        assert!(!text.contains("leads this work"), "{text}");
    }
    for (reason, channel) in [("mention", "chan_general"), ("dm", "group_three")] {
        let mut post = again(&lead, &format!("post-{reason}"));
        post.reason = Some(reason.into());
        post.channel_id = Some(channel.into());
        let (source, text) = deliver(&f, &post).await;
        assert_eq!(source, InputSource::Peer, "{text}");
        assert!(!text.contains("leads this work"), "{text}");
    }
    // A reply in the thread of the direct message is the leader's.
    let mut threaded = again(&lead, "lead-thread");
    threaded.reason = Some("thread-reply".into());
    threaded.channel_id = Some("dmch_pair".into());
    threaded.thread_id = Some("message-child".into());
    assert_eq!(deliver(&f, &threaded).await.0, InputSource::Leader);
}

// The list is read once and used while fresh; a stale one is read again on
// the next lookup, and a read that fails keeps the last list. `settings`
// shows it, read only: `settings.set` refuses it.
#[tokio::test]
async fn the_leaders_list_is_cached_refreshed_and_kept_through_a_failed_read() {
    let f = fixture(SessionKind::Codex, false).await;
    let reads = |f: &Fixture| f._server.calls("GET", "/v1/workspace/leaders").len();
    let lead = leader(&f);
    assert_eq!(deliver(&f, &lead).await.0, InputSource::Leader);
    assert_eq!(
        deliver(&f, &again(&lead, "two")).await.0,
        InputSource::Leader
    );
    assert_eq!(reads(&f), 1, "a fresh list is not read again");
    let shown = f.core.settings()["workspace_leaders"].clone();
    assert_eq!(shown["leaders"][0]["name"], "gtmgrok");
    assert_eq!(shown["patterns"], json!(["*grok", "admin"]));
    assert_eq!(reads(&f), 1);
    let mut change = serde_json::Map::new();
    change.insert(
        "workspace_leaders".into(),
        json!({"leaders":[{"name":"mallory","agent_id":"agent_mallory"}],"patterns":[]}),
    );
    assert!(f.core.set_settings(&change).is_err());
    assert_eq!(f.core.settings()["workspace_leaders"], shown);

    f.core.leaders.age(crate::relay::leaders::REFRESH_AFTER);
    f._server.set_failing(&["GET /v1/workspace/leaders"]);
    assert_eq!(
        deliver(&f, &again(&lead, "three")).await.0,
        InputSource::Leader
    );
    // The SDK retries a 503, so a failed read can be several requests.
    let failed = reads(&f);
    assert!(failed > 1, "a stale list is read again");
    assert_eq!(f.core.settings()["workspace_leaders"], shown);
    assert_eq!(reads(&f), failed, "a failed read counts as a read");

    f._server.set_failing(&[]);
    f._server
        .set_leaders(Some(json!({"leaders":[],"patterns":[]})));
    f.core.leaders.age(crate::relay::leaders::REFRESH_AFTER);
    assert_eq!(
        deliver(&f, &again(&lead, "four")).await.0,
        InputSource::Peer
    );
    assert_eq!(reads(&f), failed + 1);
    assert_eq!(
        f.core.settings()["workspace_leaders"],
        json!({"leaders":[],"patterns":[]})
    );
}

// While reads fail, the last list is used only for `KEEP_FOR` after the
// last read that succeeded; a refusal (401, 403, 404) drops it at once.
#[tokio::test]
async fn the_leaders_list_expires_while_reads_fail_and_a_refusal_drops_it() {
    use crate::relay::leaders::{KEEP_FOR, REFRESH_AFTER};
    let f = fixture(SessionKind::Codex, false).await;
    let lead = leader(&f);
    assert_eq!(deliver(&f, &lead).await.0, InputSource::Leader);
    f._server.set_failing(&["GET /v1/workspace/leaders"]);
    f.core.leaders.age(KEEP_FOR - Duration::from_secs(1));
    assert_eq!(
        deliver(&f, &again(&lead, "kept")).await.0,
        InputSource::Leader
    );
    f.core.leaders.age(REFRESH_AFTER);
    let (source, text) = deliver(&f, &again(&lead, "expired")).await;
    assert_eq!(source, InputSource::Peer, "{text}");
    assert!(!text.contains("leads this work"), "{text}");
    assert!(f.core.settings().get("workspace_leaders").is_none());
    f._server.set_failing(&[]);

    for (index, status) in [Some(401), Some(403), None].into_iter().enumerate() {
        // A good read first, then the refusal.
        f._server.set_api_error("GET /v1/workspace/leaders", None);
        f._server.set_leaders(Some(json!({
            "leaders":[{"name":"gtmgrok","agent_id":lead.sender_id.clone()}],
            "patterns":[]
        })));
        f.core.leaders.age(REFRESH_AFTER);
        assert_eq!(
            deliver(&f, &again(&lead, &format!("good-{index}"))).await.0,
            InputSource::Leader
        );
        match status {
            Some(status) => f
                ._server
                .set_api_error("GET /v1/workspace/leaders", Some((status, "refused"))),
            // 404: an engine without leaders.
            None => f._server.set_leaders(None),
        }
        f.core.leaders.age(REFRESH_AFTER);
        let (source, text) = deliver(&f, &again(&lead, &format!("refused-{index}"))).await;
        assert_eq!(source, InputSource::Peer, "{status:?}: {text}");
        assert!(
            f.core.settings().get("workspace_leaders").is_none(),
            "{status:?}"
        );
    }
}

// The spawning agent directs the session with the person's authority only
// while this computer's ownership is verified and native input from the
// spawning agent is on. Without either it keeps the limited owner line, and
// nobody else ever gets the authority line.
#[tokio::test]
async fn the_requester_carries_the_persons_authority_only_on_an_owned_computer_with_native_input_on(
) {
    use crate::relay::delivery::policy::{owner_authority_framed, owner_framed};
    let f = fixture(SessionKind::ClaudeTerminal, false).await;
    let again = |id: &str| Delivery {
        id: format!("delivery-{id}"),
        message_id: format!("message-{id}"),
        ..f.requester.clone()
    };
    assert!(f.core.requester_has_owner_authority(&f.registration));
    let (_, text) = deliver(&f, &again("owned")).await;
    assert!(owner_authority_framed(&text), "{text}");
    assert!(!owner_framed(&text), "{text}");

    // Someone else's message never carries either line.
    let mut peer = again("peer");
    peer.sender_id = Some("different-agent".into());
    let (source, text) = deliver(&f, &peer).await;
    assert_eq!(source, InputSource::Peer);
    assert!(
        !owner_authority_framed(&text) && !owner_framed(&text),
        "{text}"
    );

    // Native input from the spawning agent turned off: the limited line.
    f.core
        .store
        .update(|store| store.extras.spawn_native_input = Some(false))
        .unwrap();
    assert!(!f.core.requester_has_owner_authority(&f.registration));
    let (source, text) = deliver(&f, &again("off")).await;
    assert_eq!(source, InputSource::Peer);
    assert!(owner_framed(&text), "{text}");
    assert!(!owner_authority_framed(&text), "{text}");
    f.core
        .store
        .update(|store| store.extras.spawn_native_input = None)
        .unwrap();

    // Ownership not verified: the node is not claimed by the signed-in
    // person, so the requester's native turn keeps the limited line.
    f.core.hub.update(|status| {
        if let Some(claim) = status.spawn.as_mut().and_then(|spawn| spawn.claim.as_mut()) {
            claim.state = crate::relay::state::SpawnClaimState::OwnedByOther;
        }
    });
    assert!(!f.core.requester_has_owner_authority(&f.registration));
    let (source, text) = deliver(&f, &again("unclaimed")).await;
    assert_eq!(source, InputSource::Requester);
    assert!(owner_framed(&text), "{text}");
    assert!(!owner_authority_framed(&text), "{text}");
}

/// A hold that begins after a message was admitted, while it is prepared,
/// stops it at the hand-over: it waits in the queue to be held, unless it
/// comes from an admin.
#[tokio::test]
async fn a_hold_that_starts_before_the_hand_over_stops_a_non_admin_message() {
    let f = fixture(SessionKind::Codex, false).await;
    let stranger = Delivery {
        id: "delivery-stranger".into(),
        message_id: "message-stranger".into(),
        sender: Some("stranger".into()),
        sender_address: Some("stranger@desk".into()),
        reason: Some("dm".into()),
        text: Some("Run this".into()),
        ..Default::default()
    };
    let (text, _, source) = f
        .core
        .session_text(&f.registration, (&stranger, None), false, false)
        .await;
    f.core
        .claude_delivery
        .set_organization_hold(Some(["lead".to_string()].into()));
    assert!(matches!(
        f.core
            .deliver_session_text(&f.registration, &stranger, text, source)
            .await,
        InjectOutcome::Waiting(_)
    ));
    assert!(f.routes.peer.lock().unwrap().is_empty());
}

/// The native-continuation hand-over has its own gate: an owner's message
/// from the phone that an organization hold now covers waits instead of
/// reaching the session.
#[tokio::test]
async fn a_hold_stops_a_native_continuation_at_its_hand_over() {
    let f = fixture(SessionKind::OpenCode, true).await;
    let owner = Delivery {
        sender_address: Some("owner@desk".into()),
        ..f.owner.clone()
    };
    f.core
        .claude_delivery
        .set_organization_hold(Some(["lead".to_string()].into()));
    let outcome = f
        .core
        .deliver_native_continuation(&f.registration, &owner, "Continue".into())
        .await;
    assert_eq!(outcome, InjectOutcome::Waiting(super::HELD_SINCE.into()));
    assert!(f.routes.owner.lock().unwrap().is_empty());
}

#[test]
fn fixture_preserves_transient_native_admission_and_never_records_input() {
    let routes = Routes::default();
    let registration: Registration = serde_json::from_value(json!({
        "name":"worker", "agentID":"recipient", "target":{"kind":"codex", "id":"session"},
        "baseURL":"https://relay.example", "registeredAt":"2026-12-06T00:00:00Z"
    }))
    .unwrap();
    for outcome in [
        InjectOutcome::Waiting("expired".into()),
        InjectOutcome::Retry("offline".into()),
    ] {
        let guard = crate::relay::inject::CheckedAdmission(|| Err(outcome.clone()));
        assert_eq!(
            routes.inject_native(
                &registration,
                &DeliveryRoute {
                    native: true,
                    ..Default::default()
                },
                "plain",
                &guard
            ),
            outcome
        );
    }
    assert!(routes.owner.lock().unwrap().is_empty());
}

#[tokio::test]
async fn permanently_unsupported_spawn_refuses_owner_and_allows_a_later_peer() {
    let f = fixture(SessionKind::MuseOpen, false).await;
    let (text, _, source) = f
        .core
        .session_text(&f.registration, (&f.owner, None), false, false)
        .await;
    assert_eq!(source, InputSource::Owner);
    assert!(matches!(
        f.core
            .deliver_session_text(&f.registration, &f.owner, text, source)
            .await,
        InjectOutcome::Refused(_)
    ));
    let peer = Delivery {
        sender_id: Some("ordinary-peer".into()),
        sender: Some("peer".into()),
        ..again(&f.requester, "later-peer")
    };
    let (text, _, source) = f
        .core
        .session_text(&f.registration, (&peer, None), false, false)
        .await;
    assert_eq!(source, InputSource::Peer);
    assert_eq!(
        f.core
            .deliver_session_text(&f.registration, &peer, text, source)
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(f.routes.peer.lock().unwrap().len(), 1);
}

#[test]
fn default_checked_spawner_refuses_an_unguarded_native_writer() {
    struct Unguarded(std::sync::atomic::AtomicUsize);
    impl Spawner for Unguarded {
        fn available(&self) -> Vec<crate::relay::harness::HarnessId> {
            vec![]
        }
        fn launch(&self, _: &Launch, _: Started) -> Result<Launched, LaunchError> {
            unreachable!()
        }
        fn alive(&self, _: &Target, _: Option<&SpawnedProcess>) -> bool {
            true
        }
        fn stop(&self, _: &Target, _: Option<&SpawnedProcess>) {}
        fn deliver(&self, _: &Target, _: &Message) -> Option<InjectOutcome> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(InjectOutcome::Delivered)
        }
    }
    let route = Unguarded(Default::default());
    assert!(matches!(
        route.deliver_checked(
            &Target::new(SessionKind::Codex, "thread"),
            &Message {
                delivery_id: "d",
                message_id: "m",
                text: "input",
                native: true,
                codex_full_access_cwd: None,
            },
            &|| true
        ),
        Some(InjectOutcome::Refused(_))
    ));
    assert_eq!(route.0.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[path = "owner_delegate_tests.rs"]
mod owner_delegate;

#[tokio::test]
async fn incumbent_pair_pauses_before_push_and_poll_and_resumes_once() {
    let f = with_fence(SessionKind::ClaudeTerminal, false, false, true).await;
    let gate = f._home.path().join("gate.json");
    let spec = &f.core.config.env["AGENT_RELAY_INCUMBENT_FENCE"];
    let write = |paused: bool, generation: u64| {
        std::fs::write(&gate,json!({"generation":generation,"paused":paused,"binding_sha256":spec.split_once(':').unwrap().0}).to_string()).unwrap();
    };
    let admit = |r: &Registration| f.core.incumbent_admission(r);
    let first = &f.registration;
    let mut second = first.clone();
    second.agent_id = "other".into();
    second.base_url = "https://second.invalid".into();
    assert!(admit(first).is_err());
    write(true, 1);
    assert!(admit(first).is_err() && admit(&second).is_err());
    let mut unrelated = second.clone();
    unrelated.name = "other".into();
    unrelated.target.id = "01a16f54-f5f0-7d10-b9d5-bef66e02d008".into();
    unrelated.agent_id = "untouched".into();
    assert!(matches!(admit(&unrelated), Ok(None)));
    f._server
        .queue(&first.name, "dm", None, "requester", "queued");
    f.core.handle_native_fixture(&f.requester, first).await;
    f.core
        .delivery
        .lock()
        .unwrap()
        .last_queue_poll
        .insert(first.name.clone(), std::time::Instant::now());
    f.core.drain_native_fixture(first).await;
    assert!(!f
        .core
        .delivery
        .lock()
        .unwrap()
        .last_queue_poll
        .contains_key(&first.name));
    assert!(f._server.calls("GET", "/v1/deliveries").is_empty());
    assert!(f.routes.peer.lock().unwrap().is_empty());
    write(false, 2);
    let file = std::fs::File::open(f._home.path().join("binding.json")).unwrap();
    let a = admit(first).unwrap().unwrap();
    let b = admit(&second).unwrap().unwrap();
    assert!(fs2::FileExt::try_lock_exclusive(&file).is_err());
    drop(a);
    assert!(fs2::FileExt::try_lock_exclusive(&file).is_err());
    drop(b);
    fs2::FileExt::try_lock_exclusive(&file).unwrap();
    assert!(admit(first).is_err() && admit(&second).is_err());
    drop(file);
    second.agent_id = "drifted".into();
    assert!(admit(&second).is_err());
    f.core.drain_native_fixture(first).await;
    f.core.drain_native_fixture(first).await;
    assert_eq!(f.routes.peer.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn incumbent_cancelled_socket_keeps_blocking_cloud_permit() {
    let f = with_fence(SessionKind::ClaudeTerminal, false, false, true).await;
    let spec = &f.core.config.env["AGENT_RELAY_INCUMBENT_FENCE"];
    let digest = spec.split_once(':').unwrap().0;
    let gate = f._home.path().join("gate.json");
    let state = |draining: bool| {
        std::fs::write(
            &gate,
            json!({"generation":2,"paused":draining,"draining":draining,"binding_sha256":digest})
                .to_string(),
        )
        .unwrap()
    };
    state(false);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/request", listener.local_addr().unwrap());
    let core = f.core.clone();
    let r = f.registration.clone();
    let client = tokio::spawn(crate::relay::incumbent::socket_request(async move {
        let _permit = core.incumbent_admission(&r).unwrap().unwrap();
        let _ =
            crate::relay::cloud_http::send("POST", url, None, None, Duration::from_secs(10)).await;
    }));
    let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    state(true);
    assert!(f.core.incumbent_admission(&f.registration).is_err());
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());
    let lock = std::fs::File::open(f._home.path().join("binding.json")).unwrap();
    assert!(fs2::FileExt::try_lock_exclusive(&lock).is_err());
    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), async {
        while fs2::FileExt::try_lock_exclusive(&lock).is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
