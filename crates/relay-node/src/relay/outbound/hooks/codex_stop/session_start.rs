//! Codex `SessionStart` hook handling: discovery, registration wait, and preamble assembly.

use super::{Outbound, OutboundError, JOIN_POLL, SESSION_START};
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{SessionKind, Target};
use serde_json::{json, Value};

type CodexIdentity = (String, String, String);

impl Outbound {
    /// Agent Relay's Codex hook at SessionStart: the session's Agent Relay
    /// preamble as `additionalContext`, which Codex adds to the session once
    /// as it starts (and again after a resume, clear or compaction, when the
    /// earlier context is gone), never on every prompt. A verified chat
    /// eligible for manual self-registration receives join guidance even when
    /// automatic activation is off; the context does not register it. With
    /// no turn id at SessionStart, only a trusted
    /// Codex writer holding this thread alone can authorize its context.
    ///
    /// A session starts before the core's next pass would put it on the
    /// relay, so for one that activation admits the pass runs now, and the
    /// answer waits briefly for its name. `cwd` is the folder Codex names in
    /// the hook's input, which activation checks when the directory does
    /// not know the thread yet. Its waits for a registration end at
    /// `deadline`, [`super::JOIN_WAIT`] after the request arrived. After a
    /// compaction (`compacted`) the context also
    /// restores how to reply (`hosted_mcp::codex_compaction_rule`).
    pub(super) async fn codex_session_start(
        &self,
        pid: i32,
        thread: String,
        cwd: Option<String>,
        compacted: bool,
        inbox: &crate::relay::codex::stop_hook::StopHookInbox,
        deadline: tokio::time::Instant,
    ) -> Result<Value, OutboundError> {
        let Some(session) = self.resolve_codex_start_session(pid, thread, cwd).await? else {
            return Ok(json!({}));
        };
        let Some(commands) = self.codex_socket_commands(&session.target) else {
            return Ok(json!({}));
        };
        let Some((identity, spawn_pending)) = self
            .resolve_codex_start_identity(&session, inbox, deadline)
            .await
        else {
            return Ok(json!({}));
        };
        let server = crate::relay::hosted_mcp::server_for(&self.core.config);
        let text = match identity.as_ref() {
            // A spawned agent's registration pending: never the join advice
            // of a chat that is not on the relay, which it cannot follow.
            None if spawn_pending => crate::relay::hosted_mcp::codex_pending_preamble(&commands),
            identity => self.codex_identity_text(
                &session.target,
                &server,
                identity.map(|(name, address, link_address)| {
                    (name.as_str(), address.as_str(), link_address.as_str())
                }),
                &commands,
            ),
        };
        // An agent spawned here keeps its socket commands: the MCP may
        // refuse it as an unsynced chat. Any other chat is told the route
        // its MCP access leaves it (`Core::relay_mcp_access`).
        let text = crate::relay::hosted_mcp::with_codex_compaction_rule(
            text,
            compacted && !spawn_pending && !self.core.is_spawned(&session.target),
            cfg!(windows),
            self.core.relay_mcp_access(&session.target),
            &server,
        );
        let mut answer = json!({"hookSpecificOutput": {
            "hookEventName": SESSION_START,
            "additionalContext": text,
        }});
        // Only the helper's receipt acknowledgement spends the fallback.
        // A timeout or unreadable reply must leave later tool hooks able
        // to supply identity. Resume/compaction still gets fresh context.
        answer["relayIdentityReceipt"] = json!(match identity.as_ref() {
            Some((_, address, _)) =>
                inbox.startup_identity_receipt(&session.target.id, address, pid),
            None => inbox.startup_join_receipt(&session.target.id, pid),
        });
        Ok(answer)
    }

    async fn resolve_codex_start_session(
        &self,
        pid: i32,
        thread: String,
        cwd: Option<String>,
    ) -> Result<Option<DiscoveredSession>, OutboundError> {
        let directory = self.core.plugins.sessions.clone();
        let trusted_host =
            tokio::task::spawn_blocking(move || directory.trusted_codex_discovery_signal(pid))
                .await
                .unwrap_or(false);
        if trusted_host {
            self.core.request_codex_discovery();
        }
        let directory = self.core.plugins.sessions.clone();
        let session = tokio::task::spawn_blocking(move || {
            if !directory.holds_codex_thread(pid, &thread) {
                return None;
            }
            let target = Target::new(SessionKind::Codex, thread);
            // The session as the directory names it (its folder decides
            // whether activation admits it), else the thread alone.
            Some(match directory.caller(pid) {
                Ok(session) if session.target == target && session.directory.is_some() => session,
                _ => DiscoveredSession {
                    target,
                    title: "Codex session".into(),
                    directory: cwd,
                    updated_at_ms: None,
                    host: None,
                    live: true,
                    holder: None,
                },
            })
        })
        .await
        .ok()
        .flatten();
        // A multiplexing host can request discovery without proving which
        // chat will receive this response. Return no identity or context.
        match session {
            Some(session) => Ok(Some(session)),
            None if trusted_host => Ok(None),
            None => Err(OutboundError::not_a_session()),
        }
    }

    async fn resolve_codex_start_identity(
        &self,
        session: &DiscoveredSession,
        inbox: &crate::relay::codex::stop_hook::StopHookInbox,
        deadline: tokio::time::Instant,
    ) -> Option<(Option<CodexIdentity>, bool)> {
        // Its one current name, as `GET /whoami` and its sends use: the
        // alias once the session renamed itself.
        if let Some(identity) = self.codex_registered_identity(&session.target) {
            return Some((Some(identity), false));
        }
        if self.core.spawning_targets().contains(&session.target) {
            // A thread a spawn here started is that spawn's agent: it waits
            // for the spawn's registration, never one of its own.
            let identity = tokio::time::timeout_at(
                deadline,
                self.core.saved_spawn_registration(&session.target),
            )
            .await
            .ok()
            .flatten()
            .and_then(|_| self.codex_registered_identity(&session.target));
            return Some((identity, true));
        }
        if !self.setup.auto_activates(session).await {
            if self.core.workspace().is_none()
                || !self.core.allows_self_registration()
                || !inbox.is_ready()
            {
                return None;
            }
            return Some((None, false));
        }
        // The pass that puts it on the relay, now rather than at the
        // next poll. It goes on by itself if the answer stops waiting.
        let core = self.core.clone();
        tokio::spawn(async move { core.activate_new_sessions().await });
        let mut identity = None;
        while identity.is_none() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(JOIN_POLL).await;
            identity = self.codex_registered_identity(&session.target);
        }
        Some((identity, false))
    }
}
