//! One retained ordinary claim + initial HTTP attempt. No journal/undo protocol:
//! cancellation before fresh admission leaves the answer untouched; admission
//! before cancellation owns the initial send to completion. No detached retry.
use super::{send_trace, OutboundError, RenewalGuard};
use crate::relay::{
    client,
    daemon::Core,
    links::Endpoint,
    op_sender::hook::Admission,
    protocol::{ErrorKind, RpcError},
    workspace::Secret,
};
use serde_json::{Map, Value};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Admitted,
    Cancelled,
}
struct Request {
    phase: Mutex<Phase>,
    trace: Option<send_trace::Trace>,
}
impl Request {
    fn waiting(&self) -> bool {
        *self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            == Phase::Waiting
    }
    fn admit(&self) -> bool {
        // Never hold this short lock over Store I/O or an await. Request drop
        // and admission have one order, including the worker-result handoff.
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *phase != Phase::Waiting {
            return false;
        }
        if let Some(trace) = &self.trace {
            trace.admit_retained();
        }
        *phase = Phase::Admitted;
        true
    }
}
struct RequestGuard(Arc<Request>);
impl Drop for RequestGuard {
    fn drop(&mut self) {
        let mut phase = self
            .0
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *phase == Phase::Waiting {
            *phase = Phase::Cancelled;
        }
    }
}

type Result = std::result::Result<
    (
        relaycast::Result<client::Sent>,
        Option<Admission>,
        Option<crate::relay::store::ordinary_fallbacks::Attempt>,
    ),
    OutboundError,
>;
pub(super) struct Pending {
    request: RequestGuard,
    task: tokio::task::JoinHandle<Result>,
}
impl Pending {
    pub(super) async fn finish(self) -> Result {
        let Self {
            request: _request,
            task,
        } = self;
        // Dropping the await drops _request, never the retained task. A queued
        // worker then cannot admit; an admitted initial send keeps its guards.
        task.await.map_err(|_| owner_failed())?
    }
}
fn owner_failed() -> OutboundError {
    OutboundError::new(504, "send_in_doubt",
        "The ordinary send owner ended unexpectedly and its result is uncertain. Inspect the conversation before deciding whether to send again. If this request supplied an Idempotency-Key, preserve that same key.")
}
fn claim_error(error: RpcError, idempotency_key: Option<String>) -> OutboundError {
    if error.data.kind == ErrorKind::Conflict && idempotency_key.is_some() {
        OutboundError::new(
                            504,
                            "send_in_doubt",
                            "This attempt did not start a send because reply admission was refused. Earlier use of this Idempotency-Key may have delivered. For any retry, preserve the exact same key, recipient, parent and text; earlier delivery remains uncertain.",
                        )
    } else if error.data.kind == ErrorKind::Conflict {
        OutboundError::new(
                            409,
                            "reply_answer_pending",
                            "This attempt did not start a send because reply admission was refused. Inspect the conversation and the current sender/reply state before deciding whether to try again.",
                        )
    } else if error.data.kind == ErrorKind::StoreFailed && idempotency_key.is_some() {
        OutboundError::new(
                            500,
                            "save_failed",
                            "This attempt did not start a send because its reply state could not be saved. Prior use of this Idempotency-Key may have delivered; preserve the exact same key, recipient, parent and text for any retry. Earlier delivery remains uncertain.",
                        )
    } else {
        OutboundError::from_rpc(&error, "save_failed")
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn start(
    core: Arc<Core>,
    registration: crate::relay::store::Registration,
    endpoint: Endpoint,
    parent: Option<String>,
    base: String,
    token: Secret,
    text: String,
    attachments: Vec<String>,
    owner_approval: Option<Map<String, Value>>,
    key: Option<String>,
    history_operation: Value,
    require_tracked_history: bool,
    renewals: RenewalGuard,
    admission: Option<Admission>,
) -> Pending {
    let request = Arc::new(Request {
        phase: Mutex::new(Phase::Waiting),
        trace: send_trace::Trace::capture(),
    });
    let request_guard = RequestGuard(request.clone());
    let owned_request = request.clone();
    let owned_core = core.clone();
    let task = core.spawn_owned_write(async move {
        let claim_renewals = renewals.clone();
        let _renewals = renewals;
        let claim_core = owned_core.clone();
        let claim_request = owned_request.clone();
        let dispatch_token = token.clone();
        let history_scope = key
            .as_deref()
            .map(|key| {
                crate::relay::store::ordinary_fallbacks::Scope::for_send(
                    &registration.agent_id,
                    &base,
                    key,
                    &history_operation,
                )
                .map_err(|()| super::ordinary_history_error(key, true, true))
            })
            .transpose()?;
        let (claimed, admission, endpoint, parent) = owned_core
            .spawn_blocking_write(move || {
                // Even a queued closure retains both real guards continuously.
                let _renewals = claim_renewals;
                let admission = admission;
                #[cfg(test)]
                super::ordinary_claim_probe::observe(&claim_core.store.path());
                let claim = || {
                    claim_core.claim_socket_reply_for_dispatch_with_history(
                        &registration,
                        &endpoint,
                        parent.as_deref(),
                        admission.as_ref(),
                        || claim_request.waiting(),
                        || claim_request.admit(),
                        history_scope,
                        Some(&dispatch_token),
                        require_tracked_history,
                    )
                };
                #[cfg(test)]
                let claimed =
                    super::ordinary_claim_probe::within_claim(&claim_core.store.path(), claim);
                #[cfg(not(test))]
                let claimed = claim();
                #[cfg(test)]
                if matches!(&claimed, Ok((true, _))) {
                    super::ordinary_claim_probe::observe_after_claim(&claim_core.store.path());
                }
                (claimed, admission, endpoint, parent)
            })
            .await
            .map_err(|_| owner_failed())?;
        let (claimed, history) = claimed.map_err(|error| claim_error(error, key.clone()))?;
        if !claimed {
            // The request is already gone. No dispatch and no claim occurred.
            return Err(OutboundError::new(
                409,
                "send_cancelled",
                "Request ended before send admission.",
            ));
        }
        // This continuation was owned before enqueue and cannot be dropped by
        // the /send deadline. Admission is not proof that HTTP already began.
        // It performs ONE bounded HTTP attempt; outer live-request logic alone
        // may renew/retry. Never invoke SDK-hidden retries after cancellation.
        // Fresh answer claims or a retry's passive Start are already saved.
        // A recorded retry never claims a newer automatic answer. There is no
        // second fallible Store operation before this initial HTTP attempt.
        if let Some(trace) = &owned_request.trace {
            trace.writing();
        }
        let result = client::send_ordinary_once(
            &base,
            &token,
            &endpoint,
            parent.as_deref(),
            &text,
            &attachments,
            owner_approval.as_ref(),
            key.clone(),
            key.is_some(),
        )
        .await;
        Ok((result, admission, history))
    });
    Pending {
        request: request_guard,
        task,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dropped_request_cannot_admit_and_admitted_owner_never_reopens_waiting() {
        let waiting = Arc::new(Request {
            phase: Mutex::new(Phase::Waiting),
            trace: None,
        });
        drop(RequestGuard(waiting.clone()));
        assert!(!waiting.admit());
        assert!(*waiting.phase.lock().unwrap() == Phase::Cancelled);
        let admitted = Arc::new(Request {
            phase: Mutex::new(Phase::Waiting),
            trace: None,
        });
        let guard = RequestGuard(admitted.clone());
        assert!(admitted.admit());
        drop(guard);
        assert!(*admitted.phase.lock().unwrap() == Phase::Admitted);
        assert!(
            !admitted.admit(),
            "same retained owner never admits a new retry"
        );
    }
    #[test]
    fn owner_failure_is_uncertain_and_does_not_invent_a_protected_operation() {
        let error = owner_failed();
        assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
        assert!(!error.message.contains("protected"));
        assert!(!error.message.contains("nothing was sent"));
        assert!(error
            .message
            .contains("If this request supplied an Idempotency-Key"));
    }
    #[test]
    fn actually_queued_blocking_admission_observes_request_cancellation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        struct Release(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for Release {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        let release = Release(Some(release_tx));
        let occupying = runtime.spawn_blocking(move || {
            let _ = entered_tx.send(());
            release_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok()
        });
        let entered = entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_ok();
        let request = Arc::new(Request {
            phase: Mutex::new(Phase::Waiting),
            trace: None,
        });
        let guard = RequestGuard(request.clone());
        let queued_request = request.clone();
        // The sole real blocking worker is held before this enqueue. This is
        // queue cancellation, not a simulated predicate return.
        let queued = runtime.spawn_blocking(move || queued_request.admit());
        drop(guard);
        drop(release);
        let (occupied, admitted) = runtime.block_on(async { (occupying.await, queued.await) });
        assert!(entered && matches!(occupied, Ok(true)));
        assert!(matches!(admitted, Ok(false)));
        assert!(*request.phase.lock().unwrap() == Phase::Cancelled);
    }

    #[test]
    fn n19_conflict_guidance_does_not_invent_an_unfinished_answer_for_a_foreign_admission() {
        for cause in [
            "ordinary admission identity/storage mismatch",
            "unfinished protected reservation",
        ] {
            for keyed in [false, true] {
                let mapped = claim_error(
                    RpcError::new(ErrorKind::Conflict, cause),
                    keyed.then(|| "same-caller-key".to_string()),
                );
                assert!(mapped.message.contains("This attempt did not start a send"));
                assert!(mapped.message.contains("reply admission was refused"));
                assert!(!mapped.message.contains("unfinished answer"));
                assert!(!mapped.message.contains("nothing was sent"));
                if keyed {
                    assert_eq!(
                        (mapped.status, mapped.code.as_str()),
                        (504, "send_in_doubt")
                    );
                    assert!(mapped
                        .message
                        .contains("Earlier use of this Idempotency-Key may have delivered"));
                    assert!(mapped
                        .message
                        .contains("exact same key, recipient, parent and text"));
                } else {
                    assert_eq!(
                        (mapped.status, mapped.code.as_str()),
                        (409, "reply_answer_pending")
                    );
                    assert!(mapped.message.contains("Inspect the conversation"));
                    assert!(!mapped.message.contains("same key"));
                }
            }
        }
    }
}
