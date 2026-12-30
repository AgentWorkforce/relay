//! Status reporting and sign-in handling for `Setup`.

use super::*;

struct SignInRequest {
    flow: Option<String>,
    acknowledge: bool,
    workspace: Option<String>,
}

fn invalid_sign_in() -> OutboundError {
    OutboundError::new(
        400,
        "invalid_request",
        "POST /setup/sign-in accepts an optional workspace id, flow (browser or device), and schedule acknowledgement.",
    )
}

fn parse_sign_in_request(request: &Map<String, Value>) -> Result<SignInRequest, OutboundError> {
    if request
        .keys()
        .any(|k| k != "workspace" && k != "flow" && k != "acknowledge_uninspected_schedules")
    {
        return Err(invalid_sign_in());
    }
    let flow = match request.get("flow") {
        None => None,
        Some(Value::String(flow)) if flow == "browser" || flow == "device" => Some(flow.clone()),
        Some(_) => return Err(invalid_sign_in()),
    };
    let acknowledge = match request.get("acknowledge_uninspected_schedules") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(invalid_sign_in()),
    };
    let workspace = match request.get("workspace") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if is_uuid(&id.to_lowercase()) => Some(id.to_lowercase()),
        Some(_) => {
            return Err(OutboundError::new(
                400,
                "invalid_workspace",
                "workspace must be an Agent Relay workspace UUID.",
            ))
        }
    };
    Ok(SignInRequest {
        flow,
        acknowledge,
        workspace,
    })
}

fn uploader_summary(read: &Option<Option<Value>>) -> Value {
    match read {
        None => json!({"running": false, "healthy": false, "pending": true}),
        Some(Some(raw)) => {
            let delivery = &raw["delivery"];
            // The stage carries every degradation: a delivery failure, a
            // failed cycle (`offline`) and records waiting too long with
            // no acknowledgement (`stalled`).
            let degraded = ["needs_attention", "conflict", "offline", "not_running"]
                .contains(&raw["stage"].as_str().unwrap_or("offline"));
            json!({
                "running": raw["running"] == true,
                "paused": raw["paused"] == true,
                "healthy": raw["running"] == true && delivery["failure"].is_null() && !degraded,
                "stage": raw["stage"],
                "stalled": raw["stalled"] == true,
                "failure_code": delivery["failure_code"],
                "renewal_failure": delivery["renewal_failure"],
                "pending_records": delivery["pending_records"].as_i64().unwrap_or(0),
                "last_acknowledged_ms": delivery["last_acknowledged_ms"],
            })
        }
        Some(None) => json!({"running": false, "healthy": false}),
    }
}

fn account_person(account: &Value) -> Option<Value> {
    let person = &account["person"];
    let named = !person["name"].is_null() || !person["email"].is_null();
    named.then(|| json!({"name": person["name"], "email": person["email"]}))
}

fn apply_sign_in_state(result: &mut Value, state: &str, account: &Value) {
    if ["expired", "denied", "error"].contains(&state) {
        if let Some(message) = account["error"].as_str() {
            result["sign_in_message"] = json!(message);
        }
    } else if state == "pending_approval" {
        sign_in_state::copy_sign_in_link(account, result);
        result["sign_in_phase"] = account["phase"].clone();
    } else if state == "preparing" {
        let preparing = preparing(account);
        result["sign_in_phase"] = preparing["phase"].clone();
        result["sign_in_message"] = preparing["message"].clone();
        result["poll_after_seconds"] = preparing["poll_after_seconds"].clone();
        if !preparing["progress"].is_null() {
            result["sign_in_progress"] = preparing["progress"].clone();
        }
    }
}

pub(super) fn signed_in_response(account: &Value) -> Value {
    let mut result = json!({
        "status": "signed_in",
        "workspace": {"id": account["workspace_id"], "name": account["workspace_name"]},
    });
    result["reused_login"] = json!(account["reused_login"].as_bool().unwrap_or(true));
    result
}

/// The `preparing` answer: its phase in words and when to look again.
pub(super) fn preparing(account: &Value) -> Value {
    let phase = account["phase"]
        .as_str()
        .filter(|p| !p.is_empty())
        .unwrap_or("preparing_local_sessions");
    let reused = account["reused_login"].as_bool();
    let message = match phase {
        "checking_existing_login" => "Looking for an existing Agent Relay login.".to_string(),
        "reusing_existing_login" => "Reusing an existing Agent Relay login.".to_string(),
        "starting_device_login" => "Requesting a device login.".to_string(),
        "device_login_approved" => "Device login approved; connecting the workspace.".to_string(),
        _ => format!(
            "{}preparing the local session catalog for automatic uploads.",
            if reused == Some(true) {
                "Reused an existing Agent Relay login; "
            } else {
                ""
            }
        ),
    };
    let mut result = json!({
        "status": "preparing",
        "phase": phase,
        "message": message,
        "poll_after_seconds": 3,
    });
    if let Some(reused) = reused {
        result["reused_login"] = json!(reused);
    }
    if account["progress"].is_object() {
        result["progress"] = account["progress"].clone();
    }
    result
}

impl Setup {
    /// `GET /setup/status`, from the last known state: it waits on no
    /// network call, uploader command or setup change in progress.
    pub async fn status(self: &Arc<Self>, session: &DiscoveredSession) -> Value {
        let account = self.account().await;
        let (signed_in, state) = sign_in_state::reported(self.signed_in(&account), &account);
        self.refresh_uploader();
        let read = self.uploader.snapshot();
        let registration = self
            .core
            .store
            .read(|store| store.registration_for(&session.target).cloned());
        let directory = self.core.plugins.sessions.clone();
        let unreadable_session_files =
            tokio::task::spawn_blocking(move || directory.unreadable_session_files())
                .await
                .unwrap_or_default();
        let workspace = account["workspace_id"]
            .as_str()
            .map(|id| json!({"id": id, "name": account["workspace_name"]}));
        // Another build on this computer may hold the session: this one then
        // leaves it to that build, and its hook says nothing. Asked when the
        // session starts, the first build whose session policy admits it
        // claims it; one that does not only looks.
        let would_activate = self.auto_activates(session).await;
        let activated_elsewhere = self
            .session_activated_elsewhere(session, would_activate, registration.is_some())
            .await;
        let auto_activates = would_activate && !activated_elsewhere;
        let mut result = json!({
            "version": self.core.config().version,
            "sign_in": state,
            "signed_in": signed_in,
            "auth_health": account["auth_health"],
            "auth_error": account["auth_error"],
            "auth_checked_at": account["auth_checked_at"],
            "account": account_person(&account),
            "workspace": workspace,
            "cloud_identity_sync": self.core.plugins.account.as_ref().map(|account| account.cloud_identity_sync(&self.core)),
            "relaycast": self
                .core
                .workspace()
                .map(|_| self.core.status().workspace.verification),
            "defaults": if self.defaults_applied() { "applied" } else { "pending" },
            "sharing_mode": self.uploader.sharing_mode().unwrap_or_else(|| "selected".to_string()),
            "claude_prompt_to_join_allowed": self.prompt_to_join_allowed(),
            "auto_activate": self.core.store.read(|s| s.auto_activates()),
            "allow_self_registration": self.core.store.read(|s| s.allows_self_registration()),
            "direct_delivery": self.direct.delivers_directly(),
            "direct_delivery_user_choice": self.direct.user_choice(),
            "uploader": uploader_summary(&read),
            "session": {
                "id": session.target.id,
                "kind": session.target.kind,
                "registered": registration.is_some(),
                "auto_activates": auto_activates,
                "activated_elsewhere": activated_elsewhere,
                "name": registration.as_ref().map(|r| r.display_name().to_string()),
                "address": registration.as_ref().map(|r| r.current_address(&self.core.machine_prefix)),
                "link_address": registration.as_ref().map(|r| r.link_address(&self.core.machine_prefix)),
                "direct_delivery": self.session_delivers_directly(session.target.kind),
                "mcp": self.core.relay_mcp_access(&session.target),
                "owner_questions_via_connect": self.core.owner_questions_via_connect(&session.target),
            },
            "webhook": {"created": registration.as_ref().is_some_and(|r| r.webhook.is_some())},
            "integrations": registration
                .iter()
                .flat_map(|r| r.integrations.iter().flatten())
                .map(|i| json!({"provider": i.provider, "resource": i.resource, "event_types": i.effective_event_types(), "ready": i.ready == Some(true)}))
                .collect::<Vec<_>>(),
            "unreadable_session_files": unreadable_session_files,
        });
        apply_sign_in_state(&mut result, &state, &account);
        if let Some(reused) = account["reused_login"].as_bool() {
            result["reused_login"] = json!(reused);
        }
        if let Some(error) = self
            .defaults_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            result["defaults_error"] = json!({"code": error.code, "message": error.message});
        }
        result
    }

    async fn session_activated_elsewhere(
        &self,
        session: &DiscoveredSession,
        would_activate: bool,
        registered: bool,
    ) -> bool {
        if !would_activate || registered {
            return false;
        }
        let admitted = self.policy_admits(session).await;
        self.core
            .activated_elsewhere(&session.target, admitted)
            .await
    }

    /// Existing setup clients keep device approval, including remote callers.
    /// `flow: browser` opts into the desktop's session-aware PKCE handoff.
    pub(super) async fn sign_in(
        &self,
        request: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        let parsed = parse_sign_in_request(request)?;
        let account = self.account().await;
        let attached = self.signed_in(&account);
        if let Some(answer) = sign_in_state::answer(attached, &account, parsed.workspace.as_deref())
        {
            return answer.map(|()| signed_in_response(&account));
        }
        let mut params = json!({
            "sharing": "selected",
            "acknowledge_uninspected_schedules": parsed.acknowledge,
        });
        // Published setup guides open the URL only when user_code is present.
        // Keep their default until they opt into a browser-capable contract.
        if parsed.flow.as_deref() != Some("browser") {
            params["flow"] = json!("device");
        }
        if let Some(workspace) = &parsed.workspace {
            params["workspace"] = json!(workspace);
        }
        let started = self
            .method("account.sign_in", params)
            .await
            .map_err(sign_in_rpc_error)?;
        self.sign_in_started_response(started).await
    }

    async fn sign_in_started_response(&self, started: Value) -> Result<Value, OutboundError> {
        match started["state"].as_str() {
            Some("pending_approval") => {
                let mut result = json!({"status": "pending_approval"});
                sign_in_state::copy_sign_in_link(&started, &mut result);
                Ok(result)
            }
            Some("signed_in") => Ok(signed_in_response(&self.account().await)),
            Some("preparing") => {
                let mut current = self.account().await;
                if current["state"] != "preparing" {
                    current = started;
                }
                Ok(preparing(&current))
            }
            _ => Err(OutboundError::new(
                502,
                "sign_in_failed",
                started["error"]
                    .as_str()
                    .unwrap_or("Sign-in could not start."),
            )),
        }
    }
}

fn sign_in_rpc_error(error: RpcError) -> OutboundError {
    match error.data.kind {
        ErrorKind::Conflict | ErrorKind::Busy => {
            OutboundError::new(409, "sign_in_in_progress", error.message.clone())
        }
        _ => OutboundError::from_rpc(&error, "sign_in_failed"),
    }
}
