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
            (
                entered,
                pending_journal_while_held && held_witness,
                warned,
                pending_at_warning,
                unaccepted_before_release,
                exit,
            )
        };
        // This is the ACTUAL harness session socket, not h.call/in-process
        // dispatch. Its normal fake SessionDirectory attributes this pid.
        let sending = socket_send(&h, body.clone(), key);
        let (
            sent,
            (entered, pending_journal, warned, pending_at_warning, unaccepted_before_release, exit),
        ) = tokio::join!(sending, controller);
        assert!(
            entered && pending_journal,
            "signed original reached backend with a durable journal"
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
            Prepared::Ready { file, .. } => file.clone(),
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
