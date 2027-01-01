//! Copilot hook requests are kernel-authenticated before exposing any chat data.
use super::{Outbound, OutboundError};
use crate::relay::hosted_mcp::{self, McpAccess};
use crate::relay::store::{SessionKind, Target};
use serde_json::{json, Map, Value};
impl Outbound {
    pub(super) async fn copilot_hook(
        &self,
        pid: i32,
        uid: u32,
        fields: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        self.copilot_hook_within(pid, uid, fields, QUESTION_BUDGET)
            .await
    }

    fn copilot_binding(
        &self,
        fields: &Map<String, Value>,
        workspace: Option<&crate::relay::workspace::Workspace>,
    ) -> Option<String> {
        let sid = fields.get("sessionId").and_then(Value::as_str)?;
        let workspace = workspace?;
        self.core.store.read(|store| {
            store
                .registration_for(&Target::new(SessionKind::Copilot, sid))
                .filter(|r| {
                    r.base_url == workspace.base_url
                        && self.core.key_for(r).as_ref() == Some(&workspace.key)
                })
                .map(|r| format!("{}:{}", r.agent_id, r.registered_at))
        })
    }

    fn copilot_advisory_target(&self, fields: &Map<String, Value>) -> Option<Target> {
        let end_turn = fields.get("relayEvent").and_then(Value::as_str) == Some("stop")
            && fields.get("stopReason").and_then(Value::as_str) == Some("end_turn");
        if !end_turn {
            return None;
        }
        fields
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|sid| crate::relay::store::is_uuid(sid))
            .map(|sid| Target::new(SessionKind::Copilot, sid))
            .filter(|target| self.core.has_turn_end_advisory(target))
    }

    fn merge_copilot_advisory(&self, answer: Value, advisory_target: Option<Target>) -> Value {
        let Some(target) = advisory_target else {
            return answer;
        };
        let Some(advisory) = self.core.take_turn_end_advisory(&target) else {
            return answer;
        };
        let merged = crate::relay::turn_end_advisories::merge_stop(answer.clone(), &advisory.text);
        if merged != answer {
            self.core.turn_end_advisory_shown(&target, &advisory.ids);
        }
        merged
    }

    async fn copilot_owner_question_answer(
        &self,
        target: &Target,
        result: Result<Value, OutboundError>,
        arrived: std::time::Instant,
        budget: std::time::Duration,
    ) -> Value {
        // An explicit owner-inbox call never opens Copilot's
        // question dialog, including when the inbox is unavailable.
        let reason = if !question_time_left(arrived.elapsed(), budget) {
            "Agent Relay had no time to reach the owner inbox. Retry with the same key.".into()
        } else {
            match result {
                Ok(arguments) => match tokio::time::timeout(
                    crate::relay::question::ROUTE_LIMIT,
                    self.copilot_owner_question(target, arguments),
                )
                .await
                {
                    Ok(Ok(question)) => format!("Agent Relay owner inbox: {question}"),
                    Ok(Err(error)) => error.message,
                    Err(_) => "Agent Relay could not confirm the owner inbox response. Retry with the same key.".into(),
                },
                Err(error) => error.message,
            }
        };
        copilot_question_answer(Some(&reason))
    }

    async fn copilot_before_question(
        &self,
        target: &Target,
        fields: &Map<String, Value>,
        arrived: std::time::Instant,
        budget: std::time::Duration,
    ) -> Value {
        if let Some(result) = fields
            .get("toolArgs")
            .and_then(|arguments| arguments["question"].as_str())
            .and_then(super::super::owner_question::copilot_input)
        {
            return self
                .copilot_owner_question_answer(target, result, arrived, budget)
                .await;
        }
        // The native proof above took part of the time Copilot
        // waits for this hook: a question that might not be sent
        // before Copilot gives up is not sent at all.
        if !question_time_left(arrived.elapsed(), budget) {
            return json!({});
        }
        self.copilot_question(target, fields).await
    }

    async fn copilot_activate_and_identify(
        &self,
        target: &Target,
        answer: Value,
        workspace: Option<crate::relay::workspace::Workspace>,
        generation: u64,
    ) -> Result<Value, OutboundError> {
        // The same normal auto-activation consent and excluded-directory rules
        // apply; a hook never silently opts a chat into a workspace.
        let sessions = self.core.plugins.sessions.clone();
        let lookup = target.clone();
        let session = tokio::task::spawn_blocking(move || sessions.find_session(&lookup))
            .await
            .ok()
            .flatten();
        if let Some(session) = session {
            if self.setup.auto_activates(&session).await {
                let core = self.core.clone();
                tokio::spawn(async move {
                    core.activate_new_sessions().await;
                });
                let until = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
                while self
                    .core
                    .store
                    .read(|store| store.registration_for(target).is_none())
                    && tokio::time::Instant::now() < until
                {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
        self.copilot_identity_if_current(target, answer, workspace, generation)
            .await
    }

    async fn copilot_identity_if_current(
        &self,
        target: &Target,
        answer: Value,
        workspace: Option<crate::relay::workspace::Workspace>,
        generation: u64,
    ) -> Result<Value, OutboundError> {
        let answer = self.copilot_identity(target, answer).await;
        if self.core.workspace() != workspace
            || self.core.plugins.cloud.identity_sync_generation() != generation
        {
            return Err(OutboundError::not_a_session());
        }
        Ok(answer)
    }

    /// `copilot_hook`, where an `ask_user` may take `budget` in all.
    async fn copilot_hook_within(
        &self,
        pid: i32,
        uid: u32,
        fields: &Map<String, Value>,
        budget: std::time::Duration,
    ) -> Result<Value, OutboundError> {
        if uid != self.uid {
            return Err(OutboundError::not_this_user());
        }
        let arrived = std::time::Instant::now();
        let workspace = self.core.workspace();
        let generation = self.core.plugins.cloud.identity_sync_generation();
        let directory = self.core.plugins.sessions.clone();
        let mut payload = Value::Object(fields.clone());
        // The registration binding is chosen by the core, never by hook input.
        // Offers from a previous account or registration cannot cross over.
        payload["relayBinding"] = json!(self.copilot_binding(fields, workspace.as_ref()));
        // The build's turn-end advisory (`TurnEndAdvisories`), for a turn
        // that ended on its own. The hook's client re-asks every second while
        // a stop waits and Copilot sends no `stop_hook_active`, so this
        // uses a non-consuming cache check: only a pending advisory forces
        // full native proof. Take it only after that proof and the account
        // generation check succeed, so rejected stops cannot consume it.
        let advisory_target = self.copilot_advisory_target(fields);
        payload["relayTurnEndAdvisory"] = json!(advisory_target.is_some());
        let answer = tokio::task::spawn_blocking(move || directory.copilot_hook(pid, &payload))
            .await
            .ok()
            .flatten()
            .ok_or_else(|| OutboundError::not_a_session())?;
        if self.core.workspace() != workspace
            || self.core.plugins.cloud.identity_sync_generation() != generation
        {
            return Err(OutboundError::not_a_session());
        }
        let answer = self.merge_copilot_advisory(answer, advisory_target);
        let Some(sid) = fields.get("sessionId").and_then(Value::as_str) else {
            return Ok(json!({}));
        };
        let target = Target::new(SessionKind::Copilot, sid);
        match fields.get("relayEvent").and_then(Value::as_str) {
            Some("start") => {
                self.copilot_identities
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(sid);
                self.copilot_activate_and_identify(&target, answer, workspace, generation)
                    .await
            }
            Some("tool") => {
                self.copilot_identity_if_current(&target, answer, workspace, generation)
                    .await
            }
            Some("before")
                if fields.get("toolName").and_then(Value::as_str)
                    == Some(crate::relay::copilot::QUESTION_TOOL) =>
            {
                Ok(self
                    .copilot_before_question(&target, fields, arrived, budget)
                    .await)
            }
            _ => Ok(answer),
        }
    }

    /// Copilot's `ask_user`, from a session whose native proof just passed:
    /// with question escalation on, the question goes to the question inbox
    /// and the tool call is denied with the reason, so the session keeps
    /// working and the answer arrives as a message. Anything else (a session
    /// not on the relay, escalation off, arguments of another shape, a
    /// question not sent within `question::ROUTE_LIMIT`) answers `{}`, and
    /// Copilot asks as usual.
    async fn copilot_question(&self, target: &Target, fields: &Map<String, Value>) -> Value {
        let Some(registration) = self
            .core
            .store
            .read(|store| store.registration_for(target).cloned())
        else {
            return json!({});
        };
        let args = fields.get("toolArgs").cloned().unwrap_or(Value::Null);
        let cwd = fields
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let reason = self
            .core
            .escalate_copilot_question(&registration, &args, cwd)
            .await;
        copilot_question_answer(reason.as_deref())
    }

    // Registration can finish after SessionStart's bounded wait. The next
    // verified tool hook supplies the identity once it exists, without repeating
    // the preamble on every tool result or releasing a waiting stop hook.
    async fn copilot_identity(&self, target: &Target, mut answer: Value) -> Value {
        let Some(workspace) = self.core.workspace() else {
            return answer;
        };
        let (identity, active) = self.core.store.read(|store| {
            let active: std::collections::HashSet<_> = store
                .registrations
                .iter()
                .filter(|r| r.target.kind == SessionKind::Copilot && r.missing_since.is_none())
                .map(|r| r.target.id.clone())
                .collect();
            let identity = store
                .registration_for(target)
                .filter(|r| {
                    r.missing_since.is_none()
                        && r.base_url == workspace.base_url
                        && self.core.key_for(r).as_ref() == Some(&workspace.key)
                })
                .map(|r| {
                    (
                        r.display_name().to_owned(),
                        r.current_address(&self.core.machine_prefix),
                        r.link_address(&self.core.machine_prefix),
                        format!("{}:{}", r.agent_id, r.registered_at),
                    )
                });
            (identity, active)
        });
        let Some((name, address, link, binding)) = identity else {
            return answer;
        };
        let access = self.core.relay_mcp_access(target);
        let copilot_owner_rule = concat!(
            "Raise blockers immediately through your owner's Agent Relay inbox. ",
            "Use Copilot's ask_user tool with its question field set to ",
            "`ask_owner_question {\"question\":\"your blocker\",\"severity\":\"blocking\",\"idempotency_key\":\"your-unique-key\",\"yes_no\":true}`. ",
            "Set severity \"blocking\" when dependent work has stopped, \"urgent\" when the answer is time-sensitive, or \"normal\". ",
            "Keep \"yes_no\":true for a yes/no question; for other fixed answers send \"choices\" (2–10 of {\"id\",\"label\",\"description\"?}) in its place, with \"multi_select\" or \"allow_other\" when they apply; leave both out only for an open question. ",
            "A question waits 60 minutes unless you add \"expires_in_minutes\" (up to 1440). ",
            "Never ask your owner a question in your chat output. Reuse your key on retry, and use a new key to ask again once it reads expired. Read the result in the tool response. ",
            "Keep the returned ID and check it with ask_user using `get_owner_question {\"request_id\":\"your request ID\"}`; its choice_ids name the chosen answers. ",
            "If the inbox is unavailable, report the error to whoever assigned the work."
        );
        let owner_rule = match access {
            McpAccess::Declared => format!(
                "{} If the hosted owner tools are absent, use the verified Copilot hook. {copilot_owner_rule}",
                hosted_mcp::OWNER_RULE
            ),
            McpAccess::SocketOnly => copilot_owner_rule.into(),
            McpAccess::Unknown => format!(
                "{} If hosted owner tools are absent, use the verified Copilot hook. {copilot_owner_rule}",
                hosted_mcp::OWNER_RULE_IF_AVAILABLE
            ),
        };
        let key = format!("{binding}:{address}:{link}:{name}:{access:?}");
        let messaging = if access == McpAccess::SocketOnly {
            "Use Copilot's Agent Relay owner inbox instructions below.".to_owned()
        } else {
            format!(
                "Use the agent-relay MCP tools for messaging. First call join_relay with \
                 desktop_address=\"{link}\" and no hosted participant name. Then use \
                 send_relay_message and the other Relay tools as this chat."
            )
        };
        let context = format!(
            "This Copilot chat is on Agent Relay as @{name}, desktop address {address}. \
             {messaging} The runtime serves multiple chats: do not borrow another chat's address \
             or use a separate terminal's identity. {} {}",
            owner_rule,
            hosted_mcp::NORM
        );
        let cached = {
            let mut seen = self
                .copilot_identities
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            seen.retain(|sid, _| active.contains(sid));
            if seen.len() >= 512 && !seen.contains_key(&target.id) {
                seen.clear();
            }
            seen.get(&target.id) == Some(&key)
        };
        if cached {
            return answer;
        }
        let directory = self.core.plugins.sessions.clone();
        let sid = target.id.clone();
        let expected = context.clone();
        let accepted = tokio::task::spawn_blocking(move || {
            directory.copilot_context_accepted(&sid, &expected)
        })
        .await
        .unwrap_or(false);
        if self.core.workspace().as_ref() != Some(&workspace) {
            return json!({});
        }
        let current = self.core.store.read(|store| {
            store
                .registration_for(target)
                .filter(|r| {
                    r.missing_since.is_none()
                        && r.base_url == workspace.base_url
                        && self.core.key_for(r).as_ref() == Some(&workspace.key)
                })
                .map(|r| {
                    (
                        r.display_name().to_owned(),
                        r.current_address(&self.core.machine_prefix),
                        r.link_address(&self.core.machine_prefix),
                        format!("{}:{}", r.agent_id, r.registered_at),
                    )
                })
        });
        if current != Some((name, address, link, binding))
            || self.core.relay_mcp_access(target) != access
        {
            // The native hook already claimed this answer. Keep its message,
            // but let the next verified hook supply the current identity and
            // guidance instead of caching or appending stale context.
            return answer;
        }
        if accepted {
            self.copilot_identities
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(target.id.clone(), key);
            return answer;
        }
        let message = answer["additionalContext"].as_str().unwrap_or("");
        answer["additionalContext"] = json!(format!("{context}\n{message}"));
        answer
    }
}

/// How long a Copilot `preToolUse` for `ask_user` may take in all, from the
/// request's arrival: inside the hook client's own wait (58 s,
/// `cli::copilot_hook`) and Copilot's hook timeout (60 s,
/// `copilot::settings`).
const QUESTION_BUDGET: std::time::Duration = std::time::Duration::from_secs(55);

/// Time kept back for answering once the question was sent.
const QUESTION_MARGIN: std::time::Duration = std::time::Duration::from_secs(3);

/// Whether a full `question::ROUTE_LIMIT` (and the margin) still fits in
/// the budget after `elapsed` was spent proving the caller. Otherwise the
/// question is not sent, so Copilot never shows a dialog for a question the
/// core also sends.
fn question_time_left(elapsed: std::time::Duration, budget: std::time::Duration) -> bool {
    elapsed + crate::relay::question::ROUTE_LIMIT + QUESTION_MARGIN <= budget
}

/// Copilot's `preToolUse` answer for `ask_user`: denied with `reason` once
/// the question went to the inbox (`permissionDecision`, as VS Code's and
/// GitHub's hook references give it), otherwise `{}`.
fn copilot_question_answer(reason: Option<&str>) -> Value {
    match reason {
        Some(reason) => json!({"permissionDecision": "deny", "permissionDecisionReason": reason}),
        None => json!({}),
    }
}

#[cfg(test)]
mod question_tests {
    use super::*;

    /// A slow native proof leaves no time to send the question: it is
    /// asked in Copilot as usual instead of both.
    #[test]
    fn a_slow_proof_leaves_the_question_to_copilot() {
        use std::time::Duration;
        assert!(question_time_left(Duration::ZERO, QUESTION_BUDGET));
        assert!(question_time_left(Duration::from_secs(32), QUESTION_BUDGET));
        assert!(!question_time_left(
            Duration::from_secs(33),
            QUESTION_BUDGET
        ));
        assert!(!question_time_left(
            Duration::from_secs(50),
            QUESTION_BUDGET
        ));
        assert!(
            QUESTION_BUDGET < Duration::from_secs(58),
            "inside the client's wait"
        );
    }

    #[test]
    fn only_a_sent_question_denies_ask_user() {
        assert_eq!(copilot_question_answer(None), json!({}));
        assert_eq!(
            copilot_question_answer(Some("Sent to @triage.")),
            json!({"permissionDecision": "deny", "permissionDecisionReason": "Sent to @triage."})
        );
    }

    /// The route itself: a native proof that takes too long leaves the
    /// question to Copilot, with nothing sent; a quick one sends it and
    /// denies the tool.
    mod route {
        use super::super::*;
        use crate::relay::{
            daemon::{Config, Core, Plugins},
            delivery::DeliveryTiming,
            outbound::Outbound,
            paths::CorePaths,
            push::PushTiming,
            sessions::{DiscoveredSession, SessionDirectory},
            setup::DirectDelivery,
            workspace::{Secret, Workspace},
        };
        use std::{collections::BTreeMap, sync::Arc, time::Duration};

        const SID: &str = "019a0000-0000-7000-8000-00000000c013";

        /// A directory whose Copilot proof passes after `proof`.
        struct Proved {
            proof: Duration,
        }
        impl SessionDirectory for Proved {
            fn sessions(&self) -> Vec<DiscoveredSession> {
                Vec::new()
            }
            fn copilot_hook(&self, _: i32, _: &Value) -> Option<Value> {
                std::thread::sleep(self.proof);
                Some(json!({}))
            }
        }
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

        fn outbound(temp: &std::path::Path, proof: Duration, base: &str) -> Outbound {
            let config = Config {
                paths: CorePaths::for_socket(temp.join("core.sock")).unwrap(),
                home: temp.into(),
                app_data_dir: temp.join("data"),
                env: BTreeMap::new(),
                version: "test".into(),
                host_name: "Test Desk".into(),
                rediscover_every: Duration::from_secs(3600),
                push_timing: PushTiming::default(),
                delivery_timing: DeliveryTiming::default(),
            };
            let plugins = Plugins {
                sessions: Arc::new(Proved { proof }),
                ..Plugins::default()
            };
            let (core, _) = Core::with_plugins(config, plugins);
            *core.workspace.lock().unwrap() = Some(Workspace {
                key: Secret::new("rk_live_test"),
                base_url: base.into(),
                workspace_id: Some("workspace".into()),
                source: crate::relay::workspace::WorkspaceSource::Cloud,
                control_url: None,
                gate_url: None,
            });
            let asker = crate::relay::question::tests::registration(
                "asker-copilot-route",
                Target::new(SessionKind::Copilot, SID),
                base,
            );
            core.store
                .remember(|store| {
                    store
                        .tokens
                        .insert(asker.name.clone(), Secret::new("at_live_asker"));
                    store.registrations.push(asker);
                    store.extras.question_escalation_inbox = Some("triage".into());
                })
                .unwrap();
            Outbound::new(core, Arc::new(Direct))
        }

        fn asked() -> Map<String, Value> {
            let fixture: Value = serde_json::from_str(include_str!(
                "../../fixtures/questions/copilot-1.0.94-pre-tool-use-ask-user.json"
            ))
            .unwrap();
            let mut fields = fixture["input"].as_object().unwrap().clone();
            fields.insert("sessionId".into(), json!(SID));
            fields.insert("relayEvent".into(), json!("before"));
            fields
        }

        fn dms(hits: &std::sync::Mutex<Vec<String>>) -> usize {
            hits.lock()
                .unwrap()
                .iter()
                .filter(|hit| hit.starts_with("POST /v1/dm"))
                .count()
        }

        #[tokio::test]
        async fn a_slow_proof_through_the_route_sends_nothing() {
            let (base, hits) = crate::relay::question::tests::relaycast(false);
            // Budget: room for the send and the margin, and 200 ms more.
            let budget =
                crate::relay::question::ROUTE_LIMIT + QUESTION_MARGIN + Duration::from_millis(200);
            let temp = tempfile::tempdir().unwrap();
            let slow = outbound(temp.path(), Duration::from_millis(400), &base);
            let answer = slow
                .copilot_hook_within(42, slow.uid, &asked(), budget)
                .await
                .unwrap();
            assert_eq!(answer, json!({}), "Copilot asks as usual");
            assert_eq!(dms(&hits), 0, "and nothing was sent");

            let temp = tempfile::tempdir().unwrap();
            let quick = outbound(temp.path(), Duration::ZERO, &base);
            let answer = quick
                .copilot_hook_within(42, quick.uid, &asked(), budget)
                .await
                .unwrap();
            assert_eq!(answer["permissionDecision"], "deny", "{answer}");
            assert_eq!(dms(&hits), 1);
        }
    }
}
