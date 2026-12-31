//! Agent-token messaging, file upload, DM history, inbox, and delivery lookups.

use super::{array, segment};
use crate::relay::diagnostic_http::HttpClient;
use relaycast::{RelayError, RequestOptions};
use serde_json::{json, Value};

/// `POST /v1/dm` to an exact `agent@machine` address with an agent token.
pub async fn dm_address(
    agent: &HttpClient,
    address: &str,
    text: &str,
    idempotency_key: Option<String>,
) -> relaycast::Result<Value> {
    agent
        .post(
            "/v1/dm",
            Some(json!({"address": address, "text": text})),
            idempotency_key.map(RequestOptions::with_idempotency_key),
        )
        .await
}

/// `POST path` with `body` exactly as given: a direct message (`/v1/dm`) or
/// channel post (`/v1/channels/{name}/messages`) carrying a delegate's
/// `owner_approval`, which the SDK's typed sends do not take.
pub async fn post_message(
    agent: &HttpClient,
    path: &str,
    body: Value,
    idempotency_key: Option<String>,
) -> relaycast::Result<Value> {
    agent
        .post(
            path,
            Some(body),
            idempotency_key.map(RequestOptions::with_idempotency_key),
        )
        .await
}

/// `POST /v1/dm` by name or exact address, carrying uploaded files.
pub async fn dm_with_attachments(
    agent: &HttpClient,
    recipient: (&str, &str),
    text: &str,
    attachments: &[String],
    idempotency_key: Option<String>,
) -> relaycast::Result<Value> {
    let (field, value) = recipient;
    agent
        .post(
            "/v1/dm",
            Some(json!({(field): value, "text": text, "attachments": attachments})),
            idempotency_key.map(RequestOptions::with_idempotency_key),
        )
        .await
}

/// `GET /v1/files/{id}`, raw: the SDK's `FileInfo` has no `download_url`
/// or `status`.
pub async fn file_info(agent: &HttpClient, file_id: &str) -> relaycast::Result<Value> {
    agent
        .get(&format!("/v1/files/{}", segment(file_id)), None, None)
        .await
}

/// `POST /v1/files/upload`: `{file_id, upload_url, …}`.
pub async fn request_upload(
    agent: &HttpClient,
    filename: &str,
    content_type: &str,
    size_bytes: u64,
) -> relaycast::Result<Value> {
    agent
        .post(
            "/v1/files/upload",
            Some(json!({"filename": filename, "content_type": content_type,
                "size_bytes": size_bytes})),
            None,
        )
        .await
}

/// `POST /v1/files/{id}/complete`, read leniently.
pub async fn complete_upload(agent: &HttpClient, file_id: &str) -> relaycast::Result<Value> {
    agent
        .post(
            &format!("/v1/files/{}/complete", segment(file_id)),
            Some(json!({})),
            None,
        )
        .await
}

/// `GET /v1/dm/conversations` with an agent token, unflattened. No limit:
/// Relaycast then answers with every agent-visible conversation, and the
/// endpoint has no cursor, so a bounded first page would hide older ones.
pub async fn dm_conversations(agent: &HttpClient) -> relaycast::Result<Vec<Value>> {
    let data: Value = agent.get("/v1/dm/conversations", None, None).await?;
    array(data, "conversation list")
}

/// `GET /v1/dm/{id}/messages?limit=&before=` with an agent token, newest
/// first, as raw messages.
pub async fn dm_messages(
    agent: &HttpClient,
    conversation_id: &str,
    limit: u32,
    before: Option<&str>,
) -> relaycast::Result<Vec<Value>> {
    let limit = limit.to_string();
    let mut query = vec![("limit", limit.as_str())];
    if let Some(before) = before {
        query.push(("before", before));
    }
    let data: Value = agent
        .get(
            &format!("/v1/dm/{}/messages", segment(conversation_id)),
            Some(&query),
            None,
        )
        .await?;
    array(data, "message list")
}

/// `GET /v1/messages/{id}` with an agent token, raw: the single-message
/// endpoint keeps `thread_id`, which DM history omits.
pub async fn message(agent: &HttpClient, id: &str) -> relaycast::Result<Value> {
    agent
        .get(&format!("/v1/messages/{}", segment(id)), None, None)
        .await
}

/// `GET /v1/inbox` with an agent token, raw: what Relaycast counts as
/// unread for the caller (`unread_dms`, `unread_channels`, `mentions`).
pub async fn inbox(agent: &HttpClient) -> relaycast::Result<Value> {
    let data: Value = agent.get("/v1/inbox", None, None).await?;
    if data.is_object() {
        Ok(data)
    } else {
        Err(RelayError::InvalidResponse("unreadable inbox".into()))
    }
}

/// `GET /v1/deliveries/by-message/{id}` with an agent token: the calling
/// agent's own queued or delivered, unacknowledged delivery of one message,
/// with its `owner_approval` (or `null`). `404 delivery_not_found` once it is
/// acknowledged or expired, or for anyone else's.
pub async fn delivery_by_message(agent: &HttpClient, id: &str) -> relaycast::Result<Value> {
    agent
        .get(
            &format!("/v1/deliveries/by-message/{}", segment(id)),
            None,
            None,
        )
        .await
}
