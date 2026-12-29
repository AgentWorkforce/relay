//! The route Agent Relay's Codex hook asks (`codex::stop_hook`):
//!
//! ```text
//! POST /codex/stop-hook   {"session_id", "turn_id", "hook_event_name", "stop_hook_active",
//!                          "codex_home"}
//! ```
//!
//! `codex_home` is the hook's own `CODEX_HOME`, absent for the default
//! home. It picks that home's hook inbox (`codex::stop_hook::HomeHooks`); a
//! home that is not watched and shared is refused, and a message is handed
//! over only to a thread proven in the home the call names.
//!
//! At SessionStart it answers with the session's Agent Relay preamble
//! (`hosted_mcp::codex_preamble`); after a tool call and at a stop, with the
//! next relayed message for the running turn.

use super::{Outbound, OutboundError};
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{SessionKind, Target};
use serde_json::{json, Map, Value};
use std::time::Duration;

/// The Codex hook event that starts a session (startup, resume, clear,
/// compact or fork), as Codex names it in the hook's input.
const SESSION_START: &str = "SessionStart";

/// How long, from the request's arrival, a starting session that the core
/// is putting on the relay by itself waits for its registration, so the
/// preamble can name it: the hook client's SessionStart wait
/// (`cli::SESSION_START_TIMEOUT`, itself within Codex's hook limit) less
/// [`ANSWER_MARGIN`].
const JOIN_WAIT: Duration = join_wait(crate::relay::cli::SESSION_START_TIMEOUT);

/// Time kept back from the hook client's wait for answering once the wait
/// for a registration ends.
const ANSWER_MARGIN: Duration = Duration::from_secs(3);

/// [`JOIN_WAIT`] for a hook client that waits `client`.
const fn join_wait(client: Duration) -> Duration {
    client.saturating_sub(ANSWER_MARGIN)
}

/// The SessionStart source Codex names after compacting a thread.
const COMPACT_SOURCE: &str = "compact";

/// How often that wait looks again.
const JOIN_POLL: Duration = Duration::from_millis(250);

#[cfg(test)]
#[path = "codex_stop/affinity.rs"]
mod affinity;

#[cfg(test)]
#[path = "codex_stop/homes.rs"]
mod homes;

/// Repeat the manual MCP join route after a verified tool call if the
/// SessionStart context was missed. This does not register the chat.
fn joining_context(socket: &std::path::Path, server: &str) -> Option<Value> {
    let commands = crate::relay::hosted_mcp::CodexSocketCommands::for_probe(
        &super::super::fetch::probe_executable()?,
        socket,
    )?;
    Some(json!({"hookSpecificOutput": {
        "hookEventName": "PostToolUse",
        "additionalContext": crate::relay::hosted_mcp::codex_preamble_for(server, None, &commands)
    }}))
}

/// How long the question hook may take in all, from the request's
/// arrival: the hook client's own wait (`cli::QUESTION_HOOK_WAIT`).
const QUESTION_BUDGET: std::time::Duration = crate::relay::cli::QUESTION_HOOK_WAIT;

/// Time kept back for answering once the question was sent.
const QUESTION_MARGIN: std::time::Duration = std::time::Duration::from_secs(3);

/// Codex's PreToolUse answer for the question hook: refused with `reason`
/// once the question went to the inbox, so Codex tells the model instead
/// of showing the dialog; otherwise `{}`, which lets the tool run and the
/// dialog show (Codex 0.154, `hooks/src/events/pre_tool_use.rs`).
fn question_hook_answer(reason: Option<&str>) -> Value {
    match reason {
        Some(reason) => json!({"hookSpecificOutput": {
            "hookEventName": crate::relay::codex::stop_hook::QUESTION_EVENT,
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }}),
        None => json!({}),
    }
}

#[cfg(test)]
mod question_hook_tests {
    use super::*;

    #[test]
    fn only_a_sent_question_refuses_the_tool() {
        assert_eq!(question_hook_answer(None), json!({}));
        assert_eq!(
            question_hook_answer(Some("Sent to @triage.")),
            json!({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                "permissionDecision": "deny", "permissionDecisionReason": "Sent to @triage."}})
        );
    }
}

impl Outbound {
    /// Agent Relay's Codex hook (`codex::stop_hook`), from a Codex turn after
    /// a tool call (PostToolUse) or as it ends (Stop): the next relayed
    /// message waiting for that turn (`codex::turn_hook`), or at a stop for
    /// that thread's Conductor chat, else a recap of those delivered while
    /// the chat was idle, else `{}`. A hook must match the active turn in
    /// the requested thread's rollout held by its trusted Codex writer. A
    /// hook for a thread with nothing waiting is answered before the slower
    /// check, so a tool call is not held up.
    pub(super) async fn codex_stop_hook(
        &self,
        pid: i32,
        uid: u32,
        fields: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        use crate::relay::codex::turn_hook::HookEvent;
        if uid != self.uid {
            return Err(OutboundError::not_this_user());
        }
        let Some(default_inbox) = self.core.plugins.codex_stop_hook.clone() else {
            return Ok(json!({}));
        };
        let inbox = self.codex_hook_inbox(default_inbox, fields)?;
        let thread = fields
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_lowercase)
            .filter(|thread| crate::relay::store::is_uuid(thread))
            .ok_or_else(|| {
                OutboundError::new(
                    400,
                    "invalid_session_id",
                    "session_id must be a Codex thread id.",
                )
            })?;
        let event_name = fields.get("hook_event_name").and_then(Value::as_str);
        if event_name == Some("RelayIdentityReceipt") {
            let confirmed = fields
                .get("receipt")
                .and_then(Value::as_str)
                .is_some_and(|receipt| inbox.acknowledge_startup_identity(&thread, pid, receipt));
            return if confirmed {
                Ok(json!({}))
            } else {
                Err(OutboundError::not_a_session())
            };
        }
        if event_name == Some(SESSION_START) {
            let cwd = fields
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|cwd| std::path::Path::new(cwd).is_absolute())
                .map(str::to_string);
            let compacted = fields.get("source").and_then(Value::as_str) == Some(COMPACT_SOURCE);
            // The registration wait runs from here, the home proof included.
            let deadline = tokio::time::Instant::now() + JOIN_WAIT;
            if !self.codex_hook_home_allows(&inbox, &thread, true).await {
                return Err(OutboundError::not_a_session());
            }
            return self
                .codex_session_start(pid, thread, cwd, compacted, &inbox, deadline)
                .await;
        }
        if event_name == Some(crate::relay::codex::stop_hook::QUESTION_EVENT) {
            // The question's budget runs from here, the home proof included.
            let arrived = std::time::Instant::now();
            if !self.codex_hook_home_allows(&inbox, &thread, false).await {
                return Err(OutboundError::not_a_session());
            }
            return self
                .codex_question_hook_within(pid, thread, fields, QUESTION_BUDGET, arrived)
                .await;
        }
        let Some(event) = HookEvent::named(event_name) else {
            return Ok(json!({}));
        };
        let target = crate::relay::store::Target::new(SessionKind::Codex, thread.clone());
        let automatic = self.core.store.read(|s| s.auto_activate == Some(true));
        let identity = self.core.store.read(|s| {
            s.registration_for(&target).map(|r| {
                (
                    r.display_name().to_string(),
                    r.current_address(&self.core.machine_prefix),
                    r.link_address(&self.core.machine_prefix),
                )
            })
        });
        let refresh = automatic && identity.is_none() && inbox.needs_discovery_refresh(&thread);
        let server = crate::relay::hosted_mcp::server_for(&self.core.config);
        let guidance = if event == HookEvent::PostToolUse {
            identity
                .as_ref()
                .filter(|(_, address, _)| inbox.needs_registered_identity(&thread, address))
                .and_then(|(name, address, link_address)| {
                    let commands = self.codex_socket_commands(&target)?;
                    Some(json!({"hookSpecificOutput":{"hookEventName":"PostToolUse",
                    "additionalContext": self.codex_identity_text(
                        &target, &server, Some((name, address, link_address)), &commands)}}))
                })
        } else {
            None
        };
        let guidance = guidance.or_else(|| {
            (event == HookEvent::PostToolUse
                && identity.is_none()
                && inbox.is_ready()
                && self.core.workspace().is_some()
                && self.core.allows_self_registration()
                && self
                    .core
                    .store
                    .read(|store| store.registration_for(&target).is_none())
                && inbox.needs_registration_guidance(&thread))
            .then(|| {
                self.core
                    .plugins
                    .relay_send
                    .as_ref()
                    .and_then(|send| joining_context(&send.socket, &server))
            })
            .flatten()
        });
        if event == HookEvent::PostToolUse
            && !inbox.turns().has_offered(&thread)
            && guidance.is_none()
            && !refresh
        {
            return Ok(json!({}));
        }
        let stop_hook_active = fields
            .get("stop_hook_active")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let turn = fields
            .get("turn_id")
            .and_then(Value::as_str)
            .filter(|turn| !turn.is_empty())
            .ok_or_else(|| OutboundError::not_a_session())?
            .to_string();
        let directory = self.core.plugins.sessions.clone();
        let injector = self.core.plugins.injector.clone();
        let core = self.core.clone();
        tokio::task::spawn_blocking(move || {
            // Only a thread proven in the home whose inbox this is: a claim
            // one home's hook takes never settles another home's message.
            if directory.codex_hook_home(&thread) != Some(inbox.home().map(Into::into))
                || !directory.codex_hook_turn_matches(pid, &thread, &turn)
            {
                return Err(OutboundError::not_a_session());
            }
            let _permit = core
                .incumbent_target_admission(&target)
                .map_err(Self::held)?;
            if refresh && inbox.take_discovery_refresh(&thread) {
                core.request_codex_discovery();
            }
            if event == HookEvent::PostToolUse {
                let mut answer = inbox.turns().answer(&thread, event);
                if let Some(guidance) = guidance {
                    let take = match identity.as_ref() {
                        Some((_, address, _)) => inbox.take_registered_identity(&thread, address),
                        None => inbox.take_registration_guidance(&thread),
                    };
                    if take {
                        if let Some(text) = answer
                            .pointer("/hookSpecificOutput/additionalContext")
                            .and_then(Value::as_str)
                        {
                            let mut combined = guidance;
                            if let Some(context) =
                                combined.pointer_mut("/hookSpecificOutput/additionalContext")
                            {
                                *context = json!(format!(
                                    "{}\n\n{text}",
                                    context.as_str().unwrap_or_default()
                                ));
                            }
                            answer = combined;
                        } else {
                            answer = guidance;
                        }
                    }
                }
                return Ok(answer);
            }
            let shown = !turn.is_empty() && !injector.relay_started_turn(&target, &turn);
            let conductor = inbox.answer(
                &thread,
                stop_hook_active,
                shown,
                &|message_ref| injector.codex_recorded(&target, message_ref),
                &|message_ref| injector.final_answer(&target, message_ref),
            );
            let answer = if conductor != json!({}) {
                conductor
            } else {
                inbox.turns().answer(&thread, event)
            };
            // The build's turn-end advisory (`TurnEndAdvisories`), once, on
            // a Stop that is not already continuing from a stop hook's block
            // and whose turn the person sees. The hook has no write
            // callback, so it is acknowledged as the answer is built.
            if stop_hook_active || !shown {
                return Ok(answer);
            }
            match core.take_turn_end_advisory(&target) {
                Some(advisory) => {
                    let merged = crate::relay::turn_end_advisories::merge_stop(
                        answer.clone(),
                        &advisory.text,
                    );
                    if merged != answer {
                        core.turn_end_advisory_shown(&target, &advisory.ids);
                    }
                    Ok(merged)
                }
                None => Ok(answer),
            }
        })
        .await
        .unwrap_or_else(|_| Ok(json!({})))
    }

    /// Agent Relay's Codex hook at PreToolUse, which `hooks.json` runs for
    /// `request_user_input` and 0.180's `request_user_input_async` alone: with question escalation on, the question
    /// goes to the question inbox and the tool call is refused with the
    /// reason, so the session keeps working and the answer arrives as a
    /// message. Only the thread's running turn, held by the trusted Codex
    /// writer that called, is answered. Anything else (another tool, a
    /// session not on the relay, escalation off, input that does not parse,
    /// a question not sent within `question::ROUTE_LIMIT`) answers `{}`, and
    /// Codex shows the question as usual. The question may take `budget`
    /// in all from the request's arrival (`arrived`).
    async fn codex_question_hook_within(
        &self,
        pid: i32,
        thread: String,
        fields: &Map<String, Value>,
        budget: std::time::Duration,
        arrived: std::time::Instant,
    ) -> Result<Value, OutboundError> {
        use crate::relay::codex::stop_hook::QUESTION_TOOLS;
        if !fields
            .get("tool_name")
            .and_then(Value::as_str)
            .is_some_and(|tool| QUESTION_TOOLS.contains(&tool))
        {
            return Ok(json!({}));
        }
        let Some(input) = fields.get("tool_input").filter(|input| input.is_object()) else {
            return Ok(json!({}));
        };
        // Off costs nothing: no caller check, no lookup, nothing sent.
        if !self.core.store.read(crate::relay::question::settings::on) {
            return Ok(json!({}));
        }
        let turn = fields
            .get("turn_id")
            .and_then(Value::as_str)
            .filter(|turn| !turn.is_empty())
            .ok_or_else(|| OutboundError::not_a_session())?
            .to_string();
        let directory = self.core.plugins.sessions.clone();
        let caller = thread.clone();
        let matches = tokio::task::spawn_blocking(move || {
            directory.codex_hook_turn_matches(pid, &caller, &turn)
        })
        .await
        .unwrap_or(false);
        if !matches {
            return Err(OutboundError::not_a_session());
        }
        let target = Target::new(SessionKind::Codex, thread);
        let Some(registration) = self
            .core
            .store
            .read(|store| store.registration_for(&target).cloned())
        else {
            return Ok(json!({}));
        };
        // The caller check took part of the time the hook client waits: a
        // question that might not be sent before it gives up is not sent,
        // so Codex never shows a dialog for a question the core also sends.
        if arrived.elapsed() + crate::relay::question::ROUTE_LIMIT + QUESTION_MARGIN > budget {
            return Ok(json!({}));
        }
        let cwd = fields
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let reason = self
            .core
            .escalate_codex_hook_question(&registration, input, cwd)
            .await;
        Ok(question_hook_answer(reason.as_deref()))
    }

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
    /// `deadline`, [`JOIN_WAIT`] after the request arrived. After a
    /// compaction (`compacted`) the context also
    /// restores how to reply (`hosted_mcp::codex_compaction_rule`).
    async fn codex_session_start(
        &self,
        pid: i32,
        thread: String,
        cwd: Option<String>,
        compacted: bool,
        inbox: &crate::relay::codex::stop_hook::StopHookInbox,
        deadline: tokio::time::Instant,
    ) -> Result<Value, OutboundError> {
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
        let Some(session) = session else {
            return if trusted_host {
                Ok(json!({}))
            } else {
                Err(OutboundError::not_a_session())
            };
        };
        let Some(commands) = self.codex_socket_commands(&session.target) else {
            return Ok(json!({}));
        };
        // Its one current name, as `GET /whoami` and its sends use: the
        // alias once the session renamed itself.
        let registered = || {
            self.core.store.read(|store| {
                store.registration_for(&session.target).map(|r| {
                    (
                        r.display_name().to_string(),
                        r.current_address(&self.core.machine_prefix),
                        r.link_address(&self.core.machine_prefix),
                    )
                })
            })
        };
        let mut identity = registered();
        // Whether a spawn here started this session: if the wait for the
        // spawn's registration ends first, it is pending, not absent.
        let mut spawn_pending = false;
        if identity.is_none() && self.core.spawning_targets().contains(&session.target) {
            spawn_pending = true;
            // A thread a spawn here started is that spawn's agent: it waits
            // for the spawn's registration, never one of its own.
            identity = tokio::time::timeout_at(
                deadline,
                self.core.saved_spawn_registration(&session.target),
            )
            .await
            .ok()
            .flatten()
            .and(registered());
        } else if identity.is_none() {
            if !self.setup.auto_activates(&session).await {
                if self.core.workspace().is_none()
                    || !self.core.allows_self_registration()
                    || !inbox.is_ready()
                {
                    return Ok(json!({}));
                }
            } else {
                // The pass that puts it on the relay, now rather than at the
                // next poll. It goes on by itself if the answer stops waiting.
                let core = self.core.clone();
                tokio::spawn(async move { core.activate_new_sessions().await });
                while identity.is_none() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(JOIN_POLL).await;
                    identity = registered();
                }
            }
        }
        let text = match identity.as_ref() {
            // A spawned agent's registration pending: never the join advice
            // of a chat that is not on the relay, which it cannot follow.
            None if spawn_pending => crate::relay::hosted_mcp::codex_pending_preamble(&commands),
            identity => self.codex_identity_text(
                &session.target,
                &crate::relay::hosted_mcp::server_for(&self.core.config),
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
            &crate::relay::hosted_mcp::server_for(&self.core.config),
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

    /// The hook inbox of the Codex home a hook call names in `codex_home`
    /// (the hook's own `CODEX_HOME`): the default home's when it names
    /// none. A home that is not watched and shared, or a name that is not
    /// an absolute path, is refused. The name is the call's own claim:
    /// nothing is handed over until the thread is proven in that home.
    fn codex_hook_inbox(
        &self,
        default: std::sync::Arc<crate::relay::codex::stop_hook::StopHookInbox>,
        fields: &Map<String, Value>,
    ) -> Result<std::sync::Arc<crate::relay::codex::stop_hook::StopHookInbox>, OutboundError> {
        let claim = match fields.get("codex_home") {
            None | Some(Value::Null) => None,
            Some(Value::String(home)) if home.is_empty() => None,
            Some(Value::String(home)) => Some(std::path::PathBuf::from(home)),
            Some(_) => {
                return Err(OutboundError::new(
                    400,
                    "invalid_codex_home",
                    "codex_home must be a Codex home's path.",
                ))
            }
        };
        match (&self.core.plugins.codex_home_hooks, claim) {
            (_, None) => Ok(default),
            (Some(homes), Some(claim)) => homes
                .for_claim(Some(&claim))
                .ok_or_else(|| OutboundError::not_a_session()),
            // A core that manages one Codex home alone has one inbox: every
            // hook, which now always names its home, is answered from it,
            // as before homes were named. The thread proof still applies.
            (None, Some(_)) => Ok(default),
        }
    }

    /// Whether `thread` is proven in the home whose inbox a hook call chose.
    /// At SessionStart (`starting`), a thread no catalog holds yet and no
    /// home ever proved (`codex_hook_thread_is_new`: a new session) is
    /// allowed in any home it names; a thread in the default home's catalog,
    /// one proven in another home, or one that cannot be proven, is not.
    async fn codex_hook_home_allows(
        &self,
        inbox: &crate::relay::codex::stop_hook::StopHookInbox,
        thread: &str,
        starting: bool,
    ) -> bool {
        let directory = self.core.plugins.sessions.clone();
        let thread = thread.to_string();
        let named = inbox.home().is_some();
        let proven = tokio::task::spawn_blocking(move || {
            let proven = directory.codex_hook_home(&thread);
            // The default home is also where a thread no catalog holds yet
            // is proven: only a new session may name another home then.
            let new = starting
                && named
                && proven == Some(None)
                && directory.codex_hook_thread_is_new(&thread);
            (proven, new)
        })
        .await
        .ok();
        match (proven, inbox.home()) {
            (Some((Some(proven), _)), home) if proven.as_deref() == home => true,
            (Some((_, new)), _) => new,
            (None, _) => false,
        }
    }

    /// What the Codex session `target` is told about itself: an agent
    /// spawned here gets its own text (`codex_spawned_preamble`), and a
    /// registered chat without the MCP tools only its socket commands
    /// (`codex_socket_only_preamble`).
    fn codex_identity_text(
        &self,
        target: &Target,
        server: &str,
        identity: Option<(&str, &str, &str)>,
        commands: &crate::relay::hosted_mcp::CodexSocketCommands,
    ) -> String {
        use crate::relay::hosted_mcp::{
            codex_preamble_for, codex_socket_only_preamble, codex_spawned_preamble, McpAccess,
        };
        match identity {
            Some(identity) if self.core.is_spawned(target) => {
                codex_spawned_preamble(identity, commands)
            }
            Some(identity) if self.core.relay_mcp_access(target) == McpAccess::SocketOnly => {
                codex_socket_only_preamble(identity, commands)
            }
            identity => codex_preamble_for(server, identity, commands),
        }
    }

    /// The probe commands on this core's serving session socket, naming the
    /// space-free link to the probe while the core keeps one (`probe_alias`).
    fn codex_socket_commands(
        &self,
        target: &Target,
    ) -> Option<crate::relay::hosted_mcp::CodexSocketCommands> {
        let socket = self.core.plugins.relay_send.as_ref()?.serving.get()?;
        crate::relay::hosted_mcp::CodexSocketCommands::for_probe_with_membership(
            &super::super::fetch::probe_executable()?,
            &socket,
            self.core.owner_questions_via_connect(target),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::{
        codex::stop_hook::StopHookInbox,
        daemon::{Config, Core, Plugins},
        delivery::DeliveryTiming,
        outbound::{Outbound, RelaySend, ServingPath},
        paths::CorePaths,
        push::PushTiming,
        sessions::{DiscoveredSession, SessionDirectory},
        setup::DirectDelivery,
        workspace::{Secret, Workspace},
    };
    use std::{collections::BTreeMap, sync::Arc, time::Duration};

    const THREAD: &str = "550e8400-e29b-41d4-a716-446655440000";
    struct Sessions;
    impl SessionDirectory for Sessions {
        fn sessions(&self) -> Vec<DiscoveredSession> {
            Vec::new()
        }
        fn holds_codex_thread(&self, pid: i32, thread: &str) -> bool {
            pid == 42 && thread == THREAD
        }
        fn codex_hook_turn_matches(&self, pid: i32, thread: &str, turn: &str) -> bool {
            if turn == "question-turn-slow" {
                std::thread::sleep(std::time::Duration::from_millis(400));
                return self.holds_codex_thread(pid, thread);
            }
            if turn.starts_with("question-turn") {
                QUESTION_CHECKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return self.holds_codex_thread(pid, thread) && turn == "question-turn";
            }
            self.holds_codex_thread(pid, thread) && turn == "fixture-turn"
        }
    }

    /// How many times the question hook asked the directory about a turn.
    static QUESTION_CHECKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    struct Direct;
    impl DirectDelivery for Direct {
        fn delivers_directly(&self) -> bool {
            true
        }
        fn managed_value(&self) -> Option<String> {
            None
        }
        fn user_choice(&self) -> Option<String> {
            None
        }
        fn set_direct_delivery(&self, _: bool) -> Result<(), String> {
            Ok(())
        }
    }
    fn fixture() -> (tempfile::TempDir, Outbound, Arc<StopHookInbox>) {
        fixture_with(None)
    }

    fn fixture_with(
        turn_end_advisories: Option<Arc<dyn crate::relay::daemon::TurnEndAdvisories>>,
    ) -> (tempfile::TempDir, Outbound, Arc<StopHookInbox>) {
        fixture_in(turn_end_advisories, None)
    }

    /// The fixture as a packaged Desktop profile build named `profile`
    /// would run it: its own app data folder and core socket.
    fn fixture_in(
        turn_end_advisories: Option<Arc<dyn crate::relay::daemon::TurnEndAdvisories>>,
        profile: Option<&str>,
    ) -> (tempfile::TempDir, Outbound, Arc<StopHookInbox>) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().to_path_buf();
        let (socket, data) = match profile {
            Some(profile) => (
                format!("core.com.agentrelay.desktop.{profile}.sock"),
                format!("com.agentrelay.desktop.{profile}"),
            ),
            None => ("core.sock".to_string(), "data".to_string()),
        };
        let config = Config {
            paths: CorePaths::for_socket(home.join(socket)).unwrap(),
            home: home.clone(),
            app_data_dir: home.join(data),
            env: BTreeMap::new(),
            version: "test".into(),
            host_name: "Test Desk".into(),
            rediscover_every: Duration::from_secs(3600),
            push_timing: PushTiming::default(),
            delivery_timing: DeliveryTiming::default(),
        };
        let inbox = Arc::new(StopHookInbox::with_turns(
            crate::relay::codex::turn_hook::TurnInbox::open(home.join("turns.json")),
        ));
        inbox.set_ready(true);
        let direct = Arc::new(Direct);
        let plugins = Plugins {
            sessions: Arc::new(Sessions),
            codex_stop_hook: Some(inbox.clone()),
            turn_end_advisories,
            relay_send: Some(RelaySend {
                socket: home.join("relay.sock"),
                pointer: home.join("pointer"),
                direct_delivery: direct.clone(),
                serving: ServingPath::default(),
                agent_led_defaults_at_start: false,
            }),
            ..Plugins::default()
        };
        let (core, _) = Core::with_plugins(config, plugins);
        *core.workspace.lock().unwrap() = Some(Workspace {
            key: Secret::new("rk_live_fixture"),
            base_url: "https://cast.test".into(),
            workspace_id: Some("workspace".into()),
            source: crate::relay::workspace::WorkspaceSource::Cloud,
            control_url: None,
            gate_url: None,
        });
        (temp, Outbound::new(core, direct), inbox)
    }
    fn fields() -> Map<String, Value> {
        json!({"session_id": THREAD, "hook_event_name":"PostToolUse", "turn_id":"fixture-turn"})
            .as_object()
            .unwrap()
            .clone()
    }

    fn stop(active: bool) -> Map<String, Value> {
        json!({"session_id": THREAD, "hook_event_name": "Stop", "turn_id": "fixture-turn",
            "stop_hook_active": active})
        .as_object()
        .unwrap()
        .clone()
    }

    #[tokio::test]
    async fn a_stop_carries_the_turn_end_advisory_once() {
        use crate::relay::turn_end_advisories::fake::Queue;
        let target = Target::new(SessionKind::Codex, THREAD);
        let queue = Arc::new(Queue::with(
            target.clone(),
            " Heads up: @b edits auth.rs. ",
            &["a1", "a2"],
        ));
        let (_temp, outbound, _) = fixture_with(Some(queue.clone()));
        // A stop already continuing from a stop hook's block takes nothing.
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &stop(true))
                .await
                .unwrap(),
            json!({})
        );
        assert!(queue.taken.lock().unwrap().is_empty());
        assert!(queue.shown().is_empty());
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &stop(false))
                .await
                .unwrap(),
            json!({"decision": "block", "reason": "Heads up: @b edits auth.rs."})
        );
        assert_eq!(
            queue.shown(),
            vec![(target, vec!["a1".to_string(), "a2".to_string()])]
        );
        // The next stop has nothing left to carry.
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &stop(false))
                .await
                .unwrap(),
            json!({})
        );
        assert_eq!(queue.shown().len(), 1);
        // A tool call never takes it.
        let (_temp, outbound, _) = fixture_with(Some(queue.clone()));
        let taken = queue.taken.lock().unwrap().len();
        let _ = outbound.codex_stop_hook(42, outbound.uid, &fields()).await;
        assert_eq!(queue.taken.lock().unwrap().len(), taken);
    }

    #[tokio::test]
    async fn without_the_plugin_a_quiet_stop_says_nothing() {
        let (_temp, outbound, _) = fixture();
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &stop(false))
                .await
                .unwrap(),
            json!({})
        );
    }

    #[tokio::test]
    async fn manual_eligible_codex_gets_mcp_join_guidance_at_session_start() {
        let (_temp, outbound, inbox) = fixture();
        let send = outbound.core.plugins.relay_send.as_ref().unwrap();
        send.serving.set(Some(send.socket.clone()));
        let start = json!({"session_id": THREAD, "hook_event_name": "SessionStart"});
        assert!(outbound
            .codex_stop_hook(99, outbound.uid, start.as_object().unwrap())
            .await
            .is_err());
        let answer = outbound
            .codex_stop_hook(42, outbound.uid, start.as_object().unwrap())
            .await
            .unwrap();
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("MCP join_relay with no arguments"));
        assert!(!context.contains("register --socket"));
        assert!(!context.contains("ask-owner-question --socket"));
        assert!(!context.contains("get-owner-question --socket"));
        let receipt = answer["relayIdentityReceipt"].as_str().unwrap();
        assert!(inbox.needs_registration_guidance(THREAD));
        let ack = json!({"session_id": THREAD, "hook_event_name": "RelayIdentityReceipt", "receipt": receipt});
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, ack.as_object().unwrap())
                .await
                .unwrap(),
            json!({})
        );
        assert!(!inbox.needs_registration_guidance(THREAD));
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &fields())
                .await
                .unwrap(),
            json!({})
        );
        assert!(outbound
            .core
            .store
            .read(|store| store.registrations.is_empty()));
    }

    /// cs#30: the core's wait for a registration ends with time left for
    /// the hook client to get the answer within its own SessionStart wait,
    /// which is within Codex's hook limit. Other platforms keep five seconds.
    #[test]
    fn the_join_wait_leaves_the_hook_client_time_to_answer() {
        use crate::relay::cli::{hook_start_margin, session_start_timeout};
        let limit = Duration::from_secs(crate::relay::codex::stop_hook::HOOK_TIMEOUT_SECS);
        for windows in [true, false] {
            let client = session_start_timeout(windows);
            let wait = join_wait(client);
            assert!(!wait.is_zero(), "windows={windows}");
            assert!(wait + ANSWER_MARGIN <= client, "windows={windows}");
            assert!(
                hook_start_margin(windows) + wait + ANSWER_MARGIN <= limit,
                "windows={windows}"
            );
        }
        assert_eq!(
            join_wait(session_start_timeout(true)),
            Duration::from_secs(3)
        );
        assert_eq!(
            join_wait(session_start_timeout(false)),
            Duration::from_secs(5)
        );
        assert_eq!(
            JOIN_WAIT,
            join_wait(crate::relay::cli::SESSION_START_TIMEOUT)
        );
    }

    /// cs#30: a SessionStart after a compaction gets the same context as a
    /// startup, plus, on Windows only, the rule to reply through the MCP.
    #[tokio::test]
    async fn a_compaction_session_start_restores_the_reply_guidance() {
        let (_temp, outbound, _) = fixture();
        let send = outbound.core.plugins.relay_send.as_ref().unwrap();
        send.serving.set(Some(send.socket.clone()));
        let mut contexts = Vec::new();
        for source in ["startup", "compact"] {
            let start =
                json!({"session_id": THREAD, "hook_event_name": "SessionStart", "source": source});
            let answer = outbound
                .codex_stop_hook(42, outbound.uid, start.as_object().unwrap())
                .await
                .unwrap();
            contexts.push(
                answer["hookSpecificOutput"]["additionalContext"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let rule = crate::relay::hosted_mcp::CODEX_WINDOWS_COMPACTION_RULE;
        assert!(!contexts[0].contains(rule));
        if cfg!(windows) {
            assert_eq!(contexts[1], format!("{} {rule}", contexts[0]));
        } else {
            assert_eq!(contexts[1], contexts[0]);
        }
    }

    /// A packaged profile's Codex chats are told to use that profile's own
    /// MCP entry, before and after joining, compacted or not; the stock
    /// entry belongs to another build.
    #[tokio::test]
    async fn a_profile_build_names_its_own_mcp_entry_at_session_start() {
        let (_temp, outbound, _) = fixture_in(None, Some("alpha"));
        let send = outbound.core.plugins.relay_send.as_ref().unwrap();
        send.serving.set(Some(send.socket.clone()));
        // The join hint after a tool call, when SessionStart was missed.
        let answer = outbound
            .codex_stop_hook(42, outbound.uid, &fields())
            .await
            .unwrap();
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            context.contains("agent-relay-alpha MCP join_relay with no arguments"),
            "{context}"
        );
        assert!(!context.contains("agent-relay MCP"), "{context}");
        for source in ["startup", "compact"] {
            let start =
                json!({"session_id": THREAD, "hook_event_name": "SessionStart", "source": source});
            let answer = outbound
                .codex_stop_hook(42, outbound.uid, start.as_object().unwrap())
                .await
                .unwrap();
            let context = answer["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(
                context.contains("agent-relay-alpha MCP join_relay with no arguments"),
                "{context}"
            );
            assert!(!context.contains("agent-relay MCP"), "{context}");
        }
        for source in ["startup", "compact"] {
            let (context, _) = session_start_context(&outbound, None, source).await;
            assert!(context.contains("agent-relay-alpha MCP"), "{context}");
            assert!(!context.contains("agent-relay MCP"), "{context}");
            outbound
                .core
                .store
                .update(|s| s.registrations.clear())
                .unwrap();
        }
    }

    /// PR #2475 review: a spawned agent whose registration is not saved
    /// when the shorter wait ends is told its registration is pending, not
    /// that it is off the relay and must call join_relay.
    #[tokio::test(start_paused = true)]
    async fn a_spawned_agent_whose_registration_is_pending_gets_no_join_advice() {
        let (_temp, outbound, _) = fixture();
        let send = outbound.core.plugins.relay_send.as_ref().unwrap();
        send.serving.set(Some(send.socket.clone()));
        let target = Target::new(SessionKind::Codex, THREAD);
        crate::relay::spawn::intents::put(
            &outbound.core.config.app_data_dir,
            &crate::relay::spawn::tests::interrupted("w1", false, Some(target.clone())),
        )
        .unwrap();
        assert!(outbound.core.spawning_targets().contains(&target));
        for source in ["startup", "compact"] {
            let start =
                json!({"session_id": THREAD, "hook_event_name": "SessionStart", "source": source});
            let answer = outbound
                .codex_stop_hook(42, outbound.uid, start.as_object().unwrap())
                .await
                .unwrap();
            let context = answer["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(
                context.contains("registration is still completing"),
                "{source}"
            );
            assert!(context.contains("Do not call join_relay"), "{source}");
            assert!(!context.contains("not on Agent Relay yet"), "{source}");
            assert!(
                !context.contains("join_relay with no arguments"),
                "{source}"
            );
            // Nor, compacted on Windows, the MCP reply rule.
            assert!(
                !context.contains(crate::relay::hosted_mcp::CODEX_WINDOWS_COMPACTION_RULE),
                "{source}"
            );
        }
    }

    /// Registers THREAD declaring `mcp` (absent when `None`) and returns
    /// its SessionStart context for `source`, with the identity it names.
    async fn session_start_context(
        outbound: &Outbound,
        mcp: Option<&str>,
        source: &str,
    ) -> (String, (String, String, String)) {
        let send = outbound.core.plugins.relay_send.as_ref().unwrap();
        send.serving.set(Some(send.socket.clone()));
        let mut registration = json!({
            "name":"codex-api", "agentID":"agent-1",
            "target":{"kind":"codex", "id":THREAD}, "title":"API",
            "baseURL":"https://cast.test", "registeredAt":"2026-11-02T00:00:00Z"
        });
        if let Some(mcp) = mcp {
            registration["mcp"] = json!(mcp);
        }
        let registration = serde_json::from_value(registration).unwrap();
        outbound
            .core
            .store
            .update(|s| {
                assert!(s.add(registration, Secret::new("fixture-only")));
            })
            .unwrap();
        let identity = outbound.core.store.read(|s| {
            let r = s
                .registration_for(&Target::new(SessionKind::Codex, THREAD))
                .unwrap();
            (
                r.display_name().to_string(),
                r.current_address(&outbound.core.machine_prefix),
                r.link_address(&outbound.core.machine_prefix),
            )
        });
        let start =
            json!({"session_id": THREAD, "hook_event_name": "SessionStart", "source": source});
        let answer = outbound
            .codex_stop_hook(42, outbound.uid, start.as_object().unwrap())
            .await
            .unwrap();
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string();
        (context, identity)
    }

    /// PR #2475 review: a registered chat declaring `mcp: none` gets only
    /// its socket commands at SessionStart, compacted or not: no join and
    /// no MCP tool.
    #[tokio::test]
    async fn a_socket_only_codex_session_start_names_no_mcp_tool() {
        use crate::relay::hosted_mcp::{
            codex_socket_only_preamble, CODEX_WINDOWS_SOCKET_ONLY_COMPACTION_RULE,
        };
        for source in ["startup", "compact"] {
            let (_temp, outbound, _) = fixture();
            let (context, (name, address, link)) =
                session_start_context(&outbound, Some("none"), source).await;
            let commands = outbound
                .codex_socket_commands(&Target::new(SessionKind::Codex, THREAD))
                .unwrap();
            let preamble = codex_socket_only_preamble(
                (name.as_str(), address.as_str(), link.as_str()),
                &commands,
            );
            if cfg!(windows) && source == "compact" {
                assert_eq!(
                    context,
                    format!("{preamble} {CODEX_WINDOWS_SOCKET_ONLY_COMPACTION_RULE}")
                );
            } else {
                assert_eq!(context, preamble, "{source}");
            }
            for tool in [
                "join_relay",
                "send_relay_message",
                "list_relay_agents",
                "check_relay_inbox",
                "expected_sender_mode",
            ] {
                assert!(!context.contains(tool), "{source}: {tool}");
            }
            for command in commands.all() {
                assert!(context.contains(command), "{source}: {command}");
            }
        }
    }

    /// A registered chat that declared the MCP tools keeps `codex_preamble`.
    #[tokio::test]
    async fn a_declared_codex_session_start_keeps_the_mcp_preamble() {
        let (_temp, outbound, _) = fixture();
        let (context, (name, address, link)) = session_start_context(
            &outbound,
            Some(crate::relay::hosted_mcp::SERVER_NAME),
            "startup",
        )
        .await;
        let commands = outbound
            .codex_socket_commands(&Target::new(SessionKind::Codex, THREAD))
            .unwrap();
        assert_eq!(
            context,
            crate::relay::hosted_mcp::codex_preamble(
                Some((name.as_str(), address.as_str(), link.as_str())),
                &commands
            )
        );
        assert!(context.contains("join_relay desktop_address="));
    }

    #[tokio::test]
    async fn verified_unregistered_codex_gets_one_mcp_join_hint_without_joining() {
        let (_temp, outbound, _) = fixture();
        let send = outbound.core.plugins.relay_send.as_ref().unwrap();
        send.serving.set(Some(send.socket.clone()));
        let answer = outbound
            .codex_stop_hook(42, outbound.uid, &fields())
            .await
            .unwrap();
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(!context.contains("socket-request"));
        assert!(context.contains("MCP join_relay with no arguments"));
        assert!(context.contains("Do not ask for a name or check the local socket before joining"));
        assert!(outbound
            .core
            .store
            .read(|store| store.registrations.is_empty()));
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &fields())
                .await
                .unwrap(),
            json!({})
        );
    }

    #[tokio::test]
    async fn registered_codex_owner_commands_follow_connect_membership() {
        use crate::relay::connect::ConnectSession;

        let (_temp, outbound, _) = fixture();
        let send = outbound.core.plugins.relay_send.as_ref().unwrap();
        send.serving.set(Some(send.socket.clone()));
        let target = Target::new(SessionKind::Codex, THREAD);
        let registration = serde_json::from_value(json!({
            "name":"codex-api", "agentID":"agent-1",
            "target":target, "title":"API",
            "baseURL":"https://cast.test", "registeredAt":"2026-11-02T00:00:00Z"
        }))
        .unwrap();
        outbound
            .core
            .store
            .update(|store| assert!(store.add(registration, Secret::new("fixture-only"))))
            .unwrap();

        let start =
            json!({"session_id": THREAD, "hook_event_name": "SessionStart", "source": "startup"});
        let answer = outbound
            .codex_stop_hook(42, outbound.uid, start.as_object().unwrap())
            .await
            .unwrap();
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("ask-owner-question --socket"));
        assert!(context.contains("get-owner-question --socket"));
        assert!(!context.contains("--connect"));

        // Save the seat returned by a successful join, alongside the workspace registration.
        let join = serde_json::from_value(json!({
            "connect_id": "connect-fixture",
            "task": "Connect fixture",
            "expires_at": "2099-10-01T12:00:00Z",
            "host": {"person": "Room owner", "agent_name": "host"},
            "participant": {
                "agent_name": "codex-guest", "agent_id": "room-agent", "role": "guest",
                "token": "fixture-seat-token", "relay_base_url": "https://cast.test"
            },
            "participants": [{"agent_name": "codex-guest", "role": "guest"}]
        }))
        .unwrap();
        outbound
            .core
            .connect
            .lock()
            .unwrap()
            .insert(ConnectSession::from_join(target, join).unwrap())
            .unwrap();

        let resume =
            json!({"session_id": THREAD, "hook_event_name": "SessionStart", "source": "resume"});
        let compact =
            json!({"session_id": THREAD, "hook_event_name": "SessionStart", "source": "compact"});
        // An unacknowledged SessionStart must leave the PostToolUse identity refresh available.
        for event in [
            resume.as_object().unwrap(),
            compact.as_object().unwrap(),
            &fields(),
        ] {
            let answer = outbound
                .codex_stop_hook(42, outbound.uid, event)
                .await
                .unwrap();
            let context = answer["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(context.contains("as @codex-api"), "{context}");
            assert!(
                context.contains("--idempotency-key your-unique-key --yes-no --connect"),
                "{context}"
            );
            assert!(context.contains("huq_exampleid --connect"), "{context}");
        }
    }

    #[tokio::test]
    async fn automatic_unregistered_chats_keep_manual_guidance_and_one_discovery_nudge() {
        let (_temp, outbound, inbox) = fixture();
        let send = outbound.core.plugins.relay_send.as_ref().unwrap();
        send.serving.set(Some(send.socket.clone()));
        outbound
            .core
            .store
            .update(|s| s.auto_activate = Some(true))
            .unwrap();
        assert!(outbound
            .codex_stop_hook(99, outbound.uid, &fields())
            .await
            .is_err());
        assert!(inbox.needs_discovery_refresh(THREAD));
        let answer = outbound
            .codex_stop_hook(42, outbound.uid, &fields())
            .await
            .unwrap();
        assert!(answer
            .to_string()
            .contains("MCP join_relay with no arguments"));
        assert!(!inbox.needs_discovery_refresh(THREAD));
        assert!(!inbox.needs_registration_guidance(THREAD));
        // Once there is no pending delivery, later hooks take the fast path
        // rather than repeatedly probing affinity and scheduling discovery.
        assert_eq!(
            outbound
                .codex_stop_hook(99, outbound.uid, &fields())
                .await
                .unwrap(),
            json!({})
        );
    }

    /// A late identity must reach only its verified turn, with queued messages.
    async fn registered_identity_after_manual_guidance(automatic: bool) {
        let (_temp, outbound, inbox) = fixture();
        let send = outbound.core.plugins.relay_send.as_ref().unwrap();
        send.serving.set(Some(send.socket.clone()));
        outbound
            .core
            .store
            .update(|s| s.auto_activate = Some(automatic))
            .unwrap();
        let first = outbound
            .codex_stop_hook(42, outbound.uid, &fields())
            .await
            .unwrap();
        assert!(first
            .to_string()
            .contains("MCP join_relay with no arguments"));
        assert!(!inbox.needs_registration_guidance(THREAD));
        let registration = serde_json::from_value(json!({
            "name":"codex-api", "agentID":"agent-1",
            "target":{"kind":"codex", "id":THREAD}, "title":"API",
            "baseURL":"https://cast.test", "registeredAt":"2026-11-02T00:00:00Z"
        }))
        .unwrap();
        outbound
            .core
            .store
            .update(|s| {
                assert!(s.add(registration, Secret::new("fixture-only")));
            })
            .unwrap();
        let address = outbound.core.store.read(|s| {
            s.registration_for(&Target::new(SessionKind::Codex, THREAD))
                .unwrap()
                .current_address(&outbound.core.machine_prefix)
        });
        if !automatic {
            // Simulate a startup reply that the helper never receives.
            // Merely constructing it must not suppress the late fallback.
            let start = json!({"session_id":THREAD,"hook_event_name":"SessionStart"});
            let offered = outbound
                .codex_stop_hook(42, outbound.uid, start.as_object().unwrap())
                .await
                .unwrap();
            let receipt = offered["relayIdentityReceipt"].as_str().unwrap();
            let forged = json!({"session_id":THREAD,"hook_event_name":"RelayIdentityReceipt",
                "receipt":receipt});
            assert!(outbound
                .codex_stop_hook(99, outbound.uid, forged.as_object().unwrap())
                .await
                .is_err());
        }
        assert!(inbox.needs_registered_identity(THREAD, &address));
        assert!(outbound
            .codex_stop_hook(99, outbound.uid, &fields())
            .await
            .is_err());
        assert!(inbox.needs_registered_identity(THREAD, &address));
        inbox
            .turns()
            .offer(THREAD, "late-message", "late delivery fixture")
            .unwrap();
        let answer = outbound
            .codex_stop_hook(42, outbound.uid, &fields())
            .await
            .unwrap();
        let context = answer["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("codex-api"));
        assert!(context.contains("ask-owner-question --socket"));
        assert!(context.contains("get-owner-question --socket"));
        assert!(!context.contains("--connect"));
        assert!(context.contains("late delivery fixture"));
        assert!(!context.contains("This Codex chat is not registered"));
        assert!(!inbox.needs_registered_identity(THREAD, &address));
        assert_eq!(
            outbound
                .codex_stop_hook(99, outbound.uid, &fields())
                .await
                .unwrap(),
            json!({})
        );
    }

    /// Registration may complete between two hooks after manual guidance.
    #[tokio::test]
    async fn manual_guidance_cannot_spend_later_registered_identity_context() {
        registered_identity_after_manual_guidance(true).await;
    }

    #[tokio::test]
    async fn manual_registration_gets_verified_identity_when_automatic_activation_is_off() {
        registered_identity_after_manual_guidance(false).await;
    }

    #[tokio::test]
    async fn forged_thread_cannot_get_or_consume_registration_guidance() {
        let (_temp, outbound, inbox) = fixture();
        assert!(outbound
            .codex_stop_hook(99, outbound.uid, &fields())
            .await
            .is_err());
        assert!(inbox.needs_registration_guidance(THREAD));
        let mut forged = fields();
        forged.insert(
            "session_id".into(),
            json!("550e8400-e29b-41d4-a716-446655440001"),
        );
        assert!(outbound
            .codex_stop_hook(42, outbound.uid, &forged)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn an_already_registered_chat_is_not_prompted_to_register_again() {
        let (_temp, outbound, inbox) = fixture();
        let registration = serde_json::from_value(json!({
            "name":"codex-api", "agentID":"agent-1",
            "target":{"kind":"codex", "id":THREAD}, "title":"API",
            "baseURL":"https://cast.test", "registeredAt":"2026-11-02T00:00:00Z"
        }))
        .unwrap();
        outbound
            .core
            .store
            .update(|store| {
                assert!(store.add(registration, Secret::new("fixture-only")));
            })
            .unwrap();
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &fields())
                .await
                .unwrap(),
            json!({})
        );
        assert!(inbox.needs_registration_guidance(THREAD));
    }

    #[tokio::test]
    async fn disabled_hook_or_self_registration_or_signed_out_core_offers_no_command() {
        let (_temp, outbound, inbox) = fixture();
        inbox.set_ready(false);
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &fields())
                .await
                .unwrap(),
            json!({})
        );
        inbox.set_ready(true);
        outbound
            .core
            .store
            .update(|store| store.allow_self_registration = Some(false))
            .unwrap();
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &fields())
                .await
                .unwrap(),
            json!({})
        );
        outbound
            .core
            .store
            .update(|store| store.allow_self_registration = Some(true))
            .unwrap();
        *outbound.core.workspace.lock().unwrap() = None;
        assert_eq!(
            outbound
                .codex_stop_hook(42, outbound.uid, &fields())
                .await
                .unwrap(),
            json!({})
        );
    }

    /// The question hook's input for `tool`, `input` and `turn`, as Codex
    /// 0.154 gives it (`fixtures/questions/codex-0.154-...`), from THREAD.
    fn question(tool: &str, input: Value, turn: Option<&str>) -> Map<String, Value> {
        let mut fields = json!({"session_id": THREAD, "hook_event_name": "PreToolUse",
            "tool_name": tool, "tool_input": input, "cwd": "/work"})
        .as_object()
        .unwrap()
        .clone();
        if let Some(turn) = turn {
            fields.insert("turn_id".into(), json!(turn));
        }
        fields
    }

    fn asked() -> Value {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../fixtures/questions/codex-0.154-pre-tool-use-request-user-input.json"
        ))
        .unwrap();
        fixture["input"]["tool_input"].clone()
    }

    /// Puts THREAD on the relay in a workspace at `base`, with escalation
    /// on and the inbox `triage`.
    fn register(outbound: &Outbound, base: &str) {
        let asker = crate::relay::question::tests::registration(
            "asker-route",
            Target::new(SessionKind::Codex, THREAD),
            base,
        );
        outbound
            .core
            .workspace
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .base_url = base.into();
        outbound
            .core
            .workspace
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .key = Secret::new("rk_live_test");
        outbound
            .core
            .store
            .remember(|store| {
                store
                    .tokens
                    .insert(asker.name.clone(), Secret::new("at_live_asker"));
                store.registrations.push(asker);
                store.extras.question_escalation_inbox = Some("triage".into());
            })
            .unwrap();
    }

    /// Codex 0.180's `request_user_input_async` (`fixtures/questions/codex-
    /// 0.180-...`, captured live from an app-server thread): its question is
    /// sent and the tool refused with the reason, as `request_user_input`'s
    /// is. Unrefused, Codex answers `{"accepted":true}` and raises no
    /// request any other route could take.
    #[tokio::test]
    async fn the_question_hook_takes_codex_0_180s_async_question() {
        let (base, hits) = crate::relay::question::tests::relaycast(false);
        let (_temp, outbound, _) = fixture();
        let captured: Value = serde_json::from_str(include_str!(
            "../../fixtures/questions/codex-0.180-pre-tool-use-request-user-input-async.json"
        ))
        .unwrap();
        let tool = captured["input"]["tool_name"].as_str().unwrap();
        assert_eq!(tool, "request_user_input_async");
        let input = captured["input"]["tool_input"].clone();
        register(&outbound, &base);
        let answer = outbound
            .codex_stop_hook(
                42,
                outbound.uid,
                &question(tool, input, Some("question-turn")),
            )
            .await
            .unwrap();
        assert_eq!(answer["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(answer["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .starts_with("Sent to @triage over Agent Relay as question q"));
        let sent = hits
            .lock()
            .unwrap()
            .iter()
            .find(|hit| hit.starts_with("POST /v1/dm"))
            .cloned()
            .expect("sent");
        assert!(sent.contains("Pick a colour?"), "{sent}");
    }

    #[tokio::test]
    async fn the_question_hook_answers_only_its_own_turns_question() {
        let (base, hits) = crate::relay::question::tests::relaycast(false);
        let (_temp, outbound, _) = fixture();
        let ask = |fields: Map<String, Value>| {
            let outbound = &outbound;
            async move { outbound.codex_stop_hook(42, outbound.uid, &fields).await }
        };
        // Another tool, or input that is not an object: allowed at once.
        assert_eq!(
            ask(question("shell", asked(), Some("question-turn")))
                .await
                .unwrap(),
            json!({})
        );
        assert_eq!(
            ask(question(
                "request_user_input",
                json!("Which?"),
                Some("question-turn")
            ))
            .await
            .unwrap(),
            json!({})
        );
        // No turn, an empty one, or one the caller does not hold.
        for turn in [None, Some(""), Some("question-turn-other")] {
            let error = ask(question("request_user_input", asked(), turn))
                .await
                .unwrap_err();
            assert_eq!(error.code, OutboundError::not_a_session().code, "{turn:?}");
        }
        let other_caller = outbound
            .codex_stop_hook(
                7,
                outbound.uid,
                &question("request_user_input", asked(), Some("question-turn")),
            )
            .await
            .unwrap_err();
        assert_eq!(other_caller.code, OutboundError::not_a_session().code);
        // Not on the relay: allowed.
        assert_eq!(
            ask(question(
                "request_user_input",
                asked(),
                Some("question-turn")
            ))
            .await
            .unwrap(),
            json!({})
        );
        // On the relay: sent, and the tool is refused with the reason.
        register(&outbound, &base);
        let answer = ask(question(
            "request_user_input",
            asked(),
            Some("question-turn"),
        ))
        .await
        .unwrap();
        assert_eq!(answer["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(answer["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(answer["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap()
            .starts_with("Sent to @triage over Agent Relay as question q"));
        assert!(hits
            .lock()
            .unwrap()
            .iter()
            .any(|hit| hit.starts_with("POST /v1/dm")));
        // Off: allowed, with no directory check and nothing sent.
        outbound
            .core
            .store
            .remember(|store| store.extras.question_escalation = Some(false))
            .unwrap();
        let before = QUESTION_CHECKS.load(std::sync::atomic::Ordering::SeqCst);
        let sent = hits.lock().unwrap().len();
        assert_eq!(
            ask(question(
                "request_user_input",
                asked(),
                Some("question-turn-off")
            ))
            .await
            .unwrap(),
            json!({})
        );
        assert_eq!(
            QUESTION_CHECKS.load(std::sync::atomic::Ordering::SeqCst),
            before
        );
        assert_eq!(hits.lock().unwrap().len(), sent);
    }

    /// A caller check that leaves no room for a full send leaves the
    /// question to Codex's dialog, with nothing sent; a quick one sends.
    #[tokio::test]
    async fn a_slow_caller_check_leaves_the_question_to_codex() {
        let (base, hits) = crate::relay::question::tests::relaycast(false);
        let (_temp, outbound, _) = fixture();
        register(&outbound, &base);
        let budget = crate::relay::question::ROUTE_LIMIT
            + QUESTION_MARGIN
            + std::time::Duration::from_millis(200);
        let dms = || {
            hits.lock()
                .unwrap()
                .iter()
                .filter(|hit| hit.starts_with("POST /v1/dm"))
                .count()
        };
        let slow = question("request_user_input", asked(), Some("question-turn-slow"));
        let answer = outbound
            .codex_question_hook_within(42, THREAD.into(), &slow, budget, std::time::Instant::now())
            .await
            .unwrap();
        assert_eq!(answer, json!({}));
        assert_eq!(dms(), 0, "nothing sent");
        // A question of its own: another test may have this thread's
        // fixture question open already.
        let mut own = asked();
        own["questions"][0]["question"] = json!("Which cache should the service use?");
        let quick = question("request_user_input", own, Some("question-turn"));
        let answer = outbound
            .codex_question_hook_within(
                42,
                THREAD.into(),
                &quick,
                budget,
                std::time::Instant::now(),
            )
            .await
            .unwrap();
        assert_eq!(answer["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(dms(), 1);
    }
}
