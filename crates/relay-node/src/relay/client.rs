//! The daemon's Relaycast calls, all on the published `relaycast` SDK.
//! Nothing here speaks HTTP itself; the endpoints the SDK lacks are in
//! `sdk_gaps`, still over the SDK's `HttpClient`.
//!
//! Workspace-key calls register and remove agents and own webhooks and
//! subscriptions; agent-token calls read and settle an agent's delivery
//! queue, join its channels and send as it. Removing something already gone
//! counts as removed.

mod direct;
mod messaging;

pub use direct::{reply, send_direct, send_direct_once, send_dm, send_dm_with_attachments};
pub use messaging::{
    create_channel, create_reply_subscription, create_webhook, delete_channel, delete_subscription,
    delete_webhook, ensure_channel, join_channel, leave_channel, list_subscriptions, list_webhooks,
    send_channel, send_with_owner_approval, ApprovalDestination, CreatedWebhook, Sent,
};

use crate::relay::delivery::policy::Delivery;
use crate::relay::sdk_gaps::{self, RegisteredAgent};
use crate::relay::workspace::{Secret, Workspace};
use relaycast::types::FailDeliveryRequest;
use relaycast::{AgentClient, ClientOptions, RelayCast, RelayError};
use serde_json::{Map, Value};

/// A workspace-key client for `base_url`.
pub fn workspace_client(base_url: &str, key: &Secret) -> relaycast::Result<RelayCast> {
    RelayCast::from_client(super::sdk_http::client(
        ClientOptions::new(key.expose()).with_base_url(base_url),
    )?)
}

/// An agent-token client for `base_url`.
pub fn agent_client(base_url: &str, token: &Secret) -> relaycast::Result<AgentClient> {
    Ok(AgentClient::from_client(super::sdk_http::client(
        ClientOptions::new(token.expose()).with_base_url(base_url),
    )?))
}

/// The workspace a key belongs to, as Relaycast reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub id: String,
    pub name: String,
    pub plan: Option<String>,
}

/// `GET /v1/workspace` with the workspace key. Read through `sdk_gaps`,
/// since the SDK's `Workspace` requires `api_key_hash`, which the server no
/// longer sends.
/// A node-scoped credential asks its Control broker.
pub async fn workspace_info(workspace: &Workspace) -> relaycast::Result<WorkspaceInfo> {
    let http = sdk_gaps::workspace_http(workspace).map_err(|error| *error)?;
    let info = sdk_gaps::workspace_identity(&http).await?;
    Ok(WorkspaceInfo {
        id: info.id,
        name: info.name,
        plan: info.plan,
    })
}

fn gone_is_done(result: relaycast::Result<()>) -> relaycast::Result<()> {
    match result {
        Err(error) if error.is_not_found() => Ok(()),
        other => other,
    }
}

/// Where an agent is registered: under this computer's machine prefix and,
/// for a session when `auto_join_general` is on, in #general. A bare prefix
/// stays out of #general (test senders, aliases).
#[derive(Clone, Copy, Debug)]
pub struct Joining<'a> {
    pub machine_prefix: &'a str,
    pub general: bool,
}

impl<'a> From<&'a String> for Joining<'a> {
    fn from(machine_prefix: &'a String) -> Joining<'a> {
        Joining {
            machine_prefix,
            general: false,
        }
    }
}

/// Registers `name` with this computer's machine prefix.
pub async fn register_agent<'a>(
    base_url: &str,
    key: &Secret,
    name: &str,
    joining: impl Into<Joining<'a>>,
    metadata: Map<String, Value>,
) -> relaycast::Result<RegisteredAgent> {
    let http = sdk_gaps::http(base_url, key)?;
    sdk_gaps::register_agent(&http, name, joining.into(), metadata).await
}

/// Merges `metadata` into the agent's Relaycast metadata.
/// `status`, when given, is sent with the metadata: a `PATCH` that names
/// no status makes the agent active again, so an absent agent's update
/// must say `idle` to stay off the active roster.
pub async fn update_agent_metadata(
    base_url: &str,
    key: &Secret,
    name: &str,
    metadata: Map<String, Value>,
    status: Option<&str>,
) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: update_agent_metadata",
        base_url,
        serde_json::json!({"name": name}),
        key.expose(),
        async {
            let request = relaycast::types::UpdateAgentRequest {
                metadata: Some(metadata),
                status: status.map(str::to_string),
                ..Default::default()
            };
            workspace_client(base_url, key)?
                .update_agent(name, request)
                .await
                .map(|_| ())
        },
    )
    .await
}

/// Marks the agent `active` or `idle` on the workspace roster.
pub async fn update_agent_status(
    base_url: &str,
    key: &Secret,
    name: &str,
    status: &str,
) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: update_agent_status",
        base_url,
        serde_json::json!({"name": name, "status": status}),
        key.expose(),
        async {
            let request = relaycast::types::UpdateAgentRequest {
                status: Some(status.to_string()),
                ..Default::default()
            };
            workspace_client(base_url, key)?
                .update_agent(name, request)
                .await
                .map(|_| ())
        },
    )
    .await
}

/// Removes a failed registration only while its name still names the
/// immutable agent we created. A later holder of that name is left alone.
pub async fn delete_agent_if_id(
    base_url: &str,
    key: &Secret,
    name: &str,
    agent_id: &str,
) -> relaycast::Result<()> {
    let http = sdk_gaps::http(base_url, key)?;
    if sdk_gaps::get_agent(&http, name)
        .await?
        .as_ref()
        .is_some_and(|agent| agent["id"].as_str() == Some(agent_id))
    {
        let result = workspace_client(base_url, key)?
            .release_agent_exact(
                relaycast::types::ExactReleaseAgentRequest {
                    name: name.into(),
                    expected_agent_id: agent_id.into(),
                    reason: Some("Rollback of an unsaved Desktop relink".into()),
                    delete_agent: Some(true),
                    expected_token_hash: None,
                },
                format!("desktop-relink-rollback-{agent_id}"),
            )
            .await;
        match result {
            Ok(receipt)
                if receipt.status == relaycast::types::ActionInvocationStatus::Completed =>
            {
                Ok(())
            }
            // The name changed between the GET and the mutation. The server's
            // immutable-ID fence left the new holder alone; ours is gone.
            Err(error) if error.code() == Some("agent_identity_mismatch") => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(RelayError::InvalidResponse(
                "Relink rollback has not completed; retry the same exact release.".into(),
            )),
        }
    } else {
        Ok(())
    }
}

/// Removes the agent, freeing its name.
pub async fn delete_agent(base_url: &str, key: &Secret, name: &str) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: delete_agent",
        base_url,
        serde_json::json!({"name": name}),
        key.expose(),
        async { gone_is_done(workspace_client(base_url, key)?.delete_agent(name).await) },
    )
    .await
}

/// Keeps the agent shown as online.
pub async fn heartbeat(base_url: &str, token: &Secret) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: heartbeat",
        base_url,
        serde_json::json!({}),
        token.expose(),
        async { agent_client(base_url, token)?.heartbeat().await },
    )
    .await
}

/// How many deliveries one queue read returns at most: a read this long
/// may not be the whole queue.
pub const QUEUE_PAGE: u32 = 50;

/// The agent's delivery queue, oldest first.
pub async fn deliveries(base_url: &str, token: &Secret) -> relaycast::Result<Vec<Delivery>> {
    deliveries_up_to(base_url, token, QUEUE_PAGE)
        .await
        .map(|page| page.items)
}

/// The raw count survives malformed rows: decoded length cannot prove a
/// queue read complete when the server filled its page.
pub struct DeliveryPage {
    pub items: Vec<Delivery>,
    pub raw_count: usize,
    /// IDs of raw rows, including rows whose message body cannot decode.
    pub raw_ids: std::collections::HashSet<String>,
}

impl DeliveryPage {
    fn decode(items: Vec<Value>) -> Self {
        let raw_ids = items
            .iter()
            .filter_map(|row| {
                row["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            })
            .collect();
        Self {
            raw_ids,
            raw_count: items.len(),
            items: Delivery::list(&Value::Array(items)),
        }
    }
    pub fn complete_ids(&self, limit: u32) -> bool {
        self.raw_count < limit as usize && self.raw_ids.len() == self.raw_count
    }

    pub fn complete_order(&self, limit: u32) -> bool {
        self.complete_ids(limit) && self.items.len() == self.raw_count
    }
}

/// The oldest `limit` pending deliveries (Relaycast answers at most 200).
pub async fn deliveries_up_to(
    base_url: &str,
    token: &Secret,
    limit: u32,
) -> relaycast::Result<DeliveryPage> {
    let http = sdk_gaps::http(base_url, token)?;
    let items = sdk_gaps::deliveries(&http, limit).await?;
    Ok(DeliveryPage::decode(items))
}

pub async fn ack(base_url: &str, token: &Secret, delivery_id: &str) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: ack",
        base_url,
        serde_json::json!({"delivery_id": delivery_id}),
        token.expose(),
        async {
            agent_client(base_url, token)?
                .ack_delivery(delivery_id)
                .await
                .map(drop)
        },
    )
    .await
}

/// Marks `message_id` read for the agent `token` authenticates as:
/// Relaycast records a receipt, acks its delivery and moves the
/// conversation's read position up to it.
pub async fn mark_read(base_url: &str, token: &Secret, message_id: &str) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: mark_read",
        base_url,
        serde_json::json!({"message_id": message_id}),
        token.expose(),
        async {
            agent_client(base_url, token)?
                .mark_read(message_id)
                .await
                .map(drop)
        },
    )
    .await
}

/// Tells Relaycast the message could not be put into the session.
pub async fn fail(
    base_url: &str,
    token: &Secret,
    delivery_id: &str,
    error: &str,
    retryable: bool,
) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: fail",
        base_url,
        serde_json::json!({"delivery_id": delivery_id}),
        token.expose(),
        async {
            let error: String = error.chars().take(500).collect();
            agent_client(base_url, token)?
                .fail_delivery(
                    delivery_id,
                    Some(FailDeliveryRequest {
                        error: Some(error),
                        retryable: Some(retryable),
                    }),
                )
                .await
                .map(drop)
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Answers one request with `body` and status 200.
    fn relaycast_answering(body: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            while !String::from_utf8_lossy(&request).contains("\r\n\r\n{}") {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        base_url
    }

    #[tokio::test]
    async fn a_heartbeat_relaycast_took_without_data_succeeded() {
        let base_url = relaycast_answering(r#"{"ok":true,"data":null}"#);
        let token = Secret::new("at_live_x".to_string());
        assert!(heartbeat(&base_url, &token).await.is_ok());
        let base_url =
            relaycast_answering(r#"{"ok":false,"error":{"code":"invalid","message":"refused"}}"#);
        assert!(heartbeat(&base_url, &token).await.is_err());
        let base_url = relaycast_answering(r#"{"ok":true}"#);
        assert!(heartbeat(&base_url, &token).await.is_err());
    }
}

#[cfg(test)]
mod delivery_page_tests {
    use super::*;

    #[test]
    fn malformed_rows_do_not_make_a_full_page_look_complete() {
        for limit in [QUEUE_PAGE, 200] {
            let mut raw =
                vec![serde_json::json!({"id":"delivery", "message_id":"message"}); limit as usize];
            raw[0] = serde_json::json!({"message_id":"malformed-no-id"});
            let page = DeliveryPage::decode(raw);
            assert_eq!(page.raw_count, limit as usize);
            assert_eq!(page.items.len(), limit as usize - 1);
        }
    }
    #[test]
    fn raw_ids_survive_short_malformed_rows_but_cannot_prove_order() {
        let page = DeliveryPage::decode(vec![serde_json::json!({"id":"pending-without-message"})]);
        assert!(page.complete_ids(QUEUE_PAGE));
        assert!(!page.complete_order(QUEUE_PAGE));
        assert!(page.raw_ids.contains("pending-without-message"));
        for rows in [
            vec![serde_json::json!({"message_id":"unknown-id"})],
            vec![
                serde_json::json!({"id":"duplicate"}),
                serde_json::json!({"id":"duplicate"}),
            ],
        ] {
            let page = DeliveryPage::decode(rows);
            assert!(!page.complete_ids(QUEUE_PAGE));
            assert!(!page.complete_order(QUEUE_PAGE));
        }
    }
}
