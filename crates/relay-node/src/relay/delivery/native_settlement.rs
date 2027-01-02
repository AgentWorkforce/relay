//! Retry an already confirmed native handoff independently of queue replay.
use crate::relay::daemon::Core;
use crate::relay::sdk_gaps;
use crate::relay::store::{PendingNativeSettlement, Registration};
use relaycast::RelayError;

impl Core {
    pub(crate) fn native_settlement_reservation(
        &self,
        registration: &Registration,
        delivery_id: &str,
    ) -> Option<PendingNativeSettlement> {
        self.store.read(|store| {
            store
                .pending_native_settlements
                .as_deref()
                .unwrap_or_default()
                .iter()
                .find(|attempt| {
                    attempt.base_url == registration.base_url
                        && attempt.recipient_id == registration.agent_id
                        && attempt.delivery_id == delivery_id
                })
                .cloned()
        })
    }

    pub(super) fn has_pending_native_settlement(
        &self,
        registration: &Registration,
        delivery_id: &str,
    ) -> bool {
        self.native_settlement_reservation(registration, delivery_id)
            .is_some()
    }

    pub(crate) fn remove_unsubmitted_native_reservation(
        &self,
        reservation: &PendingNativeSettlement,
    ) -> bool {
        matches!(
            self.store.update(|store| {
                let Some(pending) = store.pending_native_settlements.as_mut() else {
                    return false;
                };
                let before = pending.len();
                pending.retain(|attempt| attempt != reservation || attempt.acceptance.is_some());
                pending.len() != before
            }),
            Ok(true)
        )
    }

    pub(super) async fn retry_native_settlements(&self) {
        self.recover_input_handoffs().await;
        let pending = self.store.read(|store| {
            store
                .pending_native_settlements
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|attempt| !attempt.confirmed && !attempt.rejected)
                .cloned()
                .collect::<Vec<_>>()
        });
        for attempt in pending {
            if self.stopping() {
                return;
            }
            self.retry_one_native_settlement(attempt).await;
        }
    }

    async fn retry_one_native_settlement(&self, attempt: PendingNativeSettlement) {
        let Some(acceptance) = attempt.acceptance.as_ref() else {
            return;
        };
        let credential = self
            .store
            .read(|store| store.credential_for_agent_id(&attempt.recipient_id));
        let Some((registration, token)) = credential else {
            return;
        };
        if registration.base_url != attempt.base_url || registration.target.id != attempt.session_id
        {
            return;
        }
        let lock = self.agent_locks.get(&registration.name);
        #[cfg(test)]
        self.reached_retry_checkpoint(
            &attempt.delivery_id,
            super::RetryCheckpoint::AcceptanceAgent,
        );
        // Keep busy evidence queued; do not suspend the global pass.
        let Ok(_agent) = lock.try_lock() else {
            return;
        };
        if !self.has_pending_native_settlement(&registration, &attempt.delivery_id)
            || self.store.flush().is_err()
        {
            return;
        }
        let scope = self.relaycast_registration_scope(&registration, &token);
        let lock = self
            .agent_locks
            .get(&format!("settlements:{}", scope.key()));
        #[cfg(test)]
        self.reached_retry_checkpoint(
            &attempt.delivery_id,
            super::RetryCheckpoint::AcceptanceWorkspace,
        );
        let Ok(_settlement) = lock.try_lock() else {
            return;
        };
        self.send_native_settlement(&attempt, acceptance, &scope, &token)
            .await;
    }

    async fn send_native_settlement(
        &self,
        attempt: &PendingNativeSettlement,
        acceptance: &sdk_gaps::NativeDeliveryAcceptance,
        scope: &crate::relay::backoff::WorkspaceScope,
        token: &crate::relay::workspace::Secret,
    ) {
        if !self.relaycast_write_allowed(scope) {
            return;
        }
        let Ok(http) = sdk_gaps::http(&attempt.base_url, token) else {
            return;
        };
        let discovery = sdk_gaps::supports_delivery_settlement(&http).await;
        self.observe_relaycast_result(scope, &discovery);
        if !matches!(discovery, Ok(true)) {
            return;
        }
        let result =
            sdk_gaps::settle_native_delivery(&http, &attempt.delivery_id, acceptance).await;
        self.observe_relaycast_write_result(scope, &result);
        match result {
            Ok(record) if confirms_attempt(&record, attempt) => {
                self.update_native_settlement(attempt, |current| current.confirmed = true);
            }
            Err(error) if rejects_settlement(&error) => {
                self.update_native_settlement(attempt, |current| current.rejected = true);
            }
            _ => {}
        }
    }

    fn update_native_settlement(
        &self,
        attempt: &PendingNativeSettlement,
        change: impl FnOnce(&mut PendingNativeSettlement),
    ) {
        let _ = self.store.remember(|store| {
            if let Some(pending) = store.pending_native_settlements.as_mut() {
                if let Some(current) = pending.iter_mut().find(|current| *current == attempt) {
                    change(current);
                }
            }
        });
    }
}

/// Answers that the same evidence can never change: the delivery already
/// failed, expired or was acknowledged, or holds different evidence. Every
/// other failure, an unknown 409 included, stays pending and is retried.
fn rejects_settlement(error: &RelayError) -> bool {
    matches!(error, RelayError::Api { status: 409, code, .. }
        if code == "delivery_terminal" || code == "evidence_conflict")
}

fn confirms_attempt(record: &serde_json::Value, attempt: &PendingNativeSettlement) -> bool {
    let Ok(serde_json::Value::Object(expected)) = serde_json::to_value(&attempt.acceptance) else {
        return false;
    };
    record["kind"] == "native_accepted"
        && record["delivery_id"] == attempt.delivery_id
        && record["recipient_agent_id"] == attempt.recipient_id
        && record["recorded_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(at).is_ok())
        && expected
            .iter()
            .all(|(key, value)| record.get(key) == Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::Store;
    use serde_json::json;

    fn attempt() -> PendingNativeSettlement {
        PendingNativeSettlement {
            delivery_id: "delivery-1".into(),
            recipient_id: "agent-1".into(),
            base_url: "https://relay.example".into(),
            confirmed: false,
            rejected: false,
            ready_to_submit: false,
            session_id: "thread-1".into(),
            message_id: "message-1".into(),
            acceptance: Some(sdk_gaps::NativeDeliveryAcceptance {
                message_id: "message-1".into(),
                evidence_id: "evidence-1".into(),
                adapter: "codex".into(),
                session_id: "thread-1".into(),
                turn_id: Some("turn-1".into()),
                source_at: None,
                source_authority: None,
                observed_at: "2026-11-30T10:00:00Z".into(),
            }),
        }
    }

    #[test]
    fn native_settlement_preserves_original_evidence_after_store_reload() {
        let mut before = Store::default();
        assert!(before.record_native_settlement(attempt()));
        let mut reloaded: Store =
            serde_json::from_slice(&serde_json::to_vec(&before).unwrap()).unwrap();
        assert!(reloaded.was_handled("delivery-1"));
        assert!(reloaded.record_native_settlement(attempt()));
        let mut changed = attempt();
        changed.acceptance.as_mut().unwrap().observed_at = "2026-11-30T10:01:00Z".into();
        assert!(!reloaded.record_native_settlement(changed));
        assert_eq!(reloaded.pending_native_settlements, Some(vec![attempt()]));
    }

    #[test]
    fn native_settlement_retains_negotiated_mode_without_a_turn_after_reload() {
        let mut store = Store::default();
        let mut reservation = attempt();
        reservation.acceptance = None;
        assert!(store.record_native_settlement(reservation.clone()));
        let mut reloaded: Store =
            serde_json::from_slice(&serde_json::to_vec(&store).unwrap()).unwrap();
        assert_eq!(reloaded.pending_native_settlements, Some(vec![reservation]));
        assert!(!reloaded.was_handled("delivery-1"));
        assert!(reloaded.record_native_settlement(attempt()));
        assert!(reloaded.was_handled("delivery-1"));
    }

    #[test]
    fn native_settlement_pre_submit_and_safe_wait_save_failures_recover() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture-store.json");
        let handle = crate::relay::store::StoreHandle::open(path.clone(), "fixture");
        let mut reservation = attempt();
        reservation.acceptance = None;

        // A directory at the file path makes atomic publication fail without
        // changing permissions or requiring a non-root test process.
        std::fs::create_dir(&path).unwrap();
        assert!(handle
            .update(|store| store.record_native_settlement(reservation.clone()))
            .is_err());
        assert!(handle.read(|store| store.pending_native_settlements.is_none()));
        std::fs::remove_dir(&path).unwrap();
        assert!(handle
            .update(|store| store.record_native_settlement(reservation.clone()))
            .unwrap());

        let backup = dir.path().join("fixture-store.saved");
        std::fs::rename(&path, &backup).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(handle
            .remember(|store| {
                store.pending_native_settlements.as_mut().unwrap()[0].ready_to_submit = true;
            })
            .is_err());
        assert!(handle.read(|store| {
            store.pending_native_settlements.as_ref().unwrap()[0].ready_to_submit
        }));
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(backup, &path).unwrap();

        assert!(handle
            .update(|store| store.record_native_settlement(reservation.clone()))
            .unwrap());
        let mut file = crate::relay::store::StoreFile::new(path, "fixture");
        let (reopened, error) = file.load();
        assert!(error.is_none());
        assert_eq!(reopened.pending_native_settlements, Some(vec![reservation]));
    }

    #[test]
    fn native_settlement_only_final_answers_reject_the_evidence() {
        let api = |status: u16, code: &str| RelayError::api(code, "", status);
        assert!(rejects_settlement(&api(409, "delivery_terminal")));
        assert!(rejects_settlement(&api(409, "evidence_conflict")));
        for (status, code) in [
            (409, "workspace_busy"),
            (404, "delivery_not_found"),
            (401, "unauthorized"),
            (429, "rate_limited"),
            (501, "capability_unavailable"),
            (503, "delivery_terminal"),
        ] {
            assert!(!rejects_settlement(&api(status, code)), "{status} {code}");
        }
    }

    #[test]
    fn native_settlement_reads_records_saved_before_rejection_existed() {
        let mut saved = serde_json::to_value(attempt()).unwrap();
        assert!(saved.get("rejected").is_none());
        let read: PendingNativeSettlement = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(read, attempt());
        saved["rejected"] = json!(true);
        let read: PendingNativeSettlement = serde_json::from_value(saved).unwrap();
        assert!(read.rejected && !read.confirmed);
    }

    #[test]
    fn native_settlement_requires_canonical_confirmation() {
        let attempt = attempt();
        let mut record = serde_json::to_value(&attempt.acceptance).unwrap();
        record["kind"] = json!("native_accepted");
        record["delivery_id"] = json!(attempt.delivery_id);
        record["recipient_agent_id"] = json!(attempt.recipient_id);
        record["recorded_at"] = json!("2026-11-30T10:00:01Z");
        assert!(confirms_attempt(&record, &attempt));
        record["recorded_at"] = json!("invalid");
        assert!(!confirms_attempt(&record, &attempt));
        record["recorded_at"] = json!("2026-11-30T10:00:01Z");
        record["turn_id"] = json!("other-turn");
        assert!(!confirms_attempt(&record, &attempt));
    }
}
