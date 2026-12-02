//! Owned, frozen pre-HTTP automatic answers. Ordinary automatic messages do
//! not acquire OP enrollment/proofs. A per-owner OS lock serializes automatic
//! producers across processes; OP arbitration remains in the Core store CAS.
use crate::relay::daemon::Core;
use crate::relay::store::{AutomaticReplyAttempt, Registration, Reply, Store};

fn sender_scope(
    store: &Store,
    owner_id: &str,
    target: &crate::relay::store::Target,
) -> Option<(Registration, String, Option<String>)> {
    let owner = store
        .registrations
        .iter()
        .find(|r| r.agent_id == owner_id && &r.target == target && r.final_answers_on())?;
    let (effective, _) = store.credential_named(&owner.name)?;
    let sender = effective
        .alias
        .as_ref()
        .map(|a| a.agent_id.clone())
        .or_else(|| store.launch_gate_of(owner).map(|g| g.agent_id.clone()))
        .unwrap_or_else(|| effective.agent_id.clone());
    let invocation_id = owner
        .spawn
        .as_ref()
        .map(|spawn| spawn.invocation_id.clone());
    Some((effective, sender, invocation_id))
}

fn current_scope(
    store: &Store,
    registration: &Registration,
    attempt: &AutomaticReplyAttempt,
) -> bool {
    if registration.target != attempt.target {
        return false;
    }
    // The invocation-bound launch view determines both actual token actor
    // and Gate origin; a raw persisted registration can name another URL.
    sender_scope(store, &attempt.agent_id, &attempt.target).is_some_and(
        |(effective, sender, invocation)| {
            effective.base_url == attempt.base_url
                && sender == attempt.sender_agent_id
                && invocation == attempt.invocation_id
        },
    )
}

impl Core {
    pub(super) fn automatic_reply_lock(&self, reply: &Reply) -> Option<std::fs::File> {
        let path = self.store.path();
        let parent = path.parent()?;
        let key = crate::relay::op_sender::sha256_hex(reply.agent_id.as_bytes());
        crate::platform::fs::try_lock_exclusive(&parent.join(format!("automatic-reply-{key}.lock")))
            .ok()
            .flatten()
    }

    pub(super) fn pending_automatic_text(&self, reply: &Reply) -> Option<String> {
        self.store.read(|s| {
            s.automatic_reply_attempts
                .iter()
                .flatten()
                .find(|a| {
                    a.agent_id == reply.agent_id
                        && a.message_id == reply.message_id
                        && !a.may_have_sent
                })
                .map(|a| a.text.clone())
        })
    }

    pub(super) fn reserve_automatic_reply(
        &self,
        reply: &Reply,
        registration: &Registration,
        text: &str,
    ) -> Result<Option<AutomaticReplyAttempt>, crate::relay::store::StoreError> {
        let Some((sender_agent_id, invocation_id)) = self.store.read(|s| {
            sender_scope(s, &reply.agent_id, &registration.target)
                .map(|(_, id, invocation)| (id, invocation))
        }) else {
            return Ok(None);
        };
        let candidate = AutomaticReplyAttempt {
            agent_id: reply.agent_id.clone(),
            message_id: reply.message_id.clone(),
            nonce: crate::relay::store::random_uuid(),
            sender_agent_id,
            invocation_id,
            base_url: registration.base_url.clone(),
            target: registration.target.clone(),
            destination: reply.destination.clone(),
            text: text.into(),
            request_key: format!("desktop-reply-{}-{}", reply.agent_id, reply.message_id),
            may_have_sent: false,
        };
        self.store.update_current(|s| {
            if !current_scope(s, registration, &candidate) {
                return None;
            }
            // Never take a protected owner's visible claim, even if a
            // mixed writer left its row's claimed flag unset.
            if s.reply_claims
                .iter()
                .flatten()
                .any(|c| c.agent_id == reply.agent_id && c.message_id == reply.message_id)
            {
                return None;
            }
            if let Some(existing) = s
                .automatic_reply_attempts
                .iter()
                .flatten()
                .find(|a| a.agent_id == reply.agent_id && a.message_id == reply.message_id)
            {
                return (!existing.may_have_sent
                    && current_scope(s, registration, existing)
                    && existing.destination == reply.destination)
                    .then(|| existing.clone());
            }
            let row = s
                .replies
                .iter_mut()
                .flatten()
                .find(|r| r.agent_id == reply.agent_id && r.message_id == reply.message_id)?;
            if row.claimed == Some(true) || row.destination != reply.destination {
                return None;
            }
            row.claimed = Some(true);
            s.automatic_reply_attempts
                .get_or_insert_with(Vec::new)
                .push(candidate.clone());
            Some(candidate)
        })
    }

    fn settle_automatic_reply(&self) -> std::io::Result<()> {
        #[cfg(test)]
        if super::claim_save_failures::settle_armed(&self.store.path()) {
            return Err(std::io::Error::other(
                "injected automatic claim settlement failure",
            ));
        }
        self.store.settle_durable()
    }

    /// The owner OS guard remains held through this call and HTTP. A
    /// failed pre-HTTP settlement can restore only this nonce, never a
    /// protected or different automatic producer's claim. A rollback that
    /// cannot settle remains crash-ambiguous; no unsent promise is made.
    pub(super) fn admit_automatic_reply(
        &self,
        attempt: &AutomaticReplyAttempt,
        registration: &Registration,
    ) -> bool {
        let changed = self.store.update_current(|s| {
            if !current_scope(s, registration, attempt)
                || s.reply_claims
                    .iter()
                    .flatten()
                    .any(|c| c.agent_id == attempt.agent_id && c.message_id == attempt.message_id)
            {
                return false;
            }
            if !s.replies.iter().flatten().any(|r| {
                r.agent_id == attempt.agent_id
                    && r.message_id == attempt.message_id
                    && r.claimed == Some(true)
                    && r.destination == attempt.destination
            }) {
                return false;
            }
            let Some(current) = s.automatic_reply_attempts.iter_mut().flatten().find(|a| {
                a.agent_id == attempt.agent_id
                    && a.message_id == attempt.message_id
                    && a.nonce == attempt.nonce
                    && !a.may_have_sent
            }) else {
                return false;
            };
            current.may_have_sent = true;
            true
        });
        if !matches!(changed, Ok(true)) {
            return false;
        }
        if self.settle_automatic_reply().is_ok() {
            return true;
        }
        // No HTTP occurred in this execution. Use a fresh merged CAS, not
        // remember/unsaved state that could later overwrite another process.
        if self
            .store
            .update_current(|s| {
                if let Some(current) = s.automatic_reply_attempts.iter_mut().flatten().find(|a| {
                    a.agent_id == attempt.agent_id
                        && a.message_id == attempt.message_id
                        && a.nonce == attempt.nonce
                }) {
                    current.may_have_sent = false;
                }
            })
            .is_ok()
        {
            let _ = self.settle_automatic_reply();
        }
        false
    }

    /// Called only after actual HTTP. A definite 401 may release this own
    /// attempt for the existing Gate renewal behavior; other outcomes keep
    /// the claimed row and can never replay an uncertain automatic POST.
    pub(super) fn finish_automatic_reply(
        &self,
        attempt: &AutomaticReplyAttempt,
        refused_bearer: bool,
    ) {
        let _ =
            self.store.update_current(|s| {
                let ours = s.automatic_reply_attempts.iter().flatten().any(|a| {
                    a.agent_id == attempt.agent_id
                        && a.message_id == attempt.message_id
                        && a.nonce == attempt.nonce
                });
                if !ours {
                    return;
                }
                if refused_bearer {
                    if let Some(row) = s.replies.iter_mut().flatten().find(|r| {
                        r.agent_id == attempt.agent_id && r.message_id == attempt.message_id
                    }) {
                        row.claimed = None;
                    }
                }
                if let Some(attempts) = s.automatic_reply_attempts.as_mut() {
                    attempts.retain(|a| a.nonce != attempt.nonce);
                    if attempts.is_empty() {
                        s.automatic_reply_attempts = None;
                    }
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::{GateEnrolment, LaunchGate};
    use crate::relay::workspace::Secret;
    #[test]
    fn a_launched_scope_uses_its_bound_gate_origin_and_actual_sender() {
        let owner: Registration = serde_json::from_value(serde_json::json!({
            "name":"worker", "agentID":"persisted-owner", "baseURL":"https://original.example",
            "target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
            "registeredAt":"2026-12-02T00:00:00Z", "replyWithFinalAnswer":true,
            "spawn":{"nodeID":"node", "nodeName":"host", "invocationID":"launch-one", "harness":"codex", "gateLaunch":true}
        })).unwrap();
        let mut store = Store::default();
        store.add(owner.clone(), Secret::new("at_unused"));
        store.launch_gates.0.insert(
            "worker".into(),
            LaunchGate {
                invocation_id: "launch-one".into(),
                gate_url: "https://gate.example".into(),
                agent_id: "actual-launched-sender".into(),
                token: Secret::new("rg_launch"),
                gate: GateEnrolment {
                    recovery: None,
                    expires_at: "2099-01-01T00:00:00Z".into(),
                    renew_at: "2098-01-01T00:00:00Z".into(),
                },
            },
        );
        let (effective, sender, invocation_id) =
            sender_scope(&store, &owner.agent_id, &owner.target).unwrap();
        assert_eq!(effective.base_url, "https://gate.example");
        assert_eq!(sender, "actual-launched-sender");
        let attempt = AutomaticReplyAttempt {
            agent_id: owner.agent_id.clone(),
            message_id: "42".into(),
            nonce: "nonce".into(),
            sender_agent_id: sender,
            invocation_id,
            base_url: effective.base_url.clone(),
            target: owner.target.clone(),
            destination: crate::relay::store::Destination::thread("42"),
            text: "frozen".into(),
            request_key: "key".into(),
            may_have_sent: false,
        };
        assert!(current_scope(&store, &effective, &attempt));
        store.registrations[0].spawn.as_mut().unwrap().invocation_id = "replacement".into();
        store
            .launch_gates
            .0
            .get_mut("worker")
            .unwrap()
            .invocation_id = "replacement".into();
        assert!(
            !current_scope(&store, &effective, &attempt),
            "even a new bound invocation with the same origin and sender cannot replay"
        );
        store.registrations[0].spawn.as_mut().unwrap().invocation_id = "launch-one".into();
        store
            .launch_gates
            .0
            .get_mut("worker")
            .unwrap()
            .invocation_id = "launch-one".into();
        store
            .launch_gates
            .0
            .get_mut("worker")
            .unwrap()
            .invocation_id = "replacement".into();
        assert!(
            !current_scope(&store, &effective, &attempt),
            "a changed invocation supplies no old launch authority"
        );
        store
            .launch_gates
            .0
            .get_mut("worker")
            .unwrap()
            .invocation_id = "launch-one".into();
        store.launch_gates.0.get_mut("worker").unwrap().agent_id = "other-sender".into();
        assert!(
            !current_scope(&store, &effective, &attempt),
            "a new sender never replays the frozen attempt"
        );
    }
}
