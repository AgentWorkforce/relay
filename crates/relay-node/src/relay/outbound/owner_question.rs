//! Submit and read a private owner question as a kernel-identified session.
//! Cloud verifies the agent or room credential and chooses the inbox.

use super::{Outbound, OutboundError, Request};
use crate::relay::cloud_session::{status_error, CloudError};
use crate::relay::session_cli::{owner_question_id, owner_question_key};
use crate::relay::store::{Registration, Target};
use crate::relay::workspace::Secret;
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
            if severity.0 != "severity" || key.0 != "idempotency_key" {
                return Err(invalid("Supply severity and idempotency_key."));
            }
            let question = std::str::from_utf8(&request.body).unwrap_or_default();
            ask_input(question, &severity.1, &key.1)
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

fn ask_input(question: &str, severity: &str, key: &str) -> Result<Value, OutboundError> {
    if !matches!(severity, "urgent" | "blocking") {
        return Err(invalid("Set severity to urgent or blocking."));
    }
    if !owner_question_key(key) {
        return Err(invalid(
            "Use a stable idempotency_key of 1–128 UTF-16 code units.",
        ));
    }
    let question = question.trim();
    if question.is_empty() || question.encode_utf16().count() > 4000 || question.contains('\0') {
        return Err(invalid("Send a question of 1–4000 UTF-16 code units."));
    }
    Ok(json!({"question": question, "severity": severity, "idempotency_key": key}))
}

/// Calls through Copilot's authenticated question hook use the tool's name
/// followed by a JSON object in the built-in ask_user's question field.
pub(super) fn copilot_input(question: &str) -> Option<Result<Value, OutboundError>> {
    let (tool, args) = question.split_once(' ')?;
    if !matches!(tool, "ask_owner_question" | "get_owner_question") {
        return None;
    }
    Some((|| {
        let value: Value = serde_json::from_str(args)
            .map_err(|_| invalid("Send the owner question arguments as a JSON object."))?;
        let args = value
            .as_object()
            .ok_or_else(|| invalid("Use a JSON object."))?;
        if tool == "ask_owner_question" && args.len() == 3 {
            return ask_input(
                value["question"].as_str().unwrap_or_default(),
                value["severity"].as_str().unwrap_or_default(),
                value["idempotency_key"].as_str().unwrap_or_default(),
            );
        }
        if tool == "get_owner_question" && args.len() == 1 {
            if let Some(id) = value["request_id"]
                .as_str()
                .filter(|id| owner_question_id(id))
            {
                return Ok(json!({"request_id": id}));
            }
        }
        Err(invalid(
            "Supply question, severity and idempotency_key, or read by request_id.",
        ))
    })())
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
        let body = input(request)?;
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
            if registration.target != caller.target {
                return Err(OutboundError::not_registered());
            }
            return self
                .workspace_owner_question(registration, token, body)
                .await;
        };
        response(value, expected_id.as_deref())
    }

    /// Called only after the Copilot hook proved the chat from its held
    /// runtime and the account generation was checked.
    pub(super) async fn copilot_owner_question(
        &self,
        target: &Target,
        body: Value,
    ) -> Result<Value, OutboundError> {
        let workspace = self
            .core
            .workspace()
            .ok_or_else(OutboundError::not_registered)?;
        let (registration, token) = self
            .core
            .store
            .read(|store| {
                let current = store.registration_for(target)?;
                store
                    .credential_named(current.display_name())
                    .filter(|(registered, _)| {
                        registered.target == *target
                            && registered.base_url == workspace.base_url
                            && self.core.key_for(registered).as_ref() == Some(&workspace.key)
                    })
            })
            .ok_or_else(OutboundError::not_registered)?;
        self.workspace_owner_question(registration, token, body)
            .await
    }

    async fn workspace_owner_question(
        &self,
        registration: Registration,
        token: Secret,
        mut body: Value,
    ) -> Result<Value, OutboundError> {
        if registration.missing_since.is_some() {
            return Err(OutboundError::not_registered());
        }
        self.admit(&registration.target.key())?;
        let cloud = &self.core.plugins.cloud;
        let generation = cloud.identity_sync_generation();
        let account = cloud
            .account()
            .ok_or_else(|| cloud_error(CloudError::SignedOut))?;
        let matches_workspace = self.core.store.read(|store| {
            store.cloud.as_ref().is_some_and(|workspace| {
                workspace.account_workspace_id.as_deref() == Some(account.workspace_id.as_str())
                    && workspace.base_url == registration.base_url
                    && !workspace.key.expose().is_empty()
                    && registration.workspace_key.as_ref() == Some(&workspace.key)
                    && registration.gate.is_none()
            }) && store
                .agent_owners
                .get(&registration.agent_id)
                .is_none_or(|owner| {
                    account.user_id.as_ref() == Some(&owner.user_id)
                        && owner.workspace_id.as_deref() == Some(account.workspace_id.as_str())
                })
        });
        if !matches_workspace {
            return Err(OutboundError::new(
                403,
                "owner_inbox_unavailable",
                "This session does not belong to the signed-in Agent Relay workspace. Rejoin the session before asking an owner question.",
            ));
        }
        let path = format!(
            "/workspaces/{}/messaging/owner-questions",
            super::query_encode(&account.workspace_id)
        );
        let expected_id = body["request_id"].as_str().map(str::to_owned);
        body["agent_id"] = json!(registration.agent_id);
        body["agent_token"] = json!(token.expose());
        let answer = cloud
            .request_for_account(&account, generation, "POST", path, body)
            .await
            .map_err(cloud_error)?;
        if cloud.account().as_ref() != Some(&account)
            || cloud.identity_sync_generation() != generation
        {
            return Err(cloud_error(CloudError::Rejected));
        }
        if answer.status == 429 {
            return Err(OutboundError::owner_question_rate_limit(
                "Workspace",
                answer.retry_after_secs,
            ));
        }
        if !answer.ok() {
            return Err(cloud_error(status_error(&answer)));
        }
        response(answer.body, expected_id.as_deref())
    }
}
