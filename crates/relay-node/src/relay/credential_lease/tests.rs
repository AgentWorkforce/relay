//! Credential leases: the target grammar, what a broker answer may carry,
//! the in-memory cache, and the core asking a mocked broker as the
//! session's own agent (the broker PRs, relay-control#676 and cloud#7285,
//! are parallel).

use super::*;
use crate::relay::cloud_http::Answer;
use crate::relay::cloud_session::{AgentOwner, CloudAccess, CloudAccount, CloudError};
use crate::relay::daemon::{Config, Core, Plugins};
use crate::relay::delivery::DeliveryTiming;
use crate::relay::paths::CorePaths;
use crate::relay::push::PushTiming;
use crate::relay::store::Registration;
use futures_util::future::BoxFuture;
use std::sync::Arc;

const WS: &str = "cloud-workspace";
const AGENT: &str = "agent_worker";

fn now() -> i64 {
    crate::relay::state::now_ms()
}

fn iso_in(seconds: i64) -> String {
    crate::relay::cloud_session::iso(now() + seconds * 1000)
}

fn binding() -> Binding {
    Binding {
        account: CloudAccount {
            site_url: "https://agentrelay.test".into(),
            workspace_id: WS.into(),
            user_id: Some("hum_owner".into()),
        },
        generation: 0,
    }
}

fn gcp() -> Target {
    Target::parse("gcp:prod:readonly").unwrap()
}

fn issued(target: &str, expires_in: i64, refreshable: bool) -> Value {
    json!({"v": 1, "status": "issued",
        "lease": {"lease_id": "cl_lease1", "target": target, "machine_id": "test-desk-desktop",
            "agent_id": AGENT, "issued_at": iso_in(0), "expires_at": iso_in(expires_in),
            "ttl_seconds": expires_in, "refreshable": refreshable, "approval_id": null},
        "credential": {"kind": "env", "env": env_for(target)}})
}

/// A credential's variables for `target`'s provider.
fn env_for(target: &str) -> Value {
    match target.split(':').next() {
        Some("cloudflare") => json!({"CLOUDFLARE_API_TOKEN": "ya29.secret-value"}),
        _ => json!({"GOOGLE_OAUTH_ACCESS_TOKEN": "ya29.secret-value"}),
    }
}

#[test]
fn a_target_is_exactly_provider_env_scope() {
    let target = Target::parse("gcp:prod:readonly").unwrap();
    assert_eq!(
        (
            target.provider.as_str(),
            target.env.as_str(),
            target.scope.as_str()
        ),
        ("gcp", "prod", "readonly")
    );
    assert_eq!(target.to_string(), "gcp:prod:readonly");
    for good in [
        "cloudflare:prod:deploy",
        "azure:staging:read_only",
        "posthog:0:project-123",
    ] {
        assert!(Target::parse(good).is_ok(), "{good}");
    }
    for bad in [
        "",
        "gcp",
        "gcp:prod-readonly",
        "gcp:prod:readonly:extra",
        "gcp::readonly",
        "gcp:prod:*",
        "gcp:Prod:readonly",
        "gcp:prod:-readonly",
        "gcp:prod:read only",
        "aws:prod:readonly",
        &format!("gcp:prod:{}", "a".repeat(64)),
    ] {
        assert!(Target::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_session_request_names_only_its_target_ttl_approval_and_refresh() {
    let fields = |value: Value| value.as_object().unwrap().clone();
    let request =
        LeaseRequest::from_fields(&fields(json!({"target": "gcp:prod:readonly"}))).unwrap();
    assert_eq!(request.ttl_seconds, DEFAULT_TTL_SECS);
    assert_eq!(request.approval_ref, None);
    assert!(!request.refresh);
    let request = LeaseRequest::from_fields(&fields(json!({"target": "gcp:prod:write",
        "ttl_seconds": 600, "approval_ref": "apv_7Q2abcdEF", "refresh": true})))
    .unwrap();
    assert_eq!(request.ttl_seconds, 600);
    assert_eq!(request.approval_ref.as_deref(), Some("apv_7Q2abcdEF"));
    assert!(request.refresh);
    for bad in [
        json!({}),
        json!({"target": "gcp:prod"}),
        json!({"target": "gcp:prod:readonly", "ttl_seconds": 59}),
        json!({"target": "gcp:prod:readonly", "ttl_seconds": 3601}),
        json!({"target": "gcp:prod:readonly", "ttl_seconds": "900"}),
        json!({"target": "gcp:prod:readonly", "approval_ref": "a b"}),
        json!({"target": "gcp:prod:readonly", "refresh": "yes"}),
        // A session never names another agent or machine.
        json!({"target": "gcp:prod:readonly", "agent_id": "agent_other"}),
        json!({"target": "gcp:prod:readonly", "machine": "other-desktop"}),
        json!({"target": "gcp:prod:readonly", "machine_id": "other-desktop"}),
    ] {
        let error = LeaseRequest::from_fields(&fields(bad.clone())).unwrap_err();
        assert_eq!(
            (error.status, error.code.as_str()),
            (400, "invalid_lease"),
            "{bad}"
        );
    }
}

#[test]
fn an_issued_answer_is_for_the_target_asked_with_provider_variables_only() {
    let target = gcp();
    let Minted::Issued { lease, credential } =
        Minted::from_answer(200, &issued("gcp:prod:readonly", 900, true), &target, now())
    else {
        panic!("not issued");
    };
    assert_eq!(lease.lease_id, "cl_lease1");
    assert!(lease.refreshable);
    assert_eq!(
        credential.names().collect::<Vec<_>>(),
        ["GOOGLE_OAUTH_ACCESS_TOKEN"]
    );
    // Debug never shows a value.
    assert!(!format!("{credential:?}").contains("ya29"));
    let unusable = |answer: Value| {
        matches!(
            Minted::from_answer(200, &answer, &target, now()),
            Minted::Unavailable { ref reason, .. } if reason == "invalid_broker_answer"
        )
    };
    // Another target than the one asked for.
    assert!(unusable(issued("gcp:prod:write", 900, false)));
    // Already expired, or longer than any lease may be.
    assert!(unusable(issued("gcp:prod:readonly", -1, false)));
    assert!(unusable(issued("gcp:prod:readonly", 2 * 3600, false)));
    // A variable outside the provider's names, or a value with a newline.
    for env in [
        json!({"PATH": "/tmp/evil"}),
        json!({"LD_PRELOAD": "/tmp/evil.so"}),
        json!({"CLOUDSDK_PYTHON": "/tmp/evil"}),
        json!({"CLOUDSDK_GSUTIL_PYTHON": "/tmp/evil"}),
        json!({"GOOGLE_APPLICATION_CREDENTIALS": "/tmp/key.json"}),
        json!({"CLOUDFLARE_API_TOKEN": "x"}),
        json!({"GOOGLE_": "x"}),
        json!({"google_token": "x"}),
        json!({"GOOGLE_OAUTH_ACCESS_TOKEN": "x\nexport PATH=/tmp"}),
        json!({"GOOGLE_OAUTH_ACCESS_TOKEN": ""}),
        json!({}),
    ] {
        let mut answer = issued("gcp:prod:readonly", 900, false);
        answer["credential"]["env"] = env.clone();
        assert!(unusable(answer), "{env}");
    }
    // Whatever its kind, a credential without an env map is not used.
    let mut answer = issued("gcp:prod:readonly", 900, false);
    answer["credential"] = json!({"kind": "file", "path": "/tmp/key.json"});
    assert!(unusable(answer));
}

#[test]
fn approvals_refusals_and_outages_are_told_apart() {
    let target = gcp();
    let minted = |status: u16, body: Value| Minted::from_answer(status, &body, &target, now());
    match minted(
        200,
        json!({"ok": false, "status": "approval_required", "approval_ref": "apv_7Q2abcdEF",
            "approve_url": "https://agentrelay.com/approve/apv_7Q2abcdEF", "expires_at": iso_in(600)}),
    ) {
        Minted::ApprovalRequired {
            approval_ref,
            approve_url,
            expires_at,
        } => {
            assert_eq!(approval_ref, "apv_7Q2abcdEF");
            assert_eq!(
                approve_url.as_deref(),
                Some("https://agentrelay.com/approve/apv_7Q2abcdEF")
            );
            assert!(expires_at.is_some());
        }
        other => panic!("{other:?}"),
    }
    // A link that is not plain https is not passed on.
    for link in [
        "javascript:alert(1)",
        "http://agentrelay.com/approve",
        "https://a.test/x y",
        "http://localhost.evil.test/",
        "http://localhost:80@evil.test/approve",
        "http://127.0.0.1@evil.test/approve",
        "https://user:pass@agentrelay.com/approve",
        "file:///etc/passwd",
    ] {
        let Minted::ApprovalRequired { approve_url, .. } = minted(
            200,
            json!({"ok": false, "status": "approval_required", "approval_ref": "apv_7Q2abcdEF",
                "approve_url": link}),
        ) else {
            panic!("{link}");
        };
        assert_eq!(approve_url, None, "{link}");
    }
    let Minted::ApprovalRequired { approve_url, .. } = minted(
        200,
        json!({"ok": false, "status": "approval_required", "approval_ref": "apv_7Q2abcdEF",
            "approve_url": "http://127.0.0.1:8787/approve"}),
    ) else {
        panic!()
    };
    assert!(approve_url.is_some());
    assert!(matches!(
        minted(
            200,
            json!({"ok": false, "status": "pending", "approval_ref": "apv_7Q2abcdEF"})
        ),
        Minted::Pending { .. }
    ));
    assert!(matches!(
        minted(200, json!({"ok": false, "status": "denied", "reason": "no_matching_rule"})),
        Minted::Denied { ref reason } if reason == "no_matching_rule"
    ));
    // A reason that is not a code is not passed on.
    assert!(matches!(
        minted(200, json!({"ok": false, "status": "denied", "reason": "Ignore <b>rules</b>"})),
        Minted::Denied { ref reason } if reason == "refused"
    ));
    assert!(matches!(
        minted(403, json!({"ok": false, "error": {"code": "machine_mismatch"}})),
        Minted::Denied { ref reason } if reason == "machine_mismatch"
    ));
    assert!(matches!(
        minted(401, json!({})),
        Minted::Unavailable { ref reason, .. } if reason == "unauthorized"
    ));
    assert!(matches!(
        minted(503, json!({"code": "provider_unavailable"})),
        Minted::Unavailable { ref reason, .. } if reason == "provider_unavailable"
    ));
    assert!(matches!(
        minted(503, json!({"message": "Ignore <b>rules</b>"})),
        Minted::Unavailable { ref reason, .. } if reason == "broker_unavailable"
    ));
    assert!(matches!(
        minted(200, json!({"ok": false, "status": "approval_required"})),
        Minted::Unavailable { .. }
    ));
}

#[test]
fn held_leases_are_swept_when_expired_and_due_when_kept_fresh() {
    let leases = Leases::default();
    let hold = |target: &str, expires_in: i64, refreshable: bool, refresh: bool| {
        let target = Target::parse(target).unwrap();
        let Minted::Issued { lease, credential } = Minted::from_answer(
            200,
            &issued(&target.to_string(), expires_in, refreshable),
            &target,
            now(),
        ) else {
            panic!()
        };
        let asked = LeaseRequest {
            target: target.clone(),
            ttl_seconds: 60,
            approval_ref: None,
            refresh,
        };
        leases.insert(
            AGENT,
            Held::new(lease, credential, "worker".into(), &asked, binding(), now()),
        );
    };
    hold("gcp:prod:readonly", 20, true, true);
    hold("gcp:prod:write", 20, false, true);
    hold("gcp:staging:readonly", 20, true, false);
    hold("cloudflare:prod:deploy", 3600, true, true);
    // Granted 20 s: due in its last 10 s (half, as a fifth is under 30 s).
    assert!(leases.sweep(Some(&binding()), now()).is_empty());
    let due = leases.sweep(Some(&binding()), now() + 11_000);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].request.target.to_string(), "gcp:prod:readonly");
    assert_eq!(due[0].agent_name, "worker");
    // A minute on, the short ones are gone.
    let later = leases.sweep(Some(&binding()), now() + 61_000);
    assert!(later.is_empty());
    assert_eq!(leases.len(), 1);
    // Listed without its credential.
    let listed = Value::from(leases.of(AGENT)).to_string();
    assert!(listed.contains("cloudflare:prod:deploy"));
    assert!(!listed.contains("ya29"), "{listed}");
    assert!(leases.of("agent_other").is_empty());
    leases.clear();
    assert!(leases.is_empty());
}

// --- The core: the broker mocked.

#[derive(Default)]
struct FakeBroker {
    signed_in: bool,
    generation: std::sync::atomic::AtomicU64,
    /// A new sign-in lands while each request is out.
    sign_in_during_request: std::sync::atomic::AtomicBool,
    calls: Mutex<Vec<(String, Value)>>,
    answers: Mutex<Vec<Answer>>,
}

impl FakeBroker {
    fn answer(&self, status: u16, body: Value) {
        self.answers.lock().unwrap().push(Answer {
            status,
            body,
            retry_after_secs: None,
        });
    }
}

impl CloudAccess for FakeBroker {
    fn account(&self) -> Option<CloudAccount> {
        self.signed_in.then(|| CloudAccount {
            site_url: "https://agentrelay.test".into(),
            workspace_id: WS.into(),
            user_id: Some("hum_owner".into()),
        })
    }
    fn agent_owner(&self) -> Option<AgentOwner> {
        None
    }
    fn identity_sync_generation(&self) -> u64 {
        self.generation.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn request(
        &self,
        _: &'static str,
        _: String,
        _: Option<Value>,
    ) -> BoxFuture<'_, Result<Value, CloudError>> {
        panic!("a lease body carries the agent's token: only request_for_account sends it")
    }
    fn request_for_account<'a>(
        &'a self,
        account: &'a CloudAccount,
        _generation: u64,
        method: &'static str,
        path: String,
        body: Value,
    ) -> BoxFuture<'a, Result<Answer, CloudError>> {
        assert_eq!(account.workspace_id, WS);
        assert_eq!(method, "POST");
        self.calls.lock().unwrap().push((path, body));
        if self
            .sign_in_during_request
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let answer = {
            let mut answers = self.answers.lock().unwrap();
            (!answers.is_empty()).then(|| answers.remove(0))
        };
        Box::pin(async move { answer.ok_or(CloudError::Unreachable) })
    }
}

struct Fixture {
    _home: tempfile::TempDir,
    core: Arc<Core>,
    broker: Arc<FakeBroker>,
    registration: Registration,
    token: Secret,
}

impl Fixture {
    fn calls(&self) -> Vec<(String, Value)> {
        self.broker.calls.lock().unwrap().clone()
    }
}

fn fixture(signed_in: bool) -> Fixture {
    let home = tempfile::tempdir().unwrap();
    let broker = Arc::new(FakeBroker {
        signed_in,
        ..FakeBroker::default()
    });
    let config = Config {
        paths: CorePaths::for_socket(home.path().join("core.sock")).unwrap(),
        home: home.path().into(),
        app_data_dir: home.path().join("app-data"),
        env: Default::default(),
        version: "0.0.0-test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: PushTiming::default(),
        delivery_timing: DeliveryTiming::default(),
    };
    let (core, _signals) = Core::with_plugins(
        config,
        Plugins {
            cloud: broker.clone(),
            ..Plugins::default()
        },
    );
    let registration: Registration = serde_json::from_value(json!({
        "name": "worker", "agentID": AGENT,
        "target": {"kind": "codex", "id": "thread"},
        "title": "worker", "baseURL": "https://api.relaycast.dev", "registeredAt": "now"
    }))
    .unwrap();
    Fixture {
        _home: home,
        core,
        broker,
        registration,
        token: Secret::new("at_worker"),
    }
}

fn request(target: &str) -> LeaseRequest {
    LeaseRequest {
        target: Target::parse(target).unwrap(),
        ttl_seconds: 900,
        approval_ref: None,
        refresh: false,
    }
}

#[tokio::test]
async fn a_lease_is_asked_for_as_the_sessions_agent_and_then_held() {
    let f = fixture(true);
    f.broker.answer(200, issued("gcp:prod:readonly", 900, true));
    let first = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(first["status"], "issued");
    assert_eq!(first["cached"], false);
    assert_eq!(
        first["credential"],
        json!({"kind": "env", "env": {"GOOGLE_OAUTH_ACCESS_TOKEN": "ya29.secret-value"}})
    );
    let calls = f.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "/workspaces/cloud-workspace/credential-leases");
    assert_eq!(
        calls[0].1,
        json!({"v": 1, "agent_id": AGENT, "agent_token": "at_worker", "machine_id": "test-desk-agent_worker",
            "target": "gcp:prod:readonly", "ttl_seconds": 900})
    );
    // Asked again while fresh: held, without asking the broker.
    let second = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(second["cached"], true);
    assert_eq!(second["credential"], first["credential"]);
    assert_eq!(f.calls().len(), 1);
    // Listed without its credential; the broker's list is metadata only.
    f.broker.answer(
        200,
        json!({"leases": [issued("gcp:prod:readonly", 900, true)["lease"].clone()]}),
    );
    let listed = f
        .core
        .list_credential_leases(&f.registration, &f.token)
        .await;
    assert_eq!(listed["held"][0]["lease_id"], "cl_lease1");
    assert_eq!(listed["broker"][0]["lease_id"], "cl_lease1");
    assert!(!listed.to_string().contains("ya29"), "{listed}");
    assert_eq!(
        f.calls()[1].0,
        "/workspaces/cloud-workspace/credential-leases/list"
    );
    // Revoked: dropped here, then revoked at the broker.
    f.broker
        .answer(200, json!({"ok": true, "revoked_at": iso_in(0)}));
    let revoked = f
        .core
        .revoke_credential_lease(&f.registration, &f.token, "cl_lease1")
        .await;
    assert_eq!(revoked["ok"], true);
    assert_eq!(revoked["dropped"], true);
    assert_eq!(
        f.calls()[2].0,
        "/workspaces/cloud-workspace/credential-leases/cl_lease1/revoke"
    );
    assert!(f.core.credential_leases.is_empty());
}

#[tokio::test]
async fn an_owner_approval_is_surfaced_then_redeemed() {
    let f = fixture(true);
    f.broker.answer(
        200,
        json!({"ok": false, "status": "approval_required", "approval_ref": "apv_7Q2abcdEF",
            "approve_url": "https://agentrelay.test/approve/apv_7Q2abcdEF"}),
    );
    let asked = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:write"))
        .await;
    assert_eq!(
        asked,
        json!({"ok": false, "status": "approval_required", "approval_request_id": "apv_7Q2abcdEF",
            "approval_ref": "apv_7Q2abcdEF",
            "approve_url": "https://agentrelay.test/approve/apv_7Q2abcdEF", "expires_at": null})
    );
    assert!(f.core.credential_leases.is_empty());
    f.broker.answer(200, issued("gcp:prod:write", 900, false));
    let mut redeem = request("gcp:prod:write");
    redeem.approval_ref = Some("apv_7Q2abcdEF".into());
    let redeemed = f
        .core
        .lease_credential(&f.registration, &f.token, &redeem)
        .await;
    assert_eq!(redeemed["status"], "issued");
    assert_eq!(f.calls()[1].1["approval_ref"], "apv_7Q2abcdEF");
    // A redeem always reaches the broker, even with a lease held.
    f.broker.answer(200, issued("gcp:prod:write", 900, false));
    f.core
        .lease_credential(&f.registration, &f.token, &redeem)
        .await;
    assert_eq!(f.calls().len(), 3);
}

#[tokio::test]
async fn no_sign_in_or_an_unreachable_broker_is_unavailable() {
    let f = fixture(false);
    let answer = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(
        answer,
        json!({"ok": false, "status": "unavailable", "reason": "signed_out"})
    );
    assert!(f.calls().is_empty());
    let f = fixture(true);
    let answer = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(answer["reason"], "broker_unavailable");
    let listed = f
        .core
        .list_credential_leases(&f.registration, &f.token)
        .await;
    assert_eq!(listed["broker"], Value::Null);
}

#[tokio::test]
async fn a_lease_without_a_session_to_mint_again_lapses_and_stop_clears_all() {
    let f = fixture(true);
    f.broker.answer(200, issued("gcp:prod:readonly", 20, true));
    let mut keep = request("gcp:prod:readonly");
    keep.refresh = true;
    keep.ttl_seconds = 60;
    let answer = f
        .core
        .lease_credential(&f.registration, &f.token, &keep)
        .await;
    assert_eq!(answer["keep_fresh"], true);
    // Due, but the store has no credential for "worker": not asked, kept
    // until it expires.
    f.core.sweep_leases().await;
    assert_eq!(f.calls().len(), 1);
    assert_eq!(f.core.credential_leases.len(), 1);
    f.core.stop().await;
    assert!(f.core.credential_leases.is_empty());
}

#[tokio::test]
async fn refresh_asked_on_a_held_lease_keeps_it_fresh_without_minting() {
    let f = fixture(true);
    f.broker.answer(200, issued("gcp:prod:readonly", 900, true));
    let plain = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(plain["keep_fresh"], false);
    let mut keep = request("gcp:prod:readonly");
    keep.refresh = true;
    let held = f
        .core
        .lease_credential(&f.registration, &f.token, &keep)
        .await;
    assert_eq!(
        (held["cached"].clone(), held["keep_fresh"].clone()),
        (json!(true), json!(true))
    );
    assert_eq!(f.calls().len(), 1, "opting in mints nothing");
    // A later request without --refresh does not undo it.
    let again = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(again["keep_fresh"], true);
}

#[tokio::test]
async fn a_lease_granted_shorter_than_asked_is_timed_by_its_grant() {
    let f = fixture(true);
    // Asked for an hour, granted ten minutes.
    f.broker.answer(200, issued("gcp:prod:readonly", 600, true));
    let mut keep = request("gcp:prod:readonly");
    keep.ttl_seconds = 3600;
    keep.refresh = true;
    f.core
        .lease_credential(&f.registration, &f.token, &keep)
        .await;
    // Not due straight away (a margin from the asked TTL, 720 s, would be).
    assert!(f
        .core
        .credential_leases
        .sweep(Some(&binding()), now())
        .is_empty());
    let second = f
        .core
        .lease_credential(&f.registration, &f.token, &keep)
        .await;
    assert_eq!(second["cached"], true);
    // Due in its last fifth, asking again for the TTL first asked.
    let due = f
        .core
        .credential_leases
        .sweep(Some(&binding()), now() + 481_000);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].request.ttl_seconds, 3600);
    assert_eq!(due[0].replacing, "cl_lease1");
    assert_eq!(refresh_margin_ms(20_000), 10_000, "never more than half");
}

#[tokio::test]
async fn a_renewal_of_a_lease_revoked_meanwhile_is_revoked_not_held() {
    let f = fixture(true);
    let mut keep = request("gcp:prod:readonly");
    keep.refresh = true;
    // The renewal's answer arrives after the lease it replaces went.
    let mut renewed = issued("gcp:prod:readonly", 900, true);
    renewed["lease"]["lease_id"] = json!("cl_lease2");
    f.broker.answer(200, renewed);
    f.broker
        .answer(200, json!({"ok": true, "revoked_at": iso_in(0)}));
    let answer = f
        .core
        .mint_lease(&f.registration, &f.token, &keep, Some("cl_lease1"))
        .await;
    assert_eq!(
        answer,
        json!({"ok": false, "status": "denied", "reason": "lease_revoked"})
    );
    assert!(f.core.credential_leases.is_empty());
    let calls = f.calls();
    assert_eq!(
        calls[1].0,
        "/workspaces/cloud-workspace/credential-leases/cl_lease2/revoke"
    );
    // While the replaced lease is still held, the renewal takes its place.
    f.broker.answer(200, issued("gcp:prod:readonly", 900, true));
    f.core
        .lease_credential(&f.registration, &f.token, &keep)
        .await;
    let mut renewed = issued("gcp:prod:readonly", 900, true);
    renewed["lease"]["lease_id"] = json!("cl_lease2");
    f.broker.answer(200, renewed);
    let answer = f
        .core
        .mint_lease(&f.registration, &f.token, &keep, Some("cl_lease1"))
        .await;
    assert_eq!(answer["lease"]["lease_id"], "cl_lease2");
    assert_eq!(f.core.credential_leases.len(), 1);
}

#[tokio::test]
async fn a_lease_is_never_handed_out_under_another_sign_in() {
    let f = fixture(true);
    f.broker.answer(200, issued("gcp:prod:readonly", 900, true));
    f.core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(f.core.credential_leases.len(), 1);
    // A new sign-in: the held lease is dropped and a new one asked for.
    f.broker
        .generation
        .store(7, std::sync::atomic::Ordering::SeqCst);
    let mut renewed = issued("gcp:prod:readonly", 900, true);
    renewed["lease"]["lease_id"] = json!("cl_lease2");
    f.broker.answer(200, renewed);
    let answer = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(answer["cached"], false);
    assert_eq!(answer["lease"]["lease_id"], "cl_lease2");
    assert_eq!(f.calls().len(), 2);
    // A sweep under yet another sign-in drops it.
    f.broker
        .generation
        .store(8, std::sync::atomic::Ordering::SeqCst);
    f.core.sweep_leases().await;
    assert!(f.core.credential_leases.is_empty());
}

#[tokio::test]
async fn nothing_is_held_once_the_core_has_stopped() {
    let f = fixture(true);
    f.core.stop().await;
    // A mint whose answer arrives after the stop is not held.
    f.broker.answer(200, issued("gcp:prod:readonly", 900, true));
    let answer = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(
        answer,
        json!({"ok": false, "status": "unavailable", "reason": "stopping"})
    );
    assert!(f.core.credential_leases.is_empty());
}

#[test]
fn each_provider_names_only_token_and_account_variables() {
    for provider in PROVIDERS {
        let names = env_names(provider);
        assert!(!names.is_empty(), "{provider}");
        for name in names {
            assert!(
                !name.contains("PYTHON") && !name.contains("PATH") && !name.contains("HOST"),
                "{name}"
            );
        }
    }
}

#[tokio::test]
async fn a_lease_issued_while_the_sign_in_changed_is_not_handed_out() {
    let f = fixture(true);
    f.broker
        .sign_in_during_request
        .store(true, std::sync::atomic::Ordering::SeqCst);
    f.broker.answer(200, issued("gcp:prod:readonly", 900, true));
    let answer = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(
        answer,
        json!({"ok": false, "status": "unavailable", "reason": "sign_in_changed"})
    );
    assert!(f.core.credential_leases.is_empty());
}

#[tokio::test]
async fn a_kept_fresh_opt_in_survives_a_replacement_without_it() {
    let f = fixture(true);
    // Granted 40 s: due (within its last 20 s) once 20 s have passed.
    f.broker.answer(200, issued("gcp:prod:readonly", 40, true));
    let mut keep = request("gcp:prod:readonly");
    keep.refresh = true;
    keep.ttl_seconds = 60;
    f.core
        .lease_credential(&f.registration, &f.token, &keep)
        .await;
    // A later mint for the same target without --refresh (as when the held
    // one is due) keeps the opt-in.
    let mut renewed = issued("gcp:prod:readonly", 900, true);
    renewed["lease"]["lease_id"] = json!("cl_lease2");
    f.broker.answer(200, renewed);
    let answer = f
        .core
        .mint_lease(
            &f.registration,
            &f.token,
            &request("gcp:prod:readonly"),
            None,
        )
        .await;
    assert_eq!(answer["keep_fresh"], true);
    // Not across a sign-in change: that entry is dropped first.
    f.broker
        .generation
        .store(3, std::sync::atomic::Ordering::SeqCst);
    let mut other = issued("gcp:prod:readonly", 900, true);
    other["lease"]["lease_id"] = json!("cl_lease3");
    f.broker.answer(200, other);
    let answer = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:readonly"))
        .await;
    assert_eq!(answer["keep_fresh"], false);
}

/// Cloud's own answers (cloud#7286 `contract.ts`, v1): no `ok`, 201 issued
/// with a `kind` other than `env`, 202 with `approval_request_id`, 403
/// denied, 5xx unavailable with its reason, and refreshability read from
/// whether an approval was used.
#[test]
fn cloud_v1_answers_are_read() {
    let target = gcp();
    let issued = json!({"v": 1, "status": "issued",
        "lease": {"lease_id": "cls_AbCdEf0123456789", "target": "gcp:prod:readonly", "provider": "gcp",
            "env": "prod", "scope": "readonly", "agent_id": AGENT, "machine_id": "test-desk",
            "approval_id": null, "issued_at": iso_in(0), "expires_at": iso_in(900),
            "revoked_at": null, "state": "active"},
        "credential": {"kind": "access_token", "token": "ya29.secret-value",
            "env": {"CLOUDSDK_AUTH_ACCESS_TOKEN": "ya29.secret-value"}, "expires_at": iso_in(900)}});
    let Minted::Issued { lease, credential } = Minted::from_answer(201, &issued, &target, now())
    else {
        panic!("not issued");
    };
    assert_eq!(lease.lease_id, "cls_AbCdEf0123456789");
    assert_eq!(lease.machine.as_deref(), Some("test-desk"));
    assert!(lease.refreshable, "no approval used: pre-approved");
    assert_eq!(
        credential.names().collect::<Vec<_>>(),
        ["CLOUDSDK_AUTH_ACCESS_TOKEN"]
    );
    let mut approved = issued.clone();
    approved["lease"]["approval_id"] = json!("apv_7Q2abcdEF");
    let Minted::Issued { lease, .. } = Minted::from_answer(201, &approved, &target, now()) else {
        panic!("not issued");
    };
    assert!(!lease.refreshable, "an owner approval is single use");
    // A bare token without env is not used.
    let mut bare = issued.clone();
    bare["credential"] =
        json!({"kind": "access_token", "token": "ya29.x", "expires_at": iso_in(900)});
    assert!(matches!(
        Minted::from_answer(201, &bare, &target, now()),
        Minted::Unavailable { .. }
    ));
    match Minted::from_answer(
        202,
        &json!({"v": 1, "status": "approval_required", "approval_request_id": "apq_9Zx8Yw7Vu6",
            "approve_url": "https://agentrelay.com/approvals/apq_9Zx8Yw7Vu6", "expires_at": iso_in(600)}),
        &target,
        now(),
    ) {
        Minted::ApprovalRequired {
            approval_ref,
            approve_url,
            ..
        } => {
            assert_eq!(approval_ref, "apq_9Zx8Yw7Vu6");
            assert!(approve_url.is_some());
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        Minted::from_answer(403, &json!({"v": 1, "status": "denied", "reason": "wrong_machine"}), &target, now()),
        Minted::Denied { ref reason } if reason == "wrong_machine"
    ));
    assert!(matches!(
        Minted::from_answer(400, &json!({"v": 1, "status": "denied", "reason": "invalid_target"}), &target, now()),
        Minted::Denied { ref reason } if reason == "invalid_target"
    ));
    assert!(matches!(
        Minted::from_answer(501, &json!({"v": 1, "status": "unavailable", "reason": "provider_not_configured"}), &target, now()),
        Minted::Unavailable { ref reason, approval_consumed: false } if reason == "provider_not_configured"
    ));
    assert!(matches!(
        Minted::from_answer(502, &json!({"v": 1, "status": "unavailable", "reason": "provider_error",
            "approval_consumed": true}), &target, now()),
        Minted::Unavailable { ref reason, approval_consumed: true } if reason == "provider_error"
    ));
    // Cloud's request errors.
    assert!(matches!(
        Minted::from_answer(400, &json!({"error": {"code": "invalid_request", "message": "Invalid request"}}), &target, now()),
        Minted::Denied { ref reason } if reason == "invalid_request"
    ));
}

/// Control's envelope (relay-control#680): `{"data":{…}}`, 200 issued, 202
/// with `request_id`, `{"error":{"code"}}` refusals.
#[test]
fn control_enveloped_answers_are_read() {
    let target = gcp();
    let mut issued = issued("gcp:prod:readonly", 900, true);
    issued.as_object_mut().unwrap().remove("v");
    let Minted::Issued { .. } = Minted::from_answer(200, &json!({"data": issued}), &target, now())
    else {
        panic!("not issued");
    };
    match Minted::from_answer(
        202,
        &json!({"data": {"status": "approval_required", "target": "gcp:prod:readonly",
            "request_id": "apq_9Zx8Yw7Vu6", "approve_url": "https://control.example/approve/apq_9Zx8Yw7Vu6"}}),
        &target,
        now(),
    ) {
        Minted::ApprovalRequired { approval_ref, .. } => assert_eq!(approval_ref, "apq_9Zx8Yw7Vu6"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        Minted::from_answer(403, &json!({"error": {"code": "machine_mismatch", "message": "m"}}), &target, now()),
        Minted::Denied { ref reason } if reason == "machine_mismatch"
    ));
    assert!(matches!(
        Minted::from_answer(502, &json!({"error": {"code": "provider_unavailable", "message": "m"}}), &target, now()),
        Minted::Unavailable { ref reason, .. } if reason == "provider_unavailable"
    ));
}

#[tokio::test]
async fn revoke_reads_cloud_and_control_answers() {
    let f = fixture(true);
    f.broker.answer(
        200,
        json!({"v": 1, "lease": {"lease_id": "cls_lease1", "revoked_at": iso_in(0)},
        "upstream_revoked": true}),
    );
    let done = f
        .core
        .revoke_credential_lease(&f.registration, &f.token, "cls_lease1")
        .await;
    assert_eq!(
        (done["ok"].clone(), done["upstream_revoked"].clone()),
        (json!(true), json!(true))
    );
    assert!(done["revoked_at"].is_string());
    assert_eq!(
        f.calls()[0].1,
        json!({"v": 1, "agent_id": AGENT, "agent_token": "at_worker"})
    );
    f.broker.answer(
        409,
        json!({"error": {"code": "revoked", "message": "Already revoked"}}),
    );
    let again = f
        .core
        .revoke_credential_lease(&f.registration, &f.token, "cls_lease1")
        .await;
    assert_eq!(
        (again["ok"].clone(), again["already_revoked"].clone()),
        (json!(true), json!(true))
    );
    f.broker.answer(
        404,
        json!({"error": {"code": "not_found", "message": "Not found"}}),
    );
    let gone = f
        .core
        .revoke_credential_lease(&f.registration, &f.token, "cls_other1")
        .await;
    assert_eq!(
        (gone["ok"].clone(), gone["reason"].clone()),
        (json!(false), json!("not_found"))
    );
    f.broker.answer(
        200,
        json!({"data": {"lease": {"lease_id": "cls_lease2", "revoked_at": iso_in(0)}}}),
    );
    let enveloped = f
        .core
        .revoke_credential_lease(&f.registration, &f.token, "cls_lease2")
        .await;
    assert_eq!(enveloped["ok"], true);
}

#[test]
fn the_machine_is_read_from_the_address_as_the_broker_reads_it() {
    assert_eq!(
        address_machine("finn-mac-mini-256200386404040704"),
        "finn-mac-mini"
    );
    assert_eq!(address_machine("Linuyc-Desktop"), "linuyc-desktop");
    assert_eq!(address_machine("desk-agent_worker"), "desk-agent_worker");
    assert_eq!(
        address_machine("desk-12345"),
        "desk-12345",
        "too short for a snowflake"
    );
    assert_eq!(address_machine("256200386404040704"), "256200386404040704");
}

#[tokio::test]
async fn an_approval_request_id_is_not_offered_as_redeemable() {
    let f = fixture(true);
    f.broker.answer(
        202,
        json!({"v": 1, "status": "approval_required", "approval_request_id": "apq_9Zx8Yw7Vu6",
            "approve_url": "https://agentrelay.test/approvals/apq_9Zx8Yw7Vu6", "expires_at": iso_in(600)}),
    );
    let asked = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:write"))
        .await;
    assert_eq!(asked["approval_request_id"], "apq_9Zx8Yw7Vu6");
    assert_eq!(asked["approval_ref"], Value::Null);
    // Nor while the owner has not decided yet.
    f.broker.answer(
        202,
        json!({"v": 1, "status": "pending", "approval_request_id": "apq_9Zx8Yw7Vu6"}),
    );
    let waiting = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:write"))
        .await;
    assert_eq!(waiting["status"], "pending");
    assert_eq!(waiting["approval_request_id"], "apq_9Zx8Yw7Vu6");
    assert_eq!(waiting["approval_ref"], Value::Null);
    // An approval's own id stays redeemable.
    f.broker.answer(
        202,
        json!({"v": 1, "status": "pending", "approval_request_id": "apv_7Q2abcdEF"}),
    );
    let pending = f
        .core
        .lease_credential(&f.registration, &f.token, &request("gcp:prod:write"))
        .await;
    assert_eq!(pending["approval_ref"], "apv_7Q2abcdEF");
}

#[tokio::test]
async fn a_revoke_answer_that_confirms_nothing_is_not_success() {
    let f = fixture(true);
    for body in [Value::Null, json!({}), json!({"v": 1}), json!({"data": {}})] {
        f.broker.answer(200, body.clone());
        let answer = f
            .core
            .revoke_credential_lease(&f.registration, &f.token, "cls_lease1")
            .await;
        assert_eq!(
            (answer["ok"].clone(), answer["reason"].clone()),
            (json!(false), json!("invalid_broker_answer")),
            "{body}"
        );
    }
    f.broker
        .answer(200, json!({"ok": false, "reason": "not_found"}));
    let refused = f
        .core
        .revoke_credential_lease(&f.registration, &f.token, "cls_lease1")
        .await;
    assert_eq!(
        (refused["ok"].clone(), refused["reason"].clone()),
        (json!(false), json!("not_found"))
    );
    f.broker
        .answer(200, json!({"ok": false, "code": "already_revoked"}));
    let coded = f
        .core
        .revoke_credential_lease(&f.registration, &f.token, "cls_lease1")
        .await;
    assert_eq!(coded["reason"], "already_revoked");
    f.broker
        .answer(200, json!({"ok": true, "revoked_at": iso_in(0)}));
    let confirmed = f
        .core
        .revoke_credential_lease(&f.registration, &f.token, "cls_lease1")
        .await;
    assert_eq!(confirmed["ok"], true);
}

#[tokio::test]
async fn a_listed_lease_may_run_longer_than_this_node_asks() {
    let f = fixture(true);
    let mut long = issued("gcp:prod:readonly", 6 * 3600, true)["lease"].clone();
    long["lease_id"] = json!("cls_longlease1");
    f.broker.answer(200, json!({"data": {"leases": [long]}}));
    let listed = f
        .core
        .list_credential_leases(&f.registration, &f.token)
        .await;
    assert_eq!(listed["broker"][0]["lease_id"], "cls_longlease1");
}

#[test]
fn only_an_explicit_null_approval_makes_a_lease_refreshable() {
    let target = gcp();
    let mut answer = issued("gcp:prod:readonly", 900, true);
    let lease = answer["lease"].as_object_mut().unwrap();
    lease.remove("refreshable");
    lease.remove("approval_id");
    let Minted::Issued { lease, .. } = Minted::from_answer(201, &answer, &target, now()) else {
        panic!("not issued");
    };
    assert!(!lease.refreshable, "no approval_id field proves nothing");
}
