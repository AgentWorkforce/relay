//! The durable journal of why auto-activation keeps a session off the
//! relay, and its Relaycast mirror: `blocked_sessions` metadata on each
//! registration so workspace tooling sees the blockers without reading
//! the local store.

use super::*;
use crate::relay::store::{ActivationFailure, PublishedJournal};

/// How much admission budget a pass may spend, and the wait reason to
/// journal when the budget is empty. Only the pace is limited: at most
/// `AUTO_ACTIVATE_MAX_PER_WINDOW` new identities a minute, never how many
/// sessions a computer keeps on the relay.
pub(super) fn auto_activation_allowance(
    store: &mut Store,
    now: chrono::DateTime<chrono::Utc>,
) -> (usize, String) {
    let source = store.auto_activation_events.clone().unwrap_or_else(|| {
        store
            .registrations
            .iter()
            .filter(|registration| registration.auto_activated == Some(true))
            .map(|registration| registration.registered_at.clone())
            .collect()
    });
    let recent: Vec<String> = source
        .into_iter()
        .filter(|event| {
            parse_time(event).is_some_and(|event| {
                let age = now.signed_duration_since(event).num_seconds();
                (0..=AUTO_ACTIVATE_WINDOW_SECONDS).contains(&age)
            })
        })
        .collect();
    let allowance = AUTO_ACTIVATE_MAX_PER_WINDOW.saturating_sub(recent.len());
    store.auto_activation_events = (!recent.is_empty()).then_some(recent);
    (
        allowance,
        "Waiting for the auto-activation rate limit.".to_string(),
    )
}

/// One session's outcome in an auto-activation pass.
pub(super) enum ActivationAttempt {
    /// Relaycast writes are paused after an earlier failure, so no
    /// admission was spent and no registration was attempted.
    Paused(String),
    /// The admission could not be journaled; the pass stops here.
    StoreFailed(String),
    /// An admission was spent and registration was attempted.
    Attempted(Result<(), String>),
}

impl Core {
    /// [`Core::auto_activate_session`] for a test outside this module: one
    /// automatic registration of `candidate`, bypassing the pass's own
    /// filters, so the registration's own guards can be tested alone.
    #[cfg(test)]
    pub(crate) async fn auto_activate_for_test(
        &self,
        candidate: &AutomaticCandidate,
    ) -> Result<(), String> {
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        match self.auto_activate_session(candidate, &now).await {
            ActivationAttempt::Attempted(result) => result,
            ActivationAttempt::Paused(message) | ActivationAttempt::StoreFailed(message) => {
                Err(message)
            }
        }
    }

    fn auto_activation_pause_reason(&self, candidate: &AutomaticCandidate) -> Option<String> {
        let workspace = self.workspace()?;
        let scope = self.relaycast_scope(&workspace.base_url, &workspace.key);
        if !self.relaycast_write_allowed(&scope) {
            return Some(
                "Relaycast writes to the workspace are paused after an earlier failure."
                    .to_string(),
            );
        }
        // A pending Desktop owner pauses before admission. A gate 401
        // happens after admission and still spends the budget.
        let Err(error) = self.desktop_registration_owner(&workspace) else {
            return None;
        };
        // Grok's saved sign-in may have a bound Cloud account before its
        // install attaches. Its Cloud lookup happens inside the admitted
        // attempt, so failed lookups spend the rate budget.
        if candidate.session.target.kind == SessionKind::GrokOpen
            && self.grok_open_fallback_account(&workspace).is_some()
        {
            return None;
        }
        Some(error.message)
    }

    fn refund_auto_activation_event(&self, now_text: &str) {
        let _ = self.store.update(|store| {
            let Some(events) = store.auto_activation_events.as_mut() else {
                return;
            };
            if let Some(index) = events.iter().rposition(|event| event == now_text) {
                events.remove(index);
            }
            if events.is_empty() {
                store.auto_activation_events = None;
            }
        });
    }

    /// One auto-activation attempt: the write-pause check, the durable
    /// admission record, then the registration itself — refunding the
    /// admission when the fleet was never reached.
    pub(super) async fn auto_activate_session(
        &self,
        candidate: &AutomaticCandidate,
        now_text: &str,
    ) -> ActivationAttempt {
        if let Some(reason) = self.auto_activation_pause_reason(candidate) {
            return ActivationAttempt::Paused(reason);
        }
        if let Err(error) = self.store.update(|store| {
            store
                .auto_activation_events
                .get_or_insert_with(Vec::new)
                .push(now_text.to_string())
        }) {
            return ActivationAttempt::StoreFailed(format!(
                "Could not save auto-activation rate state: {error}"
            ));
        }
        match self
            .register_session_authorized(
                &candidate.session,
                None,
                None,
                false,
                true,
                Some(candidate),
            )
            .await
        {
            Ok(_) => ActivationAttempt::Attempted(Ok(())),
            Err(error) => {
                // Fleet ownership is a preflight refusal: no Relaycast
                // registration was attempted, so it must not spend the
                // outbound admission budget while a broker is unavailable.
                if error.data.kind == ErrorKind::FleetUnavailable {
                    self.refund_auto_activation_event(now_text);
                }
                ActivationAttempt::Attempted(Err(error.message))
            }
        }
    }

    /// Attempt each still-unregistered session within the remaining
    /// admission budget, returning the cleared keys and the per-session
    /// blockers to journal. A `StoreFailed` outcome stops the pass: the
    /// journal itself could not be written.
    pub(super) async fn activate_sessions(
        &self,
        sessions: impl IntoIterator<Item = AutomaticCandidate>,
        mut remaining: usize,
        wait_reason: &str,
        now_text: &str,
        failures: &mut Vec<String>,
    ) -> (Vec<String>, BTreeMap<String, String>) {
        let mut cleared = Vec::new();
        let mut blocked = BTreeMap::new();
        for candidate in sessions {
            let session = &candidate.session;
            let key = session.target.key();
            if self
                .store
                .read(|store| store.registration_for(&session.target).is_some())
            {
                continue;
            }
            // A session another build on this computer holds is that build's
            // to put on: nothing blocks it here, so an earlier failure of this
            // build's is cleared rather than published as still blocking.
            if remaining == 0 {
                if self.activated_elsewhere(&session.target, false).await {
                    cleared.push(key);
                } else {
                    blocked.insert(key, wait_reason.to_string());
                }
                continue;
            }
            // A build claims it only now, ready to try, and lets it go if it
            // cannot.
            if !self.claim_for_activation(&session.target).await {
                cleared.push(key);
                continue;
            }
            let attempt = self.auto_activate_session(&candidate, now_text).await;
            if !matches!(attempt, ActivationAttempt::Attempted(Ok(()))) {
                self.release_activation_claim(&session.target).await;
            }
            match attempt {
                ActivationAttempt::Paused(message) => {
                    blocked.insert(key.clone(), message.clone());
                    failures.push(format!("{key}: {message}"));
                }
                ActivationAttempt::StoreFailed(message) => {
                    failures.push(format!("{key}: {message}"));
                    blocked.insert(
                        key,
                        "Could not save auto-activation rate state.".to_string(),
                    );
                    break;
                }
                ActivationAttempt::Attempted(result) => {
                    remaining -= 1;
                    match result {
                        Ok(()) => cleared.push(key),
                        Err(message) => {
                            failures.push(format!("{key}: {message}"));
                            blocked.insert(key, message);
                        }
                    }
                }
            }
        }
        (cleared, blocked)
    }

    /// Journal the pass's outcomes and mirror the journal onto roster
    /// metadata. `published` is the activation guard's slot — the journal
    /// this daemon last confirmed on Relaycast, `None` when it has not
    /// mirrored yet — so a cleared blocker or a failed patch both leave
    /// the mirror dirty and the next pass republishes.
    pub(super) async fn record_activation_outcomes(
        &self,
        cleared: &[String],
        blocked: &BTreeMap<String, String>,
        now_text: &str,
        failures: &mut Vec<String>,
        published: &mut Option<PublishedJournal>,
    ) {
        if let Err(error) = self
            .store
            .update(|store| store.note_activation_outcomes(cleared, blocked, now_text))
        {
            failures.push(format!("Could not save auto-activation failures: {error}"));
        }
        let journal = self.store.read(|s| s.auto_activation_failures.clone());
        // Only who is blocked and why changes what is mirrored; a timestamp
        // alone never republishes it onto every agent.
        let dirty = published
            .as_ref()
            .is_none_or(|last| !same_blockers(last, &journal));
        if dirty
            && self
                .publish_activation_blockers(journal.as_ref(), failures)
                .await
        {
            *published = Some(journal);
        }
    }

    /// The auto-activation journal, mirrored onto each registration's
    /// Relaycast metadata as `blocked_sessions`, so workspace tooling can
    /// see why a session is not on the relay without reading the local
    /// store. True only when every registration accepted the patch: write
    /// pauses and failures leave the mirror dirty for the next pass.
    async fn publish_activation_blockers(
        &self,
        blocked: Option<&BTreeMap<String, ActivationFailure>>,
        failures: &mut Vec<String>,
    ) -> bool {
        let mut metadata = Map::new();
        metadata.insert(
            "blocked_sessions".into(),
            json!(blocked
                .map(|blocked| blocked
                    .iter()
                    .map(|(session, failure)| json!({
                        "session": session,
                        "reason": failure.message,
                        "since": failure.at,
                    }))
                    .collect::<Vec<_>>())
                .unwrap_or_default()),
        );
        let mut published = true;
        for name in self.store.read(|s| {
            s.registrations
                .iter()
                .map(|r| r.name.clone())
                .collect::<Vec<_>>()
        }) {
            let lock = self.roster_locks.get(&name);
            let _publishing = lock.lock().await;
            let Some(registration) = self
                .store
                .read(|s| s.registration_answering(&name).cloned())
            else {
                continue;
            };
            let Some(key) = self.key_for(&registration) else {
                continue;
            };
            let workspace = self.relaycast_scope(&registration.base_url, &key);
            if !self.relaycast_write_allowed(&workspace) {
                published = false;
                continue;
            }
            // An absent registration stays idle through the update.
            let status = Some(self.roster_status(&registration, &name));
            // A rotated saved key is replaced; an agent out of reach has
            // no roster here to publish to.
            let (base, agent) = (registration.base_url.as_str(), registration.name.as_str());
            let (result, unreachable) = self
                .write_with_saved_key(&registration, &key, |key| {
                    let metadata = metadata.clone();
                    async move {
                        client::update_agent_metadata(base, &key, agent, metadata, status).await
                    }
                })
                .await;
            if let (Err(error), false) = (result, unreachable) {
                published = false;
                failures.push(format!(
                    "{}: could not publish blocked sessions: {error}",
                    registration.name
                ));
            }
        }
        published
    }
}

/// Whether two journals block the same sessions for the same reasons.
fn same_blockers(a: &PublishedJournal, b: &PublishedJournal) -> bool {
    let reasons = |journal: &PublishedJournal| -> Option<Vec<(String, String)>> {
        journal.as_ref().map(|failures| {
            failures
                .iter()
                .map(|(session, failure)| (session.clone(), failure.message.clone()))
                .collect()
        })
    };
    reasons(a) == reasons(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timestamp_alone_does_not_change_the_mirrored_journal() {
        let journal = |message: &str, at: &str| -> PublishedJournal {
            Some(BTreeMap::from([(
                "codex:1".to_string(),
                ActivationFailure {
                    message: message.into(),
                    at: at.into(),
                },
            )]))
        };
        let first = journal("At most 20 sessions are live.", "2026-10-17T00:00:00Z");
        assert!(same_blockers(
            &first,
            &journal("At most 20 sessions are live.", "2026-10-17T00:05:00Z")
        ));
        assert!(!same_blockers(
            &first,
            &journal("Plan limit reached.", "2026-10-17T00:00:00Z")
        ));
        assert!(!same_blockers(&first, &Some(BTreeMap::new())));
        assert!(!same_blockers(&first, &None));
    }
}
