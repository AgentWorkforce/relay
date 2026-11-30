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

struct SignedIn {
    base: String,
    owner: String,
    user: Mutex<Option<String>>,
}
impl CloudAccess for SignedIn {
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
    ready: AtomicBool,
    receipts: AtomicBool,
    busy: AtomicBool,
    receipt_entries: std::sync::atomic::AtomicUsize,
    admit_denials: std::sync::atomic::AtomicUsize,
    refuse: AtomicBool,
    allowed_peer: Mutex<Option<String>>,
    busy_save_fault: Mutex<Option<std::path::PathBuf>>,
    store_block: Mutex<Option<BlockFixtureStore>>,
    reserved: AtomicBool,
    probe: Mutex<Option<Arc<Probe>>>,
    calls: Mutex<Vec<(String, String)>>,
}
impl Injector for Native {
    fn inject(&self, _: &Target, message_id: &str, _: &str) -> InjectOutcome {
        if self.allowed_peer.lock().unwrap().as_deref() == Some(message_id) {
            return InjectOutcome::Delivered;
        }
        panic!("an owner-native delivery must not fall back to peer input")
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
        admit: &(dyn Fn() -> bool + Send + Sync),
        accepted: &(dyn Fn(crate::relay::codex::TurnReceipt) + Send + Sync),
    ) -> InjectOutcome {
        self.receipt_entries.fetch_add(1, Ordering::SeqCst);
        if self.busy.load(Ordering::SeqCst) {
            if let Some(path) = self.busy_save_fault.lock().unwrap().take() {
                *self.store_block.lock().unwrap() = Some(BlockFixtureStore::new(path));
            }
            return InjectOutcome::Waiting("busy before submission".into());
        }
        if self.refuse.load(Ordering::SeqCst) {
            return InjectOutcome::Refused("original window changed before submission".into());
        }
        let outcome = self.inject_native(registration, route, text, admit);
        if outcome == InjectOutcome::Delivered {
            accepted(crate::relay::codex::TurnReceipt::new(
                &registration.target.id, "turn-fixture", route.message_id,
            ).unwrap());
        }
        outcome
    }

    fn inject_native(
        &self,
        _: &Registration,
        route: &DeliveryRoute<'_>,
        text: &str,
        admit: &(dyn Fn() -> bool + Send + Sync),
    ) -> InjectOutcome {
        assert!(route.native);
        if !admit() {
            self.admit_denials.fetch_add(1, Ordering::SeqCst);
            return InjectOutcome::Refused("authority changed".into());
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
    });
    let (core, _) = Core::with_plugins(
        config(home.path()),
        Plugins {
            cloud: cloud.clone(),
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    let registration: Registration = serde_json::from_value(json!({
        "name":agent.name,"agentID":agent.id,"target":{"kind":"pi","id":"native-session"},
        "title":"Pi","baseURL":server.base_url,"workspaceKey":fake_relaycast::WORKSPACE_KEY,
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

    let reservation = core.native_settlement_reservation(&registration, &delivery_id).unwrap();
    assert!(reservation.ready_to_submit);
    assert!(reservation.acceptance.is_none());
    let mut file = crate::relay::store::StoreFile::new(
        core.config.app_data_dir.join(crate::relay::app_store::STORE_FILE),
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
    assert_eq!(server.delivery_state(&delivery_id).unwrap().state, "settled");
    for action in ["ack", "fail"] {
        assert!(server.calls("POST", &format!("/v1/deliveries/{delivery_id}/{action}")).is_empty());
    }
    let writes = server.calls("POST", &format!("/v1/deliveries/{delivery_id}/settle"));
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].body["turn_id"], "turn-fixture");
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
    let store_path = core.config.app_data_dir.join(crate::relay::app_store::STORE_FILE);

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
        assert!(server.calls("POST", &format!("/v1/deliveries/{id}/{action}")).is_empty());
    }
    let saved = core.native_settlement_reservation(&registration, &id);
    if fail_ready_state {
        let saved = saved.expect("proven-unsent mode must survive the failed ready-state save");
        assert!(saved.ready_to_submit && saved.acceptance.is_none());
    } else {
        assert!(saved.is_none(), "failed pre-dispatch reservation must roll back");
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
    assert_eq!(server.calls("POST", &format!("/v1/deliveries/{id}/settle")).len(), 1);
    for action in ["ack", "fail"] {
        assert!(server.calls("POST", &format!("/v1/deliveries/{id}/{action}")).is_empty());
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
    let (id, message_id) = server.send_dm("owner", "native", "original");
    delivery.id = id.clone();
    delivery.message_id = message_id;
    delivery.created_at_ms = Some(1_796_040_000_000);
    native.receipts.store(true, Ordering::SeqCst);
    native.busy.store(true, Ordering::SeqCst);
    core.handle_native_fixture(&delivery, &registration).await;
    assert!(core.native_settlement_reservation(&registration, &id).unwrap().ready_to_submit);

    let (later_id, later_message) = server.send_dm("owner", "native", "later message");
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
        assert!(server.calls("POST", &format!("/v1/deliveries/{later_id}/{action}")).is_empty());
    }

    if opt_out {
        core.store
            .update(|store| store.mobile_native_continuation = Some(false))
            .unwrap();
    } else {
        native.refuse.store(true, Ordering::SeqCst);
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

    assert!(native.calls.lock().unwrap().is_empty());
    assert_eq!(server.delivery_state(&id).unwrap().state, "failed");
    assert!(core.native_settlement_reservation(&registration, &id).is_none());
    for action in ["ack", "settle"] {
        assert!(server.calls("POST", &format!("/v1/deliveries/{id}/{action}")).is_empty());
    }

    if opt_out {
        *native.allowed_peer.lock().unwrap() = Some(later_message);
    } else {
        native.refuse.store(false, Ordering::SeqCst);
    }
    let expected = if opt_out { "acked" } else { "settled" };
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.delivery_state(&later_id).unwrap().state == "queued" {
            core.handle_native_fixture(&later, &registration).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(server.delivery_state(&later_id).unwrap().state, expected);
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

fn joint_trace_can_reconcile(attempt: &crate::relay::store::PendingNativeSettlement) -> bool {
    attempt.acceptance.is_some() && !attempt.ready_to_submit && !attempt.confirmed
}

#[test]
fn joint_trace_rejects_accepted_evidence_marked_ready_to_submit() {
    let mut attempt = crate::relay::store::PendingNativeSettlement {
        delivery_id: "delivery".into(),
        recipient_id: "recipient".into(),
        base_url: "http://127.0.0.1:9000".into(),
        session_id: "session".into(),
        message_id: "message".into(),
        acceptance: Some(crate::relay::sdk_gaps::NativeDeliveryAcceptance {
            message_id: "message".into(),
            evidence_id: "evidence".into(),
            adapter: "codex".into(),
            session_id: "session".into(),
            turn_id: Some("turn-fixture".into()),
            source_at: None,
            source_authority: None,
            observed_at: "2026-11-30T15:00:00Z".into(),
        }),
        confirmed: false,
        ready_to_submit: true,
    };
    assert!(!joint_trace_can_reconcile(&attempt));
    attempt.ready_to_submit = false;
    assert!(joint_trace_can_reconcile(&attempt));
    attempt.confirmed = true;
    assert!(!joint_trace_can_reconcile(&attempt));
}

/// Process boundary for the joint loopback engine trace. Run the ignored
/// test executable in a fresh process per phase, passing one JSON request
/// on stdin. Both phases use the same private fixture directory.
#[cfg(unix)]
#[tokio::test]
#[ignore = "requires the isolated joint-trace coordinator and loopback engine"]
async fn native_settlement_joint_trace_child() {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        home: std::path::PathBuf,
        engine: String,
        workspace_key: String,
        recipient_token: String,
        owner_id: String,
        registration: Registration,
        delivery: Value,
        #[serde(default)]
        reconcile_only: bool,
        expected_evidence_fingerprint: Option<String>,
    }

    const MAX_INPUT: u64 = 64 * 1024;
    let mut frame = Vec::new();
    std::io::stdin().lock().take(MAX_INPUT + 1).read_to_end(&mut frame).unwrap();
    assert!(frame.len() as u64 <= MAX_INPUT && frame.last() == Some(&b'\n'));
    frame.pop();
    assert!(!frame.contains(&b'\n'), "expected exactly one fixture frame");
    let mut input: Input = serde_json::from_slice(&frame).expect("invalid joint-trace fixture input");
    let config = config(&input.home);
    // Real registrations have this field. Store::decode backfills it for
    // older records, which would otherwise change our synthetic registration
    // during the reservation save before the exact admission comparison.
    let machine_prefix = crate::relay::machine::machine_prefix(&config.host_name);
    assert!(input.registration.machine_prefix.as_ref().is_none_or(|value| value == &machine_prefix));
    input.registration.machine_prefix = Some(machine_prefix);
    let engine = url::Url::parse(&input.engine).expect("invalid isolated fixture origin");
    assert_eq!(engine.scheme(), "http");
    assert_eq!(engine.host_str(), Some("127.0.0.1"));
    assert!(engine.port().is_some());
    assert_eq!(engine.path(), "/");
    assert!(engine.username().is_empty() && engine.password().is_none());
    assert!(engine.query().is_none() && engine.fragment().is_none());
    assert_eq!(input.engine, input.registration.base_url);
    let home = std::fs::symlink_metadata(&input.home).expect("fixture home required");
    assert!(home.is_dir());
    assert_eq!(input.home.canonicalize().unwrap(), input.home);
    assert!(crate::platform::fs::owned_by_current_user(&home));
    assert!(crate::platform::fs::private_to_owner(&home, 0o077));
    let marker = std::fs::symlink_metadata(input.home.join("joint-trace-fixture")).unwrap();
    assert!(marker.is_file() && crate::platform::fs::owned_by_current_user(&marker));
    let delivery = Delivery::from_queue_item(&input.delivery).expect("invalid fixture delivery");
    assert_eq!(delivery.sender_id.as_deref(), Some(input.owner_id.as_str()));

    let manifest = json!({
        "version": 1,
        "engine": input.engine,
        "owner_id": input.owner_id,
        "recipient_id": input.registration.agent_id,
        "session_id": input.registration.target.id,
        "delivery_id": delivery.id,
        "message_id": delivery.message_id,
    });
    let manifest_path = input.home.join("joint-trace-manifest.json");
    let app_data = input.home.join("app-data");
    let fingerprint = |attempt: &crate::relay::store::PendingNativeSettlement| {
        let evidence = attempt.acceptance.as_ref().expect("exact fixture evidence required");
        assert_eq!(attempt.base_url, input.engine);
        assert_eq!(attempt.recipient_id, input.registration.agent_id);
        assert_eq!(attempt.delivery_id, delivery.id);
        assert_eq!(attempt.session_id, input.registration.target.id);
        assert_eq!(attempt.message_id, delivery.message_id);
        assert_eq!(evidence.message_id, delivery.message_id);
        assert_eq!(evidence.session_id, input.registration.target.id);
        assert_eq!(evidence.adapter, "codex");
        assert_eq!(evidence.turn_id.as_deref(), Some("turn-fixture"));
        format!("{:x}", Sha256::digest(serde_json::to_vec(evidence).unwrap()))
    };
    if input.reconcile_only {
        assert!(std::fs::symlink_metadata(&manifest_path).unwrap().is_file());
        let prior: Value = serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(prior, manifest);
        let app_metadata = std::fs::symlink_metadata(&app_data).unwrap();
        assert!(app_metadata.is_dir() && crate::platform::fs::owned_by_current_user(&app_metadata));
        for entry in std::fs::read_dir(&app_data).unwrap() {
            let entry = entry.unwrap();
            assert!(!entry.file_type().unwrap().is_symlink());
        }
        let store_path = app_data.join(crate::relay::app_store::STORE_FILE);
        assert!(std::fs::symlink_metadata(&store_path).unwrap().is_file());
        let store: crate::relay::store::Store =
            serde_json::from_slice(&std::fs::read(store_path).unwrap()).unwrap();
        assert!(store.registrations.as_slice() == std::slice::from_ref(&input.registration));
        assert_eq!(store.tokens.len(), 1);
        assert!(store.tokens.get(&input.registration.name).is_some_and(|token| {
            token.expose() == input.recipient_token
        }));
        let saved_workspace = store.cloud.as_ref().expect("fixture workspace required");
        assert_eq!(saved_workspace.base_url, input.engine);
        assert!(saved_workspace.key.expose() == input.workspace_key);
        let attempts = store.pending_native_settlements.as_deref().unwrap_or_default();
        assert_eq!(attempts.len(), 1);
        assert!(joint_trace_can_reconcile(&attempts[0]), "invalid pending fixture state");
        assert_eq!(
            input.expected_evidence_fingerprint.as_deref(),
            Some(fingerprint(&attempts[0]).as_str())
        );
    } else {
        assert!(input.expected_evidence_fingerprint.is_none());
        assert!(std::fs::symlink_metadata(&app_data).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound));
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&manifest_path).unwrap();
        file.write_all(&serde_json::to_vec(&manifest).unwrap()).unwrap();
    }

    let native = Arc::new(Native::default());
    native.ready.store(true, Ordering::SeqCst);
    native.receipts.store(true, Ordering::SeqCst);
    let cloud = Arc::new(SignedIn {
        base: input.engine.clone(),
        owner: input.owner_id.clone(),
        user: Mutex::new(Some("joint-trace-person".into())),
    });
    let (core, _) = Core::with_plugins(
        config,
        Plugins {
            cloud,
            injector: native.clone(),
            ..Plugins::default()
        },
    );
    if !input.reconcile_only {
        core.store
            .update(|store| {
                store.cloud = Some(CloudWorkspace {
                    key: Secret::new(input.workspace_key.clone()),
                    base_url: input.engine.clone(),
                    ..Default::default()
                });
                store.mobile_native_continuation = Some(true);
                store.add(input.registration.clone(), Secret::new(input.recipient_token.clone()));
            })
            .unwrap();
        std::thread::scope(|scope| scope.spawn(|| core.rediscover_workspace()).join().unwrap());
        core.hub.update(|status| status.spawn = None);
        core.person_identity(false).await.expect("fixture identity unavailable");
        tokio::time::timeout(Duration::from_secs(2), async {
            while core.status().spawn.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture startup sync did not settle");
        core.hub.update(|status| {
            status.spawn = Some(crate::relay::state::SpawnStatus {
                claim: Some(crate::relay::state::SpawnClaim {
                    state: crate::relay::state::SpawnClaimState::Claimed,
                    note: None,
                }),
                ..Default::default()
            });
        });
        assert!(
            core.native_continuation_owner_turn(&input.registration, &delivery).await,
            "fixture owner-native route unavailable before delivery"
        );
    } else {
        let reservation = core
            .native_settlement_reservation(&input.registration, &delivery.id)
            .expect("restart must reopen the exact persisted reservation");
        assert!(reservation.acceptance.is_some());
    }
    core.handle_native_fixture(&delivery, &input.registration).await;

    let reservation = core.native_settlement_reservation(&input.registration, &delivery.id);
    let receipt = json!({
        "process_id": std::process::id(),
        "delivery_id": delivery.id,
        "message_id": delivery.message_id,
        "evidence_fingerprint": reservation.as_ref().filter(|attempt| attempt.acceptance.is_some()).map(fingerprint),
        "receipt_entries": native.receipt_entries.load(Ordering::SeqCst),
        "admit_denials": native.admit_denials.load(Ordering::SeqCst),
        "owner_claim_present": core.require_native_continuation_claim().is_ok(),
        "registered_binding_current": core.native_continuation_registration(&input.registration).is_some(),
        "store_error_present": core.store.error().is_some(),
        "dispatch_count": native.calls.lock().unwrap().len(),
        "has_saved_evidence": reservation.as_ref().is_some_and(|attempt| attempt.acceptance.is_some()),
        "confirmed": reservation.as_ref().is_some_and(|attempt| attempt.confirmed),
    });
    writeln!(std::io::stdout().lock(), "\nCORE_JOINT_TRACE {receipt}").unwrap();
}
