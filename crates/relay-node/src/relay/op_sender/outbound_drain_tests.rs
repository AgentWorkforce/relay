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

#[tokio::test]
async fn daemon_shutdown_drains_actual_signed_session_send_before_reporting_success() {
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
            drop(release); // BEFORE assertions; actual fake server must drain.
            let exit = match early_exit {
                Some(result) => Some(result),
                None => tokio::time::timeout(Duration::from_secs(15), &mut daemon)
                    .await
                    .ok(),
            };
            let accepted_at_exit = at_real_exit.load(std::sync::atomic::Ordering::SeqCst);
            (
                entered,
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
        let after = seen.lock().unwrap().len();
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
        drop(retained.0.take().unwrap());
    }
}

#[tokio::test]
async fn timed_out_actual_protected_post_keeps_outer_lock_until_its_journal_writer_finishes() {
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
    let key = "timed-out-protected-writer";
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
                    entry["intent"]["request_key"] == key && entry["status"] == "accepted"
                });
            exit_witness.store(success && accepted && durable, Ordering::SeqCst);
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
        if entered {
            // Observe real ownership beyond the socket drain grace and the
            // outer runtime's two-second budget while the backend is held.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        let still_owned = !owner.is_finished()
            && crate::relay::daemon::InstanceLock::acquire(&h.core.config.paths).is_err()
            && !model.state.lock().unwrap().accepted.contains_key(key);
        // Capture immediately before our explicit release, but assert only
        // after draining cleanup even if this hold-active witness regressed.
        let backend_held_before_release = hold.holding();
        drop(release);
        let result = tokio::time::timeout(Duration::from_secs(15), &mut owner).await;
        (
            entered,
            timed_out,
            still_owned,
            backend_held_before_release,
            result,
        )
    };
    let (sent, (entered, timed_out, still_owned, backend_held_before_release, exit)) =
        tokio::join!(sending, controller);
    assert!(
        entered && timed_out && still_owned && backend_held_before_release,
        "entered={entered} timed_out={timed_out} still_owned={still_owned} backend_held_before_release={backend_held_before_release}"
    );
    let (status, answer) = sent;
    assert_eq!(
        status, 504,
        "actual /send deadline answered while its blocking POST remained held"
    );
    assert_eq!(answer["ok"], false);
    assert!(
        matches!(exit, Ok(Ok(Ok(Ok(()))))),
        "real daemon drains its orphaned-await writer: {exit:?}"
    );
    assert!(
        exit_wrote.load(Ordering::SeqCst),
        "accepted journal persisted before explicit outer lock release"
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
    drop(retained.0.take().unwrap());
}
