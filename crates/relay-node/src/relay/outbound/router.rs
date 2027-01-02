//! HTTP route dispatch for the relay-send socket.

use super::{payload, Outbound, OutboundError, Purpose, Request};
use serde_json::{json, Map, Value};

impl Outbound {
    pub(super) async fn route(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/connect/ready") => Ok(json!({"ready": true})),
            ("GET", "/connect/local-state") => self.connect_local_state(pid, uid).await,
            ("POST", "/connect/join") => {
                let fields = payload(request, Purpose::Json)?;
                self.connect_join(pid, uid, &fields).await
            }
            ("POST", "/connect/send") => self.connect_send(pid, uid, request).await,
            ("GET", "/connect/status") => self.connect_status(pid, uid).await,
            ("GET", "/connect/claim") => self.connect_claim(pid, uid).await,
            ("POST", "/connect/leave") => self.connect_leave(pid, uid).await,
            _ => self.route_messaging(pid, uid, request).await,
        }
    }

    async fn route_messaging(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/whoami") => self.whoami(pid, uid).await,
            ("GET", "/agents") => self.agents(pid, uid, &request.query).await,
            ("POST", "/attachments/fetch") => self.fetch_attachment(pid, uid, &request.query).await,
            ("GET", "/messages") => self.read_message(pid, uid, &request.query).await,
            ("POST", "/messages/consume") => {
                let fields = payload(request, Purpose::Json)?;
                self.consume_message(pid, uid, &Value::Object(fields)).await
            }
            ("POST", "/send") => self.send_route(pid, uid, request).await,
            ("POST" | "GET", "/owner/questions") => {
                self.owner_question(pid, uid, request, false).await
            }
            ("POST" | "GET", "/connect/owner/questions") => {
                self.owner_question(pid, uid, request, true).await
            }
            ("POST", "/delegation/withdraw") => {
                self.withdraw_delegation_route(pid, uid, &request.query)
                    .await
            }
            ("POST", "/delegation/redeem") => {
                self.redeem_delegation_route(pid, uid, &request.query).await
            }
            ("POST", "/credentials/lease") => self.lease_credential_route(pid, uid, request).await,
            ("POST", "/credentials/list") => self.list_credential_leases_route(pid, uid).await,
            ("POST", "/credentials/revoke") => {
                self.revoke_credential_lease_route(pid, uid, &request.query)
                    .await
            }
            ("POST", "/end") => self.end_route(pid, uid, request).await,
            _ => self.route_session_and_hooks(pid, uid, request).await,
        }
    }

    async fn end_route(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        // Keep the session proved by the kernel lookup. A second
        // caller lookup could lose attribution and serve as person.
        let (session, _, _) = self.authorize(pid, uid).await?;
        self.admit(&session.target.key())?;
        let fields = payload(request, Purpose::Json)?;
        let raw = Value::Object(fields);
        let approved_id =
            crate::relay::person_guard::redeem_agent_end_for_session(&self.core, &session, &raw)
                .await
                .map_err(|error| OutboundError::new(403, "end_refused", error.message))?;
        let name = raw["name"]
            .as_str()
            .ok_or_else(|| OutboundError::new(400, "invalid_end", "Name the agent to end."))?;
        crate::relay::usage::action(
            &self.core,
            crate::relay::usage::UsageEvent::started(
                crate::relay::usage::UsageOperation::AgentUnregister,
            ),
            self.core.end_spawned_agent_if_id(name, Some(&approved_id)),
        )
        .await
        .map_err(|error| OutboundError::new(403, "end_refused", error.message))?;
        Ok(json!({}))
    }

    async fn route_session_and_hooks(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        match (request.method.as_str(), request.path.as_str()) {
            ("POST", "/register") => self.register_route(pid, uid, request).await,
            ("POST", "/relink") => self.relink(pid, uid, request).await,
            ("POST", "/channels") => self.create_channel_route(pid, uid, request).await,
            ("POST" | "DELETE", "/channels/subscribe") => {
                self.channel_subscription(pid, uid, request).await
            }
            ("DELETE", "/register") => self.unregister(pid, uid).await,
            ("GET" | "PATCH", "/settings") => self.settings_route(pid, uid, request).await,
            ("POST", "/codex/stop-hook" | "/claude/attestation" | "/copilot/hook") => {
                self.hook_route(pid, uid, request).await
            }
            ("POST", "/antigravity/hook") => self.hook_route(pid, uid, request).await,
            ("POST", "/antigravity/wake") => self.hook_route(pid, uid, request).await,
            ("POST", "/copilot/mcp" | "/claude-chat/mcp") => {
                self.hook_route(pid, uid, request).await
            }
            ("POST", "/devin/acp") => self.hook_route(pid, uid, request).await,
            ("POST", "/turn-end/take" | "/turn-end/shown") => {
                self.turn_end_route(pid, uid, request).await
            }
            ("POST", "/claude/question") => self.question_route(pid, uid, request).await,
            _ => self.route_setup(pid, uid, request).await,
        }
    }

    async fn route_setup(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/setup/status") => {
                // The SessionStart hook only reads. Applying the agent-led
                // defaults here would turn automatic activation on, which is
                // the choice that hook exists so a person can avoid.
                if request.header(crate::relay::claude::session_hook::OBSERVE_HEADER)
                    == Some(crate::relay::claude::session_hook::OBSERVE_VALUE)
                {
                    self.observe_setup_status(pid, uid).await
                } else {
                    self.setup_route(pid, uid, "GET /setup/status", Map::new())
                        .await
                }
            }
            ("POST", "/setup/sign-in")
            | ("POST", "/setup/sharing")
            | ("POST", "/setup/auto-activate")
            | ("POST", "/setup/direct-delivery")
            | ("POST", "/webhooks")
            | ("DELETE", "/webhooks")
            | ("POST", "/integrations/subscribe")
            | ("DELETE", "/integrations/subscribe") => {
                let fields = payload(request, Purpose::Json)?;
                let route = format!("{} {}", request.method, request.path);
                self.setup_route(pid, uid, &route, fields).await
            }
            _ => self.boxed_mobile_handoff_route(pid, uid, request).await,
        }
    }

    /// [`Self::mobile_handoff_route`], built outside [`Self::handle`]'s poll
    /// frame and awaited boxed. Its permission long-poll is the deepest call
    /// under `handle`; built inline, its future's temporaries sat in that
    /// frame and took a test thread's 2 MiB stack past its end in debug
    /// builds.
    fn boxed_mobile_handoff_route<'a>(
        &'a self,
        pid: i32,
        uid: u32,
        request: &'a Request,
    ) -> futures_util::future::BoxFuture<'a, Result<Value, OutboundError>> {
        Box::pin(self.mobile_handoff_route(pid, uid, request))
    }
}
