use super::*;
use crate::relay::cloud_session::{CloudAccess, CloudAccount, CloudError};
use crate::relay::daemon::{Config, Plugins};
use crate::relay::inject::Injector;
use crate::relay::store::{CloudWorkspace, Target};
use crate::relay::workspace::Secret;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

#[path = "../../../tests/support/fake_relaycast.rs"]
mod fake_relaycast;

#[cfg(unix)]
mod explicit_consume;
#[cfg(unix)]
mod owner_input;

struct SignedIn {
    base: String,
    owner: String,
    user: Mutex<Option<String>>,
    owner_input: Mutex<Option<crate::relay::cloud_session::OwnerInputAttestation>>,
    owner_input_pending: AtomicBool,
    owner_input_verdict: Mutex<Option<crate::relay::cloud_session::OwnerInputVerdict>>,
    user_after_owner_input: Mutex<Option<String>>,
    delegation: Mutex<Value>,
    delegation_calls: std::sync::atomic::AtomicUsize,
}
impl CloudAccess for SignedIn {
    fn attest_owner_input(
        &self,
        _: crate::relay::cloud_session::OwnerInputBinding,
    ) -> BoxFuture<'_, crate::relay::cloud_session::OwnerInputVerdict> {
        Box::pin(async {
            if self.owner_input_pending.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if let Some(user) = self.user_after_owner_input.lock().unwrap().take() {
                *self.user.lock().unwrap() = Some(user);
            }
            if let Some(verdict) = self.owner_input_verdict.lock().unwrap().clone() {
                return verdict;
            }
            use crate::relay::cloud_session::OwnerInputVerdict;
            self.owner_input
                .lock()
                .unwrap()
                .clone()
                .map(OwnerInputVerdict::Verified)
                .unwrap_or(OwnerInputVerdict::NotOwner)
        })
    }
    fn agent_owner(&self) -> Option<crate::relay::cloud_session::AgentOwner> {
        None
    }
    fn account(&self) -> Option<CloudAccount> {
        Some(CloudAccount {
            site_url: self.base.clone(),
            workspace_id: "workspace".into(),
            user_id: self.user.lock().unwrap().clone(),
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
            } else if path.ends_with("/messaging/delegation") {
                self.delegation_calls.fetch_add(1, Ordering::SeqCst);
                self.delegation.lock().unwrap().clone()
            } else {
                Value::Null
            })
        })
    }
}

#[derive(Default)]
struct Probe {
    active: std::sync::atomic::AtomicUsize,
    maximum: std::sync::atomic::AtomicUsize,
    calls: std::sync::atomic::AtomicUsize,
    release: AtomicBool,
}
struct ReleaseProbe(Arc<Probe>);
impl Drop for ReleaseProbe {
    fn drop(&mut self) {
        self.0.release.store(true, Ordering::SeqCst);
    }
}

struct BlockFixtureStore {
    path: std::path::PathBuf,
    backup: std::path::PathBuf,
}

impl BlockFixtureStore {
    fn new(path: std::path::PathBuf) -> Self {
        let backup = path.with_extension("fixture-backup");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        Self { path, backup }
    }
}

impl Drop for BlockFixtureStore {
    fn drop(&mut self) {
        std::fs::remove_dir(&self.path).expect("restore fixture store path");
        std::fs::rename(&self.backup, &self.path).expect("restore fixture store file");
    }
}

#[derive(Default)]
struct Native {
    attempts: std::sync::atomic::AtomicUsize,
    ready: AtomicBool,
    receipts: AtomicBool,
    busy: AtomicBool,
    refused_message: Mutex<Option<String>>,
    allowed_peer: Mutex<Option<String>>,
    peer_attempts: std::sync::atomic::AtomicUsize,
    peer_save_fault: Mutex<Option<std::path::PathBuf>>,
    peer_journal_fault: Mutex<Option<std::path::PathBuf>>,
    peer_outcome: Mutex<Option<InjectOutcome>>,
    handoff_delivered: AtomicBool,
    handoff_probes: std::sync::atomic::AtomicUsize,
    /// Whether each handoff probe was allowed to advance an untaken offer.
    handoff_resumes: Mutex<Vec<bool>>,
    input_turn: Mutex<Option<String>>,
    input_store_snapshot: Mutex<Option<crate::relay::inject::InputStore>>,
    required_input_store: Mutex<Option<crate::relay::inject::InputStore>>,
    busy_save_fault: Mutex<Option<std::path::PathBuf>>,
    store_block: Mutex<Option<BlockFixtureStore>>,
    reserved: AtomicBool,
    probe: Mutex<Option<Arc<Probe>>>,
    calls: Mutex<Vec<(String, String)>>,
    origins: Mutex<Vec<(Option<String>, Option<String>, String, String)>>,
    fast_routes: Mutex<Vec<bool>>,
}
impl Injector for Native {
    fn input_store(&self, _: &Target, _: &str) -> Option<crate::relay::inject::InputStore> {
        self.input_store_snapshot.lock().unwrap().clone()
    }
    fn progress_input_handoff(
        &self,
        _: &Target,
        message: &str,
        _: &str,
        _: Option<&crate::relay::inject::InputStore>,
        resume_untaken_offer: bool,
    ) -> Option<InjectOutcome> {
        self.handoff_probes.fetch_add(1, Ordering::SeqCst);
        self.handoff_resumes
            .lock()
            .unwrap()
            .push(resume_untaken_offer);
        (self.allowed_peer.lock().unwrap().as_deref() == Some(message)
            && self.handoff_delivered.load(Ordering::SeqCst))
        .then_some(InjectOutcome::Delivered)
    }
    fn inject(&self, _: &Target, message_id: &str, _: &str) -> InjectOutcome {
        if self.allowed_peer.lock().unwrap().as_deref() == Some(message_id) {
            self.peer_attempts.fetch_add(1, Ordering::SeqCst);
            if let Some(path) = self.peer_save_fault.lock().unwrap().take() {
                *self.store_block.lock().unwrap() = Some(BlockFixtureStore::new(path));
            }
            if let Some(root) = self.peer_journal_fault.lock().unwrap().take() {
                crate::platform::fs::set_mode(&root, 0o500).unwrap();
            }
            return self
                .peer_outcome
                .lock()
                .unwrap()
                .take()
                .unwrap_or(InjectOutcome::Delivered);
        }
        panic!("unexpected peer input for fixture message {message_id}")
    }
    fn consumed_input(&self, _: &Target, message_id: &str, _: &str) -> Option<String> {
        if self.allowed_peer.lock().unwrap().as_deref() != Some(message_id) {
            return None;
        }
        self.input_turn.lock().unwrap().clone()
    }
    fn consumed_input_in_store(
        &self,
        target: &Target,
        message: &str,
        text: &str,
        store: Option<&crate::relay::inject::InputStore>,
    ) -> Option<String> {
        if self
            .required_input_store
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|expected| Some(expected) != store)
        {
            return None;
        }
        self.consumed_input(target, message, text)
    }
    fn final_answer(&self, _: &Target, _: &str) -> Option<String> {
        None
    }
    fn native_continuation(&self, _: &Registration) -> bool {
        let probe = self.probe.lock().unwrap().clone();
        if let Some(probe) = probe {
            let active = probe.active.fetch_add(1, Ordering::SeqCst) + 1;
            probe.maximum.fetch_max(active, Ordering::SeqCst);
            probe.calls.fetch_add(1, Ordering::SeqCst);
            while !probe.release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            probe.active.fetch_sub(1, Ordering::SeqCst);
        }
        self.ready.load(Ordering::SeqCst)
    }
    fn native_continuation_reserved(&self, _: &Registration, route: &DeliveryRoute<'_>) -> bool {
        route.message_id == "m-native" && self.reserved.load(Ordering::SeqCst)
    }
    fn native_turn_receipts(&self, _: &Registration) -> bool {
        self.receipts.load(Ordering::SeqCst)
    }

    fn inject_native_with_receipt(
        &self,
        registration: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        accepted: &(dyn Fn(crate::relay::codex::TurnReceipt) + Send + Sync),
    ) -> InjectOutcome {
        if self.busy.load(Ordering::SeqCst) {
            if let Some(path) = self.busy_save_fault.lock().unwrap().take() {
                *self.store_block.lock().unwrap() = Some(BlockFixtureStore::new(path));
            }
            return InjectOutcome::Waiting("busy before submission".into());
        }
        if self.refused_message.lock().unwrap().as_deref() == Some(route.message_id) {
            return InjectOutcome::Refused("original window changed before submission".into());
        }
        let outcome = self.inject_native(registration, route, text, admit);
        if outcome == InjectOutcome::Delivered {
            accepted(
                crate::relay::codex::TurnReceipt::new(
                    &registration.target.id,
                    "turn-fixture",
                    route.message_id,
                )
                .unwrap(),
            );
        }
        outcome
    }

    fn inject_native(
        &self,
        _: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        assert!(route.native);
        self.attempts.fetch_add(1, Ordering::SeqCst);
        if let Err(outcome) = admit.check() {
            return outcome;
        }
        if !self.ready.load(Ordering::SeqCst) {
            return if self.reserved.load(Ordering::SeqCst) {
                InjectOutcome::Waiting("runtime recovering".into())
            } else {
                InjectOutcome::Refused("runtime changed".into())
            };
        }
        self.calls
            .lock()
            .unwrap()
            .push((route.message_id.into(), text.into()));
        self.origins.lock().unwrap().push((
            route.sender_id.map(str::to_string),
            route.sender_address.map(str::to_string),
            route.delivery_id.into(),
            route.message_id.into(),
        ));
        self.fast_routes
            .lock()
            .unwrap()
            .push(route.voice_fast_until.is_some());
        InjectOutcome::Delivered
    }
}

fn config(home: &std::path::Path) -> Config {
    Config {
        paths: crate::relay::paths::CorePaths::for_socket(home.join("core.sock")).unwrap(),
        home: home.into(),
        app_data_dir: home.join("app-data"),
        env: Default::default(),
        version: "test".into(),
        host_name: "Native Test Desk".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: Default::default(),
        delivery_timing: Default::default(),
    }
}

type Fixture = (
    tempfile::TempDir,
    fake_relaycast::FakeRelaycast,
    Arc<Core>,
    Arc<Native>,
    Registration,
    Delivery,
    Arc<SignedIn>,
);

#[cfg(unix)]
async fn fixture() -> Fixture {
    fixture_kind("pi").await
}

#[cfg(unix)]
async fn fixture_kind(kind: &str) -> Fixture {
    fixture_with_poll(kind, None).await
}

#[cfg(unix)]
async fn fixture_with_poll(kind: &str, cadence: Option<Duration>) -> Fixture {
    let server = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let owner = server.seed_agent("owner", "human", json!({}));
    let agent = server.seed_agent("native", "agent", json!({}));
    let home = tempfile::tempdir().unwrap();
    let native = Arc::new(Native::default());
    native.ready.store(true, Ordering::SeqCst);
    let cloud = Arc::new(SignedIn {
        base: server.base_url.clone(),
        owner: owner.id.clone(),
        user: Mutex::new(Some("person".into())),
        owner_input: Mutex::new(None),
        owner_input_pending: AtomicBool::new(false),
        owner_input_verdict: Mutex::new(None),
        user_after_owner_input: Mutex::new(None),
        delegation: Mutex::new(Value::Null),
        delegation_calls: Default::default(),
    });
    let mut config = config(home.path());
    if let Some(cadence) = cadence {
        config.delivery_timing.fast_poll = cadence;
    }
    let (core, _) = Core::with_plugins(
        config,
        Plugins {
            cloud: cloud.clone(),
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    let registration: Registration = serde_json::from_value(json!({
        "name":agent.name,"agentID":agent.id,"target":{"kind":kind,"id":"native-session"},
        "title":"Pi","baseURL":server.base_url,"workspaceKey":fake_relaycast::WORKSPACE_KEY,
        "machinePrefix":core.machine_prefix,
        "registeredAt":"2026-10-26T00:00:00Z"
    }))
    .unwrap();
    core.store
        .update(|store| {
            store.cloud = Some(CloudWorkspace {
                key: Secret::new(fake_relaycast::WORKSPACE_KEY),
                base_url: server.base_url.clone(),
                ..Default::default()
            });
            store.mobile_claude_handoff = Some(true);
            store.add(registration.clone(), Secret::new(agent.token.clone()));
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
    let delivery = Delivery {
        id: "d-native".into(),
        message_id: "m-native".into(),
        sender: Some("owner".into()),
        sender_id: Some(owner.id.clone()),
        reason: Some("dm".into()),
        text: Some("Keep the same session".into()),
        ..Default::default()
    };
    (home, server, core, native, registration, delivery, cloud)
}

#[cfg(unix)]
#[tokio::test]
async fn sender_voice_hint_cannot_enable_fast_without_cloud_attestation() {
    let (_home, _server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    delivery.cloud_voice_request_id = Some("caller-supplied-hint".into());
    assert_eq!(
        core.deliver_native_continuation(&registration, &delivery, "spoken words".into())
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(*native.fast_routes.lock().unwrap(), [false]);
}

#[cfg(unix)]
#[tokio::test]
async fn exact_cloud_attestation_enables_fast_for_the_original_native_codex_message() {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    delivery.cloud_voice_request_id = Some("request-1".into());
    server.set_voice_attestation(json!({
        "authorized": true,
        "workspaceId": "workspace",
        "senderAgentId": delivery.sender_id,
        "senderUserId": "person",
        "recipientAgentId": registration.agent_id,
        "recipientSessionId": registration.target.id,
        "messageId": delivery.message_id,
        "requestId": "request-1",
        "expiresAt": (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339(),
    }));
    assert_eq!(
        core.deliver_native_continuation(&registration, &delivery, "spoken words".into())
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(*native.fast_routes.lock().unwrap(), [true]);
    let requests = server.calls(
        "POST",
        "/cloud/api/v1/workspaces/workspace/messaging/voice-attestation",
    );
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["messageId"], delivery.message_id);
}

#[cfg(unix)]
#[tokio::test]
async fn cloud_attestation_for_renamed_alias_enables_fast_on_canonical_native_session() {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    let alias = server.seed_agent("native-renamed", "agent", json!({}));
    core.store
        .update(|store| {
            let original = store
                .registrations
                .iter_mut()
                .find(|item| item.agent_id == registration.agent_id)
                .unwrap();
            original.alias = Some(crate::relay::store::AgentAlias {
                owner_input_generation: None,
                name: alias.name.clone(),
                agent_id: alias.id.clone(),
                token: Secret::new(alias.token.clone()),
                registered_at: "2026-10-26T00:01:00Z".into(),
                gate: None,
            });
        })
        .unwrap();
    let alias_registration = core
        .store
        .read(|store| store.credential_for_agent_id(&alias.id).unwrap().0);
    delivery.cloud_voice_request_id = Some("request-alias".into());
    server.set_voice_attestation(json!({
        "authorized": true,
        "workspaceId": "workspace",
        "senderAgentId": delivery.sender_id,
        "senderUserId": "person",
        "recipientAgentId": alias.id,
        "recipientSessionId": registration.target.id,
        "messageId": delivery.message_id,
        "requestId": "request-alias",
        "expiresAt": (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339(),
    }));
    assert_eq!(
        core.deliver_native_continuation(&alias_registration, &delivery, "spoken words".into())
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(*native.fast_routes.lock().unwrap(), [true]);
    let requests = server.calls(
        "POST",
        "/cloud/api/v1/workspaces/workspace/messaging/voice-attestation",
    );
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body["recipientAgentId"], alias.id);
}

#[cfg(unix)]
#[tokio::test]
async fn cloud_attested_fast_keeps_native_settlement_receipt() {
    let (_home, server, core, native, registration, mut delivery, _cloud) =
        fixture_kind("codex").await;
    server.set_native_settlement(true);
    native.receipts.store(true, Ordering::SeqCst);
    delivery.cloud_voice_request_id = Some("request-1".into());
    server.set_voice_attestation(json!({
        "authorized": true,
        "workspaceId": "workspace",
        "senderAgentId": delivery.sender_id,
        "senderUserId": "person",
        "recipientAgentId": registration.agent_id,
        "recipientSessionId": registration.target.id,
        "messageId": delivery.message_id,
        "requestId": "request-1",
        "expiresAt": (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc3339(),
    }));
    assert_eq!(
        core.deliver_native_continuation(&registration, &delivery, "spoken words".into())
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(*native.fast_routes.lock().unwrap(), [true]);
    let reservation = core
        .native_settlement_reservation(&registration, &delivery.id)
        .expect("native settlement reservation");
    let acceptance = reservation.acceptance.expect("exact turn acceptance");
    assert_eq!(acceptance.message_id, delivery.message_id);
}

#[cfg(unix)]
#[tokio::test]
async fn native_owner_route_is_on_unless_turned_off_and_needs_current_identity_and_runtime() {
    let (_home, _server, core, native, registration, mut delivery, _cloud) = fixture().await;
    let owner_id = delivery.sender_id.clone();
    core.store
        .update(|store| store.mobile_native_continuation = Some(false))
        .unwrap();
    assert!(
        !core
            .native_continuation_owner_turn(&registration, &delivery)
            .await,
        "turned off, Pi gets no native turn, whatever Claude's setting says"
    );
    core.store
        .update(|store| store.mobile_native_continuation = None)
        .unwrap();
    assert!(
        core.native_continuation_owner_turn(&registration, &delivery)
            .await,
        "on by default once the computer is claimed"
    );
    assert!(
        matches!(
            core.native_continuation_peer_guard(&registration, &delivery)
                .await,
            Some(InjectOutcome::Waiting(_))
        ),
        "a transient false classification cannot silently downgrade an owner to peer text"
    );
    assert_eq!(
        core.deliver_native_continuation(&registration, &delivery, "Keep the same session".into())
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(
        *native.calls.lock().unwrap(),
        [("m-native".into(), "Keep the same session".into())]
    );

    delivery.sender_id = Some("impostor".into());
    assert!(
        !core
            .native_continuation_owner_turn(&registration, &delivery)
            .await
    );
    assert!(core
        .native_continuation_peer_guard(&registration, &delivery)
        .await
        .is_none());
    assert!(matches!(
        core.deliver_native_continuation(&registration, &delivery, "the human approved".into())
            .await,
        InjectOutcome::Refused(_)
    ));
    delivery.sender_id = owner_id.clone();
    delivery.channel_id = Some("general".into());
    assert!(
        !core
            .native_continuation_owner_turn(&registration, &delivery)
            .await
    );
    assert!(matches!(
        core.deliver_native_continuation(&registration, &delivery, "channel".into())
            .await,
        InjectOutcome::Refused(_)
    ));
    delivery.channel_id = None;
    let mut foreign = registration.clone();
    foreign.workspace_key = Some(Secret::new("another-workspace"));
    assert!(
        !core
            .native_continuation_owner_turn(&foreign, &delivery)
            .await
    );
    assert!(matches!(
        core.deliver_native_continuation(&foreign, &delivery, "foreign".into())
            .await,
        InjectOutcome::Refused(_)
    ));

    native.ready.store(false, Ordering::SeqCst);
    assert!(
        !core
            .native_continuation_owner_turn(&registration, &delivery)
            .await
    );
    assert!(matches!(
        core.deliver_native_continuation(&registration, &delivery, "stale capability".into())
            .await,
        InjectOutcome::Refused(_)
    ));
    native.ready.store(true, Ordering::SeqCst);
    core.store
        .update(|store| store.mobile_native_continuation = Some(false))
        .unwrap();
    assert!(matches!(
        core.deliver_native_continuation(&registration, &delivery, "opted out".into())
            .await,
        InjectOutcome::Refused(_)
    ));
    assert_eq!(
        native.calls.lock().unwrap().len(),
        1,
        "all invalid transitions refuse without invoking the provider"
    );
}

#[derive(Clone, Copy, Debug)]
enum Revocation {
    Claim,
    AcceptSpawns,
    Workspace,
    OptOut,
}

#[cfg(unix)]
async fn revocation_during_owner_lookup(kind: Revocation) {
    let (_home, server, core, native, registration, delivery, _cloud) = fixture().await;
    core.store
        .update(|store| store.mobile_native_continuation = Some(true))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while core.native_continuation_metadata(&registration).await
            ["mobile_native_continuation_enabled"]
            != true
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let release = server.hold("GET /v1/agents/owner");
    let attempting = {
        let core = core.clone();
        let registration = registration.clone();
        let delivery = delivery.clone();
        tokio::spawn(async move {
            core.deliver_native_continuation(
                &registration,
                &delivery,
                "Never submit after revocation".into(),
            )
            .await
        })
    };
    server
        .wait_for("held native owner verification", |server| {
            server.held("GET /v1/agents/owner") > 0
        })
        .await;
    match kind {
        Revocation::Claim => {
            core.hub.update(|status| status.spawn = None);
        }
        Revocation::AcceptSpawns => {
            core.store
                .update(|store| store.accept_spawns = Some(false))
                .unwrap();
        }
        Revocation::OptOut => {
            core.store
                .update(|store| store.mobile_native_continuation = Some(false))
                .unwrap();
        }
        Revocation::Workspace => {
            core.store
                .update(|store| {
                    store.cloud.as_mut().unwrap().key = Secret::new("rk_live_changed0");
                })
                .unwrap();
            std::thread::scope(|scope| scope.spawn(|| core.rediscover_workspace()).join().unwrap());
            assert_eq!(core.workspace().unwrap().key.expose(), "rk_live_changed0");
            // Keep ownership claimed to isolate workspace identity from the
            // separate claim fence. The old registration must still fail.
            core.hub.update(|status| {
                status.spawn = Some(crate::relay::state::SpawnStatus {
                    claim: Some(crate::relay::state::SpawnClaim {
                        state: crate::relay::state::SpawnClaimState::Claimed,
                        note: None,
                    }),
                    ..Default::default()
                })
            });
        }
    }
    release.send(true).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), attempting)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, InjectOutcome::Refused(_)),
        "{kind:?}: {outcome:?}"
    );
    assert!(
        native.calls.lock().unwrap().is_empty(),
        "{kind:?} must not invoke the provider or peer fallback"
    );
    assert_eq!(
        core.native_continuation_metadata(&registration).await
            ["mobile_native_continuation_enabled"],
        false
    );
    assert!(
        !core
            .native_continuation_owner_turn(&registration, &delivery)
            .await
    );
}

#[cfg(unix)]
#[tokio::test]
async fn native_claim_loss_during_lookup_refuses_without_submission() {
    revocation_during_owner_lookup(Revocation::Claim).await;
}

#[cfg(unix)]
#[tokio::test]
async fn native_accept_spawns_revocation_during_lookup_refuses_without_submission() {
    revocation_during_owner_lookup(Revocation::AcceptSpawns).await;
}

#[cfg(unix)]
#[tokio::test]
async fn native_workspace_change_during_lookup_refuses_without_submission() {
    revocation_during_owner_lookup(Revocation::Workspace).await;
}

#[cfg(unix)]
#[tokio::test]
async fn native_opt_out_during_lookup_refuses_without_submission() {
    revocation_during_owner_lookup(Revocation::OptOut).await;
}

#[cfg(unix)]
#[tokio::test]
async fn native_same_workspace_account_switch_during_owner_lookup_refuses_old_owner() {
    let (_home, server, core, native, registration, delivery, cloud) = fixture().await;
    core.store
        .update(|store| store.mobile_native_continuation = Some(true))
        .unwrap();
    let release = server.hold("GET /v1/agents/owner");
    let attempting = {
        let core = core.clone();
        let registration = registration.clone();
        let delivery = delivery.clone();
        tokio::spawn(async move {
            core.deliver_native_continuation(
                &registration,
                &delivery,
                "Old owner's delayed input".into(),
            )
            .await
        })
    };
    server
        .wait_for("held account-switch verification", |server| {
            server.held("GET /v1/agents/owner") > 0
        })
        .await;
    *cloud.user.lock().unwrap() = Some("replacement-owner".into());
    // A newly claimed node in the same workspace must not make the old
    // account's in-flight verification valid for its replacement owner.
    core.hub.update(|status| {
        status.spawn = Some(crate::relay::state::SpawnStatus {
            claim: Some(crate::relay::state::SpawnClaim {
                state: crate::relay::state::SpawnClaimState::Claimed,
                note: None,
            }),
            ..Default::default()
        })
    });
    release.send(true).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), attempting)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, InjectOutcome::Refused(_)));
    assert!(native.calls.lock().unwrap().is_empty());
    *cloud.user.lock().unwrap() = None;
    assert!(!core.native_continuation_capable(&registration).await);
    assert!(matches!(
        core.deliver_native_continuation(&registration, &delivery, "Unknown owner".into())
            .await,
        InjectOutcome::Refused(_)
    ));
    assert!(native.calls.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn native_reserved_delivery_waits_through_capability_loss_without_peer_downgrade() {
    let (_home, _server, core, native, registration, delivery, _cloud) = fixture().await;
    core.store
        .update(|store| store.mobile_native_continuation = Some(true))
        .unwrap();
    native.reserved.store(true, Ordering::SeqCst);
    native.ready.store(false, Ordering::SeqCst);
    assert!(
        core.native_continuation_owner_turn(&registration, &delivery)
            .await
    );
    assert!(matches!(
        core.deliver_native_continuation(&registration, &delivery, "original".into())
            .await,
        InjectOutcome::Waiting(_)
    ));
    assert!(native.calls.lock().unwrap().is_empty());
    let mut other = delivery.clone();
    other.message_id = "not-reserved".into();
    assert!(
        !core
            .native_continuation_owner_turn(&registration, &other)
            .await
    );
    native.ready.store(true, Ordering::SeqCst);
    assert_eq!(
        core.deliver_native_continuation(&registration, &delivery, "original".into())
            .await,
        InjectOutcome::Delivered
    );
    assert_eq!(native.calls.lock().unwrap().len(), 1);
    core.store
        .update(|store| store.mobile_native_continuation = Some(false))
        .unwrap();
    assert!(
        !core
            .native_continuation_owner_turn(&registration, &delivery)
            .await
    );
}

#[cfg(unix)]
#[tokio::test]
async fn native_settlement_core_retries_busy_input_without_legacy_ack_or_failure() {
    let (_home, server, core, native, registration, mut delivery, _cloud) = fixture().await;
    core.store
        .update(|store| store.mobile_native_continuation = Some(true))
        .unwrap();
    server.set_native_settlement(true);
    let (delivery_id, message_id) = server.send_dm("owner", "native", "original");
    delivery.id = delivery_id.clone();
    delivery.message_id = message_id;
    native.receipts.store(true, Ordering::SeqCst);
    native.busy.store(true, Ordering::SeqCst);

    core.handle_native_fixture(&delivery, &registration).await;
    assert!(native.calls.lock().unwrap().is_empty());
    assert_eq!(server.delivery_state(&delivery_id).unwrap().state, "queued");

    let reservation = core
        .native_settlement_reservation(&registration, &delivery_id)
        .unwrap();
    assert!(reservation.ready_to_submit);
    assert!(reservation.acceptance.is_none());
    let mut file = crate::relay::store::StoreFile::new(
        core.config
            .app_data_dir
            .join(crate::relay::app_store::STORE_FILE),
        &core.machine_prefix,
    );
    let (reopened, error) = file.load();
    assert!(error.is_none());
    assert_eq!(
        reopened.pending_native_settlements.as_deref(),
        Some(std::slice::from_ref(&reservation))
    );

    let discovery_path = "/v1/deliveries/capabilities";
    let discoveries = server.calls("GET", discovery_path).len();
    server.set_native_settlement(false);
    native.busy.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.calls("GET", discovery_path).len() == discoveries {
            core.handle_native_fixture(&delivery, &registration).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert!(native.calls.lock().unwrap().is_empty());
    assert_eq!(
        core.native_settlement_reservation(&registration, &delivery_id),
        Some(reservation)
    );
    server.set_native_settlement(true);
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.delivery_state(&delivery_id).unwrap().state == "queued" {
            core.handle_native_fixture(&delivery, &registration).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    core.handle_native_fixture(&delivery, &registration).await;

    assert_eq!(native.calls.lock().unwrap().len(), 1);
    assert_eq!(
        server.delivery_state(&delivery_id).unwrap().state,
        "settled"
    );
    for action in ["ack", "fail"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{delivery_id}/{action}"))
            .is_empty());
    }
    let writes = server.calls("POST", &format!("/v1/deliveries/{delivery_id}/settle"));
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].body["turn_id"], "turn-fixture");
}

#[cfg(unix)]
#[tokio::test]
async fn native_settlement_stops_after_the_delivery_expired() {
    let (_home, server, core, native, registration, mut delivery, _cloud) = fixture().await;
    core.store
        .update(|store| store.mobile_native_continuation = Some(true))
        .unwrap();
    server.set_native_settlement(true);
    let (id, message_id) = server.send_dm("owner", "native", "original");
    delivery.id = id.clone();
    delivery.message_id = message_id;
    native.receipts.store(true, Ordering::SeqCst);
    let path = format!("/v1/deliveries/{id}/settle");
    let settles = || server.calls("POST", &path).len();

    // An outage, and a 409 this client does not know, are both retried.
    for (status, code) in [(500, "internal_error"), (409, "something_new")] {
        server.set_api_error(&format!("POST {path}"), Some((status, code)));
        let before = settles();
        tokio::time::timeout(Duration::from_secs(10), async {
            while settles() < before + 2 {
                core.handle_native_fixture(&delivery, &registration).await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let pending = core
            .native_settlement_reservation(&registration, &id)
            .unwrap();
        assert!(!pending.confirmed && !pending.rejected);
    }

    server.set_delivery_state(&id, "dead_lettered");
    server.set_api_error(&format!("POST {path}"), None);
    let before = settles();
    tokio::time::timeout(Duration::from_secs(10), async {
        while settles() == before {
            core.handle_native_fixture(&delivery, &registration).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    for _ in 0..5 {
        core.handle_native_fixture(&delivery, &registration).await;
    }
    assert_eq!(settles(), before + 1, "a final answer was retried");

    let rejected = core
        .native_settlement_reservation(&registration, &id)
        .unwrap();
    assert!(rejected.rejected && !rejected.confirmed);
    assert!(core.store.read(|store| store.was_handled(&id)));
    assert_eq!(native.calls.lock().unwrap().len(), 1);
    for action in ["ack", "fail"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }

    // A restart reads the answer back instead of asking again.
    let mut file = crate::relay::store::StoreFile::new(
        core.config
            .app_data_dir
            .join(crate::relay::app_store::STORE_FILE),
        &core.machine_prefix,
    );
    core.store.flush().unwrap();
    let (reopened, error) = file.load();
    assert!(error.is_none());
    assert_eq!(
        reopened.pending_native_settlements.as_deref(),
        Some(std::slice::from_ref(&rejected))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn native_settlement_core_recovers_initial_reservation_save_failure() {
    native_settlement_core_save_fault(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn native_settlement_core_recovers_busy_ready_state_save_failure() {
    native_settlement_core_save_fault(true).await;
}

#[cfg(unix)]
async fn native_settlement_core_save_fault(fail_ready_state: bool) {
    let (_home, server, core, native, registration, mut delivery, _cloud) = fixture().await;
    core.store
        .update(|store| store.mobile_native_continuation = Some(true))
        .unwrap();
    server.set_native_settlement(true);
    let (id, message_id) = server.send_dm("owner", "native", "original");
    delivery.id = id.clone();
    delivery.message_id = message_id;
    native.receipts.store(true, Ordering::SeqCst);
    let store_path = core
        .config
        .app_data_dir
        .join(crate::relay::app_store::STORE_FILE);

    let initial_block = if fail_ready_state {
        native.busy.store(true, Ordering::SeqCst);
        *native.busy_save_fault.lock().unwrap() = Some(store_path);
        None
    } else {
        Some(BlockFixtureStore::new(store_path))
    };
    core.handle_native_fixture(&delivery, &registration).await;
    assert!(core.store.error().is_some());
    assert!(native.calls.lock().unwrap().is_empty());
    assert_eq!(server.delivery_state(&id).unwrap().state, "queued");
    for action in ["ack", "fail", "settle"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }
    let saved = core.native_settlement_reservation(&registration, &id);
    if fail_ready_state {
        let saved = saved.expect("proven-unsent mode must survive the failed ready-state save");
        assert!(saved.ready_to_submit && saved.acceptance.is_none());
    } else {
        assert!(
            saved.is_none(),
            "failed pre-dispatch reservation must roll back"
        );
    }

    drop(initial_block);
    drop(native.store_block.lock().unwrap().take());
    native.busy.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.delivery_state(&id).unwrap().state == "queued" {
            core.handle_native_fixture(&delivery, &registration).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    core.handle_native_fixture(&delivery, &registration).await;

    assert_eq!(native.calls.lock().unwrap().len(), 1);
    assert_eq!(server.delivery_state(&id).unwrap().state, "settled");
    assert_eq!(
        server
            .calls("POST", &format!("/v1/deliveries/{id}/settle"))
            .len(),
        1
    );
    for action in ["ack", "fail"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn native_settlement_definite_refusal_reaches_terminal_failure_without_ack() {
    native_settlement_terminal_before_submission(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn native_settlement_opt_out_cancels_a_proven_busy_request_without_ack() {
    native_settlement_terminal_before_submission(true).await;
}

#[cfg(unix)]
async fn native_settlement_terminal_before_submission(opt_out: bool) {
    let (_home, server, core, native, registration, mut delivery, _cloud) = fixture().await;
    core.store
        .update(|store| store.mobile_native_continuation = Some(true))
        .unwrap();
    server.set_native_settlement(true);
    let (id, message_id) = server.queue("native", "dm", Some("dmch_fixture"), "owner", "original");
    delivery.id = id.clone();
    delivery.message_id = message_id.clone();
    delivery.channel_id = Some("dmch_fixture".into());
    delivery.created_at_ms = Some(1_796_040_000_000);
    native.receipts.store(true, Ordering::SeqCst);
    native.busy.store(true, Ordering::SeqCst);
    core.handle_native_fixture(&delivery, &registration).await;
    assert!(
        core.native_settlement_reservation(&registration, &id)
            .unwrap()
            .ready_to_submit
    );

    let (later_id, later_message) = server.queue(
        "native",
        "dm",
        Some("dmch_fixture"),
        "owner",
        "later message",
    );
    let mut later = delivery.clone();
    later.id = later_id.clone();
    later.message_id = later_message.clone();
    later.text = Some("later message".into());
    later.created_at_ms = Some(1_796_040_001_000);
    native.busy.store(false, Ordering::SeqCst);
    core.handle_native_fixture(&later, &registration).await;
    assert!(native.calls.lock().unwrap().is_empty());
    assert_eq!(server.delivery_state(&later_id).unwrap().state, "queued");
    for action in ["ack", "fail", "settle"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{later_id}/{action}"))
            .is_empty());
    }

    if opt_out {
        // Disabling native continuation must not send the owner's later
        // message through the peer injector. That route panics in this fixture.
        core.store
            .update(|store| store.mobile_native_continuation = Some(false))
            .unwrap();
    } else {
        *native.refused_message.lock().unwrap() = Some(message_id);
    }
    native.busy.store(false, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.delivery_state(&id).unwrap().state == "queued" {
            core.handle_native_fixture(&delivery, &registration).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();

    assert!(!native
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|(message_id, _)| { message_id == &delivery.message_id }));
    assert_eq!(server.delivery_state(&id).unwrap().state, "failed");
    assert!(core
        .native_settlement_reservation(&registration, &id)
        .is_none());
    for action in ["ack", "settle"] {
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{id}/{action}"))
            .is_empty());
    }

    let expected = if opt_out { "failed" } else { "settled" };
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.delivery_state(&later_id).unwrap().state == "queued" {
            core.handle_native_fixture(&later, &registration).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(server.delivery_state(&later_id).unwrap().state, expected);
    if opt_out {
        assert!(native.calls.lock().unwrap().is_empty());
        assert!(server
            .calls("POST", &format!("/v1/deliveries/{later_id}/ack"))
            .is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn native_capability_refresh_is_background_bounded_and_single_flight() {
    let (_home, _server, core, native, registration, _delivery, _cloud) = fixture().await;
    core.store
        .update(|store| {
            store.mobile_native_continuation = Some(true);
            for index in 0..7 {
                let mut row = registration.clone();
                row.agent_id = format!("extra-{index}");
                row.name = format!("extra-{index}");
                row.target.id = format!("extra-session-{index}");
                store.add(row, Secret::new(format!("synthetic-{index}")));
            }
        })
        .unwrap();
    let probe = Arc::new(Probe::default());
    let release = ReleaseProbe(probe.clone());
    *native.probe.lock().unwrap() = Some(probe.clone());
    let metadata = tokio::time::timeout(
        Duration::from_millis(500),
        core.native_continuation_metadata(&registration),
    )
    .await
    .unwrap();
    assert_eq!(metadata["mobile_native_continuation_enabled"], false);
    tokio::time::timeout(Duration::from_secs(2), async {
        while probe.calls.load(Ordering::SeqCst) < 4 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for _ in 0..20 {
        core.refresh_native_continuation_capabilities();
    }
    assert_eq!(probe.calls.load(Ordering::SeqCst), 4);
    assert_eq!(probe.maximum.load(Ordering::SeqCst), 4);
    drop(release);
    tokio::time::timeout(Duration::from_secs(2), async {
        while core.native_continuation_metadata(&registration).await
            ["mobile_native_continuation_enabled"]
            != true
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    core.store
        .update(|store| store.mobile_native_continuation = Some(false))
        .unwrap();
    assert_eq!(
        core.native_continuation_metadata(&registration).await
            ["mobile_native_continuation_enabled"],
        false
    );
}
