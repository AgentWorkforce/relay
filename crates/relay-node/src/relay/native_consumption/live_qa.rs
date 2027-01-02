//! Explicitly opted-in journey against an owned real Engine and native Codex.
//! The QA account adapter supplies synthetic scope; injection and observation
//! use the production LocalInjector, process table and provider rollout.
use super::*;
use crate::relay::{
    cloud_session::{AgentOwner, CloudAccess, CloudError},
    daemon::{Config, Core, Plugins},
    delivery::policy::Delivery,
    local::{LocalConfig, LocalInjector},
    paths::CorePaths,
    process::SystemProcesses,
    push::PushTiming,
    sdk_gaps,
    store::CloudWorkspace,
    workspace::Secret,
};
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

struct QaAccount(CloudAccount);
impl CloudAccess for QaAccount {
    fn account(&self) -> Option<CloudAccount> {
        Some(self.0.clone())
    }
    fn agent_owner(&self) -> Option<AgentOwner> {
        None
    }
    fn request(
        &self,
        _: &'static str,
        _: String,
        _: Option<Value>,
    ) -> BoxFuture<'_, Result<Value, CloudError>> {
        Box::pin(async { Err(CloudError::SignedOut) })
    }
}
fn read(path: &Path) -> Result<Value, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("owned QA fixture missing: {error}"))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("invalid QA fixture: {error}"))
}
fn word<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value[key]
        .as_str()
        .ok_or_else(|| format!("missing QA fixture field: {key}"))
}
fn claim_epoch(root: &Path) -> std::io::Result<()> {
    use std::io::Write;
    for name in [
        "accepted.marker",
        "sender-disconnected.marker",
        "consume-confirmed.marker",
        "sender-recovered.marker",
    ] {
        if root.join(name).exists() {
            return Err(std::io::Error::other("stale native QA checkpoint"));
        }
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join("test-claimed.marker"))?
        .write_all(b"claimed")
}
fn marker(root: &Path, name: &str, run: &str, challenge: &str) -> Result<(), String> {
    let bytes = json!({"run_id": run, "challenge": challenge})
        .to_string()
        .into_bytes();
    crate::platform::fs::write_atomic(&root.join(name), &bytes)
        .map_err(|error| format!("the owned QA folder is writable: {error}"))
}
fn acceptance_checkpoint(
    handled: bool,
    reservation: Option<&PendingNativeSettlement>,
) -> Result<bool, &'static str> {
    if handled && reservation.is_none() {
        return Err(
            "delivery settled without native receipt reservation; inspect capability/admission diagnostics",
        );
    }
    Ok(reservation.is_some_and(|row| row.confirmed))
}

#[test]
fn native_qa_acceptance_checkpoint_allows_pending_settlement_retry() {
    let mut reservation = PendingNativeSettlement {
        delivery_id: "qa-delivery".into(),
        recipient_id: "qa-recipient".into(),
        base_url: "http://127.0.0.1".into(),
        session_id: "qa-session".into(),
        message_id: "qa-message".into(),
        acceptance: None,
        confirmed: false,
        rejected: false,
        ready_to_submit: false,
    };
    assert!(
        !acceptance_checkpoint(true, Some(&reservation)).unwrap(),
        "an accepted handover may still await HTTP confirmation"
    );
    reservation.confirmed = true;
    assert!(acceptance_checkpoint(true, Some(&reservation)).unwrap());
    assert!(!acceptance_checkpoint(false, None).unwrap());
    assert!(
        acceptance_checkpoint(true, None).is_err(),
        "ordinary ACK fallback must still fail the native journey"
    );
}

#[test]
fn native_qa_checkpoint_publication_never_exposes_partial_json() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("accepted.marker");
    marker(
        dir.path(),
        "accepted.marker",
        "run",
        &"initial".repeat(10_000),
    )
    .unwrap();
    let done = AtomicBool::new(false);
    let reads = AtomicUsize::new(0);
    let started = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let initial: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(initial["run_id"], "run");
            reads.fetch_add(1, Ordering::SeqCst);
            started.wait();
            while !done.load(Ordering::SeqCst) {
                let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap())
                    .expect("partial checkpoint JSON became visible");
                assert_eq!(value["run_id"], "run");
                assert!(value["challenge"]
                    .as_str()
                    .is_some_and(|text| text.len() >= 50_000));
                reads.fetch_add(1, Ordering::SeqCst);
            }
        });
        started.wait();
        for n in 0..20 {
            marker(
                dir.path(),
                "accepted.marker",
                "run",
                &format!("{n}{}", "later".repeat(10_000)),
            )
            .unwrap();
        }
        done.store(true, Ordering::SeqCst);
    });
    assert!(reads.load(Ordering::SeqCst) > 0);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

fn marker_matches(value: &Value, run: &str, challenge: &str) -> bool {
    value["run_id"] == run && value["challenge"] == challenge
}
async fn await_marker(
    root: &Path,
    name: &str,
    run: &str,
    challenge: &str,
) -> Result<(), &'static str> {
    tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            if let Ok(bytes) = std::fs::read(root.join(name)) {
                if serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .is_some_and(|value| marker_matches(&value, run, challenge))
                {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| "owned sender operator did not reach current run checkpoint")
}

#[test]
fn native_qa_epoch_rejects_stale_checkpoints_and_duplicate_claims() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("sender-recovered.marker"), b"old").unwrap();
    assert!(claim_epoch(dir.path()).is_err());
    std::fs::remove_file(dir.path().join("sender-recovered.marker")).unwrap();
    assert!(claim_epoch(dir.path()).is_ok());
    assert!(claim_epoch(dir.path()).is_err());
    assert!(!marker_matches(
        &json!({"run_id":"old","challenge":"old"}),
        "new",
        "new"
    ));
    assert!(!marker_matches(
        &json!({"run_id":"new","challenge":"old"}),
        "new",
        "new"
    ));
    assert!(marker_matches(
        &json!({"run_id":"new","challenge":"new"}),
        "new",
        "new"
    ));
}

#[tokio::test]
#[ignore = "requires explicitly owned real Engine and disposable authenticated native operator"]
async fn owned_native_consume_sender_reconnect_qa() {
    assert!(std::env::var("RECEIPTS_OWNED_NATIVE_QA").as_deref() == Ok("yes"));
    let root = PathBuf::from(
        std::env::var("RECEIPTS_NATIVE_QA_DIR").expect("owned QA directory required"),
    );
    let engine = read(&root.join("engine.public.json")).unwrap();
    assert!(engine["loopback_only"] == true && engine["synthetic_actors"] == 3);
    let fixture = read(&root.join("journey.private.json")).unwrap();
    let epoch = read(&root.join("active-run.public.json")).unwrap();
    let run = word(&epoch, "run_id").unwrap();
    assert!(run.len() == 64 && run.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let checkpoints = root.join("runs").join(run);
    claim_epoch(&checkpoints).expect("native QA epoch already used; start a fresh observer run");
    let challenge = crate::relay::store::random_uuid();

    let operator = &fixture["operator"];
    assert!(operator["ready"] == true);
    let origin = word(&fixture, "origin").unwrap();
    assert!(origin.starts_with("http://127.0.0.1:"));
    let actor = &fixture["actors"]["recipient"];
    let session = word(operator, "thread_id").unwrap();
    let home = root.join("core");
    std::fs::create_dir_all(&home).unwrap();
    let mut env = BTreeMap::new();
    env.insert("PATH".into(), "/opt/homebrew/bin:/usr/bin:/bin".into());
    env.insert(
        "CODEX_HOME".into(),
        word(operator, "profile").unwrap().into(),
    );
    env.insert(
        "CODEX_SQLITE_HOME".into(),
        word(operator, "profile").unwrap().into(),
    );
    let config = Config {
        paths: CorePaths::for_socket(home.join("qa.sock")).unwrap(),
        home: home.clone(),
        app_data_dir: home.join("data"),
        env: env.clone(),
        version: "receipt-owned-qa".into(),
        host_name: "receipt-owned-qa".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: PushTiming::default(),
        delivery_timing: Default::default(),
    };
    let local = LocalConfig::from_env(&|key| env.get(key).cloned(), &home);
    let table = Arc::new(SystemProcesses::default());
    let routes = Arc::new(crate::relay::codex::SystemCodexRoutes::new(
        local.codex.clone(),
        table.clone(),
        crate::relay::peer::current_uid(),
    ));
    let injector = Arc::new(LocalInjector::new(
        local,
        table,
        crate::relay::codex::CodexRouter::new(routes),
        Default::default(),
    ));
    let cloud = Arc::new(QaAccount(CloudAccount {
        site_url: origin.into(),
        workspace_id: word(&fixture["workspace"], "workspace_id").unwrap().into(),
        user_id: Some("owned-synthetic-qa".into()),
    }));
    let plugins = || Plugins {
        cloud: cloud.clone(),
        injector: injector.clone(),
        ..Default::default()
    };
    let (core, _) = Core::with_plugins(config.clone(), plugins());
    let registration: Registration = serde_json::from_value(json!({
        "name": actor["name"], "agentID": actor["id"], "target":{"kind":"codex","id":session},
        "title":"Owned synthetic receipt QA", "baseURL":origin, "workspaceKey": fixture["key"],
        "registeredAt":"2026-12-16T08:00:00Z"
    }))
    .unwrap();
    core.store
        .update(|store| {
            store.cloud = Some(CloudWorkspace {
                key: Secret::new(word(&fixture, "key").unwrap()),
                base_url: origin.into(),
                ..Default::default()
            });
            store.mobile_native_continuation = Some(false);
            store.mobile_claude_handoff = Some(false);
            store.show_relay_messages = Some(true);
            store.add(
                registration.clone(),
                Secret::new(word(actor, "token").unwrap()),
            );
        })
        .unwrap();
    assert!(core.rediscover_workspace());
    // Discovery normalizes registration metadata (including machine prefix).
    // Delivery in production receives this current authoritative store view.
    let (registration, token) = core
        .store
        .read(|store| store.credential_for_agent_id(word(actor, "id").unwrap()))
        .expect("current QA recipient missing");
    assert!(registration.target.id == session && registration.base_url == origin);
    let http = sdk_gaps::http(origin, &token).unwrap();
    assert!(sdk_gaps::supports_delivery_settlement(&http).await.unwrap());
    assert!(
        core.input_observation_account(&registration)
            .await
            .is_some(),
        "native receipt capability must be selected before any QA injection"
    );
    let _flag = crate::relay::codex::compact::FLAG_LOCK.lock().unwrap();
    crate::relay::codex::compact::set_enabled(false);
    let delivery =
        Delivery::from_queue_item(&fixture["delivery"]).expect("recipient queue delivery missing");
    assert_eq!(
        word(&epoch, "delivery_sha256").unwrap(),
        text_digest(&delivery.id),
        "observer epoch belongs to another delivery"
    );
    let until = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        core.handle_native_fixture(&delivery, &registration).await;
        let reservation = core.native_settlement_reservation(&registration, &delivery.id);
        if acceptance_checkpoint(
            core.store.read(|store| store.was_handled(&delivery.id)),
            reservation.as_ref(),
        )
        .unwrap()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < until,
            "native injection did not reach canonical acceptance"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let acceptance = core
        .native_settlement_reservation(&registration, &delivery.id)
        .unwrap();
    assert!(core
        .store
        .read(|store| store.native_reads.as_ref().unwrap()[0]
            .consumption
            .is_none()));
    marker(&checkpoints, "accepted.marker", run, &challenge).unwrap();
    await_marker(&checkpoints, "sender-disconnected.marker", run, &challenge)
        .await
        .unwrap();
    // Restart only the owned recipient Core. The native provider is retained.
    drop(core);
    let (restarted, _) = Core::with_plugins(config, plugins());
    let until = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        restarted.retry_native_consumptions().await;
        if restarted
            .store
            .read(|store| store.native_reads.as_ref().unwrap()[0].confirmed)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < until,
            "completed native input did not produce canonical consumption"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let row = restarted
        .store
        .read(|store| store.native_reads.as_ref().unwrap()[0].clone());
    assert!(row.binding.accepted == acceptance.acceptance.unwrap());
    let consumption = row.consumption.as_ref().unwrap();
    assert!(consumption.evidence.evidence_id != row.binding.accepted.evidence_id);
    assert!(consumption.evidence.turn_id == row.binding.accepted.turn_id);
    std::fs::write(
        root.join("consume.private.json"),
        serde_json::to_vec(consumption).unwrap(),
    )
    .unwrap();
    marker(&checkpoints, "consume-confirmed.marker", run, &challenge).unwrap();
    await_marker(&checkpoints, "sender-recovered.marker", run, &challenge)
        .await
        .unwrap();
    restarted.retry_native_consumptions().await;
    assert!(
        restarted
            .store
            .read(|store| store.native_reads.as_ref().unwrap()[0].clone())
            == row
    );
    println!("real native input, canonical consume, recipient restart and original sender recovery verified");
}
