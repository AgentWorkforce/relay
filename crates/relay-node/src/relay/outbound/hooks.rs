//! The session-socket routes Agent Relay's own agent hooks ask: the Codex
//! stop hook, native Copilot hooks and MCP transport, managed Devin ACP,
//! and Claude attestation.
use super::{payload, Outbound, OutboundError, Purpose, Request};
use serde_json::Value;

mod antigravity;
mod codex_stop;
mod copilot;
mod turn_end;

impl Outbound {
    pub(super) async fn hook_route(
        &self,
        pid: i32,
        uid: u32,
        request: &Request,
    ) -> Result<Value, OutboundError> {
        if let Some(account) = &self.core.plugins.account {
            if let Some(answer) = account.session_route(self, pid, uid, request) {
                return answer.await;
            }
        }
        if request.path == "/copilot/mcp" {
            return Err(OutboundError::new(
                409,
                "copilot_dispatch_unavailable",
                "This core does not provide the managed Copilot MCP transport.",
            ));
        }
        if request.path == "/claude-chat/mcp" {
            return Err(OutboundError::new(
                409,
                "claude_chat_native_unavailable",
                "This core does not provide the managed Claude Chat MCP transport.",
            ));
        }
        if request.path == "/devin/acp" {
            return Err(OutboundError::new(
                409,
                "devin_wake_unavailable",
                "This core does not provide the managed Devin ACP transport.",
            ));
        }
        if request.path == "/claude/attestation" {
            return Err(OutboundError::new(
                409,
                "attestation_unavailable",
                "This core does not sign Claude chat proofs.",
            ));
        }
        if request.path == "/antigravity/wake" {
            return self.antigravity_wake(pid, uid).await;
        }
        let fields = payload(request, Purpose::Json)?;
        if request.path == "/copilot/hook" {
            return self.copilot_hook(pid, uid, &fields).await;
        }
        if request.path == "/antigravity/hook" {
            return self.antigravity_hook(pid, uid, &fields).await;
        }
        self.codex_stop_hook(pid, uid, &fields).await
    }
}

#[cfg(test)]
mod devin_acp_tests;

#[cfg(test)]
mod claude_chat_mcp_tests;
