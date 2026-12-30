//! Setup, webhook, and integration route dispatch for `Setup::handle`.

use super::*;

fn request_has_only(request: &Map<String, Value>, key: &str) -> bool {
    request.len() == 1 && request.contains_key(key)
}

fn required_enabled(request: &Map<String, Value>) -> Result<bool, OutboundError> {
    request
        .get("enabled")
        .and_then(Value::as_bool)
        .filter(|_| request_has_only(request, "enabled"))
        .ok_or_else(|| {
            OutboundError::new(400, "invalid_enabled", "enabled must be true or false.")
        })
}

fn require_registration<'a>(
    registration: Option<&'a Registration>,
    what: &str,
) -> Result<&'a Registration, OutboundError> {
    registration.ok_or_else(|| {
        OutboundError::new(
            403,
            "not_a_relay_session",
            format!("Register this session before {what}."),
        )
    })
}

impl Setup {
    /// Answers one setup route for `session`.
    pub async fn handle(
        self: &Arc<Self>,
        session: &DiscoveredSession,
        route: &str,
        request: Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        // A key may have appeared since the last rediscovery. Relaycast is
        // asked about it in the background; status reports its answer.
        if self.core.workspace().is_none() && self.core.rediscover_workspace() {
            let core = self.core.clone();
            tokio::spawn(async move {
                let _ = core.verify_workspace().await;
            });
        }
        if route.contains("/setup/") {
            self.apply_defaults().await;
        }
        let registration = self
            .core
            .store
            .read(|store| store.registration_for(&session.target).cloned());
        match route {
            "GET /setup/status" => Ok(self.status(session).await),
            "POST /setup/sign-in" => self.sign_in(&request).await,
            "POST /setup/sharing" => self.handle_sharing(&request).await,
            "POST /setup/auto-activate" => self.handle_auto_activate(&request).await,
            "POST /setup/direct-delivery" if request_has_only(&request, "default") => {
                self.handle_direct_delivery_default(&request)
            }
            "POST /setup/direct-delivery" => self.handle_direct_delivery(&request),
            "POST /webhooks" => {
                self.handle_create_webhook(&request, registration.as_ref())
                    .await
            }
            "DELETE /webhooks" => {
                self.handle_delete_webhook(&request, registration.as_ref())
                    .await
            }
            "POST /integrations/subscribe" | "DELETE /integrations/subscribe" => {
                self.integration_request(&request, registration.as_ref(), route.starts_with("POST"))
                    .await
            }
            _ => Err(OutboundError::new(
                404,
                "not_found",
                "Use a documented Agent Relay setup route.",
            )),
        }
    }

    async fn handle_sharing(&self, request: &Map<String, Value>) -> Result<Value, OutboundError> {
        let mode = request
            .get("mode")
            .and_then(Value::as_str)
            .filter(|m| request_has_only(request, "mode") && ["new", "all", "selected"].contains(m))
            .ok_or_else(|| {
                OutboundError::new(
                    400,
                    "invalid_mode",
                    "mode must be new, all, or selected.",
                )
            })?;
        let _sharing = self.sharing.lock().await;
        self.set_sharing(mode)
            .await
            .map_err(|error| OutboundError::from_rpc(&error, "sharing_failed"))?;
        let _changing = self
            .defaults
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.complete_bootstrap()?;
        Ok(json!({ "sharing_mode": mode }))
    }

    async fn handle_auto_activate(
        &self,
        request: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        let enabled = required_enabled(request)?;
        {
            let _changing = self
                .defaults
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.set_auto_activate(enabled)?;
            self.complete_bootstrap()?;
        }
        if enabled {
            if let Some(failure) = self.activate().await {
                self.set_error(Some((&failure).into()));
                return Err(failure);
            }
        }
        self.clear_error_if("activation_failed");
        Ok(json!({ "auto_activate": enabled }))
    }

    fn handle_direct_delivery_default(
        &self,
        request: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        // The first-run default, as the apps apply it: on unless the
        // user's own settings already chose a value, which is kept.
        // Not an explicit choice, so the bootstrap stays as it is.
        if request.get("default") != Some(&Value::Bool(true)) {
            return Err(OutboundError::new(
                400,
                "invalid_default",
                "default must be true.",
            ));
        }
        {
            let _changing = self
                .defaults
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.set_direct_default()?;
        }
        self.clear_error_if("managed_policy");
        Ok(json!({
            "direct_delivery": self.direct.delivers_directly(),
            "user_choice": self.direct.user_choice(),
        }))
    }

    fn handle_direct_delivery(&self, request: &Map<String, Value>) -> Result<Value, OutboundError> {
        let enabled = required_enabled(request)?;
        {
            let _changing = self
                .defaults
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.set_direct(enabled)?;
            self.complete_bootstrap()?;
        }
        self.clear_error_if("managed_policy");
        Ok(json!({ "direct_delivery": self.direct.delivers_directly() }))
    }

    async fn handle_create_webhook(
        &self,
        request: &Map<String, Value>,
        registration: Option<&Registration>,
    ) -> Result<Value, OutboundError> {
        if !request.is_empty() {
            return Err(OutboundError::new(
                400,
                "invalid_request",
                "POST /webhooks has no request fields.",
            ));
        }
        let registration = require_registration(registration, "creating a webhook")?;
        let hook = self
            .core
            .create_webhook(&registration.name)
            .await
            .map_err(|error| OutboundError::from_rpc(&error, "webhook_failed"))?;
        Ok(json!({
            "created": hook.created,
            "webhook_id": hook.id,
            "url": hook.url,
            "secret": hook.secret.as_ref().map(|s| s.expose()),
        }))
    }

    async fn handle_delete_webhook(
        &self,
        request: &Map<String, Value>,
        registration: Option<&Registration>,
    ) -> Result<Value, OutboundError> {
        if !request.is_empty() {
            return Err(OutboundError::new(
                400,
                "invalid_request",
                "DELETE /webhooks has no request fields.",
            ));
        }
        let registration = require_registration(registration, "changing its webhook")?;
        let already_deleted = self
            .core
            .revoke_webhook(&registration.name)
            .await
            .map_err(|error| OutboundError::from_rpc(&error, "webhook_failed"))?;
        Ok(json!({"created": false, "already_deleted": already_deleted}))
    }
}
