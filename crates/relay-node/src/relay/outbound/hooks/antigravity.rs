//! Antigravity lifecycle hook requests are kernel-authenticated against the
//! live `language_server` process and its held conversation database before
//! observing session state or handing over relay messages.
use super::{Outbound, OutboundError};
use crate::relay::store::{SessionKind, Target};
use serde_json::{json, Map, Value};

impl Outbound {
    pub(super) async fn antigravity_wake(
        &self,
        pid: i32,
        uid: u32,
    ) -> Result<Value, OutboundError> {
        if uid != self.uid {
            return Err(OutboundError::not_this_user());
        }
        let core = self.core.clone();
        let directory = core.plugins.sessions.clone();
        let workspace = core.workspace();
        let expected_workspace = workspace.clone();
        let generation = core.plugins.cloud.identity_sync_generation();
        let sid = tokio::task::spawn_blocking(move || {
            let current = || {
                core.workspace() == workspace
                    && core.plugins.cloud.identity_sync_generation() == generation
            };
            let allowed = |sid: &str, binding: &str| {
                let target = Target::new(SessionKind::Antigravity, sid);
                if binding == crate::relay::antigravity::CONNECT_BINDING {
                    // Connect keeps accepted handoffs after a room closes or
                    // this conversation leaves. The waiting offer itself is
                    // the local proof; the hook drains that same thread.
                    return true;
                }
                core.store.read(|store| {
                    store.registration_for(&target).is_some_and(|registration| {
                        workspace.as_ref().is_some_and(|workspace| {
                            registration.base_url == workspace.base_url
                                && core.key_for(registration).as_ref() == Some(&workspace.key)
                                && matches_registration_binding(
                                    binding,
                                    &registration.agent_id,
                                    &registration.registered_at,
                                )
                        })
                    })
                })
            };
            directory.antigravity_wake_candidate(pid, &allowed, &current)
        })
        .await
        .ok()
        .flatten();
        let unchanged = self.core.workspace() == expected_workspace
            && self.core.plugins.cloud.identity_sync_generation() == generation;
        Ok(match sid.filter(|_| unchanged) {
            Some(sid) => json!({"conversationId": sid}),
            None => json!({}),
        })
    }

    pub(super) async fn antigravity_hook(
        &self,
        pid: i32,
        uid: u32,
        fields: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        if fields.get("relayEvent").and_then(Value::as_str)
            == Some(crate::relay::antigravity::call::PRESENT)
        {
            if uid != self.uid {
                return Err(OutboundError::not_this_user());
            }
            let directory = self.core.plugins.sessions.clone();
            let bound = tokio::task::spawn_blocking(move || directory.antigravity_present(pid))
                .await
                .unwrap_or(false);
            if !bound {
                crate::relay::diagnostics::attribution_refused(pid, "antigravity_ticket_refused");
            }
            // The command runs either way, and learns nothing here.
            return Ok(json!({}));
        }
        let answer = self.antigravity_hook_answer(pid, uid, fields).await;
        if let Some(line) = stop_decision_line(fields, answer.as_ref().ok()) {
            crate::relay::diagnostics::write(format_args!("{line}"));
        }
        answer
    }

    fn antigravity_binding(
        &self,
        fields: &Map<String, Value>,
        workspace: Option<&crate::relay::workspace::Workspace>,
    ) -> Option<String> {
        let sid = fields.get("conversationId").and_then(Value::as_str)?;
        let workspace = workspace?;
        self.core.store.read(|store| {
            store
                .registration_for(&Target::new(SessionKind::Antigravity, sid))
                .filter(|r| {
                    r.base_url == workspace.base_url
                        && self.core.key_for(r).as_ref() == Some(&workspace.key)
                })
                .map(|r| format!("{}:{}", r.agent_id, r.registered_at))
        })
    }

    fn antigravity_in_connect(&self, fields: &Map<String, Value>) -> bool {
        fields
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|sid| crate::relay::store::is_uuid(sid))
            .is_some_and(|sid| {
                self.core
                    .connect
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .sessions
                    .contains_key(&Target::new(SessionKind::Antigravity, sid).key())
            })
    }

    fn antigravity_advisory_target(&self, fields: &Map<String, Value>) -> Option<Target> {
        let is_stop = fields.get("relayEvent").and_then(Value::as_str) == Some("stop")
            && fields.get("terminationReason").and_then(Value::as_str) == Some("NO_TOOL_CALL");
        if !is_stop {
            return None;
        }
        fields
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|sid| crate::relay::store::is_uuid(sid))
            .map(|sid| Target::new(SessionKind::Antigravity, sid))
            .filter(|target| self.core.has_turn_end_advisory(target))
    }

    fn apply_antigravity_advisory(
        &self,
        answer: Value,
        advisory: Option<(crate::relay::daemon::TurnEndAdvisory, Target)>,
    ) -> Value {
        let Some((advisory, target)) = advisory else {
            return answer;
        };
        let reason = match answer["reason"].as_str().filter(|s| !s.is_empty()) {
            Some(existing) => format!("{existing}\n\n{}", advisory.text),
            None => advisory.text.clone(),
        };
        self.core.turn_end_advisory_shown(&target, &advisory.ids);
        json!({
            "decision": "continue",
            "reason": reason,
        })
    }

    async fn antigravity_question_if_due(
        &self,
        fields: &Map<String, Value>,
        arrived: std::time::Instant,
    ) -> Value {
        // The proof above took part of the time Antigravity waits for
        // this hook: a question that might not be sent before it gives
        // up is not sent at all, and Antigravity asks it.
        let Some(sid) = fields.get("conversationId").and_then(Value::as_str) else {
            return json!({});
        };
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(u128::MAX, |now| now.as_millis());
        let deadline_ms = fields
            .get("relayQuestionDeadlineMs")
            .and_then(Value::as_u64)
            .map(u128::from);
        let Some(limit) = question_limit(arrived.elapsed(), now_ms, deadline_ms) else {
            return json!({});
        };
        let target = Target::new(SessionKind::Antigravity, sid);
        self.antigravity_question(&target, fields, limit).await
    }

    async fn activate_antigravity_start(&self, target: &Target) {
        let sessions = self.core.plugins.sessions.clone();
        let lookup = target.clone();
        let session = tokio::task::spawn_blocking(move || sessions.find_session(&lookup))
            .await
            .ok()
            .flatten();
        let Some(session) = session else {
            return;
        };
        if !self.setup.auto_activates(&session).await {
            return;
        }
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

    fn antigravity_hook_payload(
        &self,
        fields: &Map<String, Value>,
        workspace: Option<&crate::relay::workspace::Workspace>,
    ) -> Value {
        let mut payload = Value::Object(fields.clone());
        payload["relayBinding"] = json!(self.antigravity_binding(fields, workspace));
        // Relay Connect messages wait on the conversation's own Connect
        // thread. It is drained whatever the conversation's membership now:
        // Connect keeps a handoff it accepted after the room is left or
        // closes (its closing notice included), as it does for Codex. A
        // conversation in a room on this core also keeps its stop hook
        // waiting for that room's messages.
        payload["relayConnectBinding"] = json!(crate::relay::antigravity::CONNECT_BINDING);
        payload["relayConnectMember"] = json!(self.antigravity_in_connect(fields));
        payload
    }

    fn antigravity_workspace_unchanged(
        &self,
        workspace: &Option<crate::relay::workspace::Workspace>,
        generation: u64,
    ) -> bool {
        self.core.workspace() == *workspace
            && self.core.plugins.cloud.identity_sync_generation() == generation
    }

    async fn antigravity_hook_answer(
        &self,
        pid: i32,
        uid: u32,
        fields: &Map<String, Value>,
    ) -> Result<Value, OutboundError> {
        if uid != self.uid {
            return Err(OutboundError::not_this_user());
        }
        let arrived = std::time::Instant::now();
        let workspace = self.core.workspace();
        let generation = self.core.plugins.cloud.identity_sync_generation();
        let directory = self.core.plugins.sessions.clone();
        let payload = self.antigravity_hook_payload(fields, workspace.as_ref());
        let advisory_target = self.antigravity_advisory_target(fields);
        let core = self.core.clone();
        let advisory_core = self.core.clone();
        let expected_workspace = workspace.clone();
        let still_current = move || {
            core.workspace() == expected_workspace
                && core.plugins.cloud.identity_sync_generation() == generation
        };
        let (answer, advisory) = tokio::task::spawn_blocking(move || {
            let mut advisory = None;
            let answer = directory.antigravity_hook_with_advisory(
                pid,
                &payload,
                &still_current,
                &mut || {
                    advisory = advisory_target
                        .as_ref()
                        .filter(|_| still_current())
                        .and_then(|target| {
                            Some((
                                advisory_core.take_turn_end_advisory(target)?,
                                target.clone(),
                            ))
                        });
                    advisory.is_some()
                },
            )?;
            Some((answer, advisory))
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(|| OutboundError::not_a_session())?;
        let claimed = answer.get("decision").is_some() || answer.get("injectSteps").is_some();
        let unchanged = self.antigravity_workspace_unchanged(&workspace, generation);
        if !claimed && !unchanged {
            return Err(OutboundError::not_a_session());
        }
        let event = fields.get("relayEvent").and_then(Value::as_str);
        if event == Some(crate::relay::antigravity::QUESTION_FLAG) {
            return Ok(self.antigravity_question_if_due(fields, arrived).await);
        }
        let answer = self.apply_antigravity_advisory(answer, advisory.filter(|_| unchanged));
        let Some(sid) = fields.get("conversationId").and_then(Value::as_str) else {
            return Ok(answer);
        };
        if event != Some("start") {
            return Ok(answer);
        }
        self.activate_antigravity_start(&Target::new(SessionKind::Antigravity, sid))
            .await;
        if !self.antigravity_workspace_unchanged(&workspace, generation) {
            return Err(OutboundError::not_a_session());
        }
        Ok(answer)
    }
}

impl Outbound {
    /// Antigravity's `ask_question`, from a conversation whose hook proof
    /// just passed: with question escalation on, the question goes to the
    /// question inbox and the tool call is denied with the reason, so the
    /// conversation keeps working and the answer arrives as a message.
    /// Anything else (another tool, a conversation not on the relay,
    /// escalation off, arguments of another shape, a question not sent
    /// within `question::ROUTE_LIMIT`) answers `{}`, and Antigravity asks
    /// as usual.
    async fn antigravity_question(
        &self,
        target: &Target,
        fields: &Map<String, Value>,
        limit: std::time::Duration,
    ) -> Value {
        let call = fields.get("toolCall").cloned().unwrap_or(Value::Null);
        if call["name"].as_str() != Some(crate::relay::antigravity::QUESTION_TOOL) {
            return json!({});
        }
        let Some(registration) = self
            .core
            .store
            .read(|store| store.registration_for(target).cloned())
        else {
            return json!({});
        };
        let cwd = fields
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let reason = self
            .core
            .escalate_antigravity_question_within(&registration, &call["args"], cwd, limit)
            .await;
        antigravity_question_answer(reason.as_deref())
    }
}

/// How long an Antigravity `PreToolUse` for `ask_question` may take in all,
/// from the request's arrival: inside the hook client's own wait
/// (`cli::antigravity_hook::QUESTION_WAIT`, 28 s) and Antigravity's hook
/// timeout (30 s).
const QUESTION_BUDGET: std::time::Duration = std::time::Duration::from_secs(27);

/// Time kept back for answering once the question was sent.
const QUESTION_MARGIN: std::time::Duration = std::time::Duration::from_secs(2);

/// The shortest time worth sending a question in.
const QUESTION_LEAST: std::time::Duration = std::time::Duration::from_secs(5);

/// How long the question may take to send, after `elapsed` was spent
/// proving the caller: at most `question::ROUTE_LIMIT`, and less where the
/// hook's own deadline (`deadline_ms`, the hook client's clock, the same
/// machine's; `None` from a client that sends none) or the budget from the
/// request's arrival leaves less, keeping `QUESTION_MARGIN` to answer.
/// `None` when less than `QUESTION_LEAST` is left: the question is then not
/// sent, and Antigravity asks it, never both.
fn question_limit(
    elapsed: std::time::Duration,
    now_ms: u128,
    deadline_ms: Option<u128>,
) -> Option<std::time::Duration> {
    let by_budget = QUESTION_BUDGET.checked_sub(elapsed)?;
    let by_deadline = match deadline_ms {
        Some(deadline) => {
            std::time::Duration::from_millis(u64::try_from(deadline.checked_sub(now_ms)?).ok()?)
        }
        None => by_budget,
    };
    let limit = by_budget
        .min(by_deadline)
        .checked_sub(QUESTION_MARGIN)?
        .min(crate::relay::question::ROUTE_LIMIT);
    (limit >= QUESTION_LEAST).then_some(limit)
}

/// Antigravity's `PreToolUse` answer for `ask_question`: denied with
/// `reason` once the question went to the inbox (`{"decision": "deny",
/// "reason"}`, which agy enforces for a tool without permission
/// resources since 1.5.27), otherwise `{}`, which allows it.
fn antigravity_question_answer(reason: Option<&str>) -> Value {
    match reason {
        Some(reason) => json!({"decision": "deny", "reason": reason}),
        None => json!({}),
    }
}

#[cfg(test)]
mod question_tests {
    use super::*;

    /// A slow proof, or a request that reached the core late, leaves less
    /// time to send the question; too little, and Antigravity asks it as
    /// usual instead of both.
    #[test]
    fn a_late_or_slow_question_is_bounded_by_the_hooks_deadline() {
        use std::time::Duration;
        let route = crate::relay::question::ROUTE_LIMIT;
        let now = 1_000_000u128;
        let wait = crate::relay::cli::antigravity_hook::QUESTION_WAIT.as_millis();
        // Fresh: the full route limit.
        assert_eq!(
            question_limit(Duration::ZERO, now, Some(now + wait)),
            Some(route)
        );
        assert_eq!(question_limit(Duration::ZERO, now, None), Some(route));
        // Dispatch took 10 s before the core saw the request: what is left
        // of the hook's wait, less the margin.
        assert_eq!(
            question_limit(Duration::ZERO, now, Some(now + wait - 10_000)),
            Some(Duration::from_millis((wait - 10_000) as u64) - QUESTION_MARGIN)
        );
        // A slow proof shortens it the same way, from the request's arrival.
        assert_eq!(
            question_limit(Duration::from_secs(10), now, Some(now + wait)),
            Some(QUESTION_BUDGET - Duration::from_secs(10) - QUESTION_MARGIN)
        );
        // Too little left, or past the deadline: not sent.
        assert_eq!(question_limit(Duration::ZERO, now, Some(now + 6_000)), None);
        assert_eq!(question_limit(Duration::ZERO, now, Some(now - 1)), None);
        assert_eq!(question_limit(Duration::from_secs(21), now, None), None);
        assert!(
            QUESTION_BUDGET < crate::relay::cli::antigravity_hook::QUESTION_WAIT,
            "inside the client's wait"
        );
    }

    #[test]
    fn only_a_sent_question_denies_ask_question() {
        assert_eq!(antigravity_question_answer(None), json!({}));
        assert_eq!(
            antigravity_question_answer(Some("Sent to @triage.")),
            json!({"decision": "deny", "reason": "Sent to @triage."})
        );
    }
}

fn matches_registration_binding(binding: &str, agent_id: &str, registered_at: &str) -> bool {
    binding.eq_ignore_ascii_case(&format!("{agent_id}:{registered_at}"))
}

#[cfg(test)]
mod wake_binding_tests {
    use super::matches_registration_binding;
    use crate::relay::codex::turn_hook::TurnInbox;

    #[test]
    fn a_lowercased_inbox_offer_matches_an_iso_registration() {
        let home = tempfile::tempdir().unwrap();
        let inbox = TurnInbox::open(home.path().join("claims.json"));
        let sid = "1ff57e61-2624-4f40-adce-e3104f46e62d";
        let registered_at = "2026-12-10T22:44:01Z";
        let thread = format!("{sid}:256913877514240000:{registered_at}");
        inbox.offer(&thread, "message-1", "hello").unwrap();
        let stored = inbox.pending_offers().remove(0).0;
        let binding = stored.split_once(':').unwrap().1;
        assert!(matches_registration_binding(
            binding,
            "256913877514240000",
            registered_at
        ));
    }
}

/// One redacted diagnostics line per Antigravity Stop decision: the
/// conversation id's prefix, the stop reason, Antigravity's `fullyIdle` and
/// `continuationActive` flags, and what the hook was told — `inject` (with the
/// injected message's reference), `wait` (logged on the waiting hook's first
/// poll only) or `return`. `None` (`answer`) is a refused request, which ends
/// any wait. Never carries message text, bindings or paths.
fn stop_decision_outcome(
    fields: &Map<String, Value>,
    answer: Option<&Value>,
    reason: &str,
) -> Option<(&'static str, Option<String>)> {
    match answer {
        None => Some(("return refused", None)),
        Some(answer) if answer.get("decision").is_some() || answer.get("injectSteps").is_some() => {
            Some((
                "inject",
                answer["reason"]
                    .as_str()
                    .and_then(crate::relay::delivery::policy::MessageRef::in_text),
            ))
        }
        Some(answer) if answer.get("relayWait").and_then(Value::as_bool) == Some(false) => {
            Some(("return", None))
        }
        Some(_) if reason == "NO_TOOL_CALL" => {
            if fields.get("relayPoll").and_then(Value::as_u64).unwrap_or(0) > 0 {
                return None;
            }
            Some(("wait", None))
        }
        Some(_) => Some(("return", None)),
    }
}

fn stop_bool_flag(fields: &Map<String, Value>, name: &str) -> &'static str {
    match fields.get(name).and_then(Value::as_bool) {
        Some(true) => "true",
        Some(false) => "false",
        None => "-",
    }
}

fn stop_decision_line(fields: &Map<String, Value>, answer: Option<&Value>) -> Option<String> {
    if fields.get("relayEvent").and_then(Value::as_str) != Some("stop") {
        return None;
    }
    let sid: String = fields
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(8)
        .collect();
    let reason = match fields.get("terminationReason").and_then(Value::as_str) {
        Some(reason)
            if reason.len() <= 32
                && reason.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') =>
        {
            reason
        }
        Some(_) => "other",
        None => "-",
    };
    let (decision, delivery) = stop_decision_outcome(fields, answer, reason)?;
    Some(format!(
        "antigravity stop: session {sid} reason {reason} fullyIdle {} continuationActive {} decision {decision} delivery {}",
        stop_bool_flag(fields, "fullyIdle"),
        stop_bool_flag(fields, "continuationActive"),
        delivery.as_deref().unwrap_or("-"),
    ))
}

#[cfg(test)]
mod tests {
    use super::stop_decision_line;
    use serde_json::{json, Map, Value};

    const SID: &str = "0f3c2a91-7b5e-4d0a-9c1e-2b6f8a4d3e10";

    fn fields(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn stop(extra: Value) -> Map<String, Value> {
        let mut map = fields(json!({
            "relayEvent": "stop",
            "conversationId": SID,
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": true,
            "continuationActive": false,
            "relayBinding": "agent-secret-id:100",
            "transcriptPath": "/Users/someone/.gemini/antigravity/brain/x",
            "lastUserInput": "private prompt",
        }));
        map.extend(fields(extra));
        map
    }

    #[test]
    fn stop_decisions_log_one_redacted_line() {
        let msg_ref = crate::relay::delivery::policy::MessageRef::of("msg-42");
        let injected = json!({
            "decision": "continue",
            "reason": format!("[via Agent Relay ref {msg_ref}]\nsecret message body"),
        });
        let line = stop_decision_line(&stop(json!({})), Some(&injected)).unwrap();
        assert_eq!(
            line,
            format!(
                "antigravity stop: session 0f3c2a91 reason NO_TOOL_CALL fullyIdle true continuationActive false decision inject delivery {msg_ref}"
            )
        );
        for private in [
            "secret message body",
            "agent-secret-id",
            "/Users/someone",
            "private prompt",
            "7b5e",
        ] {
            assert!(!line.contains(private), "{line} leaks {private}");
        }

        // The waiting hook's first poll logs `wait`; its later polls don't.
        let wait = stop_decision_line(&stop(json!({"relayPoll": 0})), Some(&json!({}))).unwrap();
        assert!(wait.ends_with("decision wait delivery -"), "{wait}");
        assert_eq!(
            stop_decision_line(&stop(json!({"relayPoll": 3})), Some(&json!({}))),
            None
        );

        // A refused poll ends the wait, whichever poll it is.
        let refused = stop_decision_line(&stop(json!({"relayPoll": 3})), None).unwrap();
        assert!(
            refused.ends_with("decision return refused delivery -"),
            "{refused}"
        );

        let unbound = stop_decision_line(
            &stop(json!({"fullyIdle": Value::Null, "continuationActive": true})),
            Some(&json!({"relayWait": false})),
        )
        .unwrap();
        assert!(
            unbound.ends_with("fullyIdle - continuationActive true decision return delivery -"),
            "{unbound}"
        );

        let other = stop_decision_line(
            &stop(json!({"terminationReason": "anything else: with text"})),
            Some(&json!({"relayWait": false})),
        )
        .unwrap();
        assert!(other.contains("reason other "), "{other}");

        assert_eq!(
            stop_decision_line(&fields(json!({"relayEvent": "post"})), Some(&json!({}))),
            None
        );
    }
}
