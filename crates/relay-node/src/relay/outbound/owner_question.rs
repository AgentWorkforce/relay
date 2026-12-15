//! Submit and read a private owner question as a kernel-identified session.
//! Cloud verifies the agent or room credential and chooses the inbox.

use super::{Outbound, OutboundError, Request};
use crate::relay::cloud_session::CloudError;
use crate::relay::session_cli::{owner_question_id, owner_question_key};
use serde_json::{json, Value};

fn invalid(message: &str) -> OutboundError {
    OutboundError::new(400, "invalid_owner_question", message)
}

fn input(request: &Request) -> Result<Value, OutboundError> {
    match (request.method.as_str(), request.query.as_slice()) {
        ("POST", [first, second]) => {
            let (severity, key) = if first.0 == "severity" {
                (first, second)
            } else {
                (second, first)
            };
            if severity.0 != "severity" || !matches!(severity.1.as_str(), "urgent" | "blocking") {
                return Err(invalid("Set severity to urgent or blocking."));
            }
            if key.0 != "idempotency_key" || !owner_question_key(&key.1) {
                return Err(invalid("Use a stable idempotency_key of 1–128 characters."));
            }
            let question = std::str::from_utf8(&request.body)
                .map(str::trim)
                .ok()
                .filter(|text| {
                    !text.is_empty() && text.encode_utf16().count() <= 4000 && !text.contains('\0')
                })
                .ok_or_else(|| {
                    invalid("Send a question of 1–4000 characters as the request body.")
                })?;
            Ok(json!({"question": question, "severity": severity.1, "idempotency_key": key.1}))
        }
        ("GET", [(field, request_id)])
            if field == "request_id"
                && owner_question_id(request_id)
                && request.body.is_empty() =>
        {
            Ok(json!({"request_id": request_id}))
        }
        _ => Err(invalid(
            "Submit question text with severity and idempotency_key, or read by request_id.",
        )),
    }
}

fn response(value: Value, expected_id: Option<&str>) -> Result<Value, OutboundError> {
    let question = value.get("data").unwrap_or(&value);
    if question["request_id"].as_str().is_none_or(|id| {
        !owner_question_id(id) || expected_id.is_some_and(|expected| expected != id)
    }) || !matches!(
        question["status"].as_str(),
        Some("pending" | "answered" | "expired")
    ) {
        return Err(OutboundError::new(
            502,
            "invalid_owner_question_response",
            "Agent Relay did not return a valid owner question. Reuse the same key if retrying.",
        ));
    }
    // Return only the question result, never upstream credentials or extra fields.
    Ok(json!({
        "request_id": question["request_id"],
        "status": question["status"],
        "severity": question["severity"],
        "answer": question["answer"],
        "expires_at": question["expires_at"],
    }))
}

fn cloud_error(error: CloudError) -> OutboundError {
    match error {
        CloudError::SignedOut | CloudError::Rejected | CloudError::AccessBlocked(_) => {
            OutboundError::new(403, "owner_inbox_unavailable", error.to_string())
        }
        CloudError::Status { status, message } if (400..500).contains(&status) => {
            OutboundError::new(
                status,
                "owner_question_refused",
                message.unwrap_or_else(|| {
                    format!("Agent Relay refused the owner question (HTTP {status}).")
                }),
            )
        }
        _ => OutboundError::new(
            503,
            "owner_inbox_unavailable",
            "Agent Relay could not reach the owner inbox. Reuse the same key if retrying.",
        ),
    }
}

impl Outbound {
    pub(super) async fn owner_question(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
        connect: bool,
    ) -> Result<Value, OutboundError> {
        let mut body = input(request)?;
        let expected_id = body["request_id"].as_str().map(str::to_owned);
        let value = if connect {
            let (caller, room) = self.connect_session(pid, uid).await?;
            self.admit(&caller.target.key())?;
            let cloud = self.core.plugins.connect_cloud.clone();
            let connect_id = room.connect_id.clone();
            tokio::task::spawn_blocking(move || {
                cloud.owner_question(room.site(), &room.connect_id, &room.token, &body)
            })
            .await
            .map_err(|_| {
                crate::relay::connect::connect_internal_error("owner_question", &connect_id)
            })??
        } else {
            let (caller, registration, token) = self.authorize(pid, uid).await?;
            if registration.target != caller.target || registration.missing_since.is_some() {
                return Err(OutboundError::not_registered());
            }
            self.admit(&caller.target.key())?;
            let cloud = &self.core.plugins.cloud;
            let account = cloud
                .account()
                .ok_or_else(|| cloud_error(CloudError::SignedOut))?;
            let path = format!(
                "/workspaces/{}/messaging/owner-questions",
                super::query_encode(&account.workspace_id)
            );
            body["agent_id"] = json!(registration.agent_id);
            body["agent_token"] = json!(token.expose());
            let value = cloud
                .request("POST", path, Some(body))
                .await
                .map_err(cloud_error)?;
            if cloud.account().as_ref() != Some(&account) {
                return Err(cloud_error(CloudError::Rejected));
            }
            value
        };
        response(value, expected_id.as_deref())
    }
}
