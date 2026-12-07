use super::{channel::pins::Pin, Core, Delivery, Registration, Secret, Target};
use crate::relay::cloud_session::{AgentOwner, CloudAccess, CloudAccount, CloudError};
use crate::relay::daemon::{Config, Plugins};
use crate::relay::inject::{InjectOutcome, Injector};
use crate::relay::outbound::channels::thread_route;
use crate::relay::paths::CorePaths;
use crate::relay::workspace::{Workspace, WorkspaceSource};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SENDER: &str = "agent-sender";
const RECIPIENT: &str = "agent-recipient";
const WORKSPACE: &str = "fixture-workspace";
const TOKEN: &str = "fixture-recipient";

#[derive(Default)]
struct Cloud {
    calls: Mutex<Vec<Value>>,
    answer: Mutex<Value>,
    change_identity: AtomicBool,
    generation: AtomicU64,
}

impl CloudAccess for Cloud {
    fn account(&self) -> Option<CloudAccount> {
        Some(CloudAccount {
            site_url: "https://cloud.example".into(),
            workspace_id: WORKSPACE.into(),
            user_id: Some("fixture-owner".into()),
        })
    }

    fn agent_owner(&self) -> Option<AgentOwner> {
        None
    }

    fn identity_sync_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn request(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
    ) -> BoxFuture<'_, Result<Value, CloudError>> {
        Box::pin(async move {
            assert_eq!(method, "POST");
            assert_eq!(
                path,
                format!("/workspaces/{WORKSPACE}/messaging/native-authority")
            );
            let body = body.unwrap();
            assert_eq!(body["recipient_agent_id"], RECIPIENT);
            assert_eq!(body["recipient_token"], TOKEN);
            self.calls.lock().unwrap().push(body);
            if self.change_identity.swap(false, Ordering::SeqCst) {
                self.generation.fetch_add(1, Ordering::SeqCst);
            }
            let answer = self.answer.lock().unwrap().clone();
            if answer.is_null() {
                Err(CloudError::Unreachable)
            } else {
                Ok(answer)
            }
        })
    }
}

#[derive(Default)]
struct Hook {
    offered: Mutex<Vec<(String, String)>>,
    withdrawn: Mutex<Vec<String>>,
    claim: Mutex<Option<InjectOutcome>>,
}

impl Injector for Hook {
    fn inject(&self, _target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.offered
            .lock()
            .unwrap()
            .push((message_id.into(), text.into()));
        InjectOutcome::WaitingForTurn("fixture hook offer".into())
    }

    fn withdraw_antigravity(&self, _target: &Target, message_id: &str) -> InjectOutcome {
        self.withdrawn.lock().unwrap().push(message_id.into());
        self.claim.lock().unwrap().clone().unwrap_or_else(|| {
            InjectOutcome::Refused(crate::relay::antigravity::ownership::REFUSAL.into())
        })
    }

    fn relay_socket(&self, _target: &Target) -> Option<(PathBuf, bool)> {
        Some(("/fixture/relay.sock".into(), true))
    }

    fn final_answer(&self, _target: &Target, _message_ref: &str) -> Option<String> {
        None
    }
}

struct Fixture {
    _home: tempfile::TempDir,
    core: Arc<Core>,
    registration: Registration,
    cloud: Arc<Cloud>,
    hook: Arc<Hook>,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let config = Config {
            paths: CorePaths::for_socket(home.path().join("core.sock")).unwrap(),
            home: home.path().into(),
            app_data_dir: home.path().join("app-data"),
            env: Default::default(),
            version: "test".into(),
            host_name: "antigravity-test".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        };
        let cloud = Arc::new(Cloud {
            answer: Mutex::new(owner_answer()),
            ..Cloud::default()
        });
        let hook = Arc::new(Hook::default());
        let (core, _) = Core::with_plugins(
            config,
            Plugins {
                cloud: cloud.clone(),
                injector: hook.clone(),
                ..Plugins::default()
            },
        );
        let base = "http://127.0.0.1:1";
        *core.workspace.lock().unwrap() = Some(Workspace {
            key: Secret::new("fixture-workspace-key"),
            base_url: base.into(),
            workspace_id: None,
            source: WorkspaceSource::Cloud,
            control_url: None,
            gate_url: None,
        });
        let registration: Registration = serde_json::from_value(json!({
            "name": "antigravity-fixture",
            "agentID": RECIPIENT,
            "target": {"kind": "antigravity", "id": "11111111-2222-3333-4444-555555555555"},
            "baseURL": base,
            "registeredAt": 1790683200.0
        }))
        .unwrap();
        core.store
            .remember(|store| {
                store.registrations.push(registration.clone());
                store
                    .tokens
                    .insert(registration.name.clone(), Secret::new(TOKEN));
            })
            .unwrap();
        core.delivery_state()
            .channel_names
            .insert("channel-id".into(), "ops".into());
        Self {
            _home: home,
            core,
            registration,
            cloud,
            hook,
        }
    }

    async fn read(&self, delivery: &Delivery) {
        self.core
            .handle_pending(std::slice::from_ref(delivery), &self.registration, true)
            .await;
    }

    fn retry_now(&self, delivery: &Delivery) {
        self.core.delivery_state().retries.remove(&delivery.id);
    }

    fn refused(&self, delivery: &Delivery) -> bool {
        self.core
            .store
            .read(|store| store.was_refused(&delivery.id))
    }
}

fn owner_answer() -> Value {
    json!({"classification": "owner", "originating_agent_id": SENDER, "authorizing_human_id": "fixture-owner"})
}

fn message(id: &str) -> Delivery {
    Delivery {
        id: format!("delivery-{id}"),
        message_id: id.into(),
        reason: Some("dm".into()),
        status: "queued".into(),
        sender: Some("sender".into()),
        sender_id: Some(SENDER.into()),
        text: Some("synthetic message".into()),
        ..Delivery::default()
    }
}

fn post(id: &str) -> Delivery {
    Delivery {
        channel_id: Some("channel-id".into()),
        reason: Some("message".into()),
        thread_id: Some("thread-root".into()),
        ..message(id)
    }
}

#[tokio::test]
async fn incomplete_push_waits_for_the_verifiable_queue_copy() {
    let fixture = Fixture::new();
    let mut queued = post("thread-reply");
    queued.reason = Some("thread-reply".into());
    let pushed = Delivery::from_push_frame(&json!({
        "type": "deliver", "delivery_id": queued.id, "msg_id": queued.message_id,
        "payload": {"type": "thread.reply", "data": {
            "agent_name": "sender", "channel_id": "channel-id", "thread_id": "thread-root",
            "text": "synthetic message"
        }}
    }))
    .unwrap();
    fixture
        .core
        .handle(&pushed, &fixture.registration, true)
        .await;
    assert!(!fixture
        .core
        .store
        .read(|store| store.was_handled(&queued.id)));
    assert!(fixture.cloud.calls.lock().unwrap().is_empty());
    assert!(fixture.core.delivery_state().lines[&fixture.registration.name].drain);
    fixture.read(&queued).await;
    assert_eq!(
        fixture.cloud.calls.lock().unwrap()[0]["message_id"],
        queued.message_id
    );
    assert_eq!(fixture.hook.offered.lock().unwrap()[0].0, queued.message_id);
}

#[tokio::test]
async fn verified_channel_post_opens_its_thread_and_is_rechecked_before_retry() {
    let fixture = Fixture::new();
    let message = post("channel-message");
    fixture.read(&message).await;
    {
        let offers = fixture.hook.offered.lock().unwrap();
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].0, message.message_id);
        assert!(offers[0].1.contains("post in #ops"));
        let reply = &offers[0].1;
        assert!(
            reply.contains("/send?channel=ops&thread_id=thread-root")
                || (reply.contains("--channel")
                    && reply.contains("--thread")
                    && reply.contains("thread-root"))
        );
    }
    let route = thread_route("ops", "thread-root");
    let routes = fixture.core.reply_parents(&fixture.registration.name);
    assert!(routes.contains(&route));
    assert!(!routes.contains(&message.message_id));

    fixture.retry_now(&message);
    *fixture.cloud.answer.lock().unwrap() = Value::Null;
    fixture.read(&message).await;
    assert!(fixture.refused(&message));
    assert!(!fixture
        .core
        .reply_parents(&fixture.registration.name)
        .contains(&route));
    assert_eq!(
        *fixture.hook.withdrawn.lock().unwrap(),
        [message.message_id.clone()]
    );
    assert_eq!(fixture.hook.offered.lock().unwrap().len(), 1);
    let calls = fixture.cloud.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls
        .iter()
        .all(|body| body["message_id"] == message.message_id));
}

#[tokio::test]
async fn direct_recheck_withdraws_an_offer_and_preserves_claimed_receipts() {
    let fixture = Fixture::new();
    for (id, claimed) in [("offered", false), ("claimed", true)] {
        let message = message(id);
        *fixture.cloud.answer.lock().unwrap() = owner_answer();
        fixture.read(&message).await;
        assert_eq!(fixture.hook.offered.lock().unwrap().last().unwrap().0, id);

        fixture.retry_now(&message);
        *fixture.cloud.answer.lock().unwrap() = json!({"classification": "peer"});
        *fixture.hook.claim.lock().unwrap() = claimed.then_some(InjectOutcome::Delivered);
        fixture.read(&message).await;
        assert_eq!(fixture.hook.withdrawn.lock().unwrap().last().unwrap(), id);
        assert_eq!(fixture.refused(&message), !claimed);
        assert!(fixture
            .core
            .store
            .read(|store| store.was_handled(&message.id)));
    }
    assert_eq!(fixture.hook.offered.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn identity_change_during_a_positive_verdict_refuses_the_delivery() {
    let fixture = Fixture::new();
    let message = message("identity-change");
    fixture.cloud.change_identity.store(true, Ordering::SeqCst);
    fixture.read(&message).await;
    assert_eq!(fixture.cloud.calls.lock().unwrap().len(), 1);
    assert!(fixture.hook.offered.lock().unwrap().is_empty());
    assert!(fixture.refused(&message));
}

#[tokio::test]
async fn missing_queue_sender_and_mismatched_verdict_are_refused() {
    let fixture = Fixture::new();
    let mut missing = message("missing-sender");
    missing.sender_id = None;
    fixture.read(&missing).await;
    assert!(fixture.refused(&missing));
    assert!(fixture.cloud.calls.lock().unwrap().is_empty());

    let mismatch = post("different-sender");
    fixture.cloud.answer.lock().unwrap()["originating_agent_id"] = json!("unrelated-id");
    fixture.read(&mismatch).await;
    assert!(fixture.refused(&mismatch));
    assert!(fixture.hook.offered.lock().unwrap().is_empty());
}

#[tokio::test]
async fn older_channel_pins_do_not_replay_and_withdraw_the_original_offer() {
    let fixture = Fixture::new();
    let message = post("queued-post");
    let batch = "chb-legacy";
    // Read the old on-disk shape, which has no per-message ownership field.
    let pin: Pin = serde_json::from_value(json!({
        "agent_id": RECIPIENT, "delivery_id": batch, "key": batch,
        "members": [message.id, "departed-delivery"],
        "text": "legacy batch text", "routes": []
    }))
    .unwrap();
    fixture.core.with_pins(|pins| pins.insert(pin)).unwrap();
    fixture.read(&message).await;
    assert!(fixture.hook.offered.lock().unwrap().is_empty());
    assert!(fixture.cloud.calls.lock().unwrap().is_empty());
    assert_eq!(*fixture.hook.withdrawn.lock().unwrap(), [batch]);
    assert!(fixture.refused(&message));
    assert!(fixture
        .core
        .store
        .read(|store| store.was_refused("departed-delivery")));
}
