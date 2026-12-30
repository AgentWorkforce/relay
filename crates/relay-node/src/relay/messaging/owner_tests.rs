//! Reading and sending as one account only, across an account switch: a
//! call meant for the account signed in before never reaches Relaycast as
//! the next one, and one whose identity was being resolved while the
//! account switched goes out as the account it was meant for, or not at
//! all.

use super::*;
use crate::relay::cloud_session::{AgentOwner, CloudAccess, CloudAccount, CloudError};
use crate::relay::daemon::{Config, Plugins};
use crate::relay::delivery::DeliveryTiming;
use crate::relay::links::Endpoint;
use crate::relay::paths::CorePaths;
use crate::relay::push::PushTiming;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

type User = Arc<Mutex<Option<String>>>;
/// The bearer token and path of each request that reached Relaycast.
type Requests = Arc<Mutex<Vec<(String, String)>>>;
/// Holds the next request to Relaycast: `reached` is notified when it
/// arrives, and it is answered once `release` is.
type Hold = Arc<Mutex<Option<(Arc<Notify>, Arc<Notify>)>>>;

/// A Relaycast that takes every send and lists nothing, recording who
/// asked for what.
async fn relaycast(requests: Requests, hold: Hold) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let requests = requests.clone();
            let hold = hold.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match socket.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => request.extend_from_slice(&buf[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&request).to_string();
                let path = head.split_whitespace().nth(1).unwrap_or("/");
                let path = path.split('?').next().unwrap_or(path).to_string();
                let token = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("authorization")
                            .then(|| value.trim().trim_start_matches("Bearer ").to_string())
                    })
                    .unwrap_or_default();
                requests.lock().unwrap().push((token, path.clone()));
                let held = hold.lock().unwrap().take();
                if let Some((reached, release)) = held {
                    reached.notify_one();
                    release.notified().await;
                }
                let data = if path == "/v1/dm" {
                    json!({"id": "m_sent", "conversation_id": "c1"})
                } else {
                    json!([])
                };
                let body = json!({"ok": true, "data": data}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    base
}

/// Signed in as `user`. Each person is issued an identity of their own,
/// for the session the credential request carries: the one signed in when
/// it was made, or with `late` when it was answered. With `hold`, that
/// request waits for `release` after notifying `reached`.
struct Switching {
    base: String,
    user: User,
    hold: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    late: std::sync::atomic::AtomicBool,
}

impl CloudAccess for Switching {
    fn account(&self) -> Option<CloudAccount> {
        Some(CloudAccount {
            site_url: "https://agentrelay.example".into(),
            workspace_id: "cloud-workspace".into(),
            user_id: Some(self.user.lock().unwrap().clone()?),
        })
    }
    fn agent_owner(&self) -> Option<AgentOwner> {
        None
    }
    fn request(
        &self,
        _: &'static str,
        path: String,
        _: Option<Value>,
    ) -> BoxFuture<'_, Result<Value, CloudError>> {
        let made = self.user.lock().unwrap().clone().unwrap_or_default();
        let late = self.late.load(std::sync::atomic::Ordering::SeqCst);
        let hold = self.hold.lock().unwrap().take();
        let base = self.base.clone();
        Box::pin(async move {
            if let Some((reached, release)) = hold {
                reached.notify_one();
                release.notified().await;
            }
            let user = if late {
                self.user.lock().unwrap().clone().unwrap_or_default()
            } else {
                made
            };
            Ok(if path.ends_with("/messaging/identity/credential") {
                json!({"identity": {"name": user, "agentId": format!("ag_{user}"),
                    "token": format!("at_{user}"), "relaycastUrl": base}})
            } else {
                Value::Null
            })
        })
    }
}

fn owner(user: &str) -> MessagingOwner {
    MessagingOwner {
        site_url: "https://agentrelay.example".into(),
        workspace_id: "cloud-workspace".into(),
        user_id: user.into(),
    }
}

struct Case {
    _home: tempfile::TempDir,
    core: Arc<Core>,
    cloud: Arc<Switching>,
    requests: Requests,
    relaycast_hold: Hold,
}

async fn core() -> Case {
    let requests = Requests::default();
    let relaycast_hold = Hold::default();
    let base = relaycast(requests.clone(), relaycast_hold.clone()).await;
    let cloud = Arc::new(Switching {
        base,
        user: Arc::new(Mutex::new(Some("ada".into()))),
        hold: Mutex::new(None),
        late: Default::default(),
    });
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let config = Config {
        paths: CorePaths::for_socket(home.join("core.sock")).unwrap(),
        home: home.into(),
        app_data_dir: home.join("app-data"),
        env: Default::default(),
        version: "test".into(),
        host_name: "owner-test".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: PushTiming::default(),
        delivery_timing: DeliveryTiming::default(),
    };
    let plugins = Plugins {
        cloud: cloud.clone(),
        ..Plugins::default()
    };
    let core = Core::with_plugins(config, plugins).0;
    Case {
        _home: temp,
        core,
        cloud,
        requests,
        relaycast_hold,
    }
}

fn switch_to(case: &Case, user: Option<&str>) {
    *case.cloud.user.lock().unwrap() = user.map(str::to_string);
}

/// Every token a request to Relaycast carried, in order.
fn tokens(requests: &Requests) -> Vec<String> {
    requests
        .lock()
        .unwrap()
        .iter()
        .map(|(token, _)| token.clone())
        .collect()
}

fn skip() -> Endpoint {
    Endpoint::Name("skip".into())
}

/// Runs `test` again in a child without file-selected TLS roots, which the
/// SDK transport refuses, when this process has them; true if it did.
fn ran_without_file_roots(test: &str) -> bool {
    let names = ["SSL_CERT_FILE", "SSL_CERT_DIR"];
    if !names
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    {
        return false;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("relay::messaging::owner::tests::{test}"),
        ])
        .env_remove(names[0])
        .env_remove(names[1])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

fn assert_owner_changed(error: &RpcError) {
    assert_eq!(error.data.kind, ErrorKind::Conflict, "{error:?}");
}

#[tokio::test]
async fn a_call_meant_for_the_last_account_never_reaches_relaycast() {
    if ran_without_file_roots("a_call_meant_for_the_last_account_never_reaches_relaycast") {
        return;
    }
    let case = core().await;
    let (core, ada) = (&case.core, owner("ada"));
    core.send_as_person_for(Some(&ada), &skip(), "as ada", None)
        .await
        .unwrap();
    assert!(tokens(&case.requests).iter().all(|token| token == "at_ada"));

    switch_to(&case, Some("bob"));
    let error = core
        .send_as_person_for(Some(&ada), &skip(), "meant for ada", None)
        .await
        .unwrap_err();
    assert_owner_changed(&error);
    let error = core
        .send_as_person_for(Some(&ada), &skip(), "a reply meant for ada", Some("m_sent"))
        .await
        .unwrap_err();
    assert_owner_changed(&error);
    assert_owner_changed(
        &core
            .history_for(Some(&ada), &skip(), None)
            .await
            .unwrap_err(),
    );
    assert_owner_changed(&core.mark_read_for(Some(&ada), "msg_1").await.unwrap_err());
    assert!(
        !tokens(&case.requests).contains(&"at_bob".to_string()),
        "no request of any kind reached Relaycast as bob"
    );

    // Named for the account signed in now, or for none, it goes as it did.
    core.send_as_person_for(Some(&owner("bob")), &skip(), "as bob", None)
        .await
        .unwrap();
    core.send_as_person(&skip(), "unpinned", None, &[])
        .await
        .unwrap();
    let sent: Vec<String> = case
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, path)| path == "/v1/dm")
        .map(|(token, _)| token.clone())
        .collect();
    assert_eq!(sent, ["at_ada", "at_bob", "at_bob"]);

    // Signed out, a call meant for anyone is refused.
    switch_to(&case, None);
    let error = core
        .send_as_person_for(Some(&owner("bob")), &skip(), "signed out", None)
        .await
        .unwrap_err();
    assert_owner_changed(&error);
}

#[tokio::test]
async fn an_identity_resolved_across_a_switch_sends_only_as_the_account_it_was_meant_for() {
    if ran_without_file_roots(
        "an_identity_resolved_across_a_switch_sends_only_as_the_account_it_was_meant_for",
    ) {
        return;
    }
    for late in [false, true] {
        let case = core().await;
        case.cloud
            .late
            .store(late, std::sync::atomic::Ordering::SeqCst);
        let (reached, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        *case.cloud.hold.lock().unwrap() = Some((reached.clone(), release.clone()));
        let sending = {
            let core = case.core.clone();
            tokio::spawn(async move {
                core.send_as_person_for(Some(&owner("ada")), &skip(), "meant for ada", None)
                    .await
            })
        };
        // Ada's credential request is in flight when Bob signs in; with
        // `late` it is answered for the session signed in by then, Bob's.
        reached.notified().await;
        switch_to(&case, Some("bob"));
        release.notify_one();
        let result = sending.await.unwrap();
        // Refused, with nothing sent: the credential came while another
        // account was signed in, and is kept for no one.
        assert_owner_changed(&result.unwrap_err());
        assert!(tokens(&case.requests).is_empty(), "late: {late}");
        assert!(case.core.messaging.lock().unwrap().identity.is_none());

        // An identity kept for Bob is never Ada's.
        let bob = case.core.person_identity(false).await.unwrap();
        assert_eq!(bob.agent_id, "ag_bob");
        let ada = Some(&owner("ada"));
        assert_owner_changed(&case.core.identity_is_owners(ada, &bob).unwrap_err());
        case.core
            .identity_is_owners(Some(&owner("bob")), &bob)
            .unwrap();
        case.core.identity_is_owners(None, &bob).unwrap();
    }
}

#[tokio::test]
async fn a_history_read_across_a_switch_hands_out_nothing() {
    if ran_without_file_roots("a_history_read_across_a_switch_hands_out_nothing") {
        return;
    }
    let case = core().await;
    // Ada's identity is resolved and kept before the read starts.
    case.core.person_identity(false).await.unwrap();
    let (reached, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    *case.relaycast_hold.lock().unwrap() = Some((reached.clone(), release.clone()));
    let reading = {
        let core = case.core.clone();
        tokio::spawn(async move { core.history_for(Some(&owner("ada")), &skip(), None).await })
    };
    // Relaycast answers Ada's read after Bob has signed in.
    reached.notified().await;
    switch_to(&case, Some("bob"));
    release.notify_one();
    assert_owner_changed(&reading.await.unwrap().unwrap_err());

    // Unpinned, the read goes on as before.
    switch_to(&case, Some("ada"));
    case.core.history(&skip(), None).await.unwrap();
}

#[tokio::test]
async fn a_failure_met_across_a_switch_is_the_switch() {
    let case = core().await;
    let core = &case.core;
    let failed = || RpcError::new(ErrorKind::NotSignedIn, "enrolment cut short");
    let ada = owner("ada");
    // Ada is still signed in, or nothing was expected: the failure as met.
    assert_eq!(
        core.owner_error(Some(&ada), failed()).data.kind,
        ErrorKind::NotSignedIn
    );
    assert_eq!(
        core.owner_error(None, failed()).data.kind,
        ErrorKind::NotSignedIn
    );
    // Bob signed in meanwhile: the switch.
    switch_to(&case, Some("bob"));
    assert_owner_changed(&core.owner_error(Some(&ada), failed()));
    assert_eq!(
        core.owner_error(None, failed()).data.kind,
        ErrorKind::NotSignedIn
    );
}

#[test]
fn an_owner_is_keyed_as_the_signed_in_account_is() {
    let account = CloudAccount {
        site_url: "https://agentrelay.example".into(),
        workspace_id: "cloud-workspace".into(),
        user_id: Some("ada".into()),
    };
    assert_eq!(owner_key(&owner("ada")), account_key(&account));
    assert_ne!(owner_key(&owner("bob")), account_key(&account));
    let wire: MessagingOwner = serde_json::from_value(json!({
        "site_url": "https://agentrelay.example",
        "workspace_id": "cloud-workspace",
        "user_id": "ada"
    }))
    .unwrap();
    assert_eq!(wire, owner("ada"));
}
