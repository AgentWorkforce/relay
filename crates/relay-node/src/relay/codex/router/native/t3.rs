//! T3 Code dispatch claim, confirmation, and observation for native router entries.

use super::digest;
use super::{
    journal, receipt_path, valid_input, CodexRouter, InjectOutcome, MessageRef, Path, State,
    T3Handoff, TurnError,
};

pub(super) const T3_PENDING: &str =
    "T3 Code accepted the message and is waiting for Codex to record it.";

impl CodexRouter {
    pub(in crate::relay::codex::router) fn t3_turn(
        &self,
        thread: &str,
        id: &str,
        text: &str,
    ) -> Option<InjectOutcome> {
        let path = receipt_path(&self.routes.native_receipts()?, thread, id);
        let key = thread.to_ascii_lowercase();
        let mut admission = None;
        let result = self.routes.t3_turn(thread, text, &mut || {
            admission = Some(self.claim_t3_dispatch(&path, thread, id, text));
            matches!(admission, Some(Ok(())))
        });
        match admission {
            Some(Err(outcome)) => Some(outcome),
            Some(Ok(())) => Some(self.settle_t3_result(&path, &key, id, result)),
            None => match result {
                Ok(None) => None,
                Err(TurnError::Refused(reason)) => Some(InjectOutcome::Waiting(reason)),
                _ => Some(InjectOutcome::InDoubt(
                    "T3 Code did not confirm the turn handoff.".into(),
                )),
            },
        }
    }

    fn settle_t3_result(
        &self,
        path: &Path,
        key: &str,
        id: &str,
        result: Result<Option<T3Handoff>, TurnError>,
    ) -> InjectOutcome {
        match result {
            Ok(Some(receipt)) => {
                match self.save_native(path, key, id, State::T3Accepted(receipt)) {
                    Ok(State::Started) => InjectOutcome::Delivered,
                    Ok(_) => InjectOutcome::Accepted(T3_PENDING.into()),
                    Err(reason) => InjectOutcome::InDoubt(reason),
                }
            }
            Err(TurnError::Refused(reason)) => {
                match self.save_native(path, key, id, State::Refused) {
                    Ok(_) => InjectOutcome::Refused(reason),
                    Err(reason) => InjectOutcome::InDoubt(reason),
                }
            }
            Err(TurnError::InDoubt(reason)) => InjectOutcome::InDoubt(reason),
            Ok(None) => InjectOutcome::InDoubt("T3 Code did not confirm the turn handoff.".into()),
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

    pub(super) fn observe_t3(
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
}
