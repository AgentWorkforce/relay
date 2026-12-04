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
    deadline: send_trace::AdmissionDeadline,
}
impl Request {
    fn waiting(&self) -> bool {
        *self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            == Phase::Waiting
            && self.deadline.live()
    }
    fn admit(&self) -> bool {
        // Never hold this short lock over Store I/O or an await. Request drop
        // and admission have one order, including the worker-result handoff.
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *phase != Phase::Waiting || !self.deadline.live() {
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
        deadline: send_trace::admission_deadline(),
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
                let claimed = claimed.and_then(|(admitted, history)| {
                    if let Some(attempt) = &history {
                        if !claim_core
                            .store
                            .settle_ordinary_history_start(attempt)
                            .map_err(|_| {
                                RpcError::new(
                                    ErrorKind::StoreFailed,
                                    "Ordinary retry history could not be durably settled.",
                                )
                            })?
                        {
                            return Err(RpcError::new(
                                ErrorKind::StoreFailed,
                                "Ordinary retry history is no longer current.",
                            ));
                        }
                    }
                    Ok((admitted, history))
                });
                (claimed, admission, endpoint, parent)
            })
            .await
            .map_err(|_| owner_failed())?;
        let (claimed, history) = claimed.map_err(|error| claim_error(error, key.clone()))?;
        if !claimed {
            if !owned_request.deadline.live() {
                return Err(owned_request.deadline.expired_error(key.is_some()));
            }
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
        // Fresh answer claims or a retry's passive Start are already saved;
        // a returned Start is also strictly settled before this initial HTTP.
        // A recorded retry never claims a newer automatic answer. A late
        // settlement failure retains visible uncertainty and never rolls back
        // an admitted claim or infers that an earlier send did not happen.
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
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn n47_real_store_wait_cannot_admit_after_deadline_while_caller_remains_unpolled() {
        use crate::relay::{
            op_sender::{
                fifo_test_child,
                http::tests::{fake_engine, ok},
            },
            store::{Destination, Registration, Reply, SessionKind, Target},
        };
        use fs2::FileExt as _;
        use std::sync::atomic::{AtomicBool, Ordering};
        let Some(home) = fifo_test_child::home_with_clean_tls_budget(
            concat!(
                module_path!(),
                "::",
                "n47_real_store_wait_cannot_admit_after_deadline_while_caller_remains_unpolled"
            ),
            std::time::Duration::from_secs(30),
        ) else {
            return;
        };
        fifo_test_child::loading(&home);
        for keyed in [false, true] {
            let phase = home.join(if keyed { "keyed" } else { "unkeyed" });
            std::fs::create_dir_all(&phase).unwrap();
            let (core, _signals) = crate::relay::daemon::lifecycle_probe::core(
                &phase,
                crate::relay::daemon::Plugins::default(),
            );
            let (base, seen) = fake_engine(Box::new(|r| {
                if r.method == "POST" && r.path == "/v1/dm" {
                    ok(serde_json::json!({"id":"101"}))
                } else {
                    None
                }
            }));
            let registration:Registration=serde_json::from_value(serde_json::json!({"name":"deadline-owner","agentID":"deadline-actor",
                "target":Target::new(SessionKind::Codex,"deadline-session"),"baseURL":base,"registeredAt":"2026-12-04T00:00:00Z",
                "replyWithFinalAnswer":true})).unwrap();
            let token = Secret::new("at_deadline_fixture");
            core.store
                .update_current(|s| {
                    s.add(registration.clone(), token.clone());
                    s.record_reply_route(&registration.agent_id, "deadline-parent");
                    s.replies = Some(vec![Reply {
                        agent_id: registration.agent_id.clone(),
                        message_id: "deadline-parent".into(),
                        destination: Destination::thread("deadline-parent"),
                        claimed: None,
                        sender_name: Some("alice".into()),
                        sender_address: None,
                        channel_id: None,
                        routing_version: Some(1),
                    }]);
                })
                .unwrap();
            let baseline = core.store.snapshot();
            let raw_before = std::fs::read(core.store.path()).unwrap();
            let mut lock_path = core.store.path().into_os_string();
            lock_path.push(".lock");
            let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let held = Arc::new(AtomicBool::new(false));
            let holding = held.clone();
            let locker = std::thread::spawn(move || {
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(std::path::PathBuf::from(lock_path))
                    .unwrap();
                file.lock_exclusive().unwrap();
                holding.store(true, Ordering::Release);
                let _ = locked_tx.send(());
                let released = release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_ok();
                fs2::FileExt::unlock(&file).unwrap();
                holding.store(false, Ordering::Release);
                released
            });
            let locked = locked_rx.await.is_ok();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let probe = super::super::ordinary_claim_probe::arm(&core.store.path(), move || {
                let _ = entered_tx.send(());
            });
            let key = keyed.then(|| "deadline-caller-key".to_owned());
            let trace = send_trace::Trace::start(key.as_deref());
            let clock = trace.clone();
            let operation = serde_json::json!({"to":"alice","text":"deadline body","mode":"wait"});
            let start_core = core.clone();
            let start_registration = registration.clone();
            let start_base = base.clone();
            let start_token = token.clone();
            let start_key = key.clone();
            let mut sent = Box::pin(trace.run(std::time::Duration::from_millis(40), async move {
                start(
                    start_core,
                    start_registration,
                    Endpoint::Name("alice".into()),
                    None,
                    start_base,
                    start_token,
                    "deadline body".into(),
                    Vec::new(),
                    None,
                    start_key,
                    operation,
                    false,
                    Arc::new(None),
                    None,
                )
                .finish()
                .await
                .map(|(r, _, _)| serde_json::json!({"id":r.unwrap().message_id}))
            }));
            let first_pending = futures_util::poll!(sent.as_mut()).is_pending();
            let entered = tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
                .await
                .is_ok();
            let deadline = clock.admission_deadline();
            // Keep the actual caller future alive and deliberately UNPOLLED:
            // only the copied absolute boundary can stop its retained worker.
            while deadline.live() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let drained_before_unlock = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                core.blocking_writes_stopped(),
            )
            .await;
            let still_held = held.load(Ordering::Acquire);
            let _ = release_tx.send(());
            let lock_released = locker.join();
            let result = sent.await;
            drop(probe);
            let drained = core.blocking_writes_stopped().await;
            let after = core.store.snapshot();
            let raw_after = std::fs::read(core.store.path()).unwrap();
            let negative_posts = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == "POST")
                .count();
            let positive = start(
                core.clone(),
                registration,
                Endpoint::Name("alice".into()),
                None,
                base,
                token,
                "deadline body".into(),
                Vec::new(),
                None,
                None,
                serde_json::json!({"to":"alice","text":"deadline body","mode":"wait"}),
                false,
                Arc::new(None),
                None,
            )
            .finish()
            .await;
            let positive_state = core.store.snapshot();
            core.stop().await;
            drop(seen);
            assert!(
                locked
                    && first_pending
                    && entered
                    && still_held
                    && matches!(drained_before_unlock, Ok(true))
            );
            assert!(matches!(lock_released, Ok(true)) && drained);
            assert!(
                matches!(result,Err(ref e) if e.status==504&&e.code==if keyed {"send_in_doubt"}else{"send_timed_out"})
            );
            assert!(
                after == baseline && raw_after == raw_before,
                "no late answer/history claim or file rewrite"
            );
            assert_eq!(negative_posts, 0);
            assert!(
                matches!(positive, Ok((Ok(_), _, _))),
                "fresh live owner can send after real lock release"
            );
            assert!(positive_state
                .replies
                .iter()
                .flatten()
                .any(|r| r.message_id == "deadline-parent" && r.claimed == Some(true)));
        }
        fifo_test_child::complete(&home);
    }

    #[test]
    fn dropped_request_cannot_admit_and_admitted_owner_never_reopens_waiting() {
        let waiting = Arc::new(Request {
            phase: Mutex::new(Phase::Waiting),
            trace: None,
            deadline: send_trace::admission_deadline(),
        });
        drop(RequestGuard(waiting.clone()));
        assert!(!waiting.admit());
        assert!(*waiting.phase.lock().unwrap() == Phase::Cancelled);
        let admitted = Arc::new(Request {
            phase: Mutex::new(Phase::Waiting),
            trace: None,
            deadline: send_trace::admission_deadline(),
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
            deadline: send_trace::admission_deadline(),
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
