//! Self-registration, relinking, unregistration, and setup routes on the
//! relay-send socket.

use super::{is_supported_kind, Outbound, OutboundError, Request};
use crate::relay::protocol::ErrorKind;
use crate::relay::sessions::DiscoveredSession;
use serde_json::{json, Map, Value};

struct RegisterRequest {
    raw_name: Option<String>,
    description: Option<String>,
}

fn parse_register_request(request: &Map<String, Value>) -> Result<RegisterRequest, OutboundError> {
    if request
        .keys()
        .any(|key| key != "name" && key != "description")
    {
        return Err(OutboundError::new(
            400,
            "invalid_request",
            "POST /register accepts only optional name and description fields.",
        ));
    }
    let raw_name = match request.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) if !name.trim().is_empty() => Some(name.clone()),
        Some(_) => {
            return Err(OutboundError::new(
                400,
                "invalid_name",
                "name must be a non-empty string when provided.",
            ))
        }
    };
    let description = match request.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|text| !text.is_empty()),
        Some(_) => {
            return Err(OutboundError::new(
                400,
                "invalid_description",
                "description must be a string when provided.",
            ))
        }
    };
    Ok(RegisterRequest {
        raw_name,
        description,
    })
}

impl Outbound {
    pub async fn register(
        &self,
        pid: i32,
        uid: u32,
        request: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        let parsed = parse_register_request(request)?;
        let session = self.identify(pid, uid).await?;
        if !is_supported_kind(session.target.kind) {
            return Err(OutboundError::new(
                400,
                "unsupported_session_kind",
                "This kind of session cannot register itself on the relay.",
            ));
        }
        self.admit(&session.target.key())?;
        if !self.core.allows_self_registration() {
            return Err(OutboundError::new(
                403,
                "not_allowed",
                "Turn on \"Let sessions put themselves on the relay\" in Agent Relay Settings first.",
            ));
        }
        let name = match &parsed.raw_name {
            Some(raw) => Some(crate::relay::agents::normalize_name(raw).ok_or_else(|| {
                OutboundError::new(
                    400,
                    "invalid_name",
                    "Use 2–48 lowercase letters, digits and single dashes.",
                )
            })?),
            None => None,
        };
        let registered = self
            .core
            .store
            .read(|store| store.registration_for(&session.target).is_some());
        if !registered {
            self.ensure_not_fleet_owned(&session).await?;
        }
        let registered = self
            .core
            .register_session(
                &session,
                name.as_deref(),
                parsed.description.as_deref(),
                true,
            )
            .await
            .map_err(|error| match error.data.kind {
                ErrorKind::Conflict => OutboundError::new(409, "name_taken", error.message),
                ErrorKind::InvalidParams => OutboundError::new(400, "invalid_name", error.message),
                _ => OutboundError::from_rpc(&error, "registration_failed"),
            })?;
        Ok(json!({
            "name": registered.name,
            "address": registered.address,
            "session_id": session.target.id,
            "direct_delivery": self.setup.session_delivers_directly(session.target.kind),
            "already_registered": registered.already_registered,
        }))
    }

    async fn ensure_not_fleet_owned(
        &self,
        session: &DiscoveredSession,
    ) -> Result<(), OutboundError> {
        // The kernel already named the exact session; its fleet
        // ownership is read fresh, never from a listing that may lag.
        let directory = self.core.plugins.sessions.clone();
        let target = session.target.clone();
        let owned = tokio::task::spawn_blocking(move || directory.fleet_owned(&target))
            .await
            .unwrap_or_else(|_| Err("The fleet could not be read.".into()));
        match owned {
            Ok(false) => Ok(()),
            Ok(true) => Err(OutboundError::new(
                403,
                "not_a_relay_session",
                "This session is already managed by this computer's relay.",
            )),
            Err(message) => Err(OutboundError::new(503, "fleet_unavailable", message)),
        }
    }

    pub(super) async fn relink(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        let workspace = match request.query.as_slice() {
            [(key, value)] if key == "workspace" => {
                crate::relay::cloud_login::valid_workspace_id(value)
            }
            _ => None,
        }
        .ok_or_else(|| {
            OutboundError::new(
                400,
                "invalid_workspace",
                "Relink requires the intended Cloud workspace UUID.",
            )
        })?;
        let session = self.identify(pid, uid).await?;
        if !is_supported_kind(session.target.kind) || !self.core.allows_self_registration() {
            return Err(OutboundError::new(403, "not_allowed", "This chat cannot register itself on Agent Relay. Check its Desktop integration and self-registration setting."));
        }
        self.admit(&session.target.key())?;
        let registered = self
            .core
            .relink_session(&session, &workspace)
            .await
            .map_err(|error| OutboundError::from_rpc(&error, "relink_failed"))?;
        Ok(json!({
            "name": registered.name,
            "address": registered.address,
            "workspace_id": workspace,
            "already_registered": registered.already_registered,
        }))
    }

    pub async fn unregister(&self, pid: i32, uid: u32) -> Result<Value, OutboundError> {
        let session = self.identify(pid, uid).await?;
        self.admit(&session.target.key())?;
        // A registration of this session still being created finishes
        // first, so it is removed rather than missed; the lock is released
        // before removal, which takes it again.
        let registration = {
            let lock = self.core.target_locks.get(&session.target.key());
            let _settled = lock.lock().await;
            self.core
                .store
                .read(|store| store.registration_for(&session.target).cloned())
        };
        let Some(registration) = registration else {
            return Ok(json!({"registered": false, "already_unregistered": true}));
        };
        self.core
            .unregister(&registration.name)
            .await
            .map_err(|error| OutboundError::from_rpc(&error, "unregistration_failed"))?;
        Ok(json!({"registered": false, "already_unregistered": false}))
    }

    /// `GET /setup/status` for a caller that must not change settings. The
    /// same body as status, without the agent-led defaults.
    pub(super) async fn observe_setup_status(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<Value, OutboundError> {
        let session = self.identify(pid, uid).await?;
        self.admit(&session.target.key())?;
        let mut status = self.setup.status(&session).await;
        // The probe the rules and hints name (the space-free link when it is
        // in use), so the SessionStart hook's commands match Claude's rules:
        // the hook runs in a process of its own, which cannot tell.
        if let (Some(fields), Some(probe)) =
            (status.as_object_mut(), super::fetch::probe_executable())
        {
            fields.insert("probe".into(), json!(probe.to_string_lossy()));
        }
        Ok(status)
    }

    pub(super) async fn setup_route(
        &self,
        pid: i32,
        uid: u32,
        route: &str,
        request: Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        let session = self.identify(pid, uid).await?;
        self.admit(&session.target.key())?;
        self.setup.handle(&session, route, request).await
    }
}
