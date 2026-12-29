//! Native input goes through the exact existing window, which keeps its own
//! permission UI. No queue, model-context injection, resume, or approval driver.
use super::*;
use sha2::{Digest, Sha256};
mod journal;
mod peer;
use journal::{Entry, State};

const T3_PENDING: &str = "T3 Code accepted the message and is waiting for Codex to record it.";

pub(super) fn receipts(config: &CodexConfig) -> PathBuf {
    // SQLite homes can share a Codex home; neither may borrow the other's
    // native receipts. The path contains no user prompt or credentials.
    let home = digest(config.home.as_os_str().as_encoded_bytes());
    config
        .sqlite_home
        .join("agent-relay-native-input")
        .join(home)
}

pub(super) fn recorded(config: &CodexConfig, thread: &str, message_id: &str) -> bool {
    rollout::rollout_path(config, thread)
        .and_then(|path| rollout::RolloutSummary::read(&path))
        .is_some_and(|summary| summary.turn_by_client_message.contains_key(message_id))
}

fn receipt_path(root: &Path, thread: &str, id: &str) -> PathBuf {
    root.join(digest(thread.to_ascii_lowercase().as_bytes()))
        .join(format!("{}.json", digest(id.as_bytes())))
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn valid_input(thread: &str, id: &str, text: &str) -> bool {
    queue::is_thread_id(thread)
        && !id.is_empty()
        && id.len() <= 1024
        && !text.trim().is_empty()
        && text.len() <= 96 * 1024
}

fn outcome(state: &State) -> Option<InjectOutcome> {
    match state {
        State::Unsent => None,
        State::Peer => Some(InjectOutcome::InDoubt(
            "A prior peer handoff must be reconciled without a new native turn.".into(),
        )),
        State::T3Accepted(_) => Some(InjectOutcome::Accepted(T3_PENDING.into())),
        State::Started => Some(InjectOutcome::Delivered),
        State::InDoubt => Some(InjectOutcome::InDoubt(
            "Codex has not confirmed this native message; it will not be sent again.".into(),
        )),
        State::Refused => Some(InjectOutcome::Refused(
            "The native Codex message was cancelled or its original window became unavailable."
                .into(),
        )),
    }
}

impl CodexRouter {
    pub(super) fn t3_turn(&self, thread: &str, id: &str, text: &str) -> Option<InjectOutcome> {
        let path = receipt_path(&self.routes.native_receipts()?, thread, id);
        let key = thread.to_ascii_lowercase();
        let mut admission = None;
        let result = self.routes.t3_turn(thread, text, &mut || {
            admission = Some(self.claim_t3_dispatch(&path, thread, id, text));
            matches!(admission, Some(Ok(())))
        });
        match (admission, result) {
            (Some(Err(outcome)), _) => Some(outcome),
            (Some(Ok(())), result) => Some(match result {
                Ok(Some(receipt)) => {
                    match self.save_native(&path, &key, id, State::T3Accepted(receipt)) {
                        Ok(State::Started) => InjectOutcome::Delivered,
                        Ok(_) => InjectOutcome::Accepted(T3_PENDING.into()),
                        Err(reason) => InjectOutcome::InDoubt(reason),
                    }
                }
                Err(TurnError::Refused(reason)) => {
                    match self.save_native(&path, &key, id, State::Refused) {
                        Ok(_) => InjectOutcome::Refused(reason),
                        Err(reason) => InjectOutcome::InDoubt(reason),
                    }
                }
                Err(TurnError::InDoubt(reason)) => InjectOutcome::InDoubt(reason),
                Ok(None) => {
                    InjectOutcome::InDoubt("T3 Code did not confirm the turn handoff.".into())
                }
            }),
            (None, Ok(None)) => None,
            (None, Err(TurnError::Refused(reason))) => Some(InjectOutcome::Waiting(reason)),
            _ => Some(InjectOutcome::InDoubt(
                "T3 Code did not confirm the turn handoff.".into(),
            )),
        }
    }

    fn claim_t3_dispatch(
        &self,
        path: &Path,
        thread: &str,
        id: &str,
        text: &str,
    ) -> Result<(), InjectOutcome> {
        if !valid_input(thread, id, text) {
            return Err(InjectOutcome::Refused("Invalid T3 Code message.".into()));
        }
        let claim = self.claim_host_probe(id)?;
        let key = thread.to_ascii_lowercase();
        let entered = journal::edit(path, |store| {
            let entry = store.claim(&key, id, &digest(text.as_bytes()))?;
            if entry.state != State::Unsent {
                return Ok(false);
            }
            let entry = store
                .entry(&key, id)
                .ok_or("T3 Code receipt disappeared.")?;
            entry.t3 = true;
            entry.state = State::InDoubt;
            Ok(true)
        });
        match entered {
            Ok(true) => Ok(()),
            other => {
                self.release_host_probe(id, claim)?;
                Err(match other {
                    Err(reason) => InjectOutcome::InDoubt(reason),
                    Ok(_) => self.previous_native(thread, id).unwrap_or_else(|| {
                        InjectOutcome::InDoubt("The T3 Code receipt is unavailable.".into())
                    }),
                })
            }
        }
    }

    pub(crate) fn mobile_control(
        &self,
        config: &CodexConfig,
        thread: &str,
        message: &str,
    ) -> Option<Box<dyn crate::relay::codex_mobile::provider::Control>> {
        let path = receipt_path(&self.routes.native_receipts()?, thread, message);
        let owner = journal::edit(&path, |store| {
            store.validate_scope(&thread.to_ascii_lowercase(), message)?;
            Ok(store
                .entry(&thread.to_ascii_lowercase(), message)
                .filter(|entry| entry.state == State::Started)
                .and_then(|entry| entry.owner.clone()))
        })
        .ok()??;
        let window = crate::relay::codex_mobile::provider::Window::open(
            config.clone(),
            thread,
            message,
            &owner,
        )?;
        Some(Box::new(window))
    }
    /// A loaded app-server can outlive its final UI subscriber. Only the
    /// window-owner protocol proves a UI still owns this exact conversation.
    /// Windows has no verified window-router transport and reports false.
    pub fn native_continuation(&self, thread: &str) -> bool {
        queue::is_thread_id(thread)
            && self.routes.native_receipts().is_some()
            && !self.routes.terminal_live(thread)
            && !self.routes.conductor_owned(thread)
            && self.routes.native_window_owner(thread).is_some()
    }

    /// Called before every peer route, including after opt-out or restart.
    /// A previously native message cannot acquire peer framing or enter a
    /// different provider transport, even if its first attempt was unsent.
    pub(super) fn previous_native(&self, thread: &str, id: &str) -> Option<InjectOutcome> {
        let path = receipt_path(&self.routes.native_receipts()?, thread, id);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => {
                return Some(InjectOutcome::InDoubt(
                    "Native Codex receipts are unavailable.".into(),
                ))
            }
            Ok(_) => {}
        }
        let recorded = self.routes.native_recorded(thread, id);
        match journal::edit(&path, |store| {
            store.validate_scope(&thread.to_ascii_lowercase(), id)?;
            let Some(entry) = store.entry(&thread.to_ascii_lowercase(), id) else {
                return Ok(None);
            };
            if recorded && entry.state != State::Peer {
                entry.state = State::Started;
            }
            if entry.state == State::Unsent {
                entry.state = State::Refused;
            }
            Ok(Some(entry.state.clone()))
        }) {
            Ok(Some(State::Peer)) => Some(self.observe_peer(thread, id)),
            Ok(Some(State::T3Accepted(receipt))) => {
                Some(self.observe_t3(&path, thread, id, &receipt))
            }
            Ok(value) => value.and_then(|state| outcome(&state)),
            Err(error) => Some(InjectOutcome::InDoubt(error)),
        }
    }

    fn observe_t3(
        &self,
        path: &Path,
        thread: &str,
        id: &str,
        receipt: &T3Handoff,
    ) -> InjectOutcome {
        let key = thread.to_ascii_lowercase();
        let reference = MessageRef::of(id);
        if self.routes.recorded(thread, &reference) {
            return match self.save_native(path, &key, id, State::Started) {
                Ok(_) => self.delivered(thread, id, &reference),
                Err(reason) => InjectOutcome::InDoubt(reason),
            };
        }
        if self.routes.t3_run_ended(thread, receipt) {
            return InjectOutcome::InDoubt(
                "The T3 Code run ended without a confirmed Codex message.".into(),
            );
        }
        InjectOutcome::Accepted(T3_PENDING.into())
    }

    #[cfg(test)]
    pub fn inject_native_existing(&self, thread: &str, id: &str, text: &str) -> InjectOutcome {
        self.inject_native_existing_guarded(thread, id, text, &|| true)
    }

    pub fn inject_native_existing_guarded(
        &self,
        thread: &str,
        id: &str,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        match self.native_attempt(thread, id, text, admit, false, None, None) {
            Ok(outcome) => outcome,
            Err(error) => InjectOutcome::InDoubt(error),
        }
    }

    pub fn inject_native_existing_guarded_with_receipt(
        &self,
        thread: &str,
        id: &str,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
    ) -> InjectOutcome {
        match self.native_attempt(thread, id, text, admit, false, None, Some(accepted)) {
            Ok(outcome) => outcome,
            Err(error) => InjectOutcome::InDoubt(error),
        }
    }

    /// The same native-window receipt and owner checks with an explicit
    /// per-turn fast tier. Production uses the deadline-bearing variant.
    #[cfg(test)]
    pub(crate) fn inject_native_existing_fast_guarded(
        &self,
        thread: &str,
        id: &str,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> InjectOutcome {
        match self.native_attempt(thread, id, text, admit, true, None, None) {
            Ok(outcome) => outcome,
            Err(error) => InjectOutcome::InDoubt(error),
        }
    }

    #[cfg(test)]
    pub(crate) fn inject_native_existing_fast_guarded_with_receipt(
        &self,
        thread: &str,
        id: &str,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
    ) -> InjectOutcome {
        match self.native_attempt(thread, id, text, admit, true, None, Some(accepted)) {
            Ok(outcome) => outcome,
            Err(error) => InjectOutcome::InDoubt(error),
        }
    }

    /// Production Cloud-attested Fast turn. The deadline is checked again by
    /// the exact window host immediately before its start-turn request.
    pub(crate) fn inject_native_existing_fast_guarded_until(
        &self,
        thread: &str,
        id: &str,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        deadline: std::time::Instant,
    ) -> InjectOutcome {
        match self.native_attempt(thread, id, text, admit, true, Some(deadline), None) {
            Ok(outcome) => outcome,
            Err(error) => InjectOutcome::InDoubt(error),
        }
    }

    /// Cloud-attested Fast turn with the exact native acceptance receipt.
    /// The host checks the deadline after owner discovery, before start-turn.
    pub(crate) fn inject_native_existing_fast_guarded_until_with_receipt(
        &self,
        thread: &str,
        id: &str,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        deadline: std::time::Instant,
        accepted: &(dyn Fn(super::super::TurnReceipt) + Send + Sync),
    ) -> InjectOutcome {
        match self.native_attempt(
            thread,
            id,
            text,
            admit,
            true,
            Some(deadline),
            Some(accepted),
        ) {
            Ok(outcome) => outcome,
            Err(error) => InjectOutcome::InDoubt(error),
        }
    }

    fn native_attempt(
        &self,
        thread: &str,
        id: &str,
        text: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        fast: bool,
        fast_until: Option<std::time::Instant>,
        accepted: Option<&(dyn Fn(super::super::TurnReceipt) + Send + Sync)>,
    ) -> Result<InjectOutcome, String> {
        if !valid_input(thread, id, text) {
            return Ok(InjectOutcome::Refused(
                "Invalid native Codex message.".into(),
            ));
        }
        if let Some(outcome) = self.turn_hook_unknown(id) {
            return Ok(outcome);
        }
        let path = self
            .routes
            .native_receipts()
            .ok_or("Native Codex continuation is unavailable.")?;
        let path = receipt_path(&path, thread, id);
        let key = thread.to_ascii_lowercase();
        let entry = self.claim_mode(&path, &key, thread, id, text)?;
        if entry.state == State::Peer {
            return Ok(self.observe_peer(thread, id));
        }
        if let State::T3Accepted(receipt) = &entry.state {
            return Ok(self.observe_t3(&path, thread, id, receipt));
        }
        if self.routes.native_recorded(thread, id) {
            self.save_native(&path, &key, id, State::Started)?;
            return Ok(InjectOutcome::Delivered);
        }
        if let Some(outcome) = outcome(&entry.state) {
            return Ok(outcome);
        }
        if self.routes.terminal_live(thread) || self.routes.conductor_owned(thread) {
            return self.cancel_unsent_native(&path, &key, id);
        }
        let Some(owner) = self.routes.native_window_owner(thread) else {
            return self.missing_native_owner(&path, &key, id);
        };
        let bound = journal::edit(&path, |store| {
            let entry = store
                .entry(&key, id)
                .ok_or("The native Codex receipt disappeared.")?;
            if entry.state != State::Unsent {
                return Ok(entry.clone());
            }
            if entry
                .owner
                .as_ref()
                .is_some_and(|previous| previous != &owner)
            {
                entry.state = State::Refused;
            } else {
                entry.owner = Some(owner.clone());
            }
            Ok(entry.clone())
        })?;
        if let Some(outcome) = outcome(&bound.state) {
            return Ok(outcome);
        }
        if !self.routes.idle(thread) {
            // This check precedes submit_native. The normal receipt caller
            // can release its pre-dispatch reservation and retry safely.
            return Ok(if accepted.is_some() {
                InjectOutcome::Waiting(BEHIND_TURN.into())
            } else {
                InjectOutcome::WaitingForTurn(BEHIND_TURN.into())
            });
        }
        if !self.routes.hidden_refs(thread).is_empty() {
            return Ok(InjectOutcome::Waiting(BEHIND_HIDDEN.into()));
        }
        match self.routes.relay_waiting(thread) {
            Some(false) => {}
            Some(true) => return Ok(InjectOutcome::Waiting(BEHIND_QUEUE.into())),
            None => return Ok(InjectOutcome::Waiting(QUEUE_UNREADABLE.into())),
        }
        self.submit_native(
            &path, &key, thread, id, text, &bound, admit, fast, fast_until, accepted,
        )
    }

    fn missing_native_owner(
        &self,
        path: &Path,
        thread: &str,
        id: &str,
    ) -> Result<InjectOutcome, String> {
        journal::edit(path, |store| {
            let entry = store
                .entry(thread, id)
                .ok_or("The native Codex receipt disappeared.")?;
            if let Some(known) = outcome(&entry.state) {
                return Ok(known);
            }
            if entry.owner.is_some() {
                return Ok(InjectOutcome::Waiting(
                    "Waiting — the original Codex window is unavailable.".into(),
                ));
            }
            entry.state = State::Refused;
            Ok(InjectOutcome::Refused(
                "The original Codex window disappeared before the message could be bound.".into(),
            ))
        })
    }

    fn cancel_unsent_native(
        &self,
        path: &Path,
        thread: &str,
        id: &str,
    ) -> Result<InjectOutcome, String> {
        journal::edit(path, |store| {
            let entry = store
                .entry(thread, id)
                .ok_or("The native Codex receipt disappeared.")?;
            if entry.state == State::Unsent {
                entry.state = State::Refused;
            }
            outcome(&entry.state).ok_or("Invalid native Codex receipt.".into())
        })
    }

    fn submit_native(
        &self,
        path: &Path,
        key: &str,
        thread: &str,
        id: &str,
        text: &str,
        bound: &Entry,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
        fast: bool,
        fast_until: Option<std::time::Instant>,
        accepted: Option<&(dyn Fn(super::super::TurnReceipt) + Send + Sync)>,
    ) -> Result<InjectOutcome, String> {
        if let Err(outcome) = admit.check() {
            if matches!(
                &outcome,
                InjectOutcome::Waiting(_)
                    | InjectOutcome::WaitingForTurn(_)
                    | InjectOutcome::Retry(_)
            ) {
                return journal::edit(path, |store| {
                    let entry = store
                        .entry(key, id)
                        .ok_or("The native Codex receipt disappeared.")?;
                    Ok(self::outcome(&entry.state).unwrap_or(outcome))
                });
            }
            return self.cancel_unsent_native(path, key, id);
        }
        let begun = journal::edit(path, |store| {
            let entry = store
                .entry(key, id)
                .ok_or("The native Codex receipt disappeared.")?;
            if entry.state != State::Unsent || entry.owner != bound.owner {
                return Ok(false);
            }
            entry.state = State::InDoubt;
            Ok(true)
        })?;
        if !begun {
            return Ok(InjectOutcome::InDoubt(
                "Another attempt holds this native Codex message.".into(),
            ));
        }
        let owner = bound
            .owner
            .as_deref()
            .ok_or("The original Codex window is unknown.")?;
        let denied = Mutex::new(None);
        let guarded = crate::relay::inject::CheckedAdmission(|| {
            let result = admit.check();
            if let Err(outcome) = &result {
                *denied
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome.clone());
            }
            result
        });
        let admit = &guarded;
        let observed = Mutex::new(None);
        let capture = |receipt: super::super::TurnReceipt| {
            if receipt.thread_id == thread
                && receipt.client_message_id == id
                && !receipt.turn_id.is_empty()
            {
                *observed
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(receipt);
            }
        };
        let result = if let Some(deadline) = fast_until {
            match accepted {
                Some(_) => self.routes.native_window_fast_until_with_receipt(
                    thread, text, id, owner, admit, deadline, &capture,
                ),
                None => self
                    .routes
                    .native_window_fast_until(thread, text, id, owner, admit, deadline),
            }
        } else if fast {
            match accepted {
                Some(_) => self
                    .routes
                    .native_window_fast_with_receipt(thread, text, id, owner, admit, &capture),
                None => self
                    .routes
                    .native_window_fast(thread, text, id, owner, admit),
            }
        } else if accepted.is_some() {
            self.routes
                .native_window_with_receipt(thread, text, id, owner, admit, &capture)
        } else {
            self.routes.native_window(thread, text, id, owner, admit)
        };
        if result == Ok(false) {
            if let Some(
                waiting @ (InjectOutcome::Waiting(_)
                | InjectOutcome::WaitingForTurn(_)
                | InjectOutcome::Retry(_)),
            ) = denied
                .into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
            {
                let state = self.save_native(path, key, id, State::Unsent)?;
                return Ok(outcome(&state).unwrap_or(waiting));
            }
        }
        let confirmed = result == Ok(true);
        let state = match result {
            Ok(true) => State::Started,
            Ok(false) | Err(TurnError::Refused(_)) => State::Refused,
            Err(TurnError::InDoubt(_)) => State::InDoubt,
        };
        let state = self.save_native(path, key, id, state)?;
        if confirmed && state == State::Started {
            if let (Some(observer), Some(receipt)) = (
                accepted,
                observed
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take(),
            ) {
                observer(receipt);
            }
        }
        outcome(&state).ok_or("Codex returned an invalid native receipt.".into())
    }

    fn save_native(
        &self,
        path: &Path,
        thread: &str,
        id: &str,
        state: State,
    ) -> Result<State, String> {
        journal::edit(path, |store| {
            let entry = store
                .entry(thread, id)
                .ok_or("The native Codex receipt disappeared.")?;
            // A simultaneous rollout observation is authoritative even if the
            // original sender later loses or rejects its response.
            if entry.state != State::Started {
                entry.state = state;
            }
            Ok(entry.state.clone())
        })
    }
}

#[cfg(test)]
mod tests;
