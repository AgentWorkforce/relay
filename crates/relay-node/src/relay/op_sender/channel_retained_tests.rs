use super::*;

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_reply_keeps_real_shared_admission_after_caller_deadline_until_http_settles() {
    use crate::relay::daemon::lifecycle_probe::within;
    use crate::relay::op_sender::{EnrollError, SenderStates};
    use crate::relay::outbound::send_trace::control_test_expiry;
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "channel_reply_keeps_real_shared_admission_after_caller_deadline_until_http_settles"
    )) {
        return;
    }
    for expires in [false, true] {
        let h = Harness::start().await;
        h.register(IN_CODEX, json!({"name":"codex-api"})).await;
        h.fake.seed_agent("alice", "agent", json!({}));
        h.fake.seed_channel("swarm", &["alice", "codex-api"]);
        let (_, parent) = h.fake.queue(
            "codex-api",
            "message",
            Some("ch_swarm"),
            "alice",
            "channel ownership control",
        );
        let actor = h
            .core
            .store
            .read(|s| s.credential_named("codex-api").unwrap().0.agent_id);
        let route = crate::relay::outbound::channels::thread_route("swarm", &parent);
        h.core
            .store
            .update_current(|s| s.record_reply_route(&actor, &route))
            .unwrap();
        let request = format!("POST /v1/messages/{parent}/replies");
        struct Release(Option<tokio::sync::watch::Sender<bool>>);
        impl Drop for Release {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    tx.send_replace(true);
                }
            }
        }
        let release = Release(Some(h.fake.hold(&request)));
        let key = if expires {
            "channel-owner-expiry-fixture"
        } else {
            "channel-owner-healthy-fixture"
        };
        let expiry = control_test_expiry(key);
        let private = h.core.store.path().parent().unwrap().to_path_buf();
        let states = SenderStates::new(&private);
        let mut sent = Box::pin(socket_send(
            &h,
            json!({"channel":"swarm","thread_id":parent,"text":"owned channel reply"}),
            key,
        ));
        let mut early = None;
        let held = within(Duration::from_secs(5), async {
            loop {
                if h.fake.held(&request) > 0 {
                    return true;
                }
                tokio::select! {
                    result = &mut sent => { early=Some(result); return false; },
                    _ = tokio::task::yield_now() => {},
                }
            }
        })
        .await
        .unwrap_or(false);
        let held_before = matches!(states.lock(&actor), Err(EnrollError::Busy));
        let timed = if held && expires {
            expiry.expire();
            Some(within(Duration::from_secs(5), &mut sent).await)
        } else {
            None
        };
        let held_after_deadline = matches!(states.lock(&actor), Err(EnrollError::Busy));
        drop(release); // all HTTP is released before any assertion/cleanup
        let healthy = if held && !expires {
            Some(within(Duration::from_secs(5), &mut sent).await)
        } else {
            None
        };
        drop(sent);
        let settled = within(Duration::from_secs(5), h.core.blocking_writes_stopped()).await;
        let released = states.lock(&actor).is_ok();
        let recorded = h.fake.call_recorder();
        h.stop().await;
        let posts = recorded("POST", &format!("/v1/messages/{parent}/replies"));
        assert!(
            held && early.is_none() && held_before,
            "actual channel POST owns the physical shared admission before the deadline"
        );
        if expires {
            let error = timed.unwrap().unwrap().unwrap_err();
            assert_eq!((error.status, error.code.as_str()), (504, "send_in_doubt"));
            assert!(held_after_deadline, "exclusive protected admission remains refused after caller deadline while actual HTTP is held");
        } else {
            assert!(
                matches!(healthy, Some(Ok(Ok(_)))),
                "healthy initial channel reply completes normally"
            );
        }
        assert!(
            matches!(settled, Ok(true)) && released,
            "local HTTP and tracked owner settle before shared admission releases"
        );
        assert_eq!(
            posts.len(),
            1,
            "one exact initial channel effect, no hidden replacement key"
        );
        assert_eq!(posts[0].idempotency_key.as_deref(), Some(key));
        assert_eq!(posts[0].body, json!({"text":"owned channel reply"}));
    }
}
