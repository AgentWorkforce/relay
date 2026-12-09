//! Gives the daemon a resource token for an opted-in managed spawn's send.
//! The application never returns either bearer value over the session socket.

use super::{Outbound, OutboundError, Registration, Secret};
use crate::relay::process::{ProcessTable, MAX_ANCESTRY};
use crate::relay::spawn::launch::SpawnedProcess;
use crate::relay::workspace::is_node_key;
use reqwest::{Client, Response, Url};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::time::Duration;

const JWT_BEARER: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const SEND_SCOPE: &str = "relay:message:send";
const MAX_AUTHORITY_RESPONSE: usize = 16_384;

pub(super) struct WorkloadSend {
    pub base_url: String,
    pub token: Secret,
}

#[cfg(test)]
#[doc(hidden)]
/// Outbound's loopback authority fixture bypasses the guarded production HTTPS client.
pub(super) struct TestAuthority {
    resource: Option<std::ffi::OsString>,
    control: Url,
    client: Client,
}

#[derive(Deserialize)]
struct Grant {
    assertion: Secret,
}

#[derive(Deserialize)]
struct Access {
    access_token: Secret,
    token_type: String,
    expires_in: u64,
    scope: String,
}

fn unavailable() -> OutboundError {
    OutboundError::new(
        503,
        "workload_authority_unavailable",
        "The workload authorization authority is unavailable.",
    )
}

fn refused() -> OutboundError {
    OutboundError::new(
        403,
        "workload_grant_refused",
        "This managed spawn could not obtain a workload credential.",
    )
}

fn misconfigured() -> OutboundError {
    OutboundError::new(
        503,
        "workload_misconfigured",
        "Check the workload authority configuration and the registered RelayCast origin.",
    )
}

fn https_url(raw: &str) -> Result<Url, OutboundError> {
    let url = Url::parse(raw).map_err(|_| misconfigured())?;
    if url.scheme() != "https"
        || url.username() != ""
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(misconfigured());
    }
    Ok(url)
}

fn process_owns_spawn(
    processes: &dyn ProcessTable,
    owner: &SpawnedProcess,
    mut pid: i32,
    uid: u32,
) -> bool {
    let processes = processes.uncached().unwrap_or(processes);
    for _ in 0..MAX_ANCESTRY {
        let Some(current) = processes.process(pid) else {
            return false;
        };
        if current.uid != uid || processes.zombie(pid) {
            return false;
        }
        if current.pid == owner.pid {
            return owner.is(Some(current));
        }
        if current.parent <= 0 || current.parent == pid {
            return false;
        }
        pid = current.parent;
    }
    false
}

async fn read<T: DeserializeOwned>(mut response: Response) -> Result<T, OutboundError> {
    if !response.status().is_success() {
        return Err(
            if response.status().is_server_error() || response.status().as_u16() == 429 {
                unavailable()
            } else {
                refused()
            },
        );
    }
    let mut output = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        if output.len() + chunk.len() > MAX_AUTHORITY_RESPONSE {
            return Err(unavailable());
        }
        output.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&output).map_err(|_| unavailable())
}

async fn exchange(
    client: &Client,
    control: &Url,
    node_key: &Secret,
    invocation_id: &str,
    worker_id: &str,
    resource: &Url,
) -> Result<Secret, OutboundError> {
    let grant_url = control
        .join("/relay-node/v1/workloads/grant")
        .map_err(|_| unavailable())?;
    let body = serde_json::json!({
        "invocation_id": invocation_id,
        "worker_id": worker_id,
        "resource": resource.as_str(),
    });
    let grant: Grant = read(
        client
            .post(grant_url)
            .bearer_auth(node_key.expose())
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|_| unavailable())?,
    )
    .await?;
    let token_url = control
        .join("/oauth/workload/token")
        .map_err(|_| unavailable())?;
    let access: Access = read(
        client
            .post(token_url)
            .form(&[
                ("grant_type", JWT_BEARER),
                ("assertion", grant.assertion.expose()),
                ("resource", resource.as_str()),
                ("scope", SEND_SCOPE),
            ])
            .send()
            .await
            .map_err(|_| unavailable())?,
    )
    .await?;
    valid_access(access)
}

fn valid_access(access: Access) -> Result<Secret, OutboundError> {
    if access.scope != SEND_SCOPE {
        return Err(refused());
    }
    let secret = access.access_token.expose().strip_prefix("relay_wat_");
    if access.token_type != "Bearer"
        || access.expires_in == 0
        || access.expires_in > 120
        || secret.is_none_or(|secret| {
            secret.len() != 43
                || !secret
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        })
    {
        return Err(unavailable());
    }
    Ok(access.access_token)
}

impl Outbound {
    /// The invocation and worker ID are taken from the caller's own managed
    /// registration. The request body contributes only the message itself.
    pub(super) async fn workload_send(
        &self,
        registration: &Registration,
        pid: i32,
        uid: u32,
        plain_message: bool,
    ) -> Result<Option<WorkloadSend>, OutboundError> {
        let resource = std::env::var_os("RELAY_WAG_RELAYCAST_RESOURCE");
        #[cfg(test)]
        let resource = self
            .test_workload_authority
            .as_ref()
            .map_or(resource, |authority| authority.resource.clone());
        let Some(resource) = resource else {
            return Ok(None);
        };
        let Some(spawn) = registration.spawn.as_ref().filter(|spawn| {
            cfg!(target_os = "linux")
                && spawn.gate_launch
                && spawn.harness == crate::relay::harness::claude::ID.name()
                && spawn.taken_over_at.is_none()
        }) else {
            return Ok(None);
        };
        let Some(owner) = &spawn.process else {
            return Err(refused());
        };
        if !plain_message {
            return Err(OutboundError::new(
                403,
                "workload_send_scope",
                "This workload credential supports new direct and channel messages without attachments or approvals.",
            ));
        }
        let processes = self.core.plugins.processes.as_ref();
        if !process_owns_spawn(processes, owner, pid, uid) {
            return Err(refused());
        }
        let resource = https_url(resource.to_str().ok_or_else(misconfigured)?)?;
        let registered_origin = https_url(&registration.base_url)?.origin();
        if resource.path() != "/v1" || resource.origin() != registered_origin {
            return Err(misconfigured());
        }
        let control = https_url(
            registration
                .control_url
                .as_deref()
                .ok_or_else(misconfigured)?,
        )?;
        let node_key = registration
            .workspace_key
            .as_ref()
            .filter(|credential| is_node_key(credential.expose()))
            .ok_or_else(refused)?;
        let build_client = || {
            crate::relay::sdk_http::environment_is_safe().map_err(|_| unavailable())?;
            let tls = crate::relay::websocket_tls::client_config();
            Client::builder()
                .use_preconfigured_tls((*tls).clone())
                .https_only(true)
                .timeout(Duration::from_secs(4))
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .build()
                .map_err(|_| unavailable())
        };
        #[cfg(test)]
        let (control, client) = match &self.test_workload_authority {
            Some(authority) => (authority.control.clone(), authority.client.clone()),
            None => (control, build_client()?),
        };
        #[cfg(not(test))]
        let client = build_client()?;
        let identity = processes.uncached().unwrap_or(processes);
        let caller = identity.process(pid).ok_or_else(refused)?;
        let token = exchange(
            &client,
            &control,
            node_key,
            &spawn.invocation_id,
            &registration.agent_id,
            &resource,
        )
        .await?;
        if identity.process(pid) != Some(caller) || !process_owns_spawn(processes, owner, pid, uid)
        {
            return Err(refused());
        }
        Ok(Some(WorkloadSend {
            base_url: resource.origin().ascii_serialization(),
            token,
        }))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod outbound_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};

    #[test]
    fn only_the_live_spawn_tree_can_use_the_workload_broker() {
        let processes = FakeProcesses::default();
        let process = |parent, start| FakeProcess {
            parent,
            uid: 1000,
            start,
            ..Default::default()
        };
        let owner = SpawnedProcess { pid: 20, start: 40 };
        processes.insert(20, process(1, 40));
        processes.insert(21, process(20, 41));
        processes.insert(30, process(1, 42));
        processes.insert(31, process(30, 43));
        assert!(process_owns_spawn(&processes, &owner, 21, 1000));
        assert!(!process_owns_spawn(&processes, &owner, 31, 1000));
        assert!(!process_owns_spawn(&processes, &owner, 21, 1001));
        processes.insert(20, process(1, 44));
        assert!(!process_owns_spawn(&processes, &owner, 21, 1000));
        processes.remove(20);
        assert!(!process_owns_spawn(&processes, &owner, 21, 1000));
    }

    #[tokio::test]
    async fn control_node_authentication_and_oauth_exchange_use_separate_requests() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let fake_token = format!("relay_wat_{}", "a".repeat(43));
        let expected_token = fake_token.clone();
        let server = std::thread::spawn(move || {
            for exchange in [false, true] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request_line = std::mem::take(&mut line);
                let mut headers = std::collections::HashMap::new();
                loop {
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_lowercase(), value.trim().to_owned());
                    line.clear();
                }
                let length = headers["content-length"].parse::<usize>().unwrap();
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                let response = if exchange {
                    assert_eq!(request_line, "POST /oauth/workload/token HTTP/1.1\r\n");
                    assert!(!headers.contains_key("authorization"));
                    assert_eq!(headers["content-type"], "application/x-www-form-urlencoded");
                    assert_eq!(
                        String::from_utf8(body).unwrap(),
                        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion=signed-fixture&resource=https%3A%2F%2Frelay.example.test%2Fv1&scope=relay%3Amessage%3Asend"
                    );
                    serde_json::json!({"access_token": fake_token, "token_type": "Bearer", "expires_in": 99, "scope": SEND_SCOPE})
                } else {
                    assert_eq!(request_line, "POST /relay-node/v1/workloads/grant HTTP/1.1\r\n");
                    assert_eq!(headers["authorization"], "Bearer sh_wk_fixture");
                    assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), serde_json::json!({
                        "invocation_id": "invocation-fixture",
                        "worker_id": "worker-fixture",
                        "resource": "https://relay.example.test/v1",
                    }));
                    serde_json::json!({"assertion": "signed-fixture"})
                }.to_string();
                write!(
                    stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response.len(), response
                ).unwrap();
            }
        });

        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let result = exchange(
            &client,
            &origin,
            &Secret::new("sh_wk_fixture"),
            "invocation-fixture",
            "worker-fixture",
            &https_url("https://relay.example.test/v1").unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(result.expose(), expected_token);
        server.join().unwrap();
    }
}
