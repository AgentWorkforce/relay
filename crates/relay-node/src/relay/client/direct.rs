//! One direct message, by its route: a reply, a DM or a DM with files,
//! through the SDK or in a single HTTP attempt.

use super::{agent_client, Sent};
use crate::relay::links::Endpoint;
use crate::relay::sdk_gaps;
use crate::relay::workspace::Secret;
use relaycast::DmOptions;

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

/// A direct message to `endpoint`: beneath `reply_to` when given, else a
/// DM, carrying any uploaded files.
pub async fn send_direct(
    base_url: &str,
    token: &Secret,
    endpoint: &Endpoint,
    reply_to: Option<&str>,
    text: &str,
    attachments: &[String],
    idempotency_key: Option<String>,
) -> relaycast::Result<Sent> {
    match (reply_to, attachments.is_empty()) {
        (Some(parent), _) => reply(base_url, token, parent, text, idempotency_key).await,
        (None, true) => send_dm(base_url, token, endpoint, text, idempotency_key).await,
        (None, false) => {
            let (base, key) = (base_url, idempotency_key);
            send_dm_with_attachments(base, token, endpoint, text, attachments, key).await
        }
    }
}

/// [`send_direct`] for text alone, in exactly one HTTP attempt with the
/// same request and key: the caller rechecks its authority before any
/// repeat. A reply reports only its message id, as [`reply`] does.
pub async fn send_direct_once(
    base_url: &str,
    token: &Secret,
    endpoint: &Endpoint,
    reply_to: Option<&str>,
    text: &str,
    idempotency_key: Option<String>,
) -> relaycast::Result<Sent> {
    let (path, body) = match (reply_to, endpoint) {
        (Some(parent), _) => (
            format!("/v1/messages/{}/replies", sdk_gaps::segment(parent)),
            serde_json::json!({"text": text}),
        ),
        (None, Endpoint::Name(name)) => (
            "/v1/dm".into(),
            serde_json::to_value(relaycast::types::SendDmRequest {
                to: name.clone(),
                text: text.into(),
                attachments: None,
                mode: Some(DmOptions::default().mode),
            })?,
        ),
        (None, Endpoint::Address(address)) => (
            "/v1/dm".into(),
            serde_json::json!({"address": address, "text": text}),
        ),
    };
    let http = sdk_gaps::http(base_url, token)?;
    let options = relaycast::RequestOptions {
        idempotency_key,
        ..Default::default()
    };
    let sent = Sent::from_value(&http.post_once(&path, &body, options).await?);
    Ok(match reply_to {
        Some(_) => Sent {
            message_id: sent.message_id,
            ..Sent::default()
        },
        None => sent,
    })
}
