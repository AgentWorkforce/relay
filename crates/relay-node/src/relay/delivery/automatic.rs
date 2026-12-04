//! Owned, frozen pre-HTTP automatic answers. Ordinary automatic messages do
//! not acquire OP enrollment/proofs. A per-owner OS lock serializes automatic
//! producers across processes; OP arbitration remains in the Core store CAS.
use crate::relay::daemon::Core;
use crate::relay::store::{AutomaticReplyAttempt, Registration, Reply, Store};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CapturedSender {
    sender_agent_id: String,
    invocation_id: Option<String>,
}
impl CapturedSender {
    pub(super) fn identity(&self) -> (String, Option<String>) {
        (self.sender_agent_id.clone(), self.invocation_id.clone())
    }
}

pub(super) fn sender_scope(
    store: &Store,
    owner_id: &str,
    target: &crate::relay::store::Target,
) -> Option<(Registration, CapturedSender)> {
    if !store.registrations.iter().any(|owner| {
        owner.agent_id == owner_id && &owner.target == target && owner.final_answers_on()
    }) {
        return None;
    }
    sender_identity_scope(store, owner_id, target)
}

// Identity/credential lookup also serves proven-unsent cancellation. Turning
// automatic replies off does not make otherwise unchanged credentials unknown.
fn sender_identity_scope(
    store: &Store,
    owner_id: &str,
    target: &crate::relay::store::Target,
) -> Option<(Registration, CapturedSender)> {
    let owner = store
        .registrations
        .iter()
        .find(|r| r.agent_id == owner_id && &r.target == target)?;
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
    Some((
        effective,
        CapturedSender {
            sender_agent_id: sender,
            invocation_id,
        },
    ))
}

fn current_scope(
    store: &Store,
    registration: &Registration,
    attempt: &AutomaticReplyAttempt,
) -> bool {
    registration.target == attempt.target
        && store
            .registrations
            .iter()
            .any(|r| r.agent_id == attempt.agent_id && r.final_answers_on())
        && store.automatic_attempt_scope(attempt)
            == crate::relay::store::AutomaticAttemptScope::Current
}

// More than one witness is persisted ambiguity, including identical duplicate
// tuples. An exact producer cleanup is not authority to elect the remaining
// witness while the parent is live. Explicit row retirement/pruning may remove
// that parent's whole history; ordinary cleanup must keep it closed.
// A nonce is scoped to its durable answer owner/parent. A valid persisted
// list or volatile cleanup list may contain another parent's same nonce.
fn same_attempt_identity(a: &AutomaticReplyAttempt, b: &AutomaticReplyAttempt) -> bool {
    a.agent_id == b.agent_id && a.message_id == b.message_id && a.nonce == b.nonce
}

fn ambiguous_automatic_parent(store: &Store, reply: &Reply) -> bool {
    store
        .automatic_reply_attempts
        .iter()
        .flatten()
        .filter(|a| a.agent_id == reply.agent_id && a.message_id == reply.message_id)
        .take(2)
        .count()
        > 1
}

fn reserve(
    store: &crate::relay::store::StoreHandle,
    reply: &Reply,
    registration: &Registration,
    text: &str,
    captured: &CapturedSender,
) -> Result<Option<AutomaticReplyAttempt>, crate::relay::store::StoreError> {
    let candidate = AutomaticReplyAttempt {
        agent_id: reply.agent_id.clone(),
        message_id: reply.message_id.clone(),
        nonce: crate::relay::store::random_uuid(),
        sender_agent_id: captured.sender_agent_id.clone(),
        invocation_id: captured.invocation_id.clone(),
        base_url: registration.base_url.clone(),
        target: registration.target.clone(),
        destination: reply.destination.clone(),
        text: text.into(),
        request_key: format!("desktop-reply-{}-{}", reply.agent_id, reply.message_id),
        may_have_sent: false,
    };
    store.update_current(|s| {
        if !current_scope(s, registration, &candidate) {
            return None;
        }
        if ambiguous_automatic_parent(s, reply) {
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

// A cached classification is not delete authority for a queued answer.
pub(super) fn discard_integration_reply(
    store: &crate::relay::store::StoreHandle,
    reply: &Reply,
    registration: &Registration,
    captured: &CapturedSender,
) -> Result<bool, crate::relay::store::StoreError> {
    store.update_current(|s| {
        let Some((current, sender)) = sender_scope(s, &reply.agent_id, &registration.target) else {
            return false;
        };
        if current != *registration
            || sender != *captured
            || !reply.targets_integration(&current)
            || s.reply_claims
                .iter()
                .flatten()
                .any(|c| c.agent_id == reply.agent_id && c.message_id == reply.message_id)
            || !s.replies.iter().flatten().any(|r| r == reply)
        {
            return false;
        }
        if let Some(rows) = s.replies.as_mut() {
            rows.retain(|r| r != reply);
            if rows.is_empty() {
                s.replies = None;
            }
        }
        true
    })
}

impl Core {
    pub(super) fn automatic_reply_lock(&self, reply: &Reply) -> Option<std::fs::File> {
        self.automatic_owner_lock(&reply.agent_id)
    }

    /// Nonblocking producer guard; absence means defer, not process exit.
    pub(crate) fn automatic_owner_lock(&self, agent_id: &str) -> Option<std::fs::File> {
        let path = self.store.path();
        let parent = path.parent()?;
        let key = crate::relay::op_sender::sha256_hex(agent_id.as_bytes());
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
        captured: &CapturedSender,
    ) -> Result<Option<AutomaticReplyAttempt>, crate::relay::store::StoreError> {
        reserve(&self.store, reply, registration, text, captured)
    }

    fn settle_automatic_reply(
        &self,
        admission: Option<&AutomaticReplyAttempt>,
    ) -> std::io::Result<()> {
        #[cfg(test)]
        if super::claim_save_failures::settle_armed(&self.store.path()) {
            if super::claim_save_failures::rollback_armed(&self.store.path()) {
                self.store.fail_writes(true);
            }
            return Err(std::io::Error::other(
                "injected automatic claim settlement failure",
            ));
        }
        if let Some(attempt) = admission {
            #[cfg(test)]
            admission_settlement_probe::run(&self.store.path());
            let mut possible = attempt.clone();
            possible.may_have_sent = true;
            match self.store.settle_automatic_reply_attempt(&possible) {
                Ok(true) => Ok(()),
                Ok(false) => Err(std::io::Error::other(
                    "automatic dispatch witness is not current",
                )),
                Err(_) => Err(std::io::Error::other(
                    "automatic dispatch witness could not be settled",
                )),
            }
        } else {
            self.store.settle_durable()
        }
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
        let changed =
            self.store.update_current(|s| {
                if !current_scope(s, registration, attempt)
                    || s.reply_claims.iter().flatten().any(|c| {
                        c.agent_id == attempt.agent_id && c.message_id == attempt.message_id
                    })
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
                if attempt.may_have_sent {
                    return false;
                }
                let mut candidates = s.automatic_reply_attempts.iter().flatten().filter(|a| {
                    a.agent_id == attempt.agent_id && a.message_id == attempt.message_id
                });
                if candidates.next() != Some(attempt) || candidates.next().is_some() {
                    return false;
                }
                let Some(current) = s
                    .automatic_reply_attempts
                    .iter_mut()
                    .flatten()
                    .find(|a| *a == attempt)
                else {
                    return false;
                };
                current.may_have_sent = true;
                true
            });
        if !matches!(changed, Ok(true)) {
            return false;
        }
        if self.settle_automatic_reply(Some(attempt)).is_ok() {
            return true;
        }
        // Preserve this execution's zero-HTTP observation even when the
        // rollback write fails. It grants no other handle a replay right.
        self.recover_automatic_reply(
            attempt,
            crate::relay::store::AutomaticReplyRecovery::RestoreUnsent,
        );
        false
    }

    /// Process a local zero-HTTP/refusal observation before extracting a body. A successful
    /// CAS and directory settlement are separate phases: an absent nonce alone
    /// never proves this process released it, and a foreign nonce is untouched.
    pub(super) fn cleanup_automatic_release(&self, reply: &Reply) -> bool {
        use crate::relay::store::AutomaticAttemptScope;
        let Some(memo) = self.store.read(|s| {
            s.automatic_reply_releases
                .0
                .iter()
                .find(|r| {
                    r.attempt.agent_id == reply.agent_id && r.attempt.message_id == reply.message_id
                })
                .cloned()
        }) else {
            return false;
        };
        if !memo.visible {
            let changed = self.store.update_current(|s| {
                if ambiguous_automatic_parent(s, reply) {
                    // Keep the local cleanup intention and every durable
                    // witness. No successful settlement resolves ambiguity.
                    return None;
                }
                let current = s
                    .automatic_reply_attempts
                    .iter()
                    .flatten()
                    .find(|a| a.agent_id == reply.agent_id && a.message_id == reply.message_id);
                if let crate::relay::store::AutomaticReplyRecovery::CancelRequester(expected) =
                    &memo.recovery
                {
                    // Unsaved cancellation may be retried only for the same
                    // requester/launcher/alias/route/invocation and full row.
                    // Visible cancellation skips this CAS and only settles.
                    if current != Some(&memo.attempt)
                        || memo.attempt.may_have_sent
                        || s.reply_claims.iter().flatten().any(|c| {
                            c.agent_id == reply.agent_id && c.message_id == reply.message_id
                        })
                    {
                        return Some(false);
                    }
                    let Some((mut effective, sender)) =
                        sender_identity_scope(s, &reply.agent_id, &expected.registration.target)
                    else {
                        return None; // missing credentials are unknown, not replacement
                    };
                    // Only reply policy is irrelevant to this already-proven
                    // zero-HTTP cancellation. Requester/route/origin/alias and
                    // invocation changes still fail the exact captured comparison.
                    effective.reply_with_final_answer =
                        expected.registration.reply_with_final_answer;
                    if effective != expected.registration
                        || sender.identity() != expected.sender_identity
                        || !s.replies.iter().flatten().any(|r| r == &expected.reply)
                    {
                        return Some(false);
                    }
                    if let Some(rows) = s.replies.as_mut() {
                        rows.retain(|r| r != &expected.reply);
                        if rows.is_empty() {
                            s.replies = None;
                        }
                    }
                    if let Some(attempts) = s.automatic_reply_attempts.as_mut() {
                        attempts.retain(|a| a != &memo.attempt);
                        if attempts.is_empty() {
                            s.automatic_reply_attempts = None;
                        }
                    }
                    return Some(true);
                }
                if memo.recovery == crate::relay::store::AutomaticReplyRecovery::FinishTerminal {
                    // No new send/requeue authority: only this process knows
                    // its producer finished. Keep rows and foreign ownership.
                    if current.is_some_and(|a| a != &memo.attempt) {
                        return Some(false);
                    }
                    if let Some(attempts) = s.automatic_reply_attempts.as_mut() {
                        attempts.retain(|a| a != &memo.attempt);
                        if attempts.is_empty() {
                            s.automatic_reply_attempts = None;
                        }
                    }
                    return Some(true);
                }
                if current != Some(&memo.attempt)
                    || s.reply_claims
                        .iter()
                        .flatten()
                        .any(|c| c.agent_id == reply.agent_id && c.message_id == reply.message_id)
                {
                    return Some(false);
                }
                let scope = s.automatic_attempt_scope(&memo.attempt);
                if scope == AutomaticAttemptScope::Unknown {
                    return None;
                }
                let Some(row) = s.replies.iter_mut().flatten().find(|r| {
                    r.agent_id == reply.agent_id
                        && r.message_id == reply.message_id
                        && r.claimed == Some(true)
                        && r.destination == memo.attempt.destination
                }) else {
                    return Some(false);
                };
                if memo.recovery == crate::relay::store::AutomaticReplyRecovery::RestoreUnsent
                    && scope == AutomaticAttemptScope::Current
                {
                    // Keep the claimed row and frozen body/key/nonce. This
                    // execution knows it did not POST; do not re-extract.
                    s.automatic_reply_attempts
                        .as_mut()
                        .unwrap()
                        .iter_mut()
                        .find(|a| same_attempt_identity(a, &memo.attempt))
                        .unwrap()
                        .may_have_sent = false;
                    return Some(true);
                }
                if scope != AutomaticAttemptScope::Replaced {
                    row.claimed = None;
                }
                let attempts = s.automatic_reply_attempts.as_mut().unwrap();
                attempts.retain(|a| !same_attempt_identity(a, &memo.attempt));
                if attempts.is_empty() {
                    s.automatic_reply_attempts = None;
                }
                Some(true)
            });
            match changed {
                Ok(Some(true)) => self.store.automatic_reply_releases(|r| {
                    if let Some(m) =
                        r.0.iter_mut()
                            .find(|r| same_attempt_identity(&r.attempt, &memo.attempt))
                    {
                        m.visible = true;
                    }
                }),
                Ok(Some(false)) => {
                    self.store.automatic_reply_releases(|r| {
                        r.0.retain(|r| !same_attempt_identity(&r.attempt, &memo.attempt))
                    });
                    return true;
                }
                Ok(None) | Err(_) => return true,
            }
        }
        if self.settle_automatic_reply(None).is_ok() {
            self.store.automatic_reply_releases(|r| {
                r.0.retain(|r| !same_attempt_identity(&r.attempt, &memo.attempt))
            });
        }
        true
    }

    /// Retire only proven obsolete, still-unsent ownership. Alias-only changes
    /// requeue for a later fresh extraction; a new origin/target/invocation
    /// retires the row. Explicit policy-off may cancel known-unsent work even
    /// without credentials; missing credentials alone and possible HTTP stay closed.
    pub(super) fn retire_obsolete_automatic(&self, reply: &Reply) -> bool {
        use crate::relay::store::AutomaticAttemptScope;
        // Called only for a pass-index candidate or a just-reserved attempt.
        // The index skips negative cached scans; this decision still adopts
        // and validates current authoritative state before any retirement.
        let changed = self.store.update_current(|s| {
            if ambiguous_automatic_parent(s, reply) {
                return None;
            }
            let Some(old) = s
                .automatic_reply_attempts
                .iter()
                .flatten()
                .find(|a| a.agent_id == reply.agent_id && a.message_id == reply.message_id)
                .cloned()
            else {
                return None;
            };
            if old.may_have_sent
                || s.reply_claims
                    .iter()
                    .flatten()
                    .any(|c| c.agent_id == reply.agent_id && c.message_id == reply.message_id)
            {
                return None;
            }
            let scope = s.automatic_attempt_scope(&old);
            let policy_off = s
                .registrations
                .iter()
                .find(|r| r.agent_id == old.agent_id)
                .is_some_and(|r| !r.final_answers_on());
            if !policy_off
                && !matches!(
                    scope,
                    AutomaticAttemptScope::AliasChanged | AutomaticAttemptScope::Replaced
                )
            {
                return None;
            }
            let Some(row) = s.replies.iter_mut().flatten().find(|r| {
                r.agent_id == reply.agent_id
                    && r.message_id == reply.message_id
                    && r.claimed == Some(true)
                    && r.destination == old.destination
            }) else {
                return None;
            };
            if scope == AutomaticAttemptScope::AliasChanged
                || (policy_off && scope != AutomaticAttemptScope::Replaced)
            {
                row.claimed = None;
            }
            let attempts = s.automatic_reply_attempts.as_mut().unwrap();
            attempts.retain(|a| !same_attempt_identity(a, &old));
            if attempts.is_empty() {
                s.automatic_reply_attempts = None;
            }
            Some(old)
        });
        match changed {
            Ok(Some(attempt)) => {
                // The removal is visible but not yet strictly settled. Keep
                // this process behind a cleanup-only barrier until it is.
                // This is not a durable cancellation receipt across fsync failure.
                self.store.automatic_reply_releases(|r| {
                    r.0.push(crate::relay::store::AutomaticReplyRelease {
                        attempt,
                        visible: true,
                        recovery: crate::relay::store::AutomaticReplyRecovery::FinishTerminal,
                    })
                });
                self.cleanup_automatic_release(reply);
                true
            }
            Err(_) => true,
            Ok(None) => false,
        }
    }

    /// A requester lookup permanently rejected this captured reply. The caller
    /// owns the automatic owner OS guard and froze `observed` before that await.
    /// Cancel only exact current known-unsent work; this grants no replay right.
    /// Returns whether the captured tuple or its exact current successor was
    /// observed with a possible-dispatch witness, for truthful guidance only.
    pub(crate) fn cancel_requester_reply(
        &self,
        reply: &Reply,
        registration: &Registration,
        captured_sender: &(String, Option<String>),
        observed: Option<&AutomaticReplyAttempt>,
    ) -> bool {
        if observed.is_some_and(|a| {
            a.agent_id != reply.agent_id
                || a.message_id != reply.message_id
                || a.destination != reply.destination
        }) {
            return false;
        }
        if observed.is_some_and(|a| a.may_have_sent) {
            return true;
        }
        let mut possible_dispatch = false;
        let mut decided = false;
        let changed = self.store.update_current(|s| {
            let Some((mut effective, sender)) =
                sender_identity_scope(s, &reply.agent_id, &registration.target)
            else {
                return false;
            };
            effective.reply_with_final_answer = registration.reply_with_final_answer;
            // Includes the captured requester/launcher, route, alias and launch
            // invocation, not a fresh relabel of the old lookup's meaning.
            if &effective != registration
                || &sender.identity() != captured_sender
                || s.reply_claims
                    .iter()
                    .flatten()
                    .any(|c| c.agent_id == reply.agent_id && c.message_id == reply.message_id)
            {
                return false;
            }
            if ambiguous_automatic_parent(s, reply) {
                possible_dispatch = s.automatic_reply_attempts.iter().flatten().any(|a| {
                    a.agent_id == reply.agent_id
                        && a.message_id == reply.message_id
                        && a.may_have_sent
                });
                return false;
            }
            let current = s
                .automatic_reply_attempts
                .iter()
                .flatten()
                .find(|a| a.agent_id == reply.agent_id && a.message_id == reply.message_id);
            possible_dispatch = current.zip(observed).is_some_and(|(current, prior)| {
                let mut possible = prior.clone();
                possible.may_have_sent = true;
                current == &possible
            });
            if current != observed
                || current.is_some_and(|a| a.may_have_sent)
                || (observed.is_none() && reply.claimed == Some(true))
                || !s.replies.iter().flatten().any(|r| r == reply)
            {
                return false;
            }
            decided = true;
            if let Some(rows) = s.replies.as_mut() {
                rows.retain(|r| r != reply);
                if rows.is_empty() {
                    s.replies = None;
                }
            }
            if let Some(observed) = observed {
                if let Some(attempts) = s.automatic_reply_attempts.as_mut() {
                    attempts.retain(|a| a != observed);
                    if attempts.is_empty() {
                        s.automatic_reply_attempts = None;
                    }
                }
            }
            true
        });
        if decided {
            if let Some(attempt) = observed {
                // Keep the ACTUAL false witness. The post-HTTP finish helper
                // deliberately forces true and is not appropriate here.
                self.store.automatic_reply_releases(|r| {
                    if !r
                        .0
                        .iter()
                        .any(|m| same_attempt_identity(&m.attempt, attempt))
                    {
                        r.0.push(crate::relay::store::AutomaticReplyRelease {
                            attempt: attempt.clone(),
                            visible: matches!(changed, Ok(true)),
                            recovery: crate::relay::store::AutomaticReplyRecovery::CancelRequester(
                                Box::new(crate::relay::store::AutomaticReplyCancellation {
                                    reply: reply.clone(),
                                    registration: registration.clone(),
                                    sender_identity: (*captured_sender).clone(),
                                }),
                            ),
                        });
                    }
                });
                // Also covers a decided write that failed: retry the exact
                // cleanup, never unclaim/re-extract or touch a newer nonce.
                self.cleanup_automatic_release(reply);
            }
        }
        possible_dispatch
    }

    /// Called only after actual HTTP, under the owner/Gate guards. A definite
    ///401 grants this process an exact nonce cleanup intention, never a disk
    /// replay right. Every other result stays terminal, even if cleanup fails.
    pub(super) fn finish_automatic_reply(
        &self,
        attempt: &AutomaticReplyAttempt,
        refused_bearer: bool,
    ) {
        self.recover_automatic_reply(
            attempt,
            if refused_bearer {
                crate::relay::store::AutomaticReplyRecovery::RequeueRefused
            } else {
                crate::relay::store::AutomaticReplyRecovery::FinishTerminal
            },
        );
    }

    fn recover_automatic_reply(
        &self,
        attempt: &AutomaticReplyAttempt,
        recovery: crate::relay::store::AutomaticReplyRecovery,
    ) {
        let mut observed = attempt.clone();
        observed.may_have_sent = true;
        self.store.automatic_reply_releases(|r| {
            if !r
                .0
                .iter()
                .any(|m| same_attempt_identity(&m.attempt, &observed))
            {
                r.0.push(crate::relay::store::AutomaticReplyRelease {
                    attempt: observed,
                    visible: false,
                    recovery,
                });
            }
        });
        self.cleanup_automatic_release(&Reply {
            agent_id: attempt.agent_id.clone(),
            message_id: attempt.message_id.clone(),
            destination: attempt.destination.clone(),
            claimed: Some(true),
            sender_name: None,
            sender_address: None,
            channel_id: None,
            routing_version: Some(1),
        });
    }
}

#[cfg(test)]
mod admission_settlement_probe {
    use std::{
        path::{Path, PathBuf},
        sync::Mutex,
    };
    type Hook = Box<dyn FnOnce() + Send>;
    static NEXT: Mutex<Vec<(PathBuf, u64, Hook)>> = Mutex::new(Vec::new());
    static IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    pub(super) struct Guard(PathBuf, u64);
    pub(super) fn once(path: &Path, hook: Hook) -> Guard {
        let mut next = NEXT.lock().unwrap();
        assert!(!next.iter().any(|(p, _, _)| p == path));
        let id = IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        next.push((path.into(), id, hook));
        Guard(path.into(), id)
    }
    pub(super) fn run(path: &Path) {
        let hook = {
            let mut next = NEXT.lock().unwrap();
            next.iter()
                .position(|(p, _, _)| p == path)
                .map(|index| next.remove(index).2)
        };
        if let Some(hook) = hook {
            hook();
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            NEXT.lock()
                .unwrap()
                .retain(|(p, id, _)| p != &self.0 || *id != self.1);
        }
    }
    #[test]
    fn stale_guard_cannot_remove_a_new_registration_for_the_same_path() {
        let path = Path::new("probe-registration-identity-fixture");
        let first = once(path, Box::new(|| {}));
        run(path);
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let set = seen.clone();
        let second = once(
            path,
            Box::new(move || {
                set.store(true, std::sync::atomic::Ordering::SeqCst);
            }),
        );
        drop(first);
        run(path);
        drop(second);
        assert!(seen.load(std::sync::atomic::Ordering::SeqCst));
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
        let (effective, captured) = sender_scope(&store, &owner.agent_id, &owner.target).unwrap();
        assert_eq!(effective.base_url, "https://gate.example");
        assert_eq!(captured.sender_agent_id, "actual-launched-sender");
        let attempt = AutomaticReplyAttempt {
            agent_id: owner.agent_id.clone(),
            message_id: "42".into(),
            nonce: "nonce".into(),
            sender_agent_id: captured.sender_agent_id.clone(),
            invocation_id: captured.invocation_id.clone(),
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

    #[test]
    fn a_stale_credential_snapshot_cannot_reserve_under_a_new_sender_or_invocation() {
        use crate::relay::store::{AgentAlias, Destination, StoreHandle};
        for replace_invocation in [false, true] {
            let folder = tempfile::tempdir().unwrap();
            let path = folder.path().join("store.json");
            let store = StoreHandle::open(path.clone(), "test");
            let mut owner: Registration = serde_json::from_value(serde_json::json!({
                "name":"worker", "agentID":"owner", "baseURL":"https://gate.example",
                "target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
                "registeredAt":"2026-12-02T00:00:00Z", "replyWithFinalAnswer":true,
                "spawn":{"nodeID":"node", "nodeName":"host", "invocationID":"one", "harness":"codex", "gateLaunch":false}
            })).unwrap();
            owner.alias = Some(AgentAlias {
                name: "alias-a".into(),
                agent_id: "actor-a".into(),
                token: Secret::new("at_alias_a"),
                registered_at: owner.registered_at.clone(),
                gate: None,
            });
            let reply = Reply {
                agent_id: owner.agent_id.clone(),
                message_id: "42".into(),
                destination: Destination::thread("42"),
                claimed: None,
                sender_name: Some("alice".into()),
                sender_address: None,
                channel_id: None,
                routing_version: Some(1),
            };
            store
                .update(|s| {
                    s.add(owner.clone(), Secret::new("at_owner"));
                    s.replies = Some(vec![reply.clone()]);
                })
                .unwrap();
            let (old_registration, old_sender) =
                store.read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
            assert_eq!(old_sender.sender_agent_id, "actor-a");
            store
                .update_current(|s| {
                    let owner = &mut s.registrations[0];
                    if replace_invocation {
                        // Same URL and sender, but a new invocation must not
                        // adopt credentials/body captured for the previous one.
                        owner.spawn.as_mut().unwrap().invocation_id = "two".into();
                    } else {
                        let alias = owner.alias.as_mut().unwrap();
                        alias.name = "alias-b".into();
                        alias.agent_id = "actor-b".into();
                        alias.token = Secret::new("at_alias_b");
                    }
                })
                .unwrap();
            assert!(
                reserve(&store, &reply, &old_registration, "old body", &old_sender)
                    .unwrap()
                    .is_none()
            );
            StoreHandle::open(path, "test").read(|s| {
                assert_eq!(s.replies.as_ref().unwrap()[0].claimed, None);
                assert!(s.automatic_reply_attempts.is_none());
            });
            let (current_registration, current_sender) =
                store.read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
            let current = reserve(
                &store,
                &reply,
                &current_registration,
                "current body",
                &current_sender,
            )
            .unwrap()
            .unwrap();
            assert_eq!(current.sender_agent_id, current_sender.sender_agent_id);
            assert_eq!(current.invocation_id, current_sender.invocation_id);
            assert_eq!(current.text, "current body");
            assert!(store.read(|s| s.replies.as_ref().unwrap()[0].claimed == Some(true)));
        }
    }
    #[test]
    fn a_policy_change_after_capture_cannot_reserve_or_admit_the_old_body() {
        use crate::relay::store::Destination;
        let folder = tempfile::tempdir().unwrap();
        let (core, _signals) = Core::new(crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(folder.path().join("core.sock"))
                .unwrap(),
            home: folder.path().into(),
            app_data_dir: folder.path().join("app-data"),
            env: Default::default(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: std::time::Duration::from_secs(3600),
            push_timing: Default::default(),
            delivery_timing: Default::default(),
        });
        let store = &core.store;
        let owner:Registration=serde_json::from_value(serde_json::json!({"name":"worker","agentID":"owner","baseURL":"https://gate.example","target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},"registeredAt":"2026-12-02T00:00:00Z","replyWithFinalAnswer":true})).unwrap();
        let reply = Reply {
            agent_id: owner.agent_id.clone(),
            message_id: "42".into(),
            destination: Destination::thread("42"),
            claimed: None,
            sender_name: Some("alice".into()),
            sender_address: None,
            channel_id: None,
            routing_version: Some(1),
        };
        store
            .update(|s| {
                s.add(owner.clone(), Secret::new("at_owner"));
                s.replies = Some(vec![reply.clone()]);
            })
            .unwrap();
        let (registration, captured) =
            store.read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
        store
            .update_current(|s| s.registrations[0].reply_with_final_answer = Some(false))
            .unwrap();
        assert!(
            reserve(&store, &reply, &registration, "old body", &captured)
                .unwrap()
                .is_none()
        );
        store
            .update_current(|s| s.registrations[0].reply_with_final_answer = Some(true))
            .unwrap();
        let attempt = reserve(&store, &reply, &registration, "frozen body", &captured)
            .unwrap()
            .unwrap();
        assert!(store.read(|s| current_scope(s, &registration, &attempt)));
        store
            .update_current(|s| s.registrations[0].reply_with_final_answer = Some(false))
            .unwrap();
        assert!(
            !store.read(|s| current_scope(s, &registration, &attempt)),
            "admission uses the same fresh policy predicate"
        );
        assert!(
            !core.admit_automatic_reply(&attempt, &registration),
            "actual admission CAS refuses the policy disabled after reservation"
        );
        let persisted = crate::relay::store::StoreHandle::open(store.path(), "test");
        assert!(!persisted.read(|s| s.automatic_reply_attempts.as_ref().unwrap()[0].may_have_sent));
    }

    // Actual reserve and actual Core admission, no HTTP/provider claim.
    #[cfg(unix)]
    #[test]
    fn new18_integration_retarget_rejects_both_stale_capture_and_reserved_admission() {
        use crate::relay::store::{Destination, StoreHandle};
        for phase in [
            "before-reserve",
            "before-admit",
            "other-channel",
            "dm-control",
        ] {
            let home = tempfile::tempdir().unwrap();
            let config = crate::relay::daemon::Config {
                paths: crate::relay::paths::CorePaths::for_socket(home.path().join("core.sock"))
                    .unwrap(),
                home: home.path().into(),
                app_data_dir: home.path().join("app-data"),
                env: Default::default(),
                version: "0.0.0-test".into(),
                host_name: "Test Desk.local".into(),
                rediscover_every: std::time::Duration::from_secs(3600),
                push_timing: crate::relay::push::PushTiming::default(),
                delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
            };
            let (core, _signals) = Core::new(config);
            let owner: Registration = serde_json::from_value(serde_json::json!({
                "name":"new18-integration", "agentID":"new18-integration-owner",
                "baseURL":"https://fixture.invalid",
                "target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
                "registeredAt":"2026-12-02T00:00:00Z", "replyWithFinalAnswer":true
            }))
            .unwrap();
            let reply = Reply {
                agent_id: owner.agent_id.clone(),
                message_id: "parent-id-is-not-channel-id".into(),
                destination: if phase == "dm-control" {
                    Destination::Dm(crate::relay::store::Payload {
                        value: "alice".into(),
                    })
                } else {
                    Destination::thread("parent-id-is-not-channel-id")
                },
                claimed: None,
                sender_name: Some("alice".into()),
                sender_address: None,
                channel_id: (phase != "dm-control").then(|| "channel-C".to_string()),
                routing_version: Some(1),
            };
            core.store
                .update_current(|s| {
                    s.add(owner.clone(), Secret::new("at_fixture"));
                    s.replies = Some(vec![reply.clone()]);
                })
                .unwrap();
            let (captured_registration, captured_sender) = core
                .store
                .read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
            let other = StoreHandle::open(core.store.path(), "test");
            let retarget = || {
                other
                    .update_current(|s| {
                        s.registrations[0].integration_channel_id = Some(
                            if phase == "other-channel" {
                                "different-channel"
                            } else {
                                "channel-C"
                            }
                            .into(),
                        );
                        assert!(
                            s.replies
                                .iter()
                                .flatten()
                                .any(|r| r.message_id == reply.message_id),
                            "integration metadata update does not remove the queued row"
                        );
                    })
                    .unwrap()
            };
            if phase == "before-reserve" || phase == "other-channel" || phase == "dm-control" {
                retarget();
            }
            let reserved = reserve(
                &core.store,
                &reply,
                &captured_registration,
                "captured body",
                &captured_sender,
            )
            .unwrap();
            if phase == "before-reserve" {
                assert!(reserved.is_none());
                assert!(core.store.read(|s| s.automatic_reply_attempts.is_none()));
                assert!(core
                    .store
                    .read(|s| s.replies.as_ref().unwrap()[0].claimed != Some(true)));
                continue;
            }
            let attempt = reserved
                .expect("ordinary other-channel/DM and pre-retarget reservation remain valid");
            if phase == "before-admit" {
                retarget();
            }
            if phase == "dm-control" {
                assert_eq!(
                    attempt.destination,
                    Destination::Dm(crate::relay::store::Payload {
                        value: "alice".into()
                    })
                );
            }
            let admitted = core.admit_automatic_reply(&attempt, &captured_registration);
            assert_eq!(admitted, phase != "before-admit");
            core.store.read(|s| {
                let saved = s
                    .automatic_reply_attempts
                    .as_ref()
                    .unwrap()
                    .iter()
                    .find(|a| a.nonce == attempt.nonce)
                    .unwrap();
                assert_eq!(
                    saved.may_have_sent, admitted,
                    "integration rejection never promotes the exact reservation to possible HTTP"
                );
                if phase == "before-admit" {
                    assert_eq!(
                        s.automatic_attempt_scope(saved),
                        crate::relay::store::AutomaticAttemptScope::Replaced
                    );
                }
            });
        }
    }

    // Uses actual reserve, Core cancellation and strict cleanup, but no requester
    // HTTP in this layer; the separate socket-module draft covers that client path.
    #[cfg(unix)]
    #[test]
    fn cr19_requester_cancellation_keeps_exact_unsent_scope_and_settlement_barriers() {
        use crate::relay::store::{ReplyClaim, StoreHandle};
        for phase in [
            "cancel",
            "true-observed",
            "true-after-capture",
            "newer-nonce",
            "protected",
            "scope-change",
            "row-change",
            "same-nonce-tuple",
            "save-failure",
            "policy-off-before-cancel",
            "save-failure-policy-off",
            "save-failure-policy-off-unknown",
            "settle-failure",
            "save-failure-row",
            "save-failure-requester",
            "save-failure-invocation",
            "save-failure-origin",
            "save-failure-unknown",
            "save-failure-true",
            "save-failure-protected",
            "save-failure-nonce",
            "settle-failure-restored",
        ] {
            let home = tempfile::tempdir().unwrap();
            let config = crate::relay::daemon::Config {
                paths: crate::relay::paths::CorePaths::for_socket(home.path().join("core.sock"))
                    .unwrap(),
                home: home.path().into(),
                app_data_dir: home.path().join("app-data"),
                env: Default::default(),
                version: "0.0.0-test".into(),
                host_name: "Test Desk.local".into(),
                rediscover_every: std::time::Duration::from_secs(3600),
                push_timing: crate::relay::push::PushTiming::default(),
                delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
            };
            let (core, _signals) = Core::new(config);
            let owner: Registration = serde_json::from_value(serde_json::json!({
                "name":"worker","agentID":"owner","baseURL":"https://fixture.invalid",
                "target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
                "registeredAt":"2026-12-02T00:00:00Z","replyWithFinalAnswer":true,
                "spawn":{"nodeID":"node","nodeName":"desk","invocationID":"inv-1","harness":"codex"}
            }))
            .unwrap();
            let mut reply = crate::relay::spawn::report_back::owed(&owner.agent_id, "42", "alice");
            core.store
                .update_current(|s| {
                    s.add(owner.clone(), Secret::new("at_fixture"));
                    s.replies = Some(vec![reply.clone()]);
                })
                .unwrap();
            // Match check_replies' pre-pass adoption before capturing scope:
            // decoding fills legacy machine_prefix before the captured snapshot.
            core.store.update_current(|_| ()).unwrap();
            let (registration, captured) = core
                .store
                .read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
            assert!(
                registration.machine_prefix.is_some(),
                "capture current decoded metadata"
            );
            let _guard = core
                .automatic_reply_lock(&reply)
                .expect("real automatic owner guard");
            let attempt = reserve(
                &core.store,
                &reply,
                &registration,
                "frozen original",
                &captured,
            )
            .unwrap()
            .unwrap();
            assert!(!attempt.may_have_sent);
            assert!(
                core.store
                    .read(|s| sender_scope(s, &owner.agent_id, &owner.target)
                        .is_some_and(|(effective, _)| effective == registration)),
                "reserve alone must not change captured effective scope before negative controls"
            );
            reply = core.store.read(|s| s.replies.as_ref().unwrap()[0].clone());
            assert_eq!(reply.claimed, Some(true));
            let other = StoreHandle::open(core.store.path(), "test");
            let mut observed = attempt.clone();
            other
                .update_current(|s| match phase {
                    "policy-off-before-cancel" => {
                        s.registrations[0].reply_with_final_answer = Some(false);
                    }
                    "true-observed" | "true-after-capture" => {
                        s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true
                    }
                    "newer-nonce" => {
                        let a = &mut s.automatic_reply_attempts.as_mut().unwrap()[0];
                        a.nonce = "newer-nonce".into();
                        a.text = "newer body".into();
                        a.request_key = "newer-key".into();
                    }
                    "same-nonce-tuple" => {
                        let a = &mut s.automatic_reply_attempts.as_mut().unwrap()[0];
                        a.text = "same nonce different body".into();
                        a.request_key = "same-nonce-different-key".into();
                    }
                    "protected" => {
                        s.reply_claims = Some(vec![ReplyClaim {
                            agent_id: owner.agent_id.clone(),
                            message_id: "42".into(),
                            owner: "protected-key".into(),
                            journal_actor_id: Some("other-journal".into()),
                        }])
                    }
                    "scope-change" => {
                        s.registrations[0].spawn.as_mut().unwrap().invocation_id = "inv-2".into()
                    }
                    "row-change" => {
                        s.replies.as_mut().unwrap()[0].sender_address = Some("changed@desk".into())
                    }
                    _ => {}
                })
                .unwrap();
            if phase == "true-observed" {
                observed.may_have_sent = true;
            }
            // Adopt the independent control before snapshot comparisons, not to
            // supply the stale cancellation with new authority.
            core.store.update_current(|_| ()).unwrap();
            let before = core.store.snapshot();
            let path = core.store.path();
            if phase.starts_with("save-failure") {
                core.store.fail_writes(true);
            }
            if phase.starts_with("settle-failure") {
                super::super::claim_save_failures::arm_settle(&path, true);
            }
            let possible_dispatch = core.cancel_requester_reply(
                &reply,
                &registration,
                &captured.identity(),
                Some(&observed),
            );
            assert_eq!(possible_dispatch, matches!(phase, "true-observed" | "true-after-capture"),
                "only the exact observed possible-dispatch tuple warrants uncertainty guidance: {phase}");
            if phase.starts_with("save-failure") {
                core.store.fail_writes(false);
            }
            if phase.starts_with("settle-failure") {
                super::super::claim_save_failures::arm_settle(&path, false);
            }
            if phase == "cancel" || phase == "policy-off-before-cancel" {
                core.store.read(|s| {
                    assert!(s.replies.is_none());
                    assert!(s.automatic_reply_attempts.is_none());
                    assert!(s.automatic_reply_releases.0.is_empty());
                });
                let reopened = StoreHandle::open(path, "test");
                reopened
                    .read(|s| assert!(s.replies.is_none() && s.automatic_reply_attempts.is_none()));
            } else if phase.starts_with("save-failure") || phase.starts_with("settle-failure") {
                core.store.read(|s| {
                    assert_eq!(s.automatic_reply_releases.0.len(), 1);
                    let m = &s.automatic_reply_releases.0[0];
                    assert_eq!(m.attempt, attempt, "memo retains the actual false witness");
                    assert_eq!(m.visible, phase.starts_with("settle-failure"));
                    assert_eq!(
                        m.recovery,
                        crate::relay::store::AutomaticReplyRecovery::CancelRequester(Box::new(
                            crate::relay::store::AutomaticReplyCancellation {
                                reply: reply.clone(),
                                registration: registration.clone(),
                                sender_identity: captured.identity(),
                            }
                        ))
                    );
                    if phase.starts_with("save-failure") {
                        assert_eq!(s.replies, before.replies);
                        assert_eq!(s.automatic_reply_attempts, before.automatic_reply_attempts);
                    } else {
                        assert!(s.replies.is_none() && s.automatic_reply_attempts.is_none());
                    }
                });
                // Another writer intervenes only AFTER the failed initial
                // save/sync, while the local cancellation memo is pending.
                other
                    .update_current(|s| match phase {
                        "save-failure-policy-off" | "save-failure-policy-off-unknown" => {
                            s.registrations[0].reply_with_final_answer = Some(false);
                            if phase == "save-failure-policy-off-unknown" {
                                s.tokens.remove("worker");
                            }
                        }
                        "save-failure-row" => {
                            s.replies.as_mut().unwrap()[0].sender_address =
                                Some("new-requester@desk".into())
                        }
                        "save-failure-requester" => {
                            s.registrations[0].spawn.as_mut().unwrap().requester =
                                Some(crate::relay::store::SpawnRequester {
                                    name: "bob".into(),
                                    agent_id: "new-requester".into(),
                                })
                        }
                        "save-failure-invocation" => {
                            s.registrations[0].spawn.as_mut().unwrap().invocation_id =
                                "new-invocation".into()
                        }
                        "save-failure-origin" => {
                            s.registrations[0].base_url = "https://replacement.invalid".into()
                        }
                        "save-failure-unknown" => {
                            s.tokens.remove("worker");
                        }
                        "save-failure-true" => {
                            s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent = true
                        }
                        "save-failure-protected" => {
                            s.reply_claims = Some(vec![ReplyClaim {
                                agent_id: owner.agent_id.clone(),
                                message_id: "42".into(),
                                owner: "later-protected-owner".into(),
                                journal_actor_id: Some("later-actor".into()),
                            }])
                        }
                        "save-failure-nonce" => {
                            s.automatic_reply_attempts.as_mut().unwrap()[0].nonce =
                                "later-nonce".into();
                        }
                        "settle-failure-restored" => {
                            // Even exact old bytes restored by a different writer
                            // are not authority to apply a visible cancellation twice.
                            s.replies = Some(vec![reply.clone()]);
                            s.automatic_reply_attempts = Some(vec![attempt.clone()]);
                        }
                        _ => {}
                    })
                    .unwrap();
                let late = other.snapshot();
                assert!(core.cleanup_automatic_release(&reply));
                if phase == "save-failure"
                    || phase == "save-failure-policy-off"
                    || phase == "settle-failure"
                {
                    core.store.read(|s| {
                        assert!(s.automatic_reply_attempts.is_none() && s.replies.is_none());
                        assert!(s.automatic_reply_releases.0.is_empty());
                    });
                } else {
                    let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
                    reopened.read(|s| {
                        assert_eq!(
                            s.replies, late.replies,
                            "{phase}: current row must not be cancelled"
                        );
                        assert_eq!(
                            s.automatic_reply_attempts, late.automatic_reply_attempts,
                            "{phase}: keep exact current tuple"
                        );
                        assert_eq!(
                            s.reply_claims, late.reply_claims,
                            "{phase}: protected owner stays current"
                        );
                        assert_eq!(
                            s.registrations, late.registrations,
                            "{phase}: scope never relabelled"
                        );
                    });
                    if phase == "save-failure-unknown" || phase == "save-failure-policy-off-unknown"
                    {
                        assert_eq!(
                            core.store.read(|s| s.automatic_reply_releases.0.len()),
                            1,
                            "missing credential keeps the cancellation decision unknown"
                        );
                        other
                            .update_current(|s| {
                                s.tokens.insert("worker".into(), Secret::new("at_fixture"));
                            })
                            .unwrap();
                        assert!(core.cleanup_automatic_release(&reply));
                        let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
                        reopened.read(|s| {
                            assert!(s.replies.is_none() && s.automatic_reply_attempts.is_none())
                        });
                    } else {
                        assert!(core.store.read(|s| s.automatic_reply_releases.0.is_empty()));
                    }
                }
            } else {
                core.store.read(|s| {
                    assert_eq!(s.replies, before.replies, "{phase}: row unchanged");
                    assert_eq!(
                        s.automatic_reply_attempts, before.automatic_reply_attempts,
                        "{phase}: attempt unchanged"
                    );
                    assert_eq!(
                        s.reply_claims, before.reply_claims,
                        "{phase}: protected evidence unchanged"
                    );
                    assert!(s.automatic_reply_releases.0.is_empty());
                });
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn automatic_admission_revalidates_the_actual_current_possible_send_file() {
        use crate::relay::store::{ReplyClaim, StoreHandle};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        for phase in [
            "current",
            "omitted",
            "false",
            "nonce",
            "body",
            "protected",
            "row",
            "unreadable",
            "missing",
            "policy",
            "integration",
            "origin",
            "target",
            "invocation",
            "launch-current",
            "launch-missing",
            "launch-other-only",
            "launch-new-sender",
        ] {
            let home = tempfile::tempdir().unwrap();
            let config = crate::relay::daemon::Config {
                paths: crate::relay::paths::CorePaths::for_socket(home.path().join("core.sock"))
                    .unwrap(),
                home: home.path().into(),
                app_data_dir: home.path().join("app-data"),
                env: Default::default(),
                version: "test".into(),
                host_name: "fixture".into(),
                rediscover_every: std::time::Duration::from_secs(3600),
                push_timing: Default::default(),
                delivery_timing: Default::default(),
            };
            let (core, _signals) = Core::new(config);
            let mut owner: Registration = serde_json::from_value(serde_json::json!({
                "name":"worker","agentID":"owner","baseURL":"https://fixture.invalid",
                "target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},
                "registeredAt":"2026-12-02T00:00:00Z","replyWithFinalAnswer":true
            }))
            .unwrap();
            if phase.starts_with("launch-") {
                owner.spawn = Some(
                    serde_json::from_value(serde_json::json!({
                        "nodeID":"node", "nodeName":"desk", "invocationID":"launch-one",
                        "harness":"codex", "gateLaunch":true
                    }))
                    .unwrap(),
                );
            }
            let mut reply = crate::relay::spawn::report_back::owed(&owner.agent_id, "42", "alice");
            if phase == "integration" {
                reply.destination = crate::relay::store::Destination::thread("42");
                reply.channel_id = Some("provider-channel".into());
            }
            core.store
                .update_current(|s| {
                    s.add(owner.clone(), Secret::new("at_fixture"));
                    s.replies = Some(vec![reply.clone()]);
                    if phase.starts_with("launch-") {
                        s.launch_gates.0.insert(
                            "worker".into(),
                            LaunchGate {
                                invocation_id: "launch-one".into(),
                                gate_url: "https://gate.example".into(),
                                agent_id: "actual-launched-sender".into(),
                                token: Secret::new("rg_launch_fixture"),
                                gate: GateEnrolment {
                                    recovery: None,
                                    expires_at: "2099-01-01T00:00:00Z".into(),
                                    renew_at: "2098-01-01T00:00:00Z".into(),
                                },
                            },
                        );
                    }
                })
                .unwrap();
            core.store.update_current(|_| ()).unwrap();
            let (registration, captured) = core
                .store
                .read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
            let _owner = core.automatic_reply_lock(&reply).unwrap();
            let attempt = core
                .reserve_automatic_reply(&reply, &registration, "frozen", &captured)
                .unwrap()
                .unwrap();
            let path = core.store.path();
            let effect_path = path.clone();
            let hit = Arc::new(AtomicUsize::new(0));
            let called = hit.clone();
            let expected = attempt.clone();
            let local = core.clone();
            let _probe = admission_settlement_probe::once(
                &path,
                Box::new(move || {
                    called.fetch_add(1, Ordering::SeqCst);
                    // Actual CAS already saved the possible-send bit. This independent
                    // whole-file writer intervenes before admission's durable decision.
                    let other = StoreHandle::open(effect_path.clone(), "test");
                    other.read(|s| {
                        let current = &s.automatic_reply_attempts.as_ref().unwrap()[0];
                        let mut possible = expected.clone();
                        possible.may_have_sent = true;
                        assert_eq!(current, &possible);
                    });
                    match phase {
                        "unreadable" => std::fs::write(&effect_path, b"not json").unwrap(),
                        "missing" => std::fs::remove_file(&effect_path).unwrap(),
                        "launch-missing" | "launch-other-only" => {
                            let held = local.store.launch_gates(|g| g.0.remove("worker").unwrap());
                            if phase == "launch-other-only" {
                                other.launch_gates(|g| {g.0.insert("worker".into(), held);});
                            }
                        },
                        "launch-new-sender" => {local.store.launch_gates(|g| g.0.get_mut("worker").unwrap().agent_id = "replacement-sender".into());},
                        _ => other
                            .update_current(|s| match phase {
                                "current" | "launch-current" => {}
                                "omitted" => s.automatic_reply_attempts = None,
                                "false" => {
                                    s.automatic_reply_attempts.as_mut().unwrap()[0].may_have_sent =
                                        false
                                }
                                "nonce" => {
                                    s.automatic_reply_attempts.as_mut().unwrap()[0].nonce =
                                        "foreign".into()
                                }
                                "body" => {
                                    s.automatic_reply_attempts.as_mut().unwrap()[0].text =
                                        "different".into()
                                }
                                "protected" => {
                                    s.reply_claims = Some(vec![ReplyClaim {
                                        agent_id: expected.agent_id.clone(),
                                        message_id: expected.message_id.clone(),
                                        owner: "protected".into(),
                                        journal_actor_id: Some("foreign-actor".into()),
                                    }])
                                }
                                "row" => s.replies = None,
                                "policy" => s.registrations[0].reply_with_final_answer = Some(false),
                                "integration" => s.registrations[0].integration_channel_id = Some("provider-channel".into()),
                                "origin" => s.registrations[0].base_url = "https://replacement.invalid".into(),
                                "target" => s.registrations[0].target.id = "replacement-target".into(),
                                "invocation" => s.registrations[0].spawn = Some(serde_json::from_value(serde_json::json!({
                                    "nodeID":"node", "nodeName":"desk", "invocationID":"replacement", "harness":"codex"
                                })).unwrap()),
                                _ => unreachable!(),
                            })
                            .unwrap(),
                    }
                }),
            );
            assert_eq!(
                core.admit_automatic_reply(&attempt, &registration),
                phase == "current" || phase == "launch-current",
                "{phase}: only exact current policy/sender/channel and durable witness may authorize caller HTTP"
            );
            assert_eq!(
                hit.load(Ordering::SeqCst),
                1,
                "{phase}: actual CAS-to-settle seam hit"
            );
            if phase == "current" || phase == "launch-current" {
                let reopened = StoreHandle::open(path.clone(), "test");
                reopened.read(|s| {
                    let mut possible = attempt.clone();
                    possible.may_have_sent = true;
                    assert_eq!(
                        s.automatic_reply_attempts.as_ref().unwrap(),
                        &vec![possible]
                    );
                    assert_eq!(s.replies.as_ref().unwrap()[0].claimed, Some(true));
                });
            }
            if phase == "omitted" {
                let reopened = StoreHandle::open(path.clone(), "test");
                assert!(
                    reopened.read(|s| s.automatic_reply_attempts.is_none()),
                    "never resurrect omitted authority from stale memory"
                );
            }
            if phase == "nonce" || phase == "body" {
                let reopened = StoreHandle::open(path, "test");
                reopened.read(|s| {
                    let kept = &s.automatic_reply_attempts.as_ref().unwrap()[0];
                    assert!(kept.may_have_sent);
                    assert_eq!(kept.nonce == "foreign", phase == "nonce");
                    assert_eq!(kept.text == "different", phase == "body");
                });
            }
        }
    }

    #[cfg(unix)]
    fn b66_cas_fixture() -> (std::sync::Arc<Core>, tempfile::TempDir, Registration, Reply) {
        let home = tempfile::tempdir().unwrap();
        let config = crate::relay::daemon::Config {
            paths: crate::relay::paths::CorePaths::for_socket(home.path().join("core.sock"))
                .unwrap(),
            home: home.path().into(),
            app_data_dir: home.path().join("app-data"),
            env: Default::default(),
            version: "0.0.0-test".into(),
            host_name: "Test Desk.local".into(),
            rediscover_every: std::time::Duration::from_secs(3600),
            push_timing: crate::relay::push::PushTiming::default(),
            delivery_timing: crate::relay::delivery::DeliveryTiming::default(),
        };
        let (core, _) = Core::new(config);
        let owner:Registration=serde_json::from_value(serde_json::json!({"name":"worker","agentID":"owner","baseURL":"https://fixture.invalid","target":{"kind":"codex","id":"00000000-0000-4000-8000-000000000001"},"registeredAt":"2026-12-03T00:00:00Z","replyWithFinalAnswer":true})).unwrap();
        let reply = Reply {
            agent_id: owner.agent_id.clone(),
            message_id: "parent".into(),
            destination: crate::relay::store::Destination::thread("parent"),
            claimed: None,
            sender_name: Some("alice".into()),
            sender_address: None,
            channel_id: None,
            routing_version: Some(1),
        };
        core.store
            .update_current(|s| {
                s.add(owner.clone(), Secret::new("at_fixture"));
                s.replies = Some(vec![reply.clone()]);
            })
            .unwrap();
        core.store.update_current(|_| ()).unwrap();
        (core, home, owner, reply)
    }

    #[cfg(unix)]
    #[test]
    fn b66_integration_retirement_decides_exact_current_scope_and_row_inside_the_cas() {
        use crate::relay::store::{ReplyClaim, StoreHandle};
        for phase in [
            "matching",
            "retargeted",
            "row-changed",
            "origin-changed",
            "credential-missing",
            "protected",
        ] {
            let (core, _home, owner, mut reply) = b66_cas_fixture();
            reply.channel_id = Some("integration-C".into());
            core.store
                .update_current(|s| {
                    s.registrations[0].integration_channel_id = Some("integration-C".into());
                    s.replies = Some(vec![reply.clone()]);
                })
                .unwrap();
            let (registration, captured) = core
                .store
                .read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
            assert!(
                reply.targets_integration(&registration),
                "actual stale-pass classification"
            );
            let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
            other
                .update_current(|s| match phase {
                    "retargeted" => {
                        s.registrations[0].integration_channel_id = Some("integration-D".into())
                    }
                    "row-changed" => {
                        s.replies.as_mut().unwrap()[0].sender_address =
                            Some("different@desk".into())
                    }
                    "origin-changed" => {
                        s.registrations[0].base_url = "https://other.invalid".into()
                    }
                    "credential-missing" => {
                        s.tokens.remove("worker");
                    }
                    "protected" => {
                        s.reply_claims = Some(vec![ReplyClaim {
                            agent_id: owner.agent_id.clone(),
                            message_id: "parent".into(),
                            owner: "protected-key".into(),
                            journal_actor_id: Some("protected-actor".into()),
                        }])
                    }
                    _ => {}
                })
                .unwrap();
            // The prior callback added a protected claim after its merge;
            // one actual fresh merge canonicalizes its redundant claimed bit.
            // Capture the durable baseline only after that normalization.
            other.update_current(|_| ()).unwrap();
            let before = other.snapshot();
            let decision_reply = if phase == "protected" {
                let row = before.replies.as_ref().unwrap()[0].clone();
                assert_eq!(row.claimed, Some(true));
                assert!(row.targets_integration(&registration));
                assert_eq!(
                    before.reply_claims.as_ref().unwrap()[0].owner,
                    "protected-key"
                );
                row // exact current row: only the protected-owner veto rejects it
            } else {
                reply.clone()
            };
            let removed =
                discard_integration_reply(&core.store, &decision_reply, &registration, &captured)
                    .unwrap();
            assert_eq!(
                removed,
                phase == "matching",
                "{phase}: fresh classification and exact row required"
            );
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            if phase == "matching" {
                assert!(reopened.read(|s| s.replies.is_none()));
            } else {
                assert_eq!(
                    reopened.read(|s| s.replies.clone()),
                    before.replies,
                    "{phase}: current queued work preserved"
                );
                assert_eq!(
                    reopened.read(|s| s.reply_claims.clone()),
                    before.reply_claims
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn b66_automatic_admission_never_marks_a_changed_or_duplicate_frozen_tuple() {
        use crate::relay::store::StoreHandle;
        for phase in [
            "exact",
            "body",
            "key",
            "nonce",
            "destination",
            "sender",
            "invocation",
            "already-possible",
            "duplicate",
        ] {
            let (core, _home, owner, reply) = b66_cas_fixture();
            let (registration, captured) = core
                .store
                .read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
            let _guard = core.automatic_reply_lock(&reply).unwrap();
            let attempt = reserve(&core.store, &reply, &registration, "frozen body", &captured)
                .unwrap()
                .unwrap();
            let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
            other
                .update_current(|s| {
                    let a = &mut s.automatic_reply_attempts.as_mut().unwrap()[0];
                    match phase {
                        "body" => a.text = "changed without changing nonce".into(),
                        "key" => a.request_key = "different-key".into(),
                        "nonce" => a.nonce = "different-nonce".into(),
                        "destination" => {
                            a.destination =
                                crate::relay::store::Destination::thread("different-parent")
                        }
                        "sender" => a.sender_agent_id = "different-sender".into(),
                        "invocation" => a.invocation_id = Some("different-invocation".into()),
                        "already-possible" => a.may_have_sent = true,
                        _ => {}
                    }
                    if phase == "duplicate" {
                        s.automatic_reply_attempts
                            .as_mut()
                            .unwrap()
                            .push(attempt.clone());
                    }
                })
                .unwrap();
            let before = other.snapshot();
            let admitted = core.admit_automatic_reply(&attempt, &registration);
            assert_eq!(
                admitted,
                phase == "exact",
                "{phase}: complete unique false tuple before mayHaveSent"
            );
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            if phase == "exact" {
                let mut expected = attempt.clone();
                expected.may_have_sent = true;
                assert_eq!(
                    reopened.read(|s| s.automatic_reply_attempts.clone()),
                    Some(vec![expected])
                );
            } else {
                assert_eq!(
                    reopened.read(|s| s.automatic_reply_attempts.clone()),
                    before.automatic_reply_attempts,
                    "{phase}: altered/duplicate evidence not flipped or relabelled"
                );
                assert!(
                    core.store.read(|s| s.automatic_reply_releases.0.is_empty()),
                    "no invented rollback memo for an unadmitted tuple"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn b66_requester_cancellation_and_deferred_retry_keep_the_actual_launched_actor() {
        use crate::relay::store::{GateEnrolment, LaunchGate, StoreHandle};
        for phase in [
            "same-actor",
            "changed-actor",
            "no-attempt-changed-actor",
            "deferred-changed-actor",
            "deferred-same-actor",
        ] {
            let (core, _home, owner, reply) = b66_cas_fixture();
            core.store.update_current(|s|s.registrations[0].spawn=Some(serde_json::from_value(serde_json::json!({"nodeID":"node","nodeName":"desk","invocationID":"launch-one","harness":"codex","gateLaunch":true})).unwrap())).unwrap();
            core.store.launch_gates(|g| {
                g.0.insert(
                    "worker".into(),
                    LaunchGate {
                        invocation_id: "launch-one".into(),
                        gate_url: "https://gate.invalid".into(),
                        agent_id: "actor-A".into(),
                        token: Secret::new("rg_actor_A_fixture"),
                        gate: GateEnrolment {
                            recovery: None,
                            expires_at: "2099-01-01T00:00:00Z".into(),
                            renew_at: "2098-01-01T00:00:00Z".into(),
                        },
                    },
                );
            });
            let (registration, captured) = core
                .store
                .read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
            let identity = captured.identity();
            assert_eq!(identity.0, "actor-A");
            let _guard = core.automatic_reply_lock(&reply).unwrap();
            let observed = if phase == "no-attempt-changed-actor" {
                None
            } else {
                Some(
                    reserve(&core.store, &reply, &registration, "frozen", &captured)
                        .unwrap()
                        .unwrap(),
                )
            };
            let current_reply = core.store.read(|s| s.replies.as_ref().unwrap()[0].clone());
            let deferred = phase.starts_with("deferred");
            if deferred {
                core.store.fail_writes(true);
                let guidance = core.cancel_requester_reply(
                    &current_reply,
                    &registration,
                    &identity,
                    observed.as_ref(),
                );
                assert!(!guidance);
                core.store.fail_writes(false);
                assert_eq!(core.store.read(|s| s.automatic_reply_releases.0.len()), 1);
            }
            core.store.launch_gates(|g| {
                let gate = g.0.get_mut("worker").unwrap();
                gate.token = Secret::new("rg_rotated_fixture");
                if phase.contains("changed-actor") {
                    gate.agent_id = "actor-B".into();
                }
            });
            let before = core.store.snapshot();
            if deferred {
                assert!(core.cleanup_automatic_release(&current_reply));
            } else {
                assert!(!core.cancel_requester_reply(
                    &current_reply,
                    &registration,
                    &identity,
                    observed.as_ref()
                ));
            }
            let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
            if phase.contains("changed-actor") {
                assert_eq!(
                    reopened.read(|s| s.replies.clone()),
                    before.replies,
                    "{phase}: changed actual actor cannot inherit old cancellation"
                );
                assert_eq!(
                    reopened.read(|s| s.automatic_reply_attempts.clone()),
                    before.automatic_reply_attempts
                );
            } else {
                assert!(
                    reopened.read(|s| s.replies.is_none() && s.automatic_reply_attempts.is_none()),
                    "same actor with rotated bearer remains eligible for exact cancellation"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn conflicting_automatic_witnesses_cannot_become_unique_through_exact_cleanup() {
        use crate::relay::store::{
            AutomaticReplyCancellation, AutomaticReplyRecovery, StoreHandle,
        };
        for operation in [
            "terminal",
            "restore",
            "refused",
            "cancel",
            "cancel-memo",
            "policy-off",
        ] {
            for conflict in [
                "none",
                "duplicate",
                "different-unsent",
                "different-possible",
            ] {
                for reverse in [false, true] {
                    let label = format!("{operation}/{conflict}/reverse={reverse}");
                    let (core, _home, owner, reply) = b66_cas_fixture();
                    let (registration, captured) = core
                        .store
                        .read(|s| sender_scope(s, &owner.agent_id, &owner.target).unwrap());
                    let _guard = core.automatic_reply_lock(&reply).unwrap();
                    let mut attempt =
                        reserve(&core.store, &reply, &registration, "frozen A", &captured)
                            .unwrap()
                            .unwrap();
                    attempt.may_have_sent = matches!(operation, "terminal" | "restore" | "refused");
                    let other = StoreHandle::open(core.store.path(), &core.machine_prefix);
                    other
                        .update_current(|s| {
                            s.automatic_reply_attempts = Some(vec![attempt.clone()]);
                            if conflict != "none" {
                                let mut second = attempt.clone();
                                if conflict != "duplicate" {
                                    second.nonce = "different-nonce".into();
                                    second.text = "independent frozen B".into();
                                    second.request_key = "different-key".into();
                                    second.may_have_sent = conflict == "different-possible";
                                }
                                let list = s.automatic_reply_attempts.as_mut().unwrap();
                                list.push(second);
                                if reverse {
                                    list.reverse();
                                }
                            }
                            if operation == "policy-off" {
                                s.registrations[0].reply_with_final_answer = Some(false);
                            }
                        })
                        .unwrap();
                    // Adopt the actual other-handle journal via the real merge
                    // before invoking the production cleanup paths.
                    core.store.update_current(|_| ()).unwrap();
                    let before = core.store.snapshot();
                    let row = before.replies.as_ref().unwrap()[0].clone();
                    match operation {
                        "terminal" | "restore" | "refused" => core.recover_automatic_reply(
                            &attempt,
                            match operation {
                                "terminal" => AutomaticReplyRecovery::FinishTerminal,
                                "restore" => AutomaticReplyRecovery::RestoreUnsent,
                                _ => AutomaticReplyRecovery::RequeueRefused,
                            },
                        ),
                        "cancel" => {
                            core.cancel_requester_reply(
                                &row,
                                &registration,
                                &captured.identity(),
                                Some(&attempt),
                            );
                        }
                        "cancel-memo" => {
                            core.store.automatic_reply_releases(|m| {
                                m.0.push(crate::relay::store::AutomaticReplyRelease {
                                    attempt: attempt.clone(),
                                    visible: false,
                                    recovery: AutomaticReplyRecovery::CancelRequester(Box::new(
                                        AutomaticReplyCancellation {
                                            reply: row.clone(),
                                            registration: registration.clone(),
                                            sender_identity: captured.identity(),
                                        },
                                    )),
                                })
                            });
                            assert!(core.cleanup_automatic_release(&row));
                        }
                        "policy-off" => {
                            core.retire_obsolete_automatic(&row);
                        }
                        _ => unreachable!(),
                    }
                    let reopened = StoreHandle::open(core.store.path(), &core.machine_prefix);
                    if conflict != "none" {
                        assert_eq!(
                            reopened.read(|s| s.automatic_reply_attempts.clone()),
                            before.automatic_reply_attempts,
                            "{label}: exact multiplicity/tuples retained"
                        );
                        assert_eq!(
                            reopened.read(|s| s.replies.clone()),
                            before.replies,
                            "{label}: cleanup does not unclaim/remove a live ambiguous row"
                        );
                        assert!(
                            reserve(
                                &core.store,
                                &row,
                                &registration,
                                "replacement body",
                                &captured
                            )
                            .unwrap()
                            .is_none(),
                            "{label}: no witness elected as reusable"
                        );
                        assert!(
                            !core.admit_automatic_reply(&attempt, &registration),
                            "{label}: ambiguity cannot grant HTTP admission"
                        );
                        let mut possible = attempt.clone();
                        possible.may_have_sent = true;
                        assert!(
                            !reopened.settle_automatic_reply_attempt(&possible).unwrap(),
                            "{label}: no strict dispatch witness"
                        );
                        // Existing explicit answer-row retirement remains the
                        // boundary for removing all of this parent's history.
                        core.store
                            .update_current(|s| {
                                s.replies = None;
                                s.prune_replies();
                            })
                            .unwrap();
                        let retired = StoreHandle::open(core.store.path(), &core.machine_prefix);
                        assert!(
                            retired.read(|s| s.automatic_reply_attempts.is_none()),
                            "{label}"
                        );
                    } else if operation == "restore" {
                        let mut unsent = attempt.clone();
                        unsent.may_have_sent = false;
                        assert_eq!(
                            reopened.read(|s| s.automatic_reply_attempts.clone()),
                            Some(vec![unsent]),
                            "{label}: unique producer still restores its own unsent witness"
                        );
                    } else {
                        assert!(
                            reopened.read(|s| s.automatic_reply_attempts.is_none()),
                            "{label}: unique cleanup still progresses"
                        );
                        if operation == "cancel" || operation == "cancel-memo" {
                            assert!(reopened.read(|s| s.replies.is_none()), "{label}");
                        }
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    #[test]
    fn n19_cleanup_scopes_same_nonce_attempts_and_memos_to_exact_owner_parent() {
        use crate::relay::store::{
            AutomaticReplyRecovery, AutomaticReplyRelease, Destination, StoreHandle,
        };
        for operation in ["restore", "refused", "terminal", "retire", "cancel"] {
            // Independent identity dimensions: the exact own owner+parent is
            // excluded from successful cleanup, while each single-component
            // difference and their combination must preserve the foreign row.
            for (other_owner, other_parent) in [(false, true), (true, false), (true, true)] {
                for foreign_first in [false, true] {
                    for foreign_memo in [false, true] {
                        let (core, _home, registration, reply) = b66_cas_fixture();
                        let (sender, captured) = core.store.read(|s| {
                            sender_scope(s, &reply.agent_id, &registration.target).unwrap()
                        });
                        let attempt = core
                            .reserve_automatic_reply(&reply, &sender, "original frozen", &captured)
                            .unwrap()
                            .unwrap();
                        let own_possible = !matches!(operation, "retire" | "cancel");
                        if own_possible {
                            assert!(core.admit_automatic_reply(&attempt, &sender));
                        }
                        let mut original = attempt.clone();
                        original.may_have_sent = own_possible;
                        let mut foreign = original.clone();
                        foreign.agent_id = if other_owner {
                            "foreign-owner".into()
                        } else {
                            reply.agent_id.clone()
                        };
                        foreign.message_id = if other_parent {
                            "foreign-parent".into()
                        } else {
                            reply.message_id.clone()
                        };
                        foreign.destination = Destination::thread(&foreign.message_id);
                        foreign.sender_agent_id = foreign.agent_id.clone();
                        foreign.request_key = "foreign-frozen-key".into();
                        foreign.text = "foreign possibly-sent body".into();
                        foreign.may_have_sent = true;
                        let mut foreign_row = reply.clone();
                        foreign_row.agent_id = foreign.agent_id.clone();
                        foreign_row.message_id = foreign.message_id.clone();
                        foreign_row.destination = foreign.destination.clone();
                        foreign_row.claimed = Some(true);
                        core.store
                            .update_current(|s| {
                                if other_owner {
                                    let mut other = registration.clone();
                                    other.name = "foreign-worker".into();
                                    other.agent_id = foreign.agent_id.clone();
                                    other.target.id = "00000000-0000-4000-8000-000000000002".into();
                                    foreign.target = other.target.clone();
                                    s.add(other, Secret::new("at_foreign_fixture"));
                                }
                                s.replies.as_mut().unwrap().push(foreign_row.clone());
                                s.automatic_reply_attempts = Some(if foreign_first {
                                    vec![foreign.clone(), original.clone()]
                                } else {
                                    vec![original.clone(), foreign.clone()]
                                });
                                if operation == "retire" {
                                    s.registrations
                                        .iter_mut()
                                        .find(|r| r.agent_id == reply.agent_id)
                                        .unwrap()
                                        .reply_with_final_answer = Some(false);
                                }
                            })
                            .unwrap();
                        if foreign_memo {
                            core.store.automatic_reply_releases(|m| {
                                m.0.push(AutomaticReplyRelease {
                                    attempt: foreign.clone(),
                                    visible: false,
                                    recovery: AutomaticReplyRecovery::FinishTerminal,
                                })
                            });
                        }
                        let current_row = core.store.read(|s| {
                            s.replies
                                .as_ref()
                                .unwrap()
                                .iter()
                                .find(|r| {
                                    r.agent_id == reply.agent_id && r.message_id == reply.message_id
                                })
                                .unwrap()
                                .clone()
                        });
                        match operation {
                            "retire" => {
                                assert!(core.retire_obsolete_automatic(&current_row));
                            }
                            "cancel" => {
                                assert!(!core.cancel_requester_reply(
                                    &current_row,
                                    &sender,
                                    &captured.identity(),
                                    Some(&attempt)
                                ));
                            }
                            other => core.recover_automatic_reply(
                                &attempt,
                                match other {
                                    "restore" => AutomaticReplyRecovery::RestoreUnsent,
                                    "refused" => AutomaticReplyRecovery::RequeueRefused,
                                    "terminal" => AutomaticReplyRecovery::FinishTerminal,
                                    _ => unreachable!(),
                                },
                            ),
                        }
                        let reopened = StoreHandle::open(core.store.path(), "test");
                        reopened.read(|s| {
                            let expected = if operation == "restore" {
                                let mut restored = original.clone(); restored.may_have_sent = false;
                                if foreign_first { vec![foreign.clone(), restored] } else { vec![restored, foreign.clone()] }
                            } else { vec![foreign.clone()] };
                            assert_eq!(s.automatic_reply_attempts.as_ref().unwrap(), &expected,
                                "{operation}/{other_owner}/{other_parent}/{foreign_first}/{foreign_memo}: only own tuple may mutate or retire");
                            assert!(s.replies.as_ref().unwrap().iter().any(|r| r == &foreign_row));
                            let own = s.replies.as_ref().unwrap().iter().find(|r| r.agent_id == reply.agent_id && r.message_id == reply.message_id);
                            if operation == "cancel" { assert!(own.is_none()); }
                            else {
                                let mut expected_row = current_row.clone();
                                if matches!(operation, "refused" | "retire") { expected_row.claimed = None; }
                                assert_eq!(own, Some(&expected_row));
                            }
                        });
                        core.store.automatic_reply_releases(|m| {
                            assert_eq!(m.0.len(), usize::from(foreign_memo));
                            if foreign_memo {
                                assert_eq!(m.0[0].attempt, foreign);
                                assert!(
                                    !m.0[0].visible,
                                    "another parent's cleanup was not settled or published"
                                );
                                assert_eq!(m.0[0].recovery, AutomaticReplyRecovery::FinishTerminal);
                            }
                        });
                    }
                }
            }
        }
    }
}
