//! Channel, webhook, subscription, and message-sending Relaycast calls
//! (re-exported by `super`).

use super::{agent_client, gone_is_done, workspace_client};
use crate::relay::links::Endpoint;
use crate::relay::sdk_gaps;
use crate::relay::workspace::Secret;
use relaycast::types::{CreateChannelRequest, CreateWebhookRequest, EventSubscription, Webhook};
use relaycast::{DmOptions, RelayError};
use serde_json::Value;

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
