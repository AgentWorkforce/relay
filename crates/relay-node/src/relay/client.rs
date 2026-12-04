//! The daemon's Relaycast calls and exact-fenced deletion transport.
//! Most calls use the SDK; the exact-fenced one-shot DELETE below preserves
//! its confirmation schema without hidden retries. Endpoints the SDK lacks
//! are in `sdk_gaps`, still over the SDK's `HttpClient`.
//!
//! Workspace-key calls register and remove agents and own webhooks and
//! subscriptions; agent-token calls read and settle an agent's delivery
//! queue, join its channels and send as it. Removing something already gone
//! counts as removed.

use crate::relay::delivery::policy::Delivery;
use crate::relay::links::Endpoint;
use crate::relay::sdk_gaps::{self, RegisteredAgent};
use crate::relay::workspace::{Secret, Workspace};
use relaycast::types::{
    CreateChannelRequest, CreateWebhookRequest, EventSubscription, FailDeliveryRequest, Webhook,
};
use relaycast::{AgentClient, ClientOptions, DmOptions, RelayCast, RelayError};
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
    let http = sdk_gaps::workspace_http(workspace)?;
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
    deliveries_up_to(base_url, token, QUEUE_PAGE).await
}

/// The oldest `limit` pending deliveries (Relaycast answers at most 200).
pub async fn deliveries_up_to(
    base_url: &str,
    token: &Secret,
    limit: u32,
) -> relaycast::Result<Vec<Delivery>> {
    let http = sdk_gaps::http(base_url, token)?;
    let items = sdk_gaps::deliveries(&http, limit).await?;
    Ok(Delivery::list(&Value::Array(items)))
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

/// Creates the channel as the agent holding `token`, which joins it (an
/// existing channel of that name is joined instead), and returns its id.
pub async fn ensure_channel(
    base_url: &str,
    token: &Secret,
    name: &str,
    topic: &str,
) -> relaycast::Result<String> {
    crate::relay::request_log::observe(
        "SDK: ensure_channel",
        base_url,
        serde_json::json!({"name": name}),
        token.expose(),
        async {
            let agent = agent_client(base_url, token)?;
            agent
                .ensure_joined_channel(CreateChannelRequest {
                    name: name.into(),
                    topic: Some(topic.into()),
                    metadata: None,
                })
                .await?;
            Ok(agent.get_channel(name).await?.channel.id)
        },
    )
    .await
}

/// Creates the channel as the agent holding `token` and joins it; a
/// channel of that name that already exists is joined instead, and a
/// membership it already holds is kept. Returns whether this call created
/// the channel.
pub async fn create_channel(
    base_url: &str,
    token: &Secret,
    name: &str,
    topic: Option<&str>,
) -> relaycast::Result<bool> {
    crate::relay::request_log::observe(
        "SDK: create_channel",
        base_url,
        serde_json::json!({"name": name}),
        token.expose(),
        async {
            let outcome = agent_client(base_url, token)?
                .ensure_joined_channel(CreateChannelRequest {
                    name: name.into(),
                    topic: topic.map(str::to_string),
                    metadata: None,
                })
                .await?;
            Ok(outcome.created)
        },
    )
    .await
}

/// Joins the channel as the agent holding `token`; returns its id.
pub async fn join_channel(base_url: &str, token: &Secret, name: &str) -> relaycast::Result<String> {
    crate::relay::request_log::observe(
        "SDK: join_channel",
        base_url,
        serde_json::json!({"name": name}),
        token.expose(),
        async {
            let agent = agent_client(base_url, token)?;
            match agent.join_channel(name).await {
                Ok(_) | Err(RelayError::Api { status: 409, .. }) => {}
                Err(error) => return Err(error),
            }
            Ok(agent.get_channel(name).await?.channel.id)
        },
    )
    .await
}

pub async fn leave_channel(base_url: &str, token: &Secret, name: &str) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: leave_channel",
        base_url,
        serde_json::json!({"name": name}),
        token.expose(),
        async { gone_is_done(agent_client(base_url, token)?.leave_channel(name).await) },
    )
    .await
}

/// `DELETE /v1/channels/{name}` with the workspace key, through the SDK's
/// archive (which takes any bearer).
pub async fn delete_channel(base_url: &str, key: &Secret, name: &str) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: delete_channel",
        base_url,
        serde_json::json!({"name": name}),
        key.expose(),
        async { gone_is_done(agent_client(base_url, key)?.archive_channel(name).await) },
    )
    .await
}

/// An inbound webhook, with the bearer Relaycast shows only now.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CreatedWebhook {
    pub id: String,
    pub url: String,
    #[serde(skip)]
    pub token: Secret,
}

pub async fn create_webhook(
    base_url: &str,
    key: &Secret,
    name: &str,
    channel: &str,
) -> relaycast::Result<CreatedWebhook> {
    crate::relay::request_log::observe(
        "SDK: create_webhook",
        base_url,
        serde_json::json!({"name": name, "channel": channel}),
        key.expose(),
        async {
            let created = workspace_client(base_url, key)?
                .create_webhook(CreateWebhookRequest {
                    name: Some(name.into()),
                    channel: channel.into(),
                })
                .await?;
            Ok(CreatedWebhook {
                id: created.webhook_id,
                url: created.url,
                token: Secret::new(created.token),
            })
        },
    )
    .await
}

pub async fn delete_webhook(base_url: &str, key: &Secret, id: &str) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: delete_webhook",
        base_url,
        serde_json::json!({}),
        key.expose(),
        async { gone_is_done(workspace_client(base_url, key)?.delete_webhook(id).await) },
    )
    .await
}

pub async fn list_webhooks(base_url: &str, key: &Secret) -> relaycast::Result<Vec<Webhook>> {
    crate::relay::request_log::observe(
        "SDK: list_webhooks",
        base_url,
        serde_json::json!({}),
        key.expose(),
        async { workspace_client(base_url, key)?.list_webhooks().await },
    )
    .await
}

/// A `thread.reply` subscription on `channel`, posting to `url`; its id.
pub async fn create_reply_subscription(
    base_url: &str,
    key: &Secret,
    channel: &str,
    url: &str,
    secret: &Secret,
) -> relaycast::Result<String> {
    let http = sdk_gaps::http(base_url, key)?;
    sdk_gaps::create_reply_subscription(&http, channel, url, secret).await
}

pub async fn list_subscriptions(
    base_url: &str,
    key: &Secret,
) -> relaycast::Result<Vec<EventSubscription>> {
    crate::relay::request_log::observe(
        "SDK: list_subscriptions",
        base_url,
        serde_json::json!({}),
        key.expose(),
        async { workspace_client(base_url, key)?.list_subscriptions().await },
    )
    .await
}

pub async fn delete_subscription(base_url: &str, key: &Secret, id: &str) -> relaycast::Result<()> {
    crate::relay::request_log::observe(
        "SDK: delete_subscription",
        base_url,
        serde_json::json!({}),
        key.expose(),
        async {
            gone_is_done(
                workspace_client(base_url, key)?
                    .delete_subscription(id)
                    .await,
            )
        },
    )
    .await
}

/// What Relaycast reported for a sent message.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Sent {
    pub message_id: Option<String>,
    pub conversation_id: Option<String>,
    /// The name an endpoint resolved to.
    pub to: Option<String>,
    pub recipients: Option<Value>,
    pub delivery: Option<Value>,
}

impl Sent {
    fn from_value(value: &Value) -> Sent {
        let string = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
        Sent {
            message_id: string(&value["message"]["id"]).or_else(|| string(&value["id"])),
            conversation_id: string(&value["conversation_id"]),
            to: string(&value["to"]),
            recipients: value.get("recipients").filter(|v| v.is_array()).cloned(),
            delivery: value.get("delivery").filter(|v| v.is_object()).cloned(),
        }
    }
}

/// Sends a direct message as the agent holding `token`.
pub async fn send_dm(
    base_url: &str,
    token: &Secret,
    endpoint: &Endpoint,
    text: &str,
    idempotency_key: Option<String>,
) -> relaycast::Result<Sent> {
    crate::relay::request_log::observe(
        "SDK: send_dm",
        base_url,
        serde_json::json!({}),
        token.expose(),
        async {
            let value = match endpoint {
                Endpoint::Name(name) => {
                    agent_client(base_url, token)?
                        .dm(
                            name,
                            text,
                            Some(DmOptions {
                                idempotency_key,
                                ..DmOptions::default()
                            }),
                        )
                        .await?
                }
                Endpoint::Address(address) => {
                    let http = sdk_gaps::http(base_url, token)?;
                    sdk_gaps::dm_address(&http, address, text, idempotency_key).await?
                }
            };
            Ok(Sent::from_value(&value))
        },
    )
    .await
}

/// Answers beneath `parent` as the agent holding `token`.
pub async fn reply(
    base_url: &str,
    token: &Secret,
    parent: &str,
    text: &str,
    idempotency_key: Option<String>,
) -> relaycast::Result<Sent> {
    crate::relay::request_log::observe(
        "SDK: reply",
        base_url,
        serde_json::json!({"parent": parent}),
        token.expose(),
        async {
            let message = agent_client(base_url, token)?
                .reply(parent, text, None, idempotency_key)
                .await?;
            Ok(Sent {
                message_id: Some(message.id),
                conversation_id: None,
                to: None,
                recipients: None,
                delivery: None,
            })
        },
    )
    .await
}

/// Where a message carrying a delegate's owner approval goes.
pub enum ApprovalDestination<'a> {
    Direct(&'a Endpoint),
    Channel(&'a str),
}

/// Sends a message with a delegate's `owner_approval` beside its text,
/// passed to Relaycast exactly as the session gave it (Relaycast stores it
/// immutably and validates it, `400 invalid_owner_approval`).
pub async fn send_with_owner_approval(
    base_url: &str,
    token: &Secret,
    destination: ApprovalDestination<'_>,
    text: &str,
    attachments: &[String],
    owner_approval: &serde_json::Map<String, serde_json::Value>,
    idempotency_key: Option<String>,
) -> relaycast::Result<Sent> {
    let mut body = serde_json::json!({"text": text, "owner_approval": owner_approval});
    if !attachments.is_empty() {
        body["attachments"] = serde_json::json!(attachments);
    }
    let path = match destination {
        ApprovalDestination::Direct(Endpoint::Name(name)) => {
            body["to"] = serde_json::json!(name);
            "/v1/dm".to_string()
        }
        ApprovalDestination::Direct(Endpoint::Address(address)) => {
            body["address"] = serde_json::json!(address);
            "/v1/dm".to_string()
        }
        ApprovalDestination::Channel(channel) => format!(
            "/v1/channels/{}/messages",
            // Already normalized by the caller (one leading `#` removed).
            sdk_gaps::segment(channel)
        ),
    };
    let http = sdk_gaps::http(base_url, token)?;
    let value = sdk_gaps::post_message(&http, &path, body, idempotency_key).await?;
    Ok(Sent::from_value(&value))
}

/// Sends a direct message carrying uploaded files (their Relaycast ids).
pub async fn send_dm_with_attachments(
    base_url: &str,
    token: &Secret,
    endpoint: &Endpoint,
    text: &str,
    attachments: &[String],
    idempotency_key: Option<String>,
) -> relaycast::Result<Sent> {
    let recipient = match endpoint {
        Endpoint::Name(name) => ("to", name.as_str()),
        Endpoint::Address(address) => ("address", address.as_str()),
    };
    let http = sdk_gaps::http(base_url, token)?;
    let value =
        sdk_gaps::dm_with_attachments(&http, recipient, text, attachments, idempotency_key).await?;
    Ok(Sent::from_value(&value))
}

/// Posts to a channel as the agent holding `token`, optionally carrying
/// uploaded files (their Relaycast ids).
pub async fn send_channel(
    base_url: &str,
    token: &Secret,
    channel: &str,
    text: &str,
    attachments: &[String],
    idempotency_key: Option<String>,
) -> relaycast::Result<Sent> {
    crate::relay::request_log::observe(
        "SDK: send_channel",
        base_url,
        serde_json::json!({"channel": channel}),
        token.expose(),
        async {
            let message = agent_client(base_url, token)?
                .send(
                    channel,
                    text,
                    (!attachments.is_empty()).then(|| attachments.to_vec()),
                    None,
                    idempotency_key,
                )
                .await?;
            Ok(Sent {
                message_id: Some(message.id),
                conversation_id: None,
                to: None,
                recipients: None,
                delivery: None,
            })
        },
    )
    .await
}

/// One ordinary direct/reply attempt owned with its fresh answer claim.
/// Unlike the SDK's keyed POST loop this cannot introduce a hidden retry
/// after the original /send has ended. The caller's live request alone owns
/// token renewal and explicit retries. Same guarded TLS/node destination,
/// bounded transport/envelope, original key/body and standard receipt shape.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_ordinary_once(
    base: &str,
    token: &Secret,
    endpoint: &Endpoint,
    parent: Option<&str>,
    text: &str,
    attachments: &[String],
    owner_approval: Option<&serde_json::Map<String, Value>>,
    idempotency_key: Option<String>,
    retry_server_error: bool,
) -> relaycast::Result<Sent> {
    let mut body = serde_json::json!({"text": text});
    let path = if let Some(parent) = parent {
        format!("/v1/messages/{}/replies", sdk_gaps::segment(parent))
    } else {
        match endpoint {
            Endpoint::Name(name) => {
                body["to"] = serde_json::json!(name);
                // Match the existing plain Name DM's DmOptions::default.
                // Address/files/approval use their existing raw-gap body.
                if attachments.is_empty() && owner_approval.is_none() {
                    body["mode"] = serde_json::json!("wait");
                }
            }
            Endpoint::Address(address) => body["address"] = serde_json::json!(address),
        }
        if !attachments.is_empty() {
            body["attachments"] = serde_json::json!(attachments);
        }
        if let Some(approval) = owner_approval {
            body["owner_approval"] = serde_json::json!(approval);
        }
        "/v1/dm".to_string()
    };
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    // Do not add message text to diagnostics where typed send_dm/reply only
    // recorded empty/parent metadata before this ownership change.
    let diagnostic = parent.map_or_else(
        || serde_json::json!({}),
        |parent| serde_json::json!({"parent":parent}),
    );
    crate::relay::request_log::observe("POST", &url, diagnostic, token.expose(), async {
        let options = relaycast::ClientOptions::new(token.expose())
            .with_base_url(base)
            .with_origin("relay-desktop", crate::VERSION);
        let transport = crate::relay::sdk_http::guarded_transport(&options)?;
        let mut request = transport
            .post(&url)
            .bearer_auth(token.expose())
            .header("X-Relaycast-Origin-Client", "relay-desktop")
            .header("X-Relaycast-Origin-Version", crate::VERSION)
            .json(&body);
        if let Some(key) = &idempotency_key {
            request = request.header("Idempotency-Key", key);
        }
        let mut response = request.send().await?;
        let status = response.status().as_u16();
        let retry_after_ms = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|v| v.saturating_mul(1000));
        let request_id = ["x-request-id", "x-correlation-id"]
            .iter()
            .find_map(|name| {
                response
                    .headers()
                    .get(*name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(|v| {
                        v.chars()
                            .filter(|c| !c.is_control())
                            .take(256)
                            .collect::<String>()
                    })
            });
        let failure =
            |code: &str, message: &str, details: Option<Value>| relaycast::RelayError::Api {
                code: code.into(),
                message: message.into(),
                status,
                request_id: request_id.clone(),
                attempts: 1,
                retry_after_ms,
                details,
            };
        // The SDK retries an eligible 5xx at HEADERS, before reading its
        // possibly malformed, oversized or stalled body. Return that evidence
        // to the live caller; this retained owner never follows it with HTTP.
        if retry_server_error && idempotency_key.is_some() && (500..=599).contains(&status) {
            return Err(failure(
                "retryable_server_error",
                "Server error; initial attempt was not confirmed",
                None,
            ));
        }
        // Match the protected OP receipt bound: successful receipts repeat
        // escaped message text. Keep hostile/refused error bodies at 64 KiB.
        let response_limit = if (200..300).contains(&status) {
            1_000_000
        } else {
            65_536
        };
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            failure(
                "invalid_response_body",
                "Send response body could not be read",
                None,
            )
        })? {
            if bytes.len().saturating_add(chunk.len()) > response_limit {
                return Err(failure(
                    "response_too_large",
                    "Send response exceeds bounded envelope",
                    None,
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        // Decode known envelope fields from the original bytes: Value alone
        // would discard duplicate ok/data/error evidence before classification.
        let received_ok = if (200..300).contains(&status) {
            #[derive(serde::Deserialize)]
            struct SendEnvelopeShape {
                ok: bool,
                #[serde(default, rename = "data")]
                _data: Option<serde::de::IgnoredAny>,
                #[serde(default, rename = "error")]
                _error: Option<serde::de::IgnoredAny>,
            }
            Some(
                serde_json::from_slice::<SendEnvelopeShape>(&bytes)
                    .map_err(|_| {
                        failure(
                            "invalid_response_body",
                            "Send endpoint returned an unreadable success envelope",
                            None,
                        )
                    })?
                    .ok,
            )
        } else {
            None
        };
        let envelope: Value = serde_json::from_slice(&bytes).map_err(|_| {
            failure(
                "invalid_response_body",
                "Send endpoint returned an unreadable response",
                None,
            )
        })?;
        if received_ok
            .is_some_and(|ok| !envelope.is_object() || (ok && envelope.get("error").is_some()))
        {
            // Structs can also decode sequences; the wire envelope is an
            // object. A true success plus any error field is contradictory.
            // Both remain uncertain after POST, even with a plausible data.id.
            return Err(failure(
                "invalid_response_body",
                "Send endpoint returned an unreadable success envelope",
                None,
            ));
        }
        if (200..300).contains(&status) && envelope.get("ok") == Some(&Value::Bool(true)) {
            let data = envelope
                .get("data")
                .filter(|data| !data.is_null())
                .ok_or_else(|| {
                    relaycast::RelayError::InvalidResponse(
                        "Send response requires a data field".into(),
                    )
                })?;
            if parent.is_some() {
                // Match pinned AgentClient::reply's MessageWithMeta contract.
                let message: relaycast::types::MessageWithMeta =
                    serde_json::from_value(data.clone())?;
                return Ok(Sent {
                    message_id: Some(message.id),
                    conversation_id: None,
                    to: None,
                    recipients: None,
                    delivery: None,
                });
            }
            return Ok(Sent::from_value(data));
        }
        Err(failure(
            envelope["error"]["code"].as_str().unwrap_or("send_refused"),
            envelope["error"]["message"]
                .as_str()
                .unwrap_or("Send was not confirmed"),
            Some(envelope.clone()),
        ))
    })
    .await
}

// Exact local pre-effect fences cannot surround retries hidden inside the SDK.
// Shared by canonical removal and checked integration cleanup only. Same
// guarded TLS/node policy and strict delete::<()> confirmation, ONE attempt.
pub(crate) async fn delete_once(base: &str, key: &Secret, path: &str) -> relaycast::Result<()> {
    use serde_json::Value;
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    crate::relay::request_log::observe("DELETE", &url, Value::Null, key.expose(), async {
        let options = relaycast::ClientOptions::new(key.expose())
            .with_base_url(base)
            .with_origin("relay-desktop", crate::VERSION);
        let transport = crate::relay::sdk_http::guarded_transport(&options)?;
        let mut response = transport
            .delete(&url)
            .bearer_auth(key.expose())
            .header("X-Relaycast-Origin-Client", "relay-desktop")
            .header("X-Relaycast-Origin-Version", crate::VERSION)
            .send()
            .await?;
        let status = response.status().as_u16();
        if status == 204 {
            return Ok(());
        }
        let retry_after_ms = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v.saturating_mul(1000));
        let request_id = ["x-request-id", "x-correlation-id"]
            .iter()
            .find_map(|name| {
                response
                    .headers()
                    .get(*name)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| {
                        let id: String = v
                            .trim()
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(256)
                            .collect();
                        (!id.is_empty()).then_some(id)
                    })
            });
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > 65536 {
                if !(200..300).contains(&status) && status != 404 {
                    return Err(relaycast::RelayError::Api {
                        code: "response_too_large".into(),
                        message: "Deletion error body exceeds bounded envelope".into(),
                        status,
                        request_id,
                        attempts: 1,
                        retry_after_ms,
                        details: None,
                    });
                }
                return Err(relaycast::RelayError::InvalidResponse(
                    "Deletion response exceeds bounded envelope".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        // A 404 confirms absence only after its advertised response completed.
        // A broken/truncated body above preserves the local recovery record.
        if status == 404 {
            return Ok(());
        }
        let data: Value =
            serde_json::from_slice(&bytes).map_err(|_| relaycast::RelayError::Api {
                code: "invalid_response_body".into(),
                message: "Deletion endpoint returned an unreadable response".into(),
                status,
                request_id: request_id.clone(),
                attempts: 1,
                retry_after_ms,
                details: None,
            })?;
        if (200..300).contains(&status) && data.get("ok") == Some(&Value::Bool(true)) {
            // Match pinned SDK delete::<()>: exactly one true ok and one
            // explicit null data field confirm deletion. Value established
            // object shape above, but cannot preserve duplicate field evidence.
            #[derive(serde::Deserialize)]
            struct DeletionConfirmation {
                ok: bool,
                data: (),
            }
            if data.get("error").is_some()
                || !matches!(
                    serde_json::from_slice::<DeletionConfirmation>(&bytes),
                    Ok(DeletionConfirmation { ok: true, data: () })
                )
            {
                return Err(relaycast::RelayError::InvalidResponse(
                    "Deletion response requires one true ok, one explicit null data and no error field"
                        .into(),
                ));
            }
            return Ok(());
        }
        Err(relaycast::RelayError::Api {
            code: data["error"]["code"]
                .as_str()
                .unwrap_or("delete_refused")
                .to_string(),
            message: data["error"]["message"]
                .as_str()
                .unwrap_or("Deletion was not confirmed")
                .to_string(),
            status,
            request_id,
            attempts: 1,
            retry_after_ms,
            details: Some(data),
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[tokio::test]
    async fn n10_delete_once_requires_complete_absence_and_preserves_bounded_error_metadata() {
        let Some(home) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
            concat!(
                module_path!(),
                "::",
                "n10_delete_once_requires_complete_absence_and_preserves_bounded_error_metadata"
            ),
            std::time::Duration::from_secs(60),
        ) else {
            return;
        };
        crate::relay::op_sender::fifo_test_child::loading(&home);
        for (status, body, advertised, kind) in [
            (404, "x".to_string(), 9, "truncated"),
            (404, "not-json".to_string(), 8, "absent"),
            (204, String::new(), 0, "absent"),
            (429, "x".repeat(65537), 65537, "large-error"),
            (429, "not-json".into(), 8, "malformed-error"),
            (200, "x".repeat(65537), 65537, "large-success"),
            (200, r#"{"ok":true,"data":null}"#.into(), 0, "confirmed"),
            (200, r#"{"ok":true,"data":null,"future_metadata":{"preserved":true}}"#.into(), 0, "confirmed"),
            (200, r#"{"ok":true,"data":null,"error":{"code":"delete_failed","message":"controlled"}}"#.into(), 0, "contradictory"),
            (200, r#"{"ok":true,"data":null,"error":null}"#.into(), 0, "contradictory"),
            (200, r#"{"ok":true,"data":null,"error":false}"#.into(), 0, "contradictory"),
            (200, r#"{"ok":true,"data":null,"error":{},"error":null}"#.into(), 0, "contradictory"),
            (200, r#"{"ok":true,"data":null,"future_metadata":{"error":"benign nested metadata"}}"#.into(), 0, "confirmed"),
            (200, r#"{"ok":false,"ok":true,"data":null}"#.into(), 0, "unconfirmed"),
            (200, r#"{"ok":true,"ok":true,"data":null}"#.into(), 0, "unconfirmed"),
            (200, r#"{"ok":true,"data":{"id":"test"},"data":null}"#.into(), 0, "unconfirmed"),
            (200, r#"{"ok":true,"data":null,"data":null}"#.into(), 0, "unconfirmed"),
            (200, r#"{"ok":true,"data":null,"data":{"id":"test"}}"#.into(), 0, "unconfirmed"),
            (200, r#"{"ok":true}"#.into(), 0, "unconfirmed"),
            (200, r#"{"ok":true,"data":false}"#.into(), 0, "unconfirmed"),
            (200, r#"[true,null]"#.into(), 0, "unconfirmed"),
            (429, r#"{"ok":false,"error":{"code":"plan_limit_exceeded","message":"quota"},"limit":2,"usage":3}"#.to_string(), 0, "quota"),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}",listener.local_addr().unwrap());
            let worker = std::thread::spawn(move || {
                let end = std::time::Instant::now()+std::time::Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((s,_)) => break s,
                        Err(e) if e.kind()==std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now()<end,"delete connection never arrived");
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        },
                        Err(e)=>panic!("delete fixture accept: {e}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                stream.set_write_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut request=Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    assert!(request.len()<16384);
                    let mut byte=[0];stream.read_exact(&mut byte).unwrap();request.push(byte[0]);
                }
                let length=if matches!(kind,"quota"|"confirmed"|"unconfirmed"|"contradictory") {body.len()} else {advertised};
                let response=format!("HTTP/1.1 {status} X\r\nContent-Length: {length}\r\nRetry-After: 120\r\nX-Request-Id: quota-request\r\nConnection: close\r\n\r\n{body}");
                let _=stream.write_all(response.as_bytes());
                String::from_utf8(request).unwrap()
            });
            let result=delete_once(&base,&Secret::new("at_fixture"),"/v1/agents/test").await;
            let request=worker.join().unwrap();
            assert!(request.starts_with("DELETE /v1/agents/test HTTP/1.1\r\n"));
            match kind {
                "absent"|"confirmed"=>assert!(result.is_ok(),"{result:?}"),
                "unconfirmed"=>assert!(result.is_err(),"duplicate/missing/non-unit confirmation must remain unfinished: {result:?}"),
                "contradictory"=>assert!(matches!(result,Err(relaycast::RelayError::InvalidResponse(_))),"an error field cannot confirm deletion: {result:?}"),
                "truncated"=>assert!(matches!(result,Err(relaycast::RelayError::Http(_))),"{result:?}"),
                "large-success"=>assert!(matches!(result,Err(relaycast::RelayError::InvalidResponse(_))),"{result:?}"),
                "quota"|"large-error"|"malformed-error"=>match result {
                    Err(relaycast::RelayError::Api {status,code,attempts,retry_after_ms,request_id,details,..})=>{
                        assert_eq!(status,429);assert_eq!(attempts,1);assert_eq!(retry_after_ms,Some(120000));
                        assert_eq!(request_id.as_deref(),Some("quota-request"));
                        if kind=="quota" {assert_eq!(code,"plan_limit_exceeded");let d=details.unwrap();assert_eq!(d["limit"],2);assert_eq!(d["usage"],3);}
                        else {assert_eq!(code,if kind=="large-error" {"response_too_large"} else {"invalid_response_body"});assert!(details.is_none());}
                    }, other=>panic!("lost deletion error metadata: {other:?}"),
                }, _=>unreachable!(),
            }
        }
        crate::relay::op_sender::fifo_test_child::complete(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn n47_one_attempt_send_keeps_malformed_success_envelopes_uncertain() {
        use crate::relay::op_sender::{fifo_test_child, http::tests::fake_engine};
        let Some(home) = fifo_test_child::home_with_clean_tls_budget(
            concat!(
                module_path!(),
                "::",
                "n47_one_attempt_send_keeps_malformed_success_envelopes_uncertain"
            ),
            std::time::Duration::from_secs(60),
        ) else {
            return;
        };
        fifo_test_child::loading(&home);
        const KEY: &str = "ordinary-wire-envelope-key";
        for parent in [None, Some("500000000000009771")] {
            for (status, body, kind) in [
                (200, r#"{"data":{"id":"500000000000009772"}}"#, "unknown"),
                (
                    200,
                    r#"{"ok":null,"data":{"id":"500000000000009772"}}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":1,"data":{"id":"500000000000009772"}}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":"true","data":{"id":"500000000000009772"}}"#,
                    "unknown",
                ),
                (200, r#"[true,{"id":"500000000000009772"}]"#, "unknown"),
                (
                    200,
                    r#"{"ok":false,"error":{"code":"test_refused","message":"controlled refusal"}}"#,
                    "refused",
                ),
                (
                    200,
                    r#"{"ok":true,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"}}"#,
                    "success",
                ),
                (
                    200,
                    r#"{"ok":false,"ok":true,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"}}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":true,"ok":false,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"},"error":{"code":"test_refused","message":"controlled refusal"}}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":true,"ok":true,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"}}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":false,"ok":false,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"},"error":{"code":"test_refused","message":"controlled refusal"}}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":true,"data":null,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"}}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":true,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"},"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"}}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":false,"error":{"code":"test_refused","message":"controlled refusal"},"error":{"code":"test_refused","message":"controlled refusal"}}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":true,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"},"error":null}"#,
                    "unknown",
                ),
                (
                    200,
                    r#"{"ok":true,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"},"error":{"code":"test_refused","message":"controlled refusal"}}"#,
                    "unknown",
                ),
                (
                    201,
                    r#"{"ok":true,"data":{"id":"500000000000009772","agent_name":"fixture","agent_id":"fixture-actor","text":"wire body","blocks":null,"created_at":"2026-12-04T00:00:00Z"},"future_metadata":{"error":"benign"},"future_metadata":null}"#,
                    "success",
                ),
                (
                    200,
                    r#"{"ok":false,"error":{"code":"test_refused","message":"controlled refusal"},"future_metadata":true}"#,
                    "refused",
                ),
                (
                    401,
                    r#"{"ok":false,"error":{"code":"test_refused","message":"controlled refusal"}}"#,
                    "refused",
                ),
            ] {
                let (base, seen) = fake_engine(Box::new(move |_| Some((status, body.into()))));
                let result = send_ordinary_once(
                    &base,
                    &Secret::new("at_wire_envelope"),
                    &Endpoint::Name("peer".into()),
                    parent,
                    "wire body",
                    &[],
                    None,
                    Some(KEY.into()),
                    false,
                )
                .await;
                let log = std::sync::Arc::clone(&*seen);
                drop(seen); // Stop/join actual HTTP worker before assertions.
                let requests = log.lock().unwrap().clone();
                assert_eq!(
                    requests.len(),
                    1,
                    "exactly one initial POST, never a hidden retry"
                );
                let request = &requests[0];
                assert_eq!(request.method, "POST");
                assert_eq!(
                    request.path,
                    if parent.is_some() {
                        "/v1/messages/500000000000009771/replies"
                    } else {
                        "/v1/dm"
                    }
                );
                assert_eq!(request.header("Idempotency-Key"), Some(KEY));
                assert_eq!(
                    request.header("Authorization"),
                    Some("Bearer at_wire_envelope")
                );
                assert!(request.header("Relay-Sender-Proof").is_none());
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&request.body).unwrap(),
                    if parent.is_some() {
                        serde_json::json!({"text":"wire body"})
                    } else {
                        serde_json::json!({"to":"peer","text":"wire body","mode":"wait"})
                    }
                );
                match kind {
                    "unknown" => assert!(
                        matches!(result,Err(relaycast::RelayError::Api{status:actual,code,attempts:1,details:None,..}) if actual==status && code=="invalid_response_body"),
                        "unreadable2xx must use the existing post-response uncertainty class"
                    ),
                    "refused" => assert!(
                        matches!(result,Err(relaycast::RelayError::Api{status:actual,code,attempts:1,..}) if actual==status && code=="test_refused")
                    ),
                    _ => assert_eq!(
                        result.unwrap().message_id.as_deref(),
                        Some("500000000000009772")
                    ),
                }
            }
        }
        fifo_test_child::complete(&home);
    }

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
