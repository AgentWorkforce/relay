//! Empty integration metadata is not a provider-channel authority.
use super::*;

#[tokio::test]
async fn n44_actual_automatic_pass_keeps_empty_integration_out_of_provider_classification() {
    if run_with_clean_tls_roots(concat!(
        module_path!(),
        "::",
        "n44_actual_automatic_pass_keeps_empty_integration_out_of_provider_classification"
    )) {
        return;
    }
    use crate::relay::delivery::{policy::MessageRef, DeliveryOutcome};
    use crate::relay::store::{Destination, Reply};
    use support::op_sender_tls as tls;
    let parent = "4944";
    let answer = "empty integration classification answer";
    for channel in ["", "provider-C"] {
        let (h, actor, _private, seen, fake) = opted_in_with_reply_driver(false, Box::new(move |r| {
            if r.method == "POST" && r.path == "/v1/messages/4944/replies" {
                return tls::ok(json!({"id":"500000000000000444","agent_id":"fixture","agent_name":"codex-api","text":"empty integration classification answer","blocks":null,"created_at":"2026-12-04T00:00:00Z"}));
            }
            tls::enrollment(r)
        }), Some((parent, answer)), true).await;
        let manual = h.manual_replies;
        let configured = h.core.store.update_current(|s| {
            let Some(owner) = s.registrations.iter_mut().find(|r| r.agent_id == actor) else {
                return false;
            };
            owner.reply_with_final_answer = Some(true);
            owner.integration_channel_id = Some(channel.into());
            s.replies = Some(vec![Reply {
                agent_id: actor.clone(),
                message_id: parent.into(),
                destination: Destination::thread(parent),
                claimed: None,
                sender_name: Some("alice".into()),
                sender_address: None,
                channel_id: Some(channel.into()),
                routing_version: Some(1),
            }]);
            true
        });
        let configured = matches!(configured, Ok(true));
        h.injector
            .answers
            .lock()
            .unwrap()
            .insert(MessageRef::of(parent), answer.into());
        let path = format!("/v1/messages/{parent}/replies");
        let before = requests(&seen, &path, None).len();
        if manual && configured && before == 0 {
            h.core.check_replies().await;
            h.core.check_replies().await;
        }
        let core = h.core.clone();
        // Drain admitted work and join the real TLS worker before evaluating
        // changed assertions, so failures cannot detach a live fixture runner.
        h.stop().await;
        drop(fake);
        let posts = requests(&seen, &path, None).len();
        let answered = core
            .activity_list(None)
            .iter()
            .any(|a| a.outcome == DeliveryOutcome::Answered && a.preview == answer);
        let retained = core.store.read(|s| {
            s.replies
                .iter()
                .flatten()
                .any(|r| r.message_id == parent && r.agent_id == actor)
        });
        assert!(
            manual && configured,
            "actual manual reply fixture must be arranged"
        );
        assert_eq!(before, 0, "no POST before the actual passes");
        if channel.is_empty() {
            assert_eq!(
                posts, 1,
                "empty metadata must reach exactly one real automatic POST"
            );
            assert!(answered);
        } else {
            assert_eq!(
                posts, 0,
                "actual configured integration parent stays vetoed"
            );
            assert!(!retained);
        }
    }
}
