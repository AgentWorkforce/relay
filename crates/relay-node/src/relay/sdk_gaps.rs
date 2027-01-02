//! Relaycast surface the published `relaycast` SDK (8.0.1) does not cover
//! the way the desktop needs it. Everything else goes through the SDK; each
//! item here is listed in `docs/relay-core.md` as needing upstream support
//! and is deleted once the SDK has it. Every HTTP call here still goes
//! through the SDK's own `HttpClient`, so auth, envelopes, retries and
//! errors are the SDK's.
//!
//! - `POST /v1/agent/node-token` has no public method.
//! - `GET /v1/workspace`: `Workspace` requires `api_key_hash`, which the
//!   deployed server no longer sends, so the SDK cannot read the answer and
//!   the workspace is never verified.
//! - The direct node socket (`/v1/node/ws`): the SDK's `WsClient` acks every
//!   `deliver` frame on the socket as it arrives. `delivery.ack` there is
//!   terminal, and the desktop acknowledges a delivery over HTTP only after
//!   it is in the session, so an early ack could lose a message. The SDK
//!   also omits `machine_id` from `node.register` (the endpoint's machine
//!   address), heartbeats every 30 s where Relaycast's direct-node liveness
//!   needs 15 s, reports `Open` before the registration reply, and cannot
//!   send `origin_surface`.
//! - `POST /v1/agents`: `CreateAgentRequest` has no `direct_machine_prefix`
//!   or `auto_join_general`.
//! - `GET /v1/agents` and `GET /v1/agents/{name}`: `Agent` has no `address`.
//! - `GET /v1/deliveries/capabilities`, `POST /v1/deliveries/{id}/settle`
//!   and `/consume` have no public methods for negotiated native acceptance
//!   and separate explicit consumption.
//! - `GET /v1/deliveries`: `DeliveryMessage` has no `agent_address` or
//!   `metadata` (the relayfile path), and requires fields older servers omit.
//! - `POST /v1/agents/{name}/subscription-channel` and
//!   `POST /v1/integrations/relayfile/inbound-target` have no methods.
//! - The SDK's event-subscription filter serializes absent members as `null`,
//!   which the deployed server rejects; the compatible request omits them.
//! - `POST /v1/dm` to an exact address: `SendDmRequest` has no `address`.
//! - `GET /v1/files/{id}`: `FileInfo` has no `download_url` or `status`, and
//!   requires fields the answer omits; the upload request and completion
//!   are read leniently for the same reason.
//! - `GET /v1/dm/conversations`: participants are flattened to names, losing
//!   the immutable `agent_id` exact-address proof needs.
//! - `GET /v1/dm/{id}/messages` and `GET /v1/messages/{id}`:
//!   `MessageWithMeta` has no `agent_address` or `thread_id`.
//! - `GET /v1/inbox`: `UnreadDm.last_message` is a string where Relaycast
//!   sends `{id, text, created_at}`, so the SDK cannot read an inbox with an
//!   unread DM in it.
//! - `RelayCast` and `AgentClient` cannot set the origin client and version;
//!   the clients here send `relay-desktop` and the desktop's version.
//!
//! The relaygate calls (`POST /v1/register`, `PATCH`/`DELETE /v1/agent`)
//! are in [`gate`]: they are relaygate's, not Relaycast's, so no SDK will
//! have them, and they are read outside the SDK's `HttpClient` (one attempt,
//! either answer shape, both forms of `Retry-After`).

mod gate;
mod messaging;
mod node_socket;
pub use gate::{
    gate_delete_self, gate_patch_self, gate_refresh, gate_register, gate_register_launch,
    new_recovery, GateError, GateRefresh, GateRegistration, GateSelfPatch, GATE_DENIED,
    GATE_NAME_SCOPE, GATE_NAME_TAKEN, GATE_UNAUTHENTICATED, GATE_UNAVAILABLE,
};
// For the agent-token calls to classify an expired `rg_` token by (re-register).
pub(crate) use gate::is_gate_unauthenticated;
pub use messaging::{
    complete_upload, delivery_by_message, dm_address, dm_conversations, dm_messages,
    dm_with_attachments, file_info, inbox, message, post_message, request_upload,
};
pub use node_socket::{
    agent_id_of_node, broker_node_socket_url, control_node_socket_url, heartbeat_frame,
    is_instance_conflict, is_register_refusal, is_register_reply, next_frame, next_read,
    node_socket_url, open_node_socket, refusal_code, refusal_retry_after, register_frame,
    send_frame, NodeClose, NodeRead, NodeSocket, INSTANCE_CONFLICT_CLOSE, NODE_HEARTBEAT_SECONDS,
    REGISTER_REJECTED_CLOSE,
};

use crate::relay::diagnostic_http::HttpClient;
use crate::relay::workspace::{Secret, Workspace, WorkspaceRoute};
use relaycast::types::DirectNodeToken;
use relaycast::{AgentClient, ClientOptions, RelayError};
use serde_json::{json, Map, Value};
#[cfg(test)]
use std::time::Duration;

/// Mints a direct node token for the agent `agent` authenticates as.
pub async fn mint_node_token(agent: &AgentClient) -> relaycast::Result<DirectNodeToken> {
    crate::relay::request_log::observe(
        "POST",
        &format!("{}/v1/agent/node-token", agent.http_client().base_url()),
        json!({}),
        "",
        agent
            .http_client()
            .post("/v1/agent/node-token", Some(json!({})), None),
    )
    .await
}

/// An SDK HTTP client for `credential` (a workspace key or an agent token)
/// at a validated origin, sending the desktop's origin metadata.
pub fn http(base_url: &str, credential: &Secret) -> relaycast::Result<HttpClient> {
    HttpClient::new(
        ClientOptions::new(credential.expose())
            .with_base_url(base_url)
            .with_origin("relay-desktop", crate::version()),
    )
}

/// An SDK HTTP client for `route`'s workspace-key calls: Relaycast for a
/// workspace key, the Control broker for a node-scoped one.
pub(crate) fn route_http(route: &WorkspaceRoute) -> Result<HttpClient, Box<relaycast::RelayError>> {
    http(&route.base(), &route.credential).map_err(Box::new)
}

/// [`route_http`] for `workspace`'s own route. Use it for the calls Control
/// brokers for a node-scoped credential: `GET /v1/workspace`,
/// `GET /v1/nodes[/{name}]`, `POST /v1/nodes`, `GET /v1/agents[/{name}]`.
pub(crate) fn workspace_http(
    workspace: &Workspace,
) -> Result<HttpClient, Box<relaycast::RelayError>> {
    route_http(&workspace.route())
}

const SETTLEMENT_V1: &str = "delivery.settle_without_read.v1";

/// A successful discovery without the capability, or a server that does not
/// implement the discovery route. Other failures leave capability unknown.
pub async fn supports_delivery_settlement(http: &HttpClient) -> relaycast::Result<bool> {
    #[derive(serde::Deserialize, serde::Serialize)]
    struct Capabilities {
        capabilities: Vec<String>,
    }
    match http
        .get::<Capabilities>("/v1/deliveries/capabilities", None, None)
        .await
    {
        Ok(data) => Ok(data.capabilities.iter().any(|name| name == SETTLEMENT_V1)),
        Err(RelayError::Api {
            status: 404 | 501, ..
        }) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Attested adapter evidence saved before the first settlement attempt.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct NativeDeliveryAcceptance {
    pub message_id: String,
    pub evidence_id: String,
    pub adapter: String,
    pub session_id: String,
    pub turn_id: Option<String>,
    pub source_at: Option<String>,
    pub source_authority: Option<String>,
    pub observed_at: String,
}

/// A separate explicit helper action. Original acceptance scope is retained;
/// the provider's later consuming turn is a distinct field.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct NativeDeliveryConsumption {
    #[serde(flatten)]
    pub evidence: NativeDeliveryAcceptance,
    pub consume_turn_id: String,
}

pub async fn consume_native_delivery(
    http: &HttpClient,
    delivery_id: &str,
    consumption: &NativeDeliveryConsumption,
) -> relaycast::Result<Value> {
    if !crate::relay::delivery::policy::is_plain_id(delivery_id) {
        return Err(RelayError::InvalidResponse(
            "invalid delivery identifier".into(),
        ));
    }
    #[derive(serde::Serialize)]
    struct Consumption<'a> {
        kind: &'static str,
        #[serde(flatten)]
        consumption: &'a NativeDeliveryConsumption,
    }
    http.post(
        &format!("/v1/deliveries/{delivery_id}/consume"),
        Some(Consumption {
            kind: "explicit_consume",
            consumption,
        }),
        None,
    )
    .await
}

/// Settle one delivery as the recipient. The caller must replay the original
/// saved evidence on retry. A failed response never authorizes a legacy ACK.
pub async fn settle_native_delivery(
    http: &HttpClient,
    delivery_id: &str,
    acceptance: &NativeDeliveryAcceptance,
) -> relaycast::Result<Value> {
    if !crate::relay::delivery::policy::is_plain_id(delivery_id) {
        return Err(RelayError::InvalidResponse(
            "invalid delivery identifier".into(),
        ));
    }
    #[derive(serde::Serialize)]
    struct Settlement<'a> {
        kind: &'static str,
        #[serde(flatten)]
        acceptance: &'a NativeDeliveryAcceptance,
    }
    http.post(
        &format!("/v1/deliveries/{delivery_id}/settle"),
        Some(Settlement {
            kind: "native_accepted",
            acceptance,
        }),
        None,
    )
    .await
}

/// The workspace a key belongs to: `GET /v1/workspace`, read leniently, as
/// the SDK's `Workspace` requires fields the server stopped sending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceIdentity {
    pub id: String,
    pub name: String,
    /// The workspace's Relaycast plan, when the server sends one.
    pub plan: Option<String>,
}

/// `GET /v1/workspace` with the workspace key. Only `id`, `name` and `plan`
/// are read; the answer must carry `id` and `name` as non-empty strings.
/// A node-scoped credential asks its Control broker, whose answer is read
/// leniently ([`crate::relay::node_credential::broker_data`]): broker images
/// older than relay-control 01614898 send a bare `{id,name}`, which the SDK
/// cannot read.
pub async fn workspace_identity(workspace: &HttpClient) -> relaycast::Result<WorkspaceIdentity> {
    let data: Value = if workspace.node_scoped() {
        workspace.get_broker("/v1/workspace").await?
    } else {
        workspace.get("/v1/workspace", None, None).await?
    };
    workspace_identity_of(&data)
}

fn workspace_identity_of(data: &Value) -> relaycast::Result<WorkspaceIdentity> {
    let field = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| RelayError::InvalidResponse(format!("workspace without {key}")))
    };
    Ok(WorkspaceIdentity {
        id: field("id")?,
        name: field("name")?,
        plan: field("plan").ok().map(|plan| plan.to_lowercase()),
    })
}

/// A registered agent and its token.
#[derive(Clone, Debug)]
pub struct RegisteredAgent {
    pub id: String,
    pub name: String,
    pub token: Secret,
}

/// `POST /v1/agents` with the workspace key. The agent joins #general only
/// when `joining.general` (the `auto_join_general` setting): otherwise it
/// exists to be addressed, not to follow channel traffic.
pub async fn register_agent(
    workspace: &HttpClient,
    name: &str,
    joining: crate::relay::client::Joining<'_>,
    metadata: Map<String, Value>,
) -> relaycast::Result<RegisteredAgent> {
    let data: Value = workspace
        .post(
            "/v1/agents",
            Some(json!({
                "name": name,
                "type": "agent",
                "direct_machine_prefix": joining.machine_prefix,
                "auto_join_general": joining.general,
                "metadata": metadata,
            })),
            None,
        )
        .await?;
    let field = |key: &str| {
        data[key]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .ok_or_else(|| RelayError::InvalidResponse("unreadable agent registration".into()))
    };
    Ok(RegisteredAgent {
        id: field("id")?,
        name: field("name")?,
        token: Secret::new(field("token")?),
    })
}

/// `GET /v1/agents?status=` with the workspace key, as raw entries (the
/// SDK's `Agent` drops `address`).
pub async fn list_agents(workspace: &HttpClient, status: &str) -> relaycast::Result<Vec<Value>> {
    let data: Value = workspace
        .get("/v1/agents", Some(&[("status", status)]), None)
        .await?;
    array(data, "agent list")
}

/// `GET /v1/agents/{name}` with the workspace key, raw (with its
/// `pending_deliveries`); `None` when no agent has the name.
pub async fn get_agent(workspace: &HttpClient, name: &str) -> relaycast::Result<Option<Value>> {
    match workspace
        .get::<Value>(&format!("/v1/agents/{}", segment(name)), None, None)
        .await
    {
        Ok(agent) => Ok(Some(agent)),
        Err(error @ RelayError::Api { status: 404, .. }) => match error.code() {
            Some("agent_not_found") | None => Ok(None),
            Some(_) => Err(error),
        },
        Err(error) => Err(error),
    }
}

/// `GET /v1/nodes/{name}` with the workspace key: the id of the node
/// holding `name` in the key's workspace; `None` when no node holds it.
pub async fn node_id_named(
    workspace: &HttpClient,
    name: &str,
) -> relaycast::Result<Option<String>> {
    match workspace
        .get::<Value>(&format!("/v1/nodes/{}", segment(name)), None, None)
        .await
    {
        Ok(node) => node["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(|id| Some(id.to_string()))
            .ok_or_else(|| RelayError::InvalidResponse("node without id".into())),
        Err(error @ RelayError::Api { status: 404, .. }) => match error.code() {
            Some("node_not_found") | None => Ok(None),
            Some(_) => Err(error),
        },
        Err(error) => Err(error),
    }
}

/// `GET /v1/deliveries?limit=` with an agent token, as raw queue items.
pub async fn deliveries(agent: &HttpClient, limit: u32) -> relaycast::Result<Vec<Value>> {
    let limit = limit.to_string();
    let data: Value = agent
        .get("/v1/deliveries", Some(&[("limit", limit.as_str())]), None)
        .await?;
    array(data, "delivery list")
}

/// The owner-authorized, single-member integration channel of an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionChannel {
    pub id: String,
    pub name: String,
}

/// `POST /v1/agents/{name}/subscription-channel` with the workspace key.
/// The answer must name `agent-events-<agent id>` with `name` as its only
/// member; anything else is refused.
pub async fn subscription_channel(
    workspace: &HttpClient,
    name: &str,
    agent_id: &str,
) -> relaycast::Result<SubscriptionChannel> {
    let data: Value = workspace
        .post(
            &format!("/v1/agents/{}/subscription-channel", segment(name)),
            None::<Value>,
            None,
        )
        .await?;
    verified_subscription_channel(&data, name, agent_id).ok_or_else(|| {
        RelayError::InvalidResponse("integration channel membership did not verify".into())
    })
}

pub fn verified_subscription_channel(
    data: &Value,
    name: &str,
    agent_id: &str,
) -> Option<SubscriptionChannel> {
    let id = data["id"].as_str().filter(|id| !id.is_empty())?;
    let channel = data["name"].as_str()?;
    let members = data["members"].as_array()?;
    let verified = channel == format!("agent-events-{agent_id}")
        && members.len() == 1
        && members[0]["agent_name"] == name;
    verified.then(|| SubscriptionChannel {
        id: id.into(),
        name: channel.into(),
    })
}

/// Where relayfile posts provider events for a channel, and its secret.
#[derive(Clone, Debug)]
pub struct InboundTarget {
    pub url: String,
    pub secret: Secret,
}

/// The two fields cleanup needs from Relaycast's webhook list. The published
/// SDK currently expects newer channel fields that older/deployed Relaycast
/// responses omit, so cleanup deliberately reads the compatible raw shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedWebhook {
    pub id: String,
    pub name: String,
}

pub async fn list_webhooks(workspace: &HttpClient) -> relaycast::Result<Vec<ListedWebhook>> {
    let data: Value = workspace.get("/v1/webhooks", None, None).await?;
    array(data, "webhook list")?
        .into_iter()
        .map(|row| match (row["id"].as_str(), row["name"].as_str()) {
            (Some(id), Some(name)) if !id.is_empty() => Ok(ListedWebhook {
                id: id.into(),
                name: name.into(),
            }),
            _ => Err(RelayError::InvalidResponse(
                "unreadable webhook list entry".into(),
            )),
        })
        .collect()
}

/// `POST /v1/integrations/relayfile/inbound-target` with the workspace key.
pub async fn relayfile_inbound_target(
    workspace: &HttpClient,
    channel: &str,
    provider: &str,
    path_glob: &str,
) -> relaycast::Result<InboundTarget> {
    let data: Value = workspace
        .post(
            "/v1/integrations/relayfile/inbound-target",
            Some(json!({"channel": channel, "provider": provider, "path_glob": path_glob})),
            None,
        )
        .await?;
    match (data["url"].as_str(), data["secret"].as_str()) {
        (Some(url), Some(secret)) if !url.is_empty() && !secret.is_empty() => Ok(InboundTarget {
            url: url.into(),
            secret: Secret::new(secret),
        }),
        _ => Err(RelayError::InvalidResponse(
            "unreadable inbound target".into(),
        )),
    }
}

/// Creates the outbound `thread.reply` subscription used for provider
/// writeback. The SDK serializes `mentions: None` as `"mentions": null`, while
/// Relaycast accepts only a string or an omitted member, so write the minimal
/// compatible filter and read only the id cleanup needs.
pub async fn create_reply_subscription(
    workspace: &HttpClient,
    channel: &str,
    url: &str,
    secret: &Secret,
) -> relaycast::Result<String> {
    let data: Value = workspace
        .post(
            "/v1/subscriptions",
            Some(json!({
                "events": ["thread.reply"],
                "filter": {"channel": channel},
                "url": url,
                "secret": secret.expose(),
            })),
            None,
        )
        .await?;
    data["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| RelayError::InvalidResponse("unreadable event subscription".into()))
}

fn array(data: Value, what: &str) -> relaycast::Result<Vec<Value>> {
    match data {
        Value::Array(items) => Ok(items),
        _ => Err(RelayError::InvalidResponse(format!("unreadable {what}"))),
    }
}

/// `value` as one path segment.
pub fn segment(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Control broker answering one request with `status` and `body`;
    /// returns its base URL and the request it got (lower case).
    fn broker(status: &str, body: &str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/relay-node", listener.local_addr().unwrap());
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let count = stream.read(&mut request).unwrap();
            stream.write_all(reply.as_bytes()).unwrap();
            String::from_utf8_lossy(&request[..count]).to_lowercase()
        });
        (base, server)
    }

    const NODE_KEY: &str = "sh_wk_fixture0123456789";

    async fn broker_identity(status: &str, body: &str) -> relaycast::Result<WorkspaceIdentity> {
        let (base, server) = broker(status, body);
        let http = http(&base, &Secret::new(NODE_KEY.to_string())).unwrap();
        let identity = workspace_identity(&http).await;
        let request = server.join().unwrap();
        assert!(
            request.starts_with("get /relay-node/v1/workspace "),
            "{request}"
        );
        assert!(request.contains(&format!("authorization: bearer {NODE_KEY}")));
        identity
    }

    #[tokio::test]
    async fn a_node_credential_reads_the_brokers_workspace_envelope() {
        let identity =
            broker_identity("200 OK", r#"{"ok":true,"data":{"id":"rw_1","name":"One"}}"#)
                .await
                .unwrap();
        assert_eq!(identity.id, "rw_1");
        assert_eq!(identity.name, "One");
    }

    /// Today's relay-control answers `GET /relay-node/v1/workspace` with a
    /// bare `{id,name}`, which the SDK cannot read.
    #[tokio::test]
    async fn a_node_credential_reads_todays_bare_workspace_body() {
        let identity = broker_identity("200 OK", r#"{"id":"rw_1","name":"One"}"#)
            .await
            .unwrap();
        assert_eq!(identity.id, "rw_1");
        assert_eq!(identity.name, "One");
    }

    /// Today's relay-control answers its own errors as a flat
    /// `{error,message}`.
    #[tokio::test]
    async fn a_node_credential_reads_todays_flat_broker_error() {
        let error = broker_identity(
            "401 Unauthorized",
            r#"{"error":"token_invalid","message":"Node credential revoked"}"#,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), Some("token_invalid"));
        assert_eq!(error.status(), Some(401));
        assert!(crate::relay::node_credential::rejects(
            crate::relay::workspace::KeyKind::NodeScoped,
            &error
        ));
    }

    #[test]
    fn a_workspace_is_read_without_the_fields_the_server_dropped() {
        let answer = json!({
            "id": "rw_7ccfea89", "name": "rw_7ccfea89", "plan": "enterprise", "system_prompt": null,
            "created_at": "2026-06-27T12:15:16.000Z", "metadata": {"cloud_workspace_id": "x"},
            "effective_retention": {}, "usage_classification": "unknown"
        });
        assert_eq!(
            workspace_identity_of(&answer).unwrap(),
            WorkspaceIdentity {
                id: "rw_7ccfea89".into(),
                name: "rw_7ccfea89".into(),
                plan: Some("enterprise".into()),
            }
        );
        for broken in [
            json!({"name": "n"}),
            json!({"id": "", "name": "n"}),
            json!({"id": "rw_1", "name": 4}),
            json!([]),
        ] {
            assert!(matches!(
                workspace_identity_of(&broken),
                Err(RelayError::InvalidResponse(_))
            ));
        }
    }

    fn node() -> DirectNodeToken {
        DirectNodeToken {
            node_id: "node_direct_agent-1".into(),
            node_name: "desk".into(),
            token: "nt_live_x".into(),
        }
    }

    #[test]
    fn the_control_bridge_socket_never_carries_a_credential_in_its_url() {
        assert_eq!(
            control_node_socket_url("https://control.example.com/", "1.2"),
            "wss://control.example.com/relay-node/v1/ws?origin_surface=desktop&origin_client=relay-desktop&origin_version=1.2"
        );
        assert_eq!(
            broker_node_socket_url("https://cast.example.com", "1.2"),
            "wss://cast.example.com/v1/node/ws?origin_surface=desktop&origin_client=relay-desktop&origin_version=1.2"
        );
        assert!(control_node_socket_url("http://127.0.0.1:9", "1")
            .starts_with("ws://127.0.0.1:9/relay-node/v1/ws?"));
    }

    #[test]
    fn socket_url_and_frames() {
        assert_eq!(
            node_socket_url("https://cast.agentrelay.com", "nt_live_a b", "1.2"),
            "wss://cast.agentrelay.com/v1/node/ws?token=nt_live_a+b&origin_surface=desktop&origin_client=relay-desktop&origin_version=1.2"
        );
        assert!(node_socket_url("http://localhost:8787", "t", "1")
            .starts_with("ws://localhost:8787/v1/node/ws?"));
        let origin = crate::relay::workspace::validated_base_url("https://[2001:db8::1]").unwrap();
        assert!(node_socket_url(&origin, "t", "1").starts_with("wss://[2001:db8::1]/v1/node/ws?"));

        let register = register_frame(&node(), "1", "desk-agent-1", "desk-agent-1-install-a");
        assert_eq!(register["type"], "node.register");
        assert_eq!(register["id"], "register-node_direct_agent-1");
        assert_eq!(register["machine_id"], "desk-agent-1");
        assert_eq!(register["version"], "relay-desktop/1");
        assert_eq!(register["resume_cursor"], Value::Null);
        assert_eq!(
            register["provider"],
            json!({"name": "default", "instance_id": "desk-agent-1-install-a"})
        );

        let heartbeat = heartbeat_frame(&node(), "1");
        assert_eq!(heartbeat["type"], "node.heartbeat");
        assert_eq!(heartbeat["handlers_live"], false);
        assert_eq!(heartbeat["node_id"], "node_direct_agent-1");
        assert_eq!(agent_id_of_node("node_direct_agent-1"), "agent-1");
    }

    #[test]
    fn only_the_registration_reply_marks_a_socket_live() {
        assert!(is_register_reply(
            &json!({"type":"reply","id":"register-node_direct_a","ok":true})
        ));
        assert!(!is_register_reply(
            &json!({"type":"reply","id":"register-node_direct_a","ok":false})
        ));
        assert!(!is_register_reply(&json!({"type":"reply","id":"other"})));
        assert!(!is_register_reply(
            &json!({"type":"deliver","id":"register-x"})
        ));
    }

    #[test]
    fn a_refused_registration_is_told_apart_from_an_instance_conflict() {
        let conflict = json!({"v": 1, "type": "reply", "id": "register-node_direct_a",
            "ok": false, "error": {"code": "provider_instance_conflict", "status": 409}});
        assert!(is_register_refusal(&conflict));
        assert!(is_instance_conflict(&conflict));
        let by_status = json!({"type": "error", "id": "register-node_direct_a",
            "ok": false, "status": 409});
        assert!(is_register_refusal(&by_status));
        assert!(is_instance_conflict(&by_status));
        let other = json!({"type": "reply", "id": "register-node_direct_a",
            "ok": false, "code": "node_token_invalid"});
        assert!(is_register_refusal(&other));
        assert!(!is_instance_conflict(&other));
        assert!(!is_register_refusal(
            &json!({"type": "reply", "id": "register-node_direct_a", "ok": true})
        ));
        assert!(!is_register_refusal(
            &json!({"type": "reply", "id": "presence-1", "ok": false})
        ));
        assert_eq!(refusal_retry_after(&conflict), None);
        let hinted = json!({"type": "reply", "id": "register-node_direct_a", "ok": false,
            "error": {"code": "provider_instance_conflict", "retry_after_ms": 45000}});
        assert_eq!(refusal_retry_after(&hinted), Some(Duration::from_secs(45)));
        let in_seconds = json!({"type": "error", "id": "register-node_direct_a", "ok": false,
            "code": "provider_instance_conflict", "retry_after": 31});
        assert_eq!(
            refusal_retry_after(&in_seconds),
            Some(Duration::from_secs(31))
        );
        assert_eq!(refusal_code(&other), Some("node_token_invalid"));
        assert_eq!(refusal_code(&conflict), Some("provider_instance_conflict"));
    }

    #[test]
    fn a_retry_after_too_long_for_a_duration_is_the_longest_wait() {
        for huge in ["1e100", "1e30", "2e19"] {
            let frame: Value = serde_json::from_str(&format!(
                r#"{{"type": "reply", "id": "register-a", "ok": false, "retry_after": {huge}}}"#
            ))
            .unwrap();
            assert_eq!(
                refusal_retry_after(&frame),
                Some(Duration::from_secs(u64::MAX)),
                "{huge}"
            );
        }
        let close = NodeClose {
            code: 4009,
            reason: r#"{"retry_after": 1e100}"#.into(),
        };
        assert_eq!(close.retry_after(), Some(Duration::from_secs(u64::MAX)));
        assert_eq!(
            refusal_retry_after(&json!({"retry_after": 1.5})),
            Some(Duration::from_millis(1500))
        );
    }

    #[test]
    fn a_conflict_close_is_told_apart_from_a_supersede() {
        let close = |code: u16, reason: &str| NodeClose {
            code,
            reason: reason.into(),
        };
        assert!(close(4009, "provider_instance_conflict").is_instance_conflict());
        assert!(close(4009, "").is_instance_conflict());
        assert!(!close(4001, "node registration rejected").is_instance_conflict());
        assert!(!close(4000, "superseded").is_instance_conflict());
        assert!(!close(1013, "conflict").is_instance_conflict());
        assert!(close(4009, "").is_register_refusal());
        assert!(close(4001, "node registration rejected").is_register_refusal());
        assert!(!close(4000, "superseded").is_register_refusal());
        assert_eq!(
            close(4009, "provider_instance_conflict").retry_after(),
            None
        );
        assert_eq!(
            close(
                4009,
                r#"{"code":"provider_instance_conflict","retry_after_ms":45000}"#
            )
            .retry_after(),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            close(4009, "provider_instance_conflict retry_after_ms=1500").retry_after(),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            close(4009, "provider_instance_conflict; retry_after: 40").retry_after(),
            Some(Duration::from_secs(40))
        );
    }
}
