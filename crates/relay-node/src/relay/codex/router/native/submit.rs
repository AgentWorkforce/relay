//! Submitting a bound native Codex window turn with admission checks and receipts.

use super::{journal, outcome, CodexRouter, Entry, InjectOutcome, Mutex, Path, State, TurnError};
use crate::relay::codex::TurnReceipt;
use crate::relay::inject::{CheckedAdmission, NativeAdmission};

pub(super) struct NativeSubmission<'a> {
    pub(super) path: &'a Path,
    pub(super) key: &'a str,
    pub(super) thread: &'a str,
    pub(super) id: &'a str,
    pub(super) text: &'a str,
    pub(super) bound: &'a Entry,
    pub(super) admit: &'a (dyn NativeAdmission + Send + Sync),
    pub(super) fast: bool,
    pub(super) fast_until: Option<std::time::Instant>,
    pub(super) accepted: Option<&'a (dyn Fn(TurnReceipt) + Send + Sync)>,
}

fn is_retryable_waiting(outcome: &InjectOutcome) -> bool {
    matches!(
        outcome,
        InjectOutcome::Waiting(_) | InjectOutcome::WaitingForTurn(_) | InjectOutcome::Retry(_)
    )
}

fn begin_dispatch(
    path: &Path,
    key: &str,
    id: &str,
    owner: &Option<String>,
) -> Result<bool, String> {
    journal::edit(path, |store| {
        let entry = store
            .entry(key, id)
            .ok_or("The native Codex receipt disappeared.")?;
        if entry.state != State::Unsent || &entry.owner != owner {
            return Ok(false);
        }
        entry.state = State::InDoubt;
        Ok(true)
    })
}

fn dispatch_state(result: &Result<bool, TurnError>) -> State {
    match result {
        Ok(true) => State::Started,
        Ok(false) | Err(TurnError::Refused(_)) => State::Refused,
        Err(TurnError::InDoubt(_)) => State::InDoubt,
    }
}

impl CodexRouter {
    pub(super) fn submit_native(
        &self,
        req: &NativeSubmission<'_>,
    ) -> Result<InjectOutcome, String> {
        if let Some(early) = self.check_initial_admission(req)? {
            return Ok(early);
        }
        if !begin_dispatch(req.path, req.key, req.id, &req.bound.owner)? {
            return Ok(InjectOutcome::InDoubt(
                "Another attempt holds this native Codex message.".into(),
            ));
        }
        let owner = req
            .bound
            .owner
            .as_deref()
            .ok_or("The original Codex window is unknown.")?;
        let denied = Mutex::new(None);
        let guarded = CheckedAdmission(|| {
            let result = req.admit.check();
            if let Err(outcome) = &result {
                *denied
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome.clone());
            }
            result
        });
        let observed = Mutex::new(None);
        let capture = |receipt: TurnReceipt| {
            if receipt.thread_id == req.thread
                && receipt.client_message_id == req.id
                && !receipt.turn_id.is_empty()
            {
                *observed
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(receipt);
            }
        };
        let result = self.invoke_native_window(req, owner, &guarded, &capture);
        let denied = denied
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let observed = observed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        self.finish_native_dispatch(req, result, denied, observed)
    }

    fn finish_native_dispatch(
        &self,
        req: &NativeSubmission<'_>,
        result: Result<bool, TurnError>,
        denied: Option<InjectOutcome>,
        observed: Option<TurnReceipt>,
    ) -> Result<InjectOutcome, String> {
        if result == Ok(false) {
            if let Some(waiting) = denied.filter(is_retryable_waiting) {
                let state = self.save_native(req.path, req.key, req.id, State::Unsent)?;
                return Ok(outcome(&state).unwrap_or(waiting));
            }
        }
        let confirmed = result == Ok(true);
        let state = self.save_native(req.path, req.key, req.id, dispatch_state(&result))?;
        if confirmed && state == State::Started {
            if let (Some(observer), Some(receipt)) = (req.accepted, observed) {
                observer(receipt);
            }
        }
        outcome(&state).ok_or("Codex returned an invalid native receipt.".into())
    }

    fn check_initial_admission(
        &self,
        req: &NativeSubmission<'_>,
    ) -> Result<Option<InjectOutcome>, String> {
        let Err(denied) = req.admit.check() else {
            return Ok(None);
        };
        if is_retryable_waiting(&denied) {
            return journal::edit(req.path, |store| {
                let entry = store
                    .entry(req.key, req.id)
                    .ok_or("The native Codex receipt disappeared.")?;
                Ok(outcome(&entry.state).unwrap_or(denied))
            })
            .map(Some);
        }
        self.cancel_unsent_native(req.path, req.key, req.id)
            .map(Some)
    }

    fn invoke_native_window(
        &self,
        req: &NativeSubmission<'_>,
        owner: &str,
        admit: &(dyn NativeAdmission + Send + Sync),
        capture: &(dyn Fn(TurnReceipt) + Send + Sync),
    ) -> Result<bool, TurnError> {
        let with_receipt = req.accepted.is_some();
        if let Some(deadline) = req.fast_until {
            return if with_receipt {
                self.routes.native_window_fast_until_with_receipt(
                    req.thread, req.text, req.id, owner, admit, deadline, capture,
                )
            } else {
                self.routes
                    .native_window_fast_until(req.thread, req.text, req.id, owner, admit, deadline)
            };
        }
        if req.fast {
            return if with_receipt {
                self.routes.native_window_fast_with_receipt(
                    req.thread, req.text, req.id, owner, admit, capture,
                )
            } else {
                self.routes
                    .native_window_fast(req.thread, req.text, req.id, owner, admit)
            };
        }
        if with_receipt {
            self.routes
                .native_window_with_receipt(req.thread, req.text, req.id, owner, admit, capture)
        } else {
            self.routes
                .native_window(req.thread, req.text, req.id, owner, admit)
        }
    }
}
