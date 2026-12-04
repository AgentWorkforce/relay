//! Exact synchronous race between credential capture and locked claim.
use super::*;
use crate::relay::daemon::lifecycle_probe::core as fixture_core;
use crate::relay::store::{Payload, ReplyRoute, StoreHandle};
use serde_json::json;
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

struct Pending {
    path: PathBuf,
    identity: Arc<()>,
    run: Box<dyn FnOnce()>,
}
thread_local! { static BEFORE:RefCell<Option<Pending>>=const {RefCell::new(None)}; }
struct Guard(PathBuf, Arc<()>);
impl Drop for Guard {
    fn drop(&mut self) {
        BEFORE.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot
                .as_ref()
                .is_some_and(|held| held.path == self.0 && Arc::ptr_eq(&held.identity, &self.1))
            {
                slot.take();
            }
        });
    }
}
fn arm(path: &Path, run: impl FnOnce() + 'static) -> Guard {
    let identity = Arc::new(());
    BEFORE.with(|slot| {
        let old = slot.borrow_mut().replace(Pending {
            path: path.into(),
            identity: identity.clone(),
            run: Box::new(run),
        });
        assert!(old.is_none(), "one exact preclaim callback per test thread");
    });
    Guard(path.into(), identity)
}
pub(super) fn before_claim(path: &Path) {
    let pending = BEFORE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|held| held.path == path) {
            slot.take()
        } else {
            None
        }
    });
    if let Some(pending) = pending {
        (pending.run)();
    }
}

// Diagnostics print only schema field names, never serialized values/tokens.
// The fixture owns these Stores and leaves SettingsExtras at defaults.
fn changed_store_field_names(left: &Store, right: &Store) -> Vec<String> {
    let left_value = serde_json::to_value(left).unwrap();
    let right_value = serde_json::to_value(right).unwrap();
    let left_fields = left_value.as_object().unwrap();
    let right_fields = right_value.as_object().unwrap();
    let mut changed: Vec<String> = left_fields
        .keys()
        .chain(right_fields.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|name| left_fields.get(*name) != right_fields.get(*name))
        .cloned()
        .collect();
    if left.launch_gates.0 != right.launch_gates.0 {
        changed.push("launch_gates".into());
    }
    let releases = |store: &Store| {
        store
            .automatic_reply_releases
            .0
            .iter()
            .map(|release| {
                (
                    release.attempt.clone(),
                    release.visible,
                    release.recovery.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    if releases(left) != releases(right) {
        changed.push("automatic_reply_releases".into());
    }
    changed.sort();
    changed
}

#[tokio::test]
async fn n47_protected_claim_rechecks_current_actor_before_frozen_none_or_answer_claim() {
    for with_target in [false, true] {
        for phase in [
            "same",
            "replacement",
            "missing",
            "missing-credential",
            "known-channel",
        ] {
            if phase == "known-channel" && !with_target {
                continue;
            }
            let home = tempfile::tempdir().unwrap();
            let (core, _push) = fixture_core(home.path(), Default::default());
            let registration: Registration = serde_json::from_value(json!({
                "name":"worker","agentID":"old-actor","baseURL":"https://relay.invalid",
                "target":{"kind":"codex","id":"actor-claim-fixture"},
                "registeredAt":"2026-12-04T00:00:00Z","machinePrefix":core.machine_prefix
            }))
            .unwrap();
            let reply = Reply {
                agent_id: "old-actor".into(),
                message_id: "500000000000009775".into(),
                destination: Destination::Dm(Payload {
                    value: "peer".into(),
                }),
                claimed: None,
                sender_name: Some("peer".into()),
                sender_address: None,
                // dmch_ is only a local private-route candidate. A non-dmch_
                // value is positive channel evidence and must veto this
                // implicit-DM claim; the companion phase checks that veto.
                channel_id: Some("dmch_actor_claim_fixture".into()),
                routing_version: Some(1),
            };
            core.store
                .update_current(|s| {
                    s.add(registration.clone(), Secret::new("at_actor_original"));
                    if with_target {
                        s.replies = Some(vec![reply.clone()]);
                        s.reply_routes = Some(vec![ReplyRoute {
                            agent_id: reply.agent_id.clone(),
                            message_id: reply.message_id.clone(),
                            peer_name: Some("peer".into()),
                            peer_id: Some("peer-id".into()),
                            kind: Some("dm".into()),
                            channel_id: reply.channel_id.clone(),
                            ..Default::default()
                        }]);
                    }
                })
                .unwrap();
            let initially_selectable = core.store.read(|store| {
                store.socket_reply_target("old-actor", &Endpoint::Name("peer".into()), None)
            });
            let expected = Arc::new(std::sync::Mutex::new(None));
            let capture = expected.clone();
            let path = core.store.path();
            let prefix = core.machine_prefix.clone();
            let callback_path = path.clone();
            let guard = arm(&path, move || {
                let fresh = StoreHandle::open(callback_path.clone(), &prefix);
                fresh
                    .update_current(|s| match phase {
                        "replacement" => {
                            let mut next = registration.clone();
                            next.agent_id = "new-actor".into();
                            s.remove("worker");
                            s.add(next, Secret::new("at_actor_replacement"));
                            if with_target {
                                let mut newer = reply.clone();
                                newer.agent_id = "new-actor".into();
                                s.replies = Some(vec![newer]);
                            }
                        }
                        "missing" => {
                            s.remove("worker");
                        }
                        "missing-credential" => {
                            s.tokens.remove("worker");
                        }
                        "known-channel" => {
                            // Same exact journal actor and credential, but an
                            // independently saved channel route must still
                            // refuse an implicit private answer claim.
                            let row = s
                                .replies
                                .as_mut()
                                .unwrap()
                                .iter_mut()
                                .find(|row| row.agent_id == "old-actor")
                                .unwrap();
                            row.channel_id = Some("channel_actor_claim_fixture".into());
                            let route = s
                                .reply_routes
                                .as_mut()
                                .unwrap()
                                .iter_mut()
                                .find(|route| route.agent_id == "old-actor")
                                .unwrap();
                            route.channel_id = row.channel_id.clone();
                            route.kind = Some("channel".into());
                        }
                        _ => {}
                    })
                    .unwrap();
                let writer_cache = fresh.snapshot();
                // The writer callback just changed live-parent/route fields
                // after its merge. Capture the actual independent physical
                // decode BEFORE the claim, matching the deciding read's
                // documented canonical channel-fact representation.
                let physical = StoreHandle::open(callback_path, &prefix).snapshot();
                let decode_changes = changed_store_field_names(&writer_cache, &physical);
                *capture.lock().unwrap() = Some((physical, decode_changes));
            });
            let result = core.claim_socket_reply_target_on_route(
                "worker",
                &Endpoint::Name("peer".into()),
                None,
                with_target.then_some("500000000000009775"),
                "protected-owner-key",
                false,
                "old-actor",
                None,
            );
            drop(guard);
            let expected = expected.lock().unwrap().take();
            let current = StoreHandle::open(path, &core.machine_prefix).snapshot();
            core.stop().await;
            let (expected, decode_changes) = expected
                .expect("actual after-capture callback reached before physical deciding claim");
            let expected_decode_changes: Vec<String> =
                if with_target && matches!(phase, "replacement" | "known-channel") {
                    vec!["replyChannelEvidence".into()]
                } else {
                    Vec::new()
                };
            assert_eq!(decode_changes, expected_decode_changes,
                "{phase}/target={with_target}: only the exact source-predicted preclaim channel-fact decode delta is allowed");
            assert_eq!(initially_selectable.as_deref(), with_target.then_some("500000000000009775"),
                "{phase}/target={with_target}: the positive fixture starts with the exact expected selectable private candidate");
            if phase == "same" {
                assert!(result.is_ok(), "{phase}/target={with_target}: {result:?}");
                if with_target {
                    assert!(current
                        .replies
                        .iter()
                        .flatten()
                        .any(|r| r.claimed == Some(true)));
                    assert!(current
                        .reply_claims
                        .iter()
                        .flatten()
                        .any(|c| c.agent_id == "old-actor"
                            && c.owner == "protected-owner-key"
                            && c.journal_actor_id.as_deref() == Some("old-actor")));
                } else {
                    assert_eq!(current.replies, expected.replies);
                    assert_eq!(current.reply_claims, expected.reply_claims);
                }
            } else {
                assert!(
                    matches!(result, Err(TargetClaimError::Gone)),
                    "{phase}/target={with_target}: changed actor cannot authorize even Nothing, and known channel cannot claim implicit private work: {result:?}"
                );
                assert!(
                    current == expected,
                    "{phase}/target={with_target}: entire physical preclaim state preserved; changed field names={:?}",
                    changed_store_field_names(&expected, &current)
                );
                assert_eq!(current.launch_gates.0, expected.launch_gates.0);
                let releases = |s: &Store| {
                    s.automatic_reply_releases
                        .0
                        .iter()
                        .map(|r| (r.attempt.clone(), r.visible, r.recovery.clone()))
                        .collect::<Vec<_>>()
                };
                assert_eq!(releases(&current), releases(&expected));
            }
            assert_eq!(current.registrations, expected.registrations);
            assert_eq!(current.tokens, expected.tokens);
        }
    }
}
