//! An already-open Grok session joins without a Cloud sign-in, and a signed-in
//! session is bound to its person.
use super::{open_grok_owner, AgentOwner, CloudAccount, NewRegistration};
use crate::relay::cloud_session::{CloudAccess, CloudError};
use crate::relay::daemon::{Config, Core, Plugins};
use crate::relay::existing_session::enablement::OpenLeaderRequest;
use crate::relay::managed_sessions::ManagedAuthority;
use crate::relay::paths::CorePaths;
use crate::relay::sessions::{DiscoveredSession, SessionDirectory};
use crate::relay::store::{SessionKind, Target};
use crate::relay::workspace::Secret;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "../../../tests/support/fake_relaycast.rs"]
mod fake_relaycast;

const SESSION: &str = "01a190ab-f370-7331-9f9b-5a99d6fecfda";
const REFERENCE: &str = "existing:grok:reference";

fn account(user_id: Option<&str>) -> CloudAccount {
    CloudAccount {
        site_url: "https://agentrelay.com".into(),
        workspace_id: "rw_account".into(),
        user_id: user_id.map(str::to_owned),
    }
}

#[test]
fn an_attached_install_decides_the_owner() {
    let owner = AgentOwner {
        user_id: "user-install".into(),
        workspace_id: None,
    };
    assert_eq!(
        open_grok_owner(Some(owner), Some(account(Some("user-account"))), 501),
        Some("user-install".into())
    );
}

// A build without an uploader never attaches an install.
#[test]
fn a_signed_in_account_owns_its_session_without_an_install() {
    assert_eq!(
        open_grok_owner(None, Some(account(Some("user-account"))), 501),
        Some("user-account".into())
    );
}

#[test]
fn an_account_whose_person_is_unknown_owns_nothing() {
    assert_eq!(open_grok_owner(None, Some(account(None)), 501), None);
}

#[test]
fn nobody_signed_in_leaves_the_session_with_the_os_user() {
    assert_eq!(
        open_grok_owner(None, None, 501),
        Some("local-user:501".into())
    );
    assert_ne!(
        open_grok_owner(None, None, 501),
        open_grok_owner(None, None, 502)
    );
}

/// One open Grok session, as `sessions.list` offers it, whose binding exists
/// once `sessions.existing.register` would have proved its leader.
struct OpenGrok {
    bound: Mutex<Option<OpenLeaderRequest>>,
}

impl OpenGrok {
    fn row() -> DiscoveredSession {
        DiscoveredSession {
            target: Target::new(SessionKind::GrokOpen, SESSION),
            title: "Reply with just the word ready".into(),
            directory: Some("/Users/me/relay-test".into()),
            updated_at_ms: None,
            live: true,
            host: None,
            holder: None,
        }
    }
}

impl SessionDirectory for OpenGrok {
    fn sessions(&self) -> Vec<DiscoveredSession> {
        vec![Self::row()]
    }

    fn auto_activation_sessions(&self) -> Vec<DiscoveredSession> {
        vec![Self::row()]
    }

    fn find_session(&self, target: &Target) -> Option<DiscoveredSession> {
        (*target == Self::row().target).then(Self::row)
    }

    fn register_existing(&self, request: OpenLeaderRequest) -> Result<DiscoveredSession, String> {
        *self.bound.lock().unwrap() = Some(request);
        Ok(Self::row())
    }

    fn route_binding(&self, _target: &Target) -> Option<String> {
        self.bound
            .lock()
            .unwrap()
            .as_ref()
            .map(|_| REFERENCE.to_owned())
    }

    fn managed_authority(&self, _target: &Target) -> Option<ManagedAuthority> {
        self.bound
            .lock()
            .unwrap()
            .as_ref()
            .map(|request| ManagedAuthority {
                workspace_id: request.workspace_id.clone(),
                owner_id: request.owner_id.clone(),
                owner_uid: request.owner_uid,
            })
    }
}

/// A sign-in nothing can name the person of: no credential to ask with.
struct UnknownPerson;

impl CloudAccess for UnknownPerson {
    fn account(&self) -> Option<CloudAccount> {
        Some(account(None))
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

async fn activate(
    cloud: Option<Arc<dyn CloudAccess>>,
) -> (
    Arc<OpenGrok>,
    Vec<String>,
    fake_relaycast::FakeRelaycast,
    Arc<Core>,
    tempfile::TempDir,
) {
    activate_with(move |home, plugins| {
        if let Some(cloud) = cloud {
            if let Some(account) = cloud.account() {
                // A signed-in Desktop has saved this Cloud workspace binding
                // even if its history install has not attached after restart.
                let path = home.join("app-data/injectable-agents.json");
                let mut store: Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                store["cloud"]["accountWorkspaceID"] = Value::String(account.workspace_id);
                std::fs::write(path, store.to_string()).unwrap();
            }
            plugins.cloud = cloud;
        }
    })
    .await
}

async fn activate_with(
    setup: impl FnOnce(&std::path::Path, &mut Plugins),
) -> (
    Arc<OpenGrok>,
    Vec<String>,
    fake_relaycast::FakeRelaycast,
    Arc<Core>,
    tempfile::TempDir,
) {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let fake = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let data = home.join("app-data");
    fake_relaycast::sign_in_store(&data, fake_relaycast::WORKSPACE_KEY, &fake.base_url);
    let directory = Arc::new(OpenGrok {
        bound: Mutex::new(None),
    });
    let mut plugins = Plugins {
        sessions: directory.clone(),
        ..Default::default()
    };
    setup(home, &mut plugins);
    let (core, _signals) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: data,
            env: Default::default(),
            version: "test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        },
        plugins,
    );
    if let Some(account) = &core.plugins.account {
        account.attach(&core);
    }
    core.rediscover_workspace();
    core.store
        .update(|store| store.auto_activate = Some(true))
        .unwrap();
    core.verify_workspace().await.unwrap();
    let failures = core.activate_new_sessions().await;
    (directory, failures, fake, core, temp)
}

// What `relay init` leaves: a local workspace, and nobody signed in.
#[tokio::test]
async fn an_open_grok_session_joins_a_signed_out_computer() {
    let (directory, failures, fake, core, _temp) = activate(None).await;
    assert!(failures.is_empty(), "{failures:?}");
    let uid = crate::relay::peer::current_uid();
    let bound = directory.bound.lock().unwrap().clone().unwrap();
    assert_eq!(bound.owner_id, format!("local-user:{uid}"));
    assert_eq!(bound.owner_uid, uid);
    assert_eq!(bound.session_id, SESSION);
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 1);
    assert!(core.store.read(|store| {
        store
            .registration_for(&OpenGrok::row().target)
            .is_some_and(|registration| registration.auto_activated == Some(true))
            && store
                .auto_activation_failures
                .as_ref()
                .is_none_or(|failures| failures.is_empty())
    }));
    // Adding it again answers through the same authority.
    assert!(core
        .register_target(&OpenGrok::row().target, None, None)
        .await
        .is_ok());
}

#[tokio::test]
async fn a_sign_in_that_has_no_person_yet_binds_nothing() {
    let (directory, failures, fake, core, _temp) = activate(Some(Arc::new(UnknownPerson))).await;
    assert!(directory.bound.lock().unwrap().is_none());
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 0);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("could not confirm who is signed in"));
    for _ in 0..6 {
        core.activate_new_sessions().await;
    }
    assert_eq!(
        core.store
            .read(|store| store.auto_activation_events.as_ref().map(Vec::len)),
        Some(crate::relay::agents::AUTO_ACTIVATE_MAX_PER_WINDOW)
    );
}

/// A saved sign-in after a restart: the account has no person in memory and
/// Cloud refuses the held bearer until it is renewed.
struct SavedSignIn {
    site: String,
}

impl SavedSignIn {
    /// Cloud's `/auth/whoami`, on loopback.
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let site = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head);
                let (status, body) = if !head.contains("/auth/whoami") {
                    ("404 X", "{}")
                } else if head.contains("Bearer renewed") {
                    ("200 OK", r#"{"user":{"id":"user-saved"}}"#)
                } else {
                    ("401 X", "{}")
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { site }
    }
}

impl CloudAccess for SavedSignIn {
    fn account(&self) -> Option<CloudAccount> {
        Some(CloudAccount {
            site_url: self.site.clone(),
            ..account(None)
        })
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

    fn credential(&self, refused: Option<Secret>) -> BoxFuture<'_, Option<(String, Secret)>> {
        let bearer = if refused.is_some() { "renewed" } else { "held" };
        let held = (self.site.clone(), Secret::new(bearer.to_string()));
        Box::pin(async move { Some(held) })
    }
}

/// Sign-out or account replacement while the held bearer is being renewed.
struct ChangingSignIn {
    saved: SavedSignIn,
    account: Mutex<Option<CloudAccount>>,
    next: Mutex<Option<Option<CloudAccount>>>,
}

impl ChangingSignIn {
    fn start() -> Self {
        let saved = SavedSignIn::start();
        let account = CloudAccount {
            site_url: saved.site.clone(),
            ..account(None)
        };
        Self {
            saved,
            account: Mutex::new(Some(account)),
            next: Mutex::new(None),
        }
    }
}

impl CloudAccess for ChangingSignIn {
    fn account(&self) -> Option<CloudAccount> {
        self.account.lock().unwrap().clone()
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

    fn credential(&self, refused: Option<Secret>) -> BoxFuture<'_, Option<(String, Secret)>> {
        if let Some(next) = self.next.lock().unwrap().take() {
            *self.account.lock().unwrap() = next;
        }
        self.saved.credential(refused)
    }
}

#[tokio::test]
async fn a_saved_sign_in_owns_its_session_after_a_restart() {
    let (directory, failures, fake, core, _temp) =
        activate(Some(Arc::new(SavedSignIn::start()))).await;
    assert!(failures.is_empty(), "{failures:?}");
    let bound = directory.bound.lock().unwrap().clone().unwrap();
    assert_eq!(bound.owner_id, "user-saved");
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 1);
    let registered = core
        .store
        .read(|store| store.registration_for(&OpenGrok::row().target).cloned())
        .unwrap();
    assert_eq!(
        core.store
            .read(|store| store.owner_of(&registered.agent_id).cloned()),
        Some(AgentOwner {
            user_id: "user-saved".into(),
            workspace_id: Some("rw_account".into()),
        })
    );
}

#[tokio::test]
async fn a_saved_sign_in_waits_for_its_workspace_binding() {
    let cloud = Arc::new(SavedSignIn::start());
    let (directory, failures, fake, core, _temp) =
        activate_with(move |_, plugins| plugins.cloud = cloud).await;
    assert!(directory.bound.lock().unwrap().is_none());
    assert_eq!(fake.calls("POST", "/v1/agents").len(), 0);
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("still verifying the owner"));
    assert!(core.store.read(|store| store.agent_owners.is_empty()));
}

#[tokio::test]
async fn an_open_grok_owner_is_not_taken_from_a_sign_out_or_account_switch() {
    for switch_account in [false, true] {
        let cloud = Arc::new(ChangingSignIn::start());
        let (_, failures, _, core, _) = activate(Some(cloud.clone())).await;
        assert!(failures.is_empty(), "{failures:?}");
        let replacement = switch_account.then(|| CloudAccount {
            site_url: cloud.saved.site.clone(),
            ..account(Some("another-person"))
        });
        *cloud.next.lock().unwrap() = Some(replacement);
        let workspace = core.workspace().unwrap();
        let result = core
            .registration_owner_for_session(&OpenGrok::row(), &workspace)
            .await;
        assert!(
            result.is_err_and(|error| error.message.contains("still verifying the owner")),
            "switch_account={switch_account}"
        );
    }
}

// `agent-relay cloud login` alone: the CLI's file does not make `CloudAccess`
// report a signed-in account, and an open Grok session still joins without it.
#[cfg(feature = "relay-cli")]
mod cli_login {
    use super::*;
    use crate::relay::cloud_session::SignedOut;
    use std::path::Path;

    const SITE: &str = "https://agentrelay.com";

    fn write_cli_login(home: &Path, contents: &str) {
        let relay_home = home.join(".agentworkforce/relay");
        std::fs::create_dir_all(&relay_home).unwrap();
        std::fs::write(relay_home.join("cloud-auth.json"), contents).unwrap();
    }

    fn fresh_login() -> String {
        serde_json::json!({
            "apiUrl": format!("{SITE}/cloud"),
            "accessToken": "fake-cli-token",
            "accessTokenExpiresAt": "2099-01-01T00:00:00Z",
        })
        .to_string()
    }

    async fn assert_signed_out(cloud: &dyn CloudAccess) {
        assert!(cloud.account().is_none());
        assert!(cloud.agent_owner().is_none());
        assert!(cloud.credential(None).await.is_none());
        assert!(matches!(
            cloud.request("GET", "/members".into(), None).await,
            Err(CloudError::SignedOut)
        ));
    }

    #[tokio::test]
    async fn a_cli_login_alone_leaves_cloud_access_signed_out() {
        let (_directory, failures, _fake, core, _temp) =
            activate_with(|home, _| write_cli_login(home, &fresh_login())).await;
        assert!(failures.is_empty(), "{failures:?}");

        assert_signed_out(core.plugins.cloud.as_ref()).await;
        assert_signed_out(&SignedOut).await;
    }

    #[tokio::test]
    async fn an_open_grok_session_is_owned_the_same_with_or_without_a_cli_login() {
        let (with_login, failures, fake, _core, _temp) =
            activate_with(|home, _| write_cli_login(home, &fresh_login())).await;
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(fake.calls("POST", "/v1/agents").len(), 1);
        let (without_login, failures, ..) = activate_with(|_, _| {}).await;
        assert!(failures.is_empty(), "{failures:?}");

        let owner = |directory: &OpenGrok| directory.bound.lock().unwrap().clone().unwrap();
        let (kept, plain) = (owner(&with_login), owner(&without_login));
        let uid = crate::relay::peer::current_uid();
        assert_eq!(kept.owner_id, format!("local-user:{uid}"));
        assert_eq!(kept.owner_id, plain.owner_id);
        assert_eq!(kept.owner_uid, plain.owner_uid);
    }

    #[tokio::test]
    async fn a_broken_or_missing_cli_login_is_signed_out_too() {
        for contents in [None, Some("not json"), Some("{}")] {
            let (_directory, failures, _fake, core, _temp) = activate_with(|home, _| {
                if let Some(contents) = contents {
                    write_cli_login(home, contents);
                }
            })
            .await;
            assert!(failures.is_empty(), "{failures:?}");
            assert_signed_out(core.plugins.cloud.as_ref()).await;
        }
    }
}

#[tokio::test]
async fn new_registration_returns_the_persisted_native_instance_generation() {
    let (_directory, failures, _fake, core, _temp) = activate(None).await;
    assert!(failures.is_empty());
    let target = OpenGrok::row().target;
    let saved_agent = core
        .store
        .read(|store| store.registration_for(&target).unwrap().clone());
    core.store
        .update(|store| {
            store
                .retired_owner_inputs
                .get_or_insert_with(Default::default)
                .insert("recipient-v2:legacy-history".into());
        })
        .unwrap();
    let workspace = core.workspace().unwrap();
    let competing = core
        .create_registration(NewRegistration {
            session: &OpenGrok::row(),
            name: "round3-competing-registration",
            description: None,
            added_by_session: false,
            auto_activated: false,
            workspace: &workspace,
            route_binding: Some(REFERENCE.into()),
            relink: None,
        })
        .await
        .unwrap_err();
    assert_eq!(competing.data.kind, crate::relay::protocol::ErrorKind::Busy);
    assert_eq!(
        core.store
            .read(|store| store.registration_for(&target).unwrap().agent_id.clone()),
        saved_agent.agent_id
    );
    let mut distinct_session = OpenGrok::row();
    distinct_session.target.id = "01a190ab-f370-7331-9f9b-5a99d6fecfdb".into();
    let returned = core
        .create_registration(NewRegistration {
            session: &distinct_session,
            name: "round3-persisted-generation",
            description: None,
            added_by_session: false,
            auto_activated: false,
            workspace: &workspace,
            route_binding: Some(REFERENCE.into()),
            relink: None,
        })
        .await
        .unwrap();
    let saved = core
        .store
        .read(|store| store.registration_named(&returned.name).unwrap().clone());
    assert!(returned.owner_input_generation.is_some());
    assert_eq!(
        returned.owner_input_generation,
        saved.owner_input_generation
    );
}

#[tokio::test]
async fn a_live_codex_session_can_relink_after_a_plane_move() {
    relink_plane_move(false).await;
}

#[tokio::test]
async fn relink_uses_the_renamed_chat_name_when_the_original_is_taken() {
    relink_plane_move(true).await;
}

struct RelinkFleet {
    owned: Mutex<Result<bool, String>>,
}
impl SessionDirectory for RelinkFleet {
    fn sessions(&self) -> Vec<DiscoveredSession> {
        Vec::new()
    }
    fn fleet_owned(&self, _target: &Target) -> Result<bool, String> {
        self.owned.lock().unwrap().clone()
    }
}

async fn relink_plane_move(renamed_same_origin: bool) {
    struct StagingSignIn;
    const WORKSPACE: &str = "c6f63f49-89fa-4364-8345-5abb6811f006";
    impl CloudAccess for StagingSignIn {
        fn account(&self) -> Option<CloudAccount> {
            Some(CloudAccount {
                site_url: "https://api.public-staging.agentrelay.com".into(),
                workspace_id: WORKSPACE.into(),
                user_id: Some("staging-owner".into()),
            })
        }

        fn agent_owner(&self) -> Option<AgentOwner> {
            Some(AgentOwner {
                user_id: "staging-owner".into(),
                workspace_id: Some(WORKSPACE.into()),
            })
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

    let temp = tempfile::tempdir().unwrap();
    let staging = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let old = fake_relaycast::FakeRelaycast::start(Default::default()).await;
    let home = temp.path();
    let data = home.join("app-data");
    let directory = Arc::new(RelinkFleet {
        owned: Mutex::new(Ok(false)),
    });
    fake_relaycast::sign_in_store(&data, fake_relaycast::WORKSPACE_KEY, &staging.base_url);
    let (core, _signals) = Core::with_plugins(
        Config {
            paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
            home: home.into(),
            app_data_dir: data,
            env: Default::default(),
            version: "test".into(),
            host_name: "Staging agent".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        },
        Plugins {
            cloud: Arc::new(StagingSignIn),
            sessions: directory.clone(),
            ..Default::default()
        },
    );
    let session = DiscoveredSession {
        target: Target::new(SessionKind::Codex, SESSION),
        ..OpenGrok::row()
    };
    let mut registration: crate::relay::store::Registration =
        serde_json::from_value(serde_json::json!({
            "name": "layered-relink",
            "agentID": "previous-registration",
            "target": &session.target,
            "title": "Layered lead",
            "baseURL": &old.base_url,
            "workspaceKey": "rk_live_old",
            "registeredAt": "2026-12-10T00:00:00Z",
        }))
        .unwrap();
    let expected_name = if renamed_same_origin {
        "renamed-relink"
    } else {
        "layered-relink"
    };
    if renamed_same_origin {
        registration.base_url = staging.base_url.clone();
        staging.seed_agent("layered-relink", "agent", serde_json::json!({}));
        registration.alias = Some(
            serde_json::from_value(serde_json::json!({
                "name": expected_name, "agentID": "old-alias-id", "token": "old-alias-token",
                "registeredAt": "2026-12-10T00:00:00Z",
            }))
            .unwrap(),
        );
    }
    registration.mcp = Some("none".into());
    registration.reply_with_final_answer = Some(false);
    core.store
        .update(|store| {
            store.cloud.as_mut().unwrap().account_workspace_id = Some(WORKSPACE.into());
            assert!(store.add(registration, Secret::new("old-test-agent-token")));
        })
        .unwrap();
    core.rediscover_workspace();
    core.hub.update(|status| {
        status.workspace.verification = crate::relay::state::Verification::Verified;
        status.workspace.checked_at_ms = Some(crate::relay::state::now_ms());
    });

    let stale = core
        .register_session(&session, Some(expected_name), None, true)
        .await
        .unwrap();
    assert!(stale.already_registered);
    assert!(staging
        .calls("POST", "/v1/agents")
        .iter()
        .all(|call| call.body["name"] != "layered-relink"));

    assert!(core
        .relink_session(&session, "00000000-0000-4000-8000-000000000001")
        .await
        .is_err());
    // The relink path applies the same fail-closed fleet proof as creation.
    for result in [Ok(true), Err("fleet unavailable".to_owned())] {
        *directory.owned.lock().unwrap() = result;
        assert!(core.relink_session(&session, WORKSPACE).await.is_err());
    }
    *directory.owned.lock().unwrap() = Ok(false);
    let mut integration =
        crate::relay::store::Integration::new("github", "AgentWorkforce/relay#2457", WORKSPACE);
    integration.subscription_id = Some("old-provider-subscription".into());
    core.store
        .update_latest(|store| {
            store
                .registrations
                .iter_mut()
                .find(|row| row.target == session.target)
                .unwrap()
                .integrations = Some(vec![integration.clone()]);
        })
        .unwrap();
    assert!(core.relink_session(&session, WORKSPACE).await.is_err());
    assert!(staging.calls("POST", "/v1/agents").is_empty());
    core.store
        .update_latest(|store| {
            let saved = store
                .registrations
                .iter_mut()
                .find(|row| row.target == session.target)
                .unwrap();
            assert_eq!(
                saved.integrations.as_deref(),
                Some([integration.clone()].as_slice())
            );
            saved.integrations = None;
        })
        .unwrap();
    let webhook: crate::relay::store::Webhook = serde_json::from_value(serde_json::json!({
        "id": "old-hook", "url": "https://old.example/hook", "token": "old-hook-token",
        "channelName": "hook-old", "channelID": "old-channel",
    }))
    .unwrap();
    core.store
        .update_latest(|store| {
            store
                .registrations
                .iter_mut()
                .find(|row| row.target == session.target)
                .unwrap()
                .webhook = Some(webhook.clone());
        })
        .unwrap();
    assert!(core.relink_session(&session, WORKSPACE).await.is_err());
    assert!(staging.calls("POST", "/v1/agents").is_empty());
    core.store
        .update_latest(|store| {
            let saved = store
                .registrations
                .iter_mut()
                .find(|row| row.target == session.target)
                .unwrap();
            assert_eq!(saved.webhook, Some(webhook.clone()));
            saved.webhook = None;
        })
        .unwrap();

    // Change both preferences while Relaycast registration is in flight.
    let held = staging.hold("POST /v1/agents");
    let uppercase_workspace = WORKSPACE.to_ascii_uppercase();
    let relink = core.relink_session(&session, &uppercase_workspace);
    let change_preferences = async {
        staging
            .wait_for("held registration", |relay| {
                relay.held("POST /v1/agents") > 0
            })
            .await;
        core.store
            .update_latest(|store| {
                let saved = store
                    .registrations
                    .iter_mut()
                    .find(|row| row.target == session.target)
                    .unwrap();
                saved.mcp = Some("agent-relay-sessions".into());
                saved.reply_with_final_answer = Some(!renamed_same_origin);
            })
            .unwrap();
        held.send(true).unwrap();
    };
    let (linked, ()) = tokio::join!(relink, change_preferences);
    let linked = linked.unwrap();
    assert_eq!(linked.name, expected_name);
    assert!(!linked.already_registered);
    let now = core
        .store
        .read(|store| store.registration_for(&session.target).cloned().unwrap());
    assert_ne!(now.agent_id, "previous-registration");
    assert_eq!(now.mcp.as_deref(), Some("agent-relay-sessions"));
    assert_eq!(now.reply_with_final_answer, Some(!renamed_same_origin));
    assert_eq!(now.base_url, staging.base_url);
    assert_eq!(
        core.store
            .read(|store| store.agent_owners.get(&now.agent_id).cloned()),
        Some(AgentOwner {
            user_id: "staging-owner".into(),
            workspace_id: Some(WORKSPACE.into()),
        })
    );
    assert!(old.calls("POST", "/v1/agents").is_empty());
    assert!(old.calls("DELETE", "/v1/agents/layered-relink").is_empty());

    assert!(
        core.relink_session(&session, WORKSPACE)
            .await
            .unwrap()
            .already_registered
    );
    assert_eq!(
        staging
            .calls("POST", "/v1/agents")
            .iter()
            .filter(|call| call.body["name"] == expected_name)
            .count(),
        1
    );

    // An already-registered renamed chat reports the canonical MCP address.
    core.store.update_latest(|store| {
        let saved = store.registrations.iter_mut().find(|row| row.target == session.target).unwrap();
        saved.alias = Some(serde_json::from_value(serde_json::json!({
            "name": "latest-visible-name", "agentID": "latest-alias-id", "token": "latest-alias-token",
            "registeredAt": "2026-12-15T00:00:00Z",
        })).unwrap());
    }).unwrap();
    let existing = core.relink_session(&session, WORKSPACE).await.unwrap();
    assert!(existing.already_registered);
    assert_eq!(existing.name, "latest-visible-name");
    assert_eq!(existing.address, now.link_address(&core.machine_prefix));

    // A roster proof repairs only the caller's key, never siblings or cleanup.
    let displaced = Secret::new("rk_live_displaced");
    core.store
        .update_latest(|store| {
            let current = store
                .registrations
                .iter_mut()
                .find(|row| row.target == session.target)
                .unwrap();
            current.workspace_key = Some(displaced.clone());
            let mut sibling = current.clone();
            sibling.name = "key-sibling".into();
            sibling.alias = None;
            sibling.agent_id = "key-sibling-id".into();
            sibling.target =
                Target::new(SessionKind::Codex, "00000000-0000-4000-8000-0000000000ee");
            assert!(store.add(sibling, Secret::new("sibling-token")));
            store.add_pending_cleanup(crate::relay::store::PendingCleanup {
                agent_id: None,
                kind: crate::relay::store::CleanupKind::Channel,
                name: "old-channel".into(),
                base_url: staging.base_url.clone(),
                workspace_key: displaced.clone(),
            });
        })
        .unwrap();
    assert!(
        core.relink_session(&session, &uppercase_workspace)
            .await
            .unwrap()
            .already_registered
    );
    core.store.read(|store| {
        assert_eq!(
            store
                .registration_for(&session.target)
                .unwrap()
                .workspace_key,
            Some(Secret::new(fake_relaycast::WORKSPACE_KEY))
        );
        assert_eq!(
            store
                .registration_named("key-sibling")
                .unwrap()
                .workspace_key,
            Some(displaced.clone())
        );
        assert!(store
            .pending_cleanups
            .as_ref()
            .unwrap()
            .iter()
            .all(|row| row.workspace_key == displaced));
    });

    // Reconciliation during the final roster wait must not return success.
    let get = format!("GET /v1/agents/{expected_name}");
    let held_before = staging.held(&get);
    let release = staging.hold(&get);
    let relink = core.relink_session(&session, WORKSPACE);
    let archive = async {
        staging
            .wait_for("held roster check", |relay| relay.held(&get) > held_before)
            .await;
        core.store
            .update_latest(|store| {
                store
                    .registrations
                    .iter_mut()
                    .find(|row| row.target == session.target)
                    .unwrap()
                    .archived_at = Some("2026-12-15T00:00:00Z".into());
            })
            .unwrap();
        release.send(true).unwrap();
    };
    let (result, ()) = tokio::join!(relink, archive);
    assert!(result.is_err());

    // A failed save must clean the newly minted ID despite a stale row with
    // the same name, URL and key. Exercise both immediate and retried cleanup.
    core.store
        .update_latest(|store| {
            let saved = store
                .registrations
                .iter_mut()
                .find(|row| row.target == session.target)
                .unwrap();
            saved.archived_at = None;
            saved.alias = None;
            store.pending_cleanups = None;
        })
        .unwrap();
    staging.forget_agent(expected_name);
    let post = "POST /v1/agents";
    let held_before = staging.held(post);
    let release = staging.hold(post);
    let delete = "POST /v1/agents/release-exact";
    if renamed_same_origin {
        staging.set_api_error(delete, Some((403, "forbidden")));
    }
    let relink = core.relink_session(&session, WORKSPACE);
    let fail_save = async {
        staging
            .wait_for("held replacement", |relay| relay.held(post) > held_before)
            .await;
        core.store
            .update_latest(|store| {
                let saved = store
                    .registrations
                    .iter_mut()
                    .find(|row| row.target == session.target)
                    .unwrap();
                if renamed_same_origin {
                    // Keep the stale row active: a merge must not discard the
                    // new agent's cleanup merely because this name is retained.
                    saved.webhook = Some(webhook.clone());
                } else {
                    saved.integrations = Some(vec![integration.clone()]);
                }
            })
            .unwrap();
        release.send(true).unwrap();
    };
    let (result, ()) = tokio::join!(relink, fail_save);
    assert!(result.is_err());
    core.store.read(|store| {
        let saved = store.registration_for(&session.target).unwrap();
        if renamed_same_origin {
            assert_eq!(saved.webhook, Some(webhook.clone()));
        } else {
            assert_eq!(
                saved.integrations.as_deref(),
                Some([integration.clone()].as_slice())
            );
        }
    });
    if renamed_same_origin {
        let minted = staging.agent(expected_name).unwrap();
        core.store.read(|store| {
            assert_eq!(
                store.pending_cleanups.as_ref().unwrap()[0]
                    .agent_id
                    .as_deref(),
                Some(minted.id.as_str())
            )
        });
        staging.set_api_error(delete, None);
        core.retry_pending_cleanups().await;
    }
    assert!(staging.agent(expected_name).is_none());
    assert!(core.store.read(|store| store
        .pending_cleanups
        .as_ref()
        .is_none_or(|rows| rows.is_empty())));

    // A retry never deletes a different remote agent that reused the name.
    let later = staging.seed_agent(expected_name, "agent", serde_json::json!({}));
    core.store
        .update_latest(|store| {
            store.add_pending_cleanup(crate::relay::store::PendingCleanup {
                agent_id: Some("failed-registration-id".into()),
                kind: crate::relay::store::CleanupKind::Agent,
                name: expected_name.into(),
                base_url: staging.base_url.clone(),
                workspace_key: Secret::new(fake_relaycast::WORKSPACE_KEY),
            })
        })
        .unwrap();
    core.retry_pending_cleanups().await;
    assert_eq!(staging.agent(expected_name).unwrap().id, later.id);
}
