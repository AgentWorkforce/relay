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
        let answer = self.antigravity_hook_answer(pid, uid, fields).await;
        if let Some(line) = stop_decision_line(fields, answer.as_ref().ok()) {
            crate::relay::diagnostics::write(format_args!("{line}"));
        }
        answer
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
        let workspace = self.core.workspace();
        let generation = self.core.plugins.cloud.identity_sync_generation();
        let directory = self.core.plugins.sessions.clone();
        let mut payload = Value::Object(fields.clone());
        let binding = fields
            .get("conversationId")
            .and_then(Value::as_str)
            .and_then(|sid| {
                let workspace = workspace.as_ref()?;
                self.core.store.read(|store| {
                    store
                        .registration_for(&Target::new(SessionKind::Antigravity, sid))
                        .filter(|r| {
                            r.base_url == workspace.base_url
                                && self.core.key_for(r).as_ref() == Some(&workspace.key)
                        })
                        .map(|r| format!("{}:{}", r.agent_id, r.registered_at))
                })
            });
        payload["relayBinding"] = json!(binding);
        // Relay Connect messages wait on the conversation's own Connect
        // thread. It is drained whatever the conversation's membership now:
        // Connect keeps a handoff it accepted after the room is left or
        // closes (its closing notice included), as it does for Codex. A
        // conversation in a room on this core also keeps its stop hook
        // waiting for that room's messages.
        let in_connect = fields
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|sid| crate::relay::store::is_uuid(sid))
            .is_some_and(|sid| {
                self.core
                    .connect
                    .lock()
                    .unwrap()
                    .sessions
                    .contains_key(&Target::new(SessionKind::Antigravity, sid).key())
            });
        payload["relayConnectBinding"] = json!(crate::relay::antigravity::CONNECT_BINDING);
        payload["relayConnectMember"] = json!(in_connect);
        let advisory_target = fields
            .get("conversationId")
            .and_then(Value::as_str)
            .filter(|sid| crate::relay::store::is_uuid(sid))
            .filter(|_| {
                fields.get("relayEvent").and_then(Value::as_str) == Some("stop")
                    && fields.get("terminationReason").and_then(Value::as_str)
                        == Some("NO_TOOL_CALL")
            })
            .map(|sid| Target::new(SessionKind::Antigravity, sid))
            .filter(|target| self.core.has_turn_end_advisory(target));
        let core = self.core.clone();
        let expected_workspace = workspace.clone();
        let still_current = move || {
            core.workspace() == expected_workspace
                && core.plugins.cloud.identity_sync_generation() == generation
        };
        let answer = tokio::task::spawn_blocking(move || {
            directory.antigravity_hook(pid, &payload, &still_current)
        })
        .await
        .ok()
        .flatten()
        .ok_or_else(OutboundError::not_a_session)?;
        let claimed = answer.get("decision").is_some() || answer.get("injectSteps").is_some();
        let unchanged = self.core.workspace() == workspace
            && self.core.plugins.cloud.identity_sync_generation() == generation;
        if !claimed && !unchanged {
            return Err(OutboundError::not_a_session());
        }
        let answer = match advisory_target
            .filter(|_| unchanged)
            .and_then(|target| Some((self.core.take_turn_end_advisory(&target)?, target)))
        {
            Some((advisory, target)) => {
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
            None => answer,
        };
        let Some(sid) = fields.get("conversationId").and_then(Value::as_str) else {
            return Ok(answer);
        };
        if fields.get("relayEvent").and_then(Value::as_str) != Some("start") {
            return Ok(answer);
        }
        let target = Target::new(SessionKind::Antigravity, sid);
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
                    .read(|store| store.registration_for(&target).is_none())
                    && tokio::time::Instant::now() < until
                {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        }
        if self.core.workspace() != workspace
            || self.core.plugins.cloud.identity_sync_generation() != generation
        {
            return Err(OutboundError::not_a_session());
        }
        Ok(answer)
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
    let flag = |name: &str| match fields.get(name).and_then(Value::as_bool) {
        Some(true) => "true",
        Some(false) => "false",
        None => "-",
    };
    let (decision, delivery) = match answer {
        None => ("return refused", None),
        Some(answer) if answer.get("decision").is_some() || answer.get("injectSteps").is_some() => {
            (
                "inject",
                answer["reason"]
                    .as_str()
                    .and_then(crate::relay::delivery::policy::MessageRef::in_text),
            )
        }
        Some(answer) if answer.get("relayWait").and_then(Value::as_bool) == Some(false) => {
            ("return", None)
        }
        Some(_) if reason == "NO_TOOL_CALL" => {
            if fields.get("relayPoll").and_then(Value::as_u64).unwrap_or(0) > 0 {
                return None;
            }
            ("wait", None)
        }
        Some(_) => ("return", None),
    };
    Some(format!(
        "antigravity stop: session {sid} reason {reason} fullyIdle {} continuationActive {} decision {decision} delivery {}",
        flag("fullyIdle"),
        flag("continuationActive"),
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
