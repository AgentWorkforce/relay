//! Actual daemon + session HTTP /send + owned signed TLS backend drain.
//! Authored draft: no direct fabricated RelaySocket stop result or wire identity.
use super::*;
use crate::relay::protocol::Topic;

struct RetainOutboundHome(Option<tempfile::TempDir>);
impl Drop for RetainOutboundHome {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            eprintln!(
                "retained undrained outbound fixture: {}",
                dir.keep().display()
            );
        }
    }
}
struct RequestShutdownOnDrop(Arc<crate::relay::daemon::Core>);
impl Drop for RequestShutdownOnDrop {
    fn drop(&mut self) {
        self.0.request_shutdown();
    }
}

// A completed /send deadline has already closed its connection, so that
// connection's one-second grace need not warn. Observe the real later writer
// fence and poll the actual daemon/outer-lock owner for a bounded real second.
// Capture any Ready result once so cleanup never repolls a completed JoinHandle.
async fn observe_held_writer_fence<T>(
    lifecycle: &crate::relay::daemon::lifecycle_probe::SyncProbe,
    owner: &mut tokio::task::JoinHandle<T>,
) -> (bool, Option<Result<T, tokio::task::JoinError>>) {
    use crate::relay::daemon::lifecycle_probe::within;
    let entered = within(Duration::from_secs(5), async {
        while !lifecycle.outbound_writers_draining() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    if !entered {
        return (false, None);
    }
    let mut completed = None;
    let observation = within(Duration::from_secs(1), async {
        // within rejects a Ready value observed after its real-wall deadline.
        // Retain that actual JoinHandle result even in this late-Ready case.
        completed = Some((&mut *owner).await);
    })
    .await;
    (observation.is_err() && completed.is_none(), completed)
}

// Keep the actual daemon or its outer-lock owner available after the first
// watchdog. A cleanup completion never turns that original timeout into PASS.
// If even cleanup remains unknown, the enclosing owned child is killed/reaped;
// we never claim aborting only a wrapper settled its blocking writers.
async fn settle_actual_drain_owner_with_budget<T>(
    owner: &mut tokio::task::JoinHandle<T>,
    completed: Option<Result<T, tokio::task::JoinError>>,
    first: Duration,
    cleanup: Duration,
    on_cleanup: Option<Box<dyn FnOnce()>>,
) -> Option<Result<T, tokio::task::JoinError>> {
    if completed.is_some() {
        return completed;
    }
    let (on_time, result) =
        crate::relay::daemon::lifecycle_probe::joined_within(first, owner).await;
    match result {
        Ok(result) if on_time => Some(result),
        Ok(Err(error)) => {
            if error.is_panic() {
                crate::relay::server::discard_panic_payload(error.into_panic());
            }
            None // consumed late failure: never repoll or qualify it
        }
        Ok(Ok(_)) => None, // consumed late result: original failure stays
        Err(_) => {
            if let Some(release) = on_cleanup {
                release();
            }
            let (_, cleanup_result) =
                crate::relay::daemon::lifecycle_probe::joined_within(cleanup, owner).await;
            if let Ok(Err(error)) = cleanup_result {
                if error.is_panic() {
                    crate::relay::server::discard_panic_payload(error.into_panic());
                }
            }
            None // even a completed cleanup is not the original timely result
        }
    }
}
async fn settle_actual_drain_owner<T>(
    owner: &mut tokio::task::JoinHandle<T>,
    completed: Option<Result<T, tokio::task::JoinError>>,
) -> Option<Result<T, tokio::task::JoinError>> {
    settle_actual_drain_owner_with_budget(
        owner,
        completed,
        Duration::from_secs(15),
        Duration::from_secs(15),
        None,
    )
    .await
}

fn queued_drain_warnings(
    events: &mut tokio::sync::broadcast::Receiver<crate::relay::protocol::Event>,
) -> Option<usize> {
    let mut warnings = 0;
    loop {
        match events.try_recv() {
            Ok(event) => {
                warnings += usize::from(
                    event.topic == Topic::Activity
                        && event.data["message"]
                            == "Waiting for admitted session requests to finish before stopping.",
                );
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            | Err(tokio::sync::broadcast::error::TryRecvError::Closed) => return Some(warnings),
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => return None,
        }
    }
}

#[tokio::test]
async fn daemon_shutdown_drains_actual_signed_session_send_before_reporting_success() {
    let Some(owned_child_home) = super::super::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "daemon_shutdown_drains_actual_signed_session_send_before_reporting_success"
        ),
        Duration::from_secs(120),
    ) else {
        return;
    };
    super::super::fifo_test_child::loading(&owned_child_home);
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "daemon_shutdown_drains_actual_signed_session_send_before_reporting_success"
    )) {
        return;
    }
    use super::super::{
        http::Client,
        journal::{Outbox, Prepared},
        KeyStore, SenderStates,
    };
    use support::op_sender_tls::SendHold;
    // Delayed crosses actual outbound DRAIN warning; quick is the identical
    // native socket/backend path released without waiting through the grace.
    for delayed in [true, false] {
        let (mut h, model, private, seen, actor, _fake) =
            gate_over_https_with_reply_driver(true).await;
        let mut retained = RetainOutboundHome(Some(std::mem::replace(
            &mut h._temp,
            tempfile::tempdir().unwrap(),
        )));
        let _stop_on_panic = RequestShutdownOnDrop(h.core.clone());
        let mut daemon = h
            .task
            .take()
            .expect("actual fixture daemon owns its relay-send socket");
        let hold = Arc::new(SendHold::default());
        let release = hold.release_on_drop();
        model.state.lock().unwrap().send_hold = Some(hold.clone());
        let key = if delayed {
            "outbound-drain-delayed"
        } else {
            "outbound-drain-quick"
        };
        let body = json!({"to":"alice","text":"signed outbound drain original"});
        let at_real_exit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exit_flag = at_real_exit.clone();
        let exit_model = model.clone();
        let exit_private = private.clone();
        let _exit_probe = crate::relay::daemon::exit_probe::ExitProbe::new(
            &h.core.store.path(),
            move |_, success| {
                let accepted = exit_model.state.lock().unwrap().accepted.contains_key(key);
                let durable = std::fs::read_dir(exit_private.join("op-sender-outbox"))
                    .unwrap()
                    .filter_map(|e| e.ok())
                    .filter_map(|e| std::fs::read(e.path()).ok())
                    .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .any(|entry| {
                        entry["intent"]["request_key"] == key
                            && entry["status"] == "accepted"
                            && entry["may_have_sent"] == true
                    });
                exit_flag.store(
                    success && accepted && durable,
                    std::sync::atomic::Ordering::SeqCst,
                );
            },
        );
        let drain_probe =
            crate::relay::daemon::lifecycle_probe::SyncProbe::new(&h.core.store.path());
        let log_start = seen.lock().unwrap().len();
        let mut events = h.core.hub.subscribe();
        let core = h.core.clone();
        let waiting_hold = hold.clone();
        let controller = async {
            // Real GateModel hold is reached only AFTER actual session HTTP
            // admission, binding, journal preparation and protected POST.
            let entered =
                tokio::task::spawn_blocking(move || waiting_hold.arrived(Duration::from_secs(5)))
                    .await
                    .unwrap_or(false);
            let pending_journal_while_held = Outbox::new(&private)
                .has_entry(&actor, key)
                .unwrap_or(false);
            let held_entries: Vec<Value> = std::fs::read_dir(private.join("op-sender-outbox"))
                .unwrap()
                .filter_map(|e| e.ok())
                .filter_map(|e| std::fs::read(e.path()).ok())
                .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .filter(|entry| entry["intent"]["request_key"] == key)
                .collect();
            let held_witness = held_entries.len() == 1
                && held_entries[0]["status"] == "pending"
                && held_entries[0]["may_have_sent"] == true;

            core.request_shutdown();
            let quick_drain_entered_while_held = if !delayed && entered {
                crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(5), async {
                    while !drain_probe.outbound_draining() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .is_ok()
                    && hold.holding()
            } else {
                false
            };
            let mut early_exit = None;
            let warned = if delayed && entered {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        tokio::select! {
                            result = &mut daemon => { early_exit = Some(result); break false; }
                            event = events.recv() => match event {
                                Ok(event) if event.topic == Topic::Activity
                                    && event.data["message"] == "Waiting for admitted session requests to finish before stopping." => break true,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break false,
                                _ => {},
                            }
                        }
                    }
                }).await.unwrap_or(false)
            } else {
                false
            };
            if warned {
                // Allow a hypothetical warn-then-abort implementation to run;
                // merely observing the warning could precede cancellation.
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let pending_at_warning = !daemon.is_finished();
            let unaccepted_before_release = !model.state.lock().unwrap().accepted.contains_key(key);
            let quick_warning_before_release = if !delayed {
                queued_drain_warnings(&mut events)
            } else {
                Some(0)
            };
            drop(release); // BEFORE assertions; actual fake server must drain.
            let exit = settle_actual_drain_owner(&mut daemon, early_exit).await;
            let quick_warning_after_settlement = if !delayed {
                queued_drain_warnings(&mut events)
            } else {
                Some(0)
            };
            let quick_warning_free = quick_warning_before_release == Some(0)
                && quick_warning_after_settlement == Some(0);
            let accepted_at_exit = at_real_exit.load(std::sync::atomic::Ordering::SeqCst);
            (
                entered,
                quick_drain_entered_while_held,
                quick_warning_free,
                pending_journal_while_held && held_witness,
                warned,
                pending_at_warning,
                unaccepted_before_release,
                accepted_at_exit,
                exit,
            )
        };
        // This is the ACTUAL harness session socket, not h.call/in-process
        // dispatch. Its normal fake SessionDirectory attributes this pid.
        let sending = socket_send(&h, body.clone(), key);
        let (
            sent,
            (
                entered,
                quick_drain_entered_while_held,
                quick_warning_free,
                pending_journal,
                warned,
                pending_at_warning,
                unaccepted_before_release,
                accepted_at_exit,
                exit,
            ),
        ) = tokio::join!(sending, controller);
        assert!(
            entered && pending_journal,
            "signed original reached backend with a durable journal"
        );
        assert!(
            accepted_at_exit,
            "daemon exit observed acceptance AND durable journal before awaiting sender completion"
        );
        assert!(
            unaccepted_before_release,
            "backend hold precedes any original acceptance"
        );
        if delayed {
            assert!(warned, "actual outbound one-second drain grace reached");
            assert!(
                pending_at_warning,
                "actual daemon/RelaySocket.stop still awaits admitted signed request"
            );
        }
        if !delayed {
            assert!(
                quick_drain_entered_while_held && quick_warning_free,
                "quick control reaches actual drain while held and publishes no grace warning; lagged observation is not proof of absence"
            );
        }
        let sent =
            sent.expect("actual HTTP session caller receives original receipt after release");
        let original = model.state.lock().unwrap().accepted[key].clone();
        assert_eq!(sent["message_id"], original);
        // daemon requires outbound_settled=true to return Ok. Therefore this
        // is actual daemon integration evidence of RelaySocket::stop success,
        // not a directly mocked/public bool (the owned handle is daemon-private).
        assert!(
            matches!(exit, Some(Ok(Ok(())))),
            "actual daemon accepts only successful outbound drain: {exit:?}"
        );
        let posts: Vec<_> = seen.lock().unwrap()[log_start..]
            .iter()
            .filter(|r| r.method == "POST" && r.path == "/v1/dm")
            .cloned()
            .collect();
        assert_eq!(posts.len(), 1, "no second POST under any key");
        assert_eq!(posts[0].header("Idempotency-Key"), Some(key));
        assert!(posts[0]
            .header("Relay-Sender-Proof")
            .is_some_and(|p| !p.is_empty()));
        let frozen_body: Value = serde_json::from_slice(&posts[0].body).unwrap();
        assert_eq!(frozen_body["text"], body["text"]);
        assert_eq!(
            serde_json::to_vec(&frozen_body).unwrap(),
            posts[0].body,
            "cached private API reuses exact canonical POST bytes, including Core-added fields"
        );
        let states = SenderStates::new(&private);
        let keys = KeyStore::new(&private);
        let owner = states.lock(&actor).unwrap();
        let (origin, bearer) = h.core.store.read(|s| {
            let (r, t) = s.credential_named("codex-api").unwrap();
            (r.base_url, t)
        });
        let client = Client::new(&origin, bearer.expose()).unwrap();
        let outbox = Outbox::new(&private);
        let after = seen.lock().unwrap().len(); // includes preparation in the cached-retry no-network boundary
        let prepared = outbox
            .prepare_locked(
                &states,
                &keys,
                &actor,
                "/v1/dm",
                &frozen_body,
                key,
                &client,
                &owner,
            )
            .unwrap();
        assert!(prepared.completed());
        let file = match &prepared {
            Prepared::Ready(crate::relay::op_sender::journal::ReadyState { file, .. }) => {
                file.clone()
            }
            _ => panic!("durable cached operation retains journal context"),
        };
        let journal: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        assert_eq!(journal["intent"]["request_key"], key);
        assert_eq!(journal["status"], "accepted");
        assert_eq!(journal["may_have_sent"], true);
        assert_eq!(journal["receipt"]["message_id"], original);
        assert_eq!(
            journal["proof_header"],
            posts[0].header("Relay-Sender-Proof").unwrap()
        );
        assert_eq!(
            outbox
                .dispatch_with(prepared, &client, &mut || panic!(
                    "cached result never reclaims"
                ))
                .unwrap()
                .message_id,
            original
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            after,
            "cached receipt needs no further network"
        );
        drop(owner);
        model.state.lock().unwrap().send_hold = None;
        h.stop().await; // actual task already joined; idempotent fixture cleanup.
        retained
            .0
            .take()
            .unwrap()
            .close()
            .expect("settled original fixture home closes");
    }
    super::super::fifo_test_child::complete(&owned_child_home);
}

#[tokio::test]
async fn timed_out_actual_protected_post_keeps_outer_lock_until_its_journal_writer_finishes() {
    let Some(owned_child_home) = super::super::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "timed_out_actual_protected_post_keeps_outer_lock_until_its_journal_writer_finishes"
        ),
        Duration::from_secs(120),
    ) else {
        return;
    };
    super::super::fifo_test_child::loading(&owned_child_home);
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "timed_out_actual_protected_post_keeps_outer_lock_until_its_journal_writer_finishes"
    )) {
        return;
    }
    actual_orphaned_writer(false).await;
    super::super::fifo_test_child::complete(&owned_child_home);
}
#[tokio::test]
async fn actual_post_accept_writer_panic_after_http_timeout_fails_socket_and_daemon_settlement() {
    let Some(owned_child_home) = super::super::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "actual_post_accept_writer_panic_after_http_timeout_fails_socket_and_daemon_settlement"
        ),
        Duration::from_secs(120),
    ) else {
        return;
    };
    super::super::fifo_test_child::loading(&owned_child_home);
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "actual_post_accept_writer_panic_after_http_timeout_fails_socket_and_daemon_settlement"
    )) {
        return;
    }
    actual_orphaned_writer(true).await;
    super::super::fifo_test_child::complete(&owned_child_home);
}
async fn actual_orphaned_writer(panic_after_accept: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use support::op_sender_tls::SendHold;
    let (mut h, model, private, seen, _actor, _fake) =
        gate_over_https_with_reply_driver(true).await;
    // The fixture already completed its warm protected send. Audit EVERY
    // subsequent DM POST, regardless of key, without resetting its history.
    let dm_posts_before = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/v1/dm")
        .count();
    let mut retained = RetainOutboundHome(Some(std::mem::replace(
        &mut h._temp,
        tempfile::tempdir().unwrap(),
    )));
    let _stop_on_panic = RequestShutdownOnDrop(h.core.clone());
    let hold = Arc::new(SendHold::default());
    let release = hold.release_on_drop();
    model.state.lock().unwrap().send_hold = Some(hold.clone());
    let key = if panic_after_accept {
        "panicked-post-accept-writer"
    } else {
        "timed-out-protected-writer"
    };
    let lifecycle = crate::relay::daemon::lifecycle_probe::SyncProbe::new(&h.core.store.path());
    let mut accepted_panic = None;
    assert!(requests(&seen, "/v1/dm", Some(key)).is_empty());
    let outer = crate::relay::daemon::InstanceLock::acquire(&h.core.config.paths).unwrap();
    let daemon = h.task.take().unwrap();
    let exit_wrote = Arc::new(AtomicBool::new(false));
    let exit_witness = exit_wrote.clone();
    let exit_model = model.clone();
    let exit_private = private.clone();
    let _exit_probe = crate::relay::daemon::exit_probe::ExitProbe::new(
        &h.core.store.path(),
        move |_, success| {
            let accepted = exit_model.state.lock().unwrap().accepted.contains_key(key);
            let durable = std::fs::read_dir(exit_private.join("op-sender-outbox"))
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| std::fs::read(entry.path()).ok())
                .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .any(|entry| {
                    entry["intent"]["request_key"] == key
                        && if panic_after_accept {
                            entry["status"] == "pending"
                                && entry["may_have_sent"] == true
                                && entry["dispatch_revision"] == 1
                        } else {
                            entry["status"] == "accepted"
                        }
                });
            exit_witness.store(
                success == !panic_after_accept && accepted && durable,
                Ordering::SeqCst,
            );
        },
    );
    let mut owner = tokio::spawn(async move {
        // Real actual-daemon future under an EXPLICIT test-owned outer lock,
        // not a claim this is full serve_with/runtime.shutdown_timeout.
        let result = daemon.await;
        drop(outer);
        result
    });
    let caller_done = Arc::new(AtomicBool::new(false));
    let done = caller_done.clone();
    let sending = async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // The shared HTTP helper's ten-second client watchdog would expire
        // when this control advances the actual forty-five-second Trace.
        // Keep only this real session-socket client's watchdog longer; do not
        // change the production deadline, held POST, or shared helper default.
        h.sessions.call_from(
            std::process::id() as i32,
            session(
                SessionKind::Codex,
                CODEX,
                "/Users/me/Projects/Relay Desktop",
            ),
        );
        let body = json!({"to":"alice","text":"timeout retains original writer"}).to_string();
        let raw = format!(
            "POST /send HTTP/1.1\r\nHost: relay\r\nIdempotency-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = crate::relay::transport::CoreStream::connect(&h.relay_socket)
            .await
            .unwrap();
        stream.write_all(raw.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        tokio::time::timeout(Duration::from_secs(90), stream.read_to_end(&mut bytes))
            .await
            .expect("actual Trace timeout response before client watchdog")
            .unwrap();
        let response = String::from_utf8(bytes).unwrap();
        let status: u16 = response.split_whitespace().nth(1).unwrap().parse().unwrap();
        let answer: Value =
            serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        done.store(true, Ordering::SeqCst);
        (status, answer)
    };
    let controller = async {
        let entered = {
            let hold = hold.clone();
            tokio::task::spawn_blocking(move || hold.arrived(Duration::from_secs(5)))
                .await
                .unwrap()
        };
        if entered && panic_after_accept {
            // Only Accepted-status save may trip this exact dir/key seam.
            // Initial Pending/revision writes already occurred before POST.
            accepted_panic = Some(super::super::journal::test_save_failure::arm_panic(
                &private, key,
            ));
        }
        if entered {
            // The actual /send Trace deadline is45s. Its ureq TLS worker uses
            // wall-clock I/O; virtual time does not release the real backend.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(46)).await;
            // A live blocking worker prevents paused-clock auto-advance.
            // Resume before polling client I/O with timer-based sleeps so
            // that this controller cannot wait for the fake's safety expiry.
            tokio::time::resume();
        }
        let timed_out = tokio::time::timeout(Duration::from_secs(2), async {
            while !caller_done.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok();
        h.core.request_shutdown();
        let (writer_fence_held, completed) =
            observe_held_writer_fence(&lifecycle, &mut owner).await;
        let still_owned = !owner.is_finished()
            && lifecycle.outbound().is_none()
            && crate::relay::daemon::InstanceLock::acquire(&h.core.config.paths).is_err()
            && !model.state.lock().unwrap().accepted.contains_key(key);
        // Capture immediately before our explicit release, but assert only
        // after draining cleanup even if this hold-active witness regressed.
        let backend_held_before_release = hold.holding();
        drop(release);
        let result = settle_actual_drain_owner(&mut owner, completed)
            .await
            .ok_or("actual daemon did not finish within its first watchdog");
        (
            entered,
            timed_out,
            writer_fence_held,
            still_owned,
            backend_held_before_release,
            result,
        )
    };
    let (
        sent,
        (entered, timed_out, writer_fence_held, still_owned, backend_held_before_release, exit),
    ) = tokio::join!(sending, controller);
    assert!(
        entered && timed_out && writer_fence_held && still_owned && backend_held_before_release,
        "entered={entered} timed_out={timed_out} writer_fence_held={writer_fence_held} still_owned={still_owned} backend_held_before_release={backend_held_before_release}"
    );
    let (status, answer) = sent;
    assert_eq!(
        status, 504,
        "actual /send deadline answered while its blocking POST remained held"
    );
    assert_eq!(answer["ok"], false);
    assert_eq!(
        answer["error"]["code"], "send_in_doubt",
        "backend was reached; neither writer cell may claim definite non-send"
    );
    if panic_after_accept {
        assert!(
            matches!(exit, Ok(Ok(Ok(Err(_))))),
            "actual post-accept writer panic must fail daemon settlement: {exit:?}"
        );
        assert_eq!(
            accepted_panic.as_ref().unwrap().hits(),
            1,
            "actual accepted-status writer hit the panic seam"
        );
    } else {
        assert!(
            matches!(exit, Ok(Ok(Ok(Ok(()))))),
            "real daemon drains its orphaned-await writer: {exit:?}"
        );
    }
    assert_eq!(
        lifecycle.outbound(),
        Some(!panic_after_accept),
        "actual RelaySocket::stop health reaches daemon"
    );
    for _ in 0..2 {
        assert_eq!(
            crate::relay::daemon::lifecycle_probe::within(
                Duration::from_secs(5),
                h.core.blocking_writes_stopped()
            )
            .await
            .unwrap(),
            !panic_after_accept,
            "zero-count failure remains sticky after dropped await"
        );
    }
    assert!(
        exit_wrote.load(Ordering::SeqCst),
        "real exit retained the truthful accepted/Pending journal before explicit outer lock release"
    );
    let dm_posts_after = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/v1/dm")
        .count();
    assert_eq!(
        dm_posts_after,
        dm_posts_before + 1,
        "exactly one new DM POST across ALL keys after completed setup"
    );
    assert_eq!(
        requests(&seen, "/v1/dm", Some(key))
            .iter()
            .filter(|r| r.method == "POST")
            .count(),
        1,
        "exactly one POST used the original target key"
    );
    assert!(crate::relay::daemon::InstanceLock::acquire(&h.core.config.paths).is_ok());
    drop(h);
    retained
        .0
        .take()
        .unwrap()
        .close()
        .expect("settled original fixture home closes");
}

#[tokio::test]
async fn timed_out_actual_channel_admission_keeps_outer_lock_until_the_real_callback_finishes() {
    let Some(owned_child_home) = super::super::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "timed_out_actual_channel_admission_keeps_outer_lock_until_the_real_callback_finishes"
        ),
        Duration::from_secs(120),
    ) else {
        return;
    };
    super::super::fifo_test_child::loading(&owned_child_home);
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "timed_out_actual_channel_admission_keeps_outer_lock_until_the_real_callback_finishes"
    )) {
        return;
    }
    use crate::relay::daemon::lifecycle_probe::{within, ChannelAdmissionHold};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut h = Harness::start_gate().await;
    h.register(IN_CODEX, json!({"name":"codex-api"})).await;
    h.fake.seed_agent("alice", "agent", json!({}));
    let actor = h.core.store.read(|s| {
        s.registrations
            .iter()
            .find(|r| r.name == "codex-api")
            .unwrap()
            .agent_id
            .clone()
    });
    let parent = h
        .call(
            IN_CODEX,
            "POST",
            "/send",
            json!({"to":"alice","text":"channel admission parent"}),
        )
        .await
        .unwrap()["message_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let route = crate::relay::outbound::channels::thread_route("swarm", &parent);
    h.core
        .store
        .update(move |s| {
            s.reply_routes
                .get_or_insert_with(Vec::new)
                .push(crate::relay::store::ReplyRoute {
                    agent_id: actor,
                    message_id: route,
                    ..Default::default()
                })
        })
        .unwrap();
    let mut retained = RetainOutboundHome(Some(std::mem::replace(
        &mut h._temp,
        tempfile::tempdir().unwrap(),
    )));
    let _stop = RequestShutdownOnDrop(h.core.clone());
    let private = h.core.store.path().parent().unwrap().to_path_buf();
    let hold = ChannelAdmissionHold::new(&private);
    let key = "actual-held-channel-admission";
    let reply_path = format!("/v1/messages/{parent}/replies");
    let before = h.fake.calls("POST", &reply_path).len();
    let lifecycle = crate::relay::daemon::lifecycle_probe::SyncProbe::new(&h.core.store.path());
    let outer = crate::relay::daemon::InstanceLock::acquire(&h.core.config.paths).unwrap();
    let daemon = h.task.take().unwrap();
    let mut owner = tokio::spawn(async move {
        let answer = daemon.await;
        drop(outer);
        answer
    });
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sent = done.clone();
    let sending = async {
        h.sessions.call_from(
            std::process::id() as i32,
            session(
                SessionKind::Codex,
                CODEX,
                "/Users/me/Projects/Relay Desktop",
            ),
        );
        let body = json!({"channel":"swarm","thread_id":parent,"text":"no detached channel reply"})
            .to_string();
        let raw=format!("POST /send HTTP/1.1\r\nHost: relay\r\nIdempotency-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len());
        let mut stream = crate::relay::transport::CoreStream::connect(&h.relay_socket)
            .await
            .unwrap();
        stream.write_all(raw.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        within(Duration::from_secs(12), stream.read_to_end(&mut bytes))
            .await
            .unwrap()
            .unwrap();
        let response = String::from_utf8(bytes).unwrap();
        let status: u16 = response.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        sent.store(true, std::sync::atomic::Ordering::Release);
        (status, body)
    };
    let controller = async {
        let entered = within(Duration::from_secs(5), async {
            while !hold.entered() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        if entered {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(46)).await;
            tokio::time::resume();
        }
        let replied = within(Duration::from_secs(2), async {
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        h.core.request_shutdown();
        let (writer_fence_held, completed) =
            observe_held_writer_fence(&lifecycle, &mut owner).await;
        let owned = !owner.is_finished()
            && lifecycle.outbound().is_none()
            && crate::relay::daemon::InstanceLock::acquire(&h.core.config.paths).is_err()
            && hold.holding();
        let no_reply = h.fake.calls("POST", &reply_path).len() == before;
        hold.release();
        let exit = settle_actual_drain_owner(&mut owner, completed)
            .await
            .ok_or("actual daemon did not finish within its first watchdog");
        (entered, replied, writer_fence_held, owned, no_reply, exit)
    };
    let ((status, answer), (entered, replied, writer_fence_held, owned, no_reply, exit)) =
        tokio::join!(sending, controller);
    assert!(
        entered && replied && writer_fence_held && owned && no_reply,
        "entered={entered} replied={replied} writer_fence_held={writer_fence_held} owned={owned} no_reply={no_reply}"
    );
    assert_eq!(status, 504);
    assert_eq!(answer["ok"], false);
    assert_eq!(
        answer["error"]["code"], "send_in_doubt",
        "no current POST does not prove an earlier use of this key was unsent"
    );
    assert!(
        matches!(exit, Ok(Ok(Ok(Ok(()))))),
        "actual daemon settles only after held callback: {exit:?}"
    );
    assert!(hold.finished());
    assert_eq!(
        h.fake.calls("POST", &reply_path).len(),
        before,
        "timed-out request cannot resume and send after admission returns"
    );
    assert!(h.core.blocking_writes_stopped().await);
    assert!(crate::relay::daemon::InstanceLock::acquire(&h.core.config.paths).is_ok());
    h.stop().await;
    retained
        .0
        .take()
        .unwrap()
        .close()
        .expect("settled original fixture home closes");
    super::super::fifo_test_child::complete(&owned_child_home);
}

#[tokio::test]
async fn n35_drain_watchdog_retains_actual_join_and_never_qualifies_late_cleanup() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct ObservedDrop(Arc<AtomicUsize>);
    impl Drop for ObservedDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicUsize::new(0));
    let observed = dropped.clone();
    let mut ready = tokio::spawn(async move { ObservedDrop(observed) });
    let ready_seen = crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(2), async {
        while !ready.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_ok();
    if !ready_seen {
        ready.abort();
        let _ = ready.await;
        assert!(ready_seen, "owned async unit became ready");
        return;
    }
    let ready_cleanup_entered = Arc::new(AtomicUsize::new(0));
    let ready_cleanup_hit = ready_cleanup_entered.clone();
    let late = settle_actual_drain_owner_with_budget(
        &mut ready,
        None,
        Duration::ZERO,
        Duration::from_secs(2),
        Some(Box::new(move || {
            ready_cleanup_hit.fetch_add(1, Ordering::SeqCst);
        })),
    )
    .await;
    assert!(late.is_none());
    assert_eq!(
        ready_cleanup_entered.load(Ordering::SeqCst),
        0,
        "already-ready late result is consumed by first observation, never cleanup"
    );
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "late consumed result dropped exactly once, never repolled"
    );
    let dropped = Arc::new(AtomicUsize::new(0));
    let observed = dropped.clone();
    let (release, waiting) = tokio::sync::oneshot::channel();
    let mut pending = tokio::spawn(async move {
        waiting.await.unwrap();
        ObservedDrop(observed)
    });
    let cleanup_entered = Arc::new(AtomicUsize::new(0));
    let hit = cleanup_entered.clone();
    let result = settle_actual_drain_owner_with_budget(
        &mut pending,
        None,
        Duration::ZERO,
        Duration::from_secs(2),
        Some(Box::new(move || {
            hit.fetch_add(1, Ordering::SeqCst);
            let _ = release.send(());
        })),
    )
    .await;
    let finished = pending.is_finished();
    if !finished {
        pending.abort();
        let _ = pending.await;
    } // this unit owns only a plain async task
    assert_eq!(
        cleanup_entered.load(Ordering::SeqCst),
        1,
        "release only after first result was actually unconsumed"
    );
    assert!(
        result.is_none(),
        "second cleanup success cannot qualify first timeout"
    );
    assert!(
        finished && dropped.load(Ordering::SeqCst) == 1,
        "actual pending join completed/consumed before cleanup ended"
    );
}

#[tokio::test]
async fn n36_drain_watchdog_safely_consumes_late_and_cleanup_panic_payloads() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let Some(home) = super::super::fifo_test_child::home_with_budget(
        concat!(
            module_path!(),
            "::",
            "n36_drain_watchdog_safely_consumes_late_and_cleanup_panic_payloads"
        ),
        Duration::from_secs(30),
    ) else {
        return;
    };
    super::super::fifo_test_child::loading(&home);
    struct DestructivePayload(Arc<AtomicUsize>);
    impl Drop for DestructivePayload {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("fixture panic-payload destructor must never execute");
        }
    }
    fn discard(error: tokio::task::JoinError) {
        if error.is_panic() {
            crate::relay::server::discard_panic_payload(error.into_panic());
        }
    }
    for cleanup_phase in [false, true] {
        let drops = Arc::new(AtomicUsize::new(0));
        let payload_drops = drops.clone();
        let panicked = Arc::new(AtomicBool::new(false));
        let actual_panic = panicked.clone();
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let mut owner: tokio::task::JoinHandle<()> = tokio::spawn(async move {
            if cleanup_phase {
                let _ = held.await;
            }
            actual_panic.store(true, Ordering::SeqCst);
            std::panic::panic_any(DestructivePayload(payload_drops));
        });
        // The first case is actually completed before its zero-budget
        // observation. The second remains pending until actual cleanup entry.
        if !cleanup_phase {
            let ready =
                crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(2), async {
                    while !owner.is_finished() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .is_ok();
            if !ready {
                owner.abort();
                if let Err(error) = owner.await {
                    discard(error);
                }
                assert!(
                    ready,
                    "owned panic task became ready before late observation"
                );
                return;
            }
        }
        let cleanup_entered = Arc::new(AtomicUsize::new(0));
        let hit = cleanup_entered.clone();
        // Even the already-ready case carries a witness: if first
        // observation skipped it, cleanup must not be mistaken for success.
        let on_cleanup: Option<Box<dyn FnOnce()>> = Some(Box::new(move || {
            hit.fetch_add(1, Ordering::SeqCst);
            let _ = release.send(());
        }));
        let result = settle_actual_drain_owner_with_budget(
            &mut owner,
            None,
            Duration::ZERO,
            Duration::from_secs(2),
            on_cleanup,
        )
        .await;
        let still_failure = result.is_none();
        if let Some(Err(error)) = result {
            discard(error);
        }
        let finished = owner.is_finished();
        if !finished {
            owner.abort();
            if let Err(error) = owner.await {
                discard(error);
            }
        } else {
            // Never poll a completed/consumed handle again. If the helper
            // left a completed panic result behind, its destructive Drop
            // makes this bounded owned child fail instead of a false PASS.
            drop(owner);
        }
        assert!(
            still_failure && finished && panicked.load(Ordering::SeqCst),
            "late or cleanup panic is consumed without qualifying the original timeout"
        );
        assert_eq!(
            cleanup_entered.load(Ordering::SeqCst),
            usize::from(cleanup_phase)
        );
        assert_eq!(
            drops.load(Ordering::SeqCst),
            0,
            "arbitrary panic payload was safely discarded"
        );
    }
    super::super::fifo_test_child::complete(&home);
}
