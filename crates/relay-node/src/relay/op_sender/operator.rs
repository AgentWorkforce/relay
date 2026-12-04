//! Explicit recovery on the same-user privileged bridge, not session SEND.
//! Status returns no credential or proof. Explicit abandon clears only the
//! selected safe pending record; configured approval and keys remain intact.
use super::{EnrollError, Operation, SenderStates};
use crate::relay::daemon::Core;
use crate::relay::protocol::{ErrorKind, RpcError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SenderProofStatusParams {
    pub name: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SenderProofAbandonParams {
    pub name: String,
    pub expected_local_agent_id: String,
    pub expected_enrollment_request_id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SenderProofPendingStatus {
    pub operation: String,
    pub enrollment_request_id: String,
    pub abandonable: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SenderProofStatus {
    pub local_agent_id: String,
    pub pending: Option<SenderProofPendingStatus>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct SenderProofAbandoned {
    pub local_agent_id: String,
    pub abandoned_operation: Option<String>,
}
fn local_actor_named(store: &crate::relay::store::Store, name: &str) -> Option<String> {
    if let Some(registration) = store.registration_named(name) {
        return Some(registration.agent_id.clone());
    }
    store.registrations.iter().find_map(|r| {
        r.alias
            .iter()
            .chain(r.retired())
            .find(|alias| alias.name == name)
            .map(|alias| alias.agent_id.clone())
    })
}
fn operation_name(operation: Operation) -> String {
    match operation {
        Operation::Enroll => "enroll",
        Operation::Renew => "renew",
        Operation::Retire => "retire",
    }
    .into()
}
fn recovery_error(error: EnrollError) -> RpcError {
    match error {
        EnrollError::RecoveryUncertain => RpcError::new(ErrorKind::Internal, "Sender recovery may already have changed the pending operation but could not be made durable. Inspect status before retrying."),
        EnrollError::Busy => RpcError::new(ErrorKind::Busy, "The sender is busy; inspect status and retry recovery later."),
        EnrollError::OtherOperationPending(_) => RpcError::new(ErrorKind::Conflict, "This signed uncertain operation or retirement cannot be abandoned. Its original operation must be retained; no recovery change was made."),
        EnrollError::Mismatch(_) => RpcError::new(ErrorKind::Conflict, "The pending operation changed; inspect status again before abandoning it."),
        EnrollError::Proof(_) | EnrollError::Unconfigured | EnrollError::NotApplicable => RpcError::invalid_params("The exact local sender identity is invalid."),
        _ => RpcError::new(ErrorKind::StoreFailed, "Sender recovery could not be safely loaded or made durable. Inspect status before retrying."),
    }
}
impl Core {
    // server.rs admits this bridge only for current_uid. This is the existing
    // machine-owner IPC trust boundary, not proof of a human operator PID.
    // Session SEND and its HTTP/MCP routes do not expose these methods.
    // server::call_from also applies the existing person-control guard to
    // abandon_pending: known agent-session callers are refused, while a
    // same-user process outside sessions (or without platform PID) is allowed.
    // This is not human attestation or a boundary against arbitrary same-user code.
    fn check_sender_recovery_identity(&self, name: &str, expected: &str) -> Result<(), RpcError> {
        let matches = self
            .store
            .update_current(|s| local_actor_named(s, name).is_some_and(|id| id == expected))
            .map_err(|_| {
                RpcError::new(
                    ErrorKind::StoreFailed,
                    "The current sender identity could not be read safely.",
                )
            })?;
        if !matches {
            return Err(RpcError::new(
                ErrorKind::Conflict,
                "The name no longer names the expected local sender identity.",
            ));
        }
        Ok(())
    }
    async fn preflight_sender_recovery_actor(
        &self,
        name: &str,
        expected: Option<&str>,
    ) -> Result<String, RpcError> {
        let core = self
            .me
            .upgrade()
            .ok_or_else(|| RpcError::new(ErrorKind::ShuttingDown, "The local core is stopping."))?;
        let name = name.to_string();
        let expected = expected.map(str::to_string);
        self.spawn_blocking_write(move || {
            let actor = core
                .store
                .update_current(|s| local_actor_named(s, &name))
                .map_err(|_| {
                    RpcError::new(
                        ErrorKind::StoreFailed,
                        "The current sender identity could not be read safely.",
                    )
                })?
                .ok_or_else(|| {
                    RpcError::new(
                        ErrorKind::NotFound,
                        "No current local sender has that name.",
                    )
                })?;
            if expected.as_deref().is_some_and(|id| id != actor.as_str()) {
                return Err(RpcError::new(
                    ErrorKind::Conflict,
                    "The name no longer names the expected local sender identity.",
                ));
            }
            Ok(actor)
        })
        .await
        .map_err(|_| {
            RpcError::new(
                ErrorKind::Internal,
                "Local sender recovery preflight did not complete.",
            )
        })?
    }

    pub(crate) async fn sender_proof_status(
        &self,
        request: SenderProofStatusParams,
    ) -> Result<SenderProofStatus, RpcError> {
        let local_agent_id = self
            .preflight_sender_recovery_actor(&request.name, None)
            .await?;
        let gate = self.gate_locks.get(&request.name);
        let gate_guard = gate.lock_owned().await;
        let core = self
            .me
            .upgrade()
            .ok_or_else(|| RpcError::new(ErrorKind::ShuttingDown, "The local core is stopping."))?;
        self.spawn_blocking_write(move || {
            let _gate = gate_guard;
            let path = core.store.path();
            let private = path.parent().ok_or_else(|| {
                RpcError::new(
                    ErrorKind::Internal,
                    "Sender recovery storage is unavailable.",
                )
            })?;
            // Recheck after the Gate wait and before creating any actor file.
            core.check_sender_recovery_identity(&request.name, &local_agent_id)?;
            let states = SenderStates::new(private);
            let actor = states.lock(&local_agent_id).map_err(recovery_error)?;
            core.check_sender_recovery_identity(&request.name, &local_agent_id)?;
            let state = states
                .status_locked(&local_agent_id, &actor)
                .map_err(recovery_error)?;
            Ok(SenderProofStatus {
                local_agent_id,
                pending: state.pending.map(|p| SenderProofPendingStatus {
                    operation: operation_name(p.operation),
                    enrollment_request_id: p.enrollment_request_id,
                    abandonable: p.operation != Operation::Retire
                        && (p.terminal || p.signature.is_none()),
                }),
            })
        })
        .await
        .map_err(|_| {
            RpcError::new(
                ErrorKind::Internal,
                "Local sender recovery did not complete; inspect status before retrying.",
            )
        })?
    }
    pub(crate) async fn sender_proof_abandon_pending(
        &self,
        request: SenderProofAbandonParams,
    ) -> Result<SenderProofAbandoned, RpcError> {
        super::bounded(
            &request.expected_enrollment_request_id,
            "enrollment request id",
        )
        .map_err(|_| {
            RpcError::invalid_params("An exact pending enrollment request id is required.")
        })?;
        super::local_id(&request.expected_local_agent_id)
            .map_err(|_| RpcError::invalid_params("The exact local sender identity is invalid."))?;
        self.preflight_sender_recovery_actor(&request.name, Some(&request.expected_local_agent_id))
            .await?;
        let gate = self.gate_locks.get(&request.name);
        let gate_guard = gate.lock_owned().await;
        let core = self
            .me
            .upgrade()
            .ok_or_else(|| RpcError::new(ErrorKind::ShuttingDown, "The local core is stopping."))?;
        self.spawn_blocking_write(move || {
            let _gate = gate_guard;
            let path = core.store.path();
            let private = path.parent().ok_or_else(|| {
                RpcError::new(
                    ErrorKind::Internal,
                    "Sender recovery storage is unavailable.",
                )
            })?;
            core.check_sender_recovery_identity(&request.name, &request.expected_local_agent_id)?;
            let states = SenderStates::new(private);
            let actor = states
                .lock(&request.expected_local_agent_id)
                .map_err(recovery_error)?;
            core.check_sender_recovery_identity(&request.name, &request.expected_local_agent_id)?;
            let abandoned = states
                .abandon_pending_locked(
                    &request.expected_local_agent_id,
                    Some(&request.expected_enrollment_request_id),
                    &actor,
                )
                .map_err(recovery_error)?;
            Ok(SenderProofAbandoned {
                local_agent_id: request.expected_local_agent_id,
                abandoned_operation: abandoned.map(operation_name),
            })
        })
        .await
        .map_err(|_| {
            RpcError::new(
                ErrorKind::Internal,
                "Local sender recovery did not complete; inspect status before retrying.",
            )
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_after_replacement_is_not_typed_as_an_unchanged_store_failure() {
        assert_eq!(
            recovery_error(EnrollError::RecoveryUncertain).data.kind,
            ErrorKind::Internal
        );
        assert_eq!(
            recovery_error(EnrollError::State("OP sender state could not be saved"))
                .data
                .kind,
            ErrorKind::StoreFailed
        );
        assert_eq!(
            recovery_error(EnrollError::State(
                "OP sender state could not be made durable"
            ))
            .data
            .kind,
            ErrorKind::StoreFailed,
            "pre-operation settlement refusal made no recovery change"
        );
    }

    #[tokio::test]
    async fn ordinary_sender_status_needs_no_runtime_key_or_state_directory_settlement() {
        use crate::relay::daemon::{lifecycle_probe, Plugins};
        use crate::relay::store::Registration;
        use crate::relay::workspace::Secret;
        let folder = tempfile::tempdir().unwrap();
        let (core, _signals) = lifecycle_probe::core(folder.path(), Plugins::default());
        let registration: Registration = serde_json::from_value(serde_json::json!({
            "name":"ordinary-status", "agentID":"ordinary-status", "target":{"kind":"codex","id":"status-session"},
            "title":"fixture", "baseURL":"http://127.0.0.1:9", "registeredAt":"2026-12-01T00:00:00Z"
        })).unwrap();
        core.store
            .update_current(|s| s.add(registration, Secret::new("at_public_status_fixture")))
            .unwrap();
        let request = || SenderProofStatusParams {
            name: "ordinary-status".into(),
        };
        let status = core.sender_proof_status(request()).await.unwrap();
        assert_eq!(status.local_agent_id, "ordinary-status");
        assert!(status.pending.is_none());
        let private = core.store.path().parent().unwrap().to_path_buf();
        let path = private.join("op-sender-state/ordinary-status.json");
        assert!(std::fs::symlink_metadata(&path)
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound));
        assert!(!private.join("op-sender-keys").exists());
        let ordinary = serde_json::to_vec(&super::super::SenderState::default()).unwrap();
        std::fs::write(&path, &ordinary).unwrap();
        let existing = core.sender_proof_status(request()).await;
        #[cfg(unix)]
        assert!(existing.unwrap().pending.is_none());
        #[cfg(not(unix))]
        assert_eq!(
            existing.unwrap_err().data.kind,
            ErrorKind::StoreFailed,
            "present state still requires real supported directory settlement"
        );
        assert_eq!(std::fs::read(&path).unwrap(), ordinary);
        std::fs::write(&path, b"not JSON").unwrap();
        assert_eq!(
            core.sender_proof_status(request())
                .await
                .unwrap_err()
                .data
                .kind,
            ErrorKind::StoreFailed
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"not JSON");
        assert!(!private.join("op-sender-keys").exists());
        core.request_shutdown();
        assert!(core.blocking_writes_stopped().await);
    }

    fn recovery_fixture(name: &str, actor: &str) -> (tempfile::TempDir, std::sync::Arc<Core>) {
        use crate::relay::daemon::{lifecycle_probe, Plugins};
        use crate::relay::store::Registration;
        use crate::relay::workspace::Secret;
        let home = tempfile::tempdir().unwrap();
        let (core, _signals) = lifecycle_probe::core(home.path(), Plugins::default());
        let row: Registration = serde_json::from_value(serde_json::json!({
            "name":name,"agentID":actor,"target":{"kind":"codex","id":"recovery-preflight-session"},
            "baseURL":"http://127.0.0.1:9","registeredAt":"2026-12-03T00:00:00Z"
        }))
        .unwrap();
        core.store
            .update_current(|s| s.add(row, Secret::new("at_public_recovery_fixture")))
            .unwrap();
        (home, core)
    }

    #[tokio::test]
    async fn rejected_recovery_names_and_actor_mismatches_allocate_no_gate_or_actor_locks() {
        let (_home, core) = recovery_fixture("known-sender", "known-local-actor");
        let before = core.gate_locks.entry_count();
        for index in 0..16 {
            let name = format!("unknown-recovery-{index}");
            assert_eq!(
                core.sender_proof_status(SenderProofStatusParams { name: name.clone() })
                    .await
                    .unwrap_err()
                    .data
                    .kind,
                ErrorKind::NotFound
            );
            assert_eq!(
                core.sender_proof_abandon_pending(SenderProofAbandonParams {
                    name,
                    expected_local_agent_id: "known-local-actor".into(),
                    expected_enrollment_request_id: "fixture-pending".into(),
                })
                .await
                .unwrap_err()
                .data
                .kind,
                ErrorKind::NotFound
            );
        }
        let mismatch = core
            .sender_proof_abandon_pending(SenderProofAbandonParams {
                name: "known-sender".into(),
                expected_local_agent_id: "different-local-actor".into(),
                expected_enrollment_request_id: "fixture-pending".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(mismatch.data.kind, ErrorKind::Conflict);
        assert_eq!(core.gate_locks.entry_count(), before);
        let store_path = core.store.path();
        let states_dir = store_path.parent().unwrap().join("op-sender-state");
        assert!(
            !states_dir.exists(),
            "rejected names/actors do not create any OP lock namespace"
        );
        let status = core
            .sender_proof_status(SenderProofStatusParams {
                name: "known-sender".into(),
            })
            .await
            .unwrap();
        assert_eq!(status.local_agent_id, "known-local-actor");
        assert!(status.pending.is_none());
        assert_eq!(core.gate_locks.entry_count(), before + 1);
        assert!(!states_dir.join("different-local-actor.lock").exists());
        core.request_shutdown();
        assert!(core.blocking_writes_stopped().await);
    }

    #[tokio::test]
    async fn recovery_rechecks_identity_after_the_gate_wait_before_creating_an_actor_lock() {
        for abandoning in [false, true] {
            let (home, core) = recovery_fixture("race-sender", "race-original");
            let gate = core.gate_locks.get("race-sender");
            let held = gate.clone().lock_owned().await;
            let references = std::sync::Arc::strong_count(&gate);
            let running = core.clone();
            let mut task = tokio::spawn(async move {
                if abandoning {
                    running
                        .sender_proof_abandon_pending(SenderProofAbandonParams {
                            name: "race-sender".into(),
                            expected_local_agent_id: "race-original".into(),
                            expected_enrollment_request_id: "fixture-pending".into(),
                        })
                        .await
                        .map(|_| ())
                } else {
                    running
                        .sender_proof_status(SenderProofStatusParams {
                            name: "race-sender".into(),
                        })
                        .await
                        .map(|_| ())
                }
            });
            let reached = crate::relay::daemon::lifecycle_probe::within(
                std::time::Duration::from_secs(5),
                async {
                    while std::sync::Arc::strong_count(&gate) <= references {
                        tokio::task::yield_now().await;
                    }
                },
            )
            .await
            .is_ok();
            let other =
                crate::relay::store::StoreHandle::open(core.store.path(), &core.machine_prefix);
            other
                .update_current(|s| s.registrations[0].agent_id = "race-replacement".into())
                .unwrap();
            drop(held); // cleanup before asserting any witness
            let (on_time, ended) = crate::relay::daemon::lifecycle_probe::joined_within(
                std::time::Duration::from_secs(5),
                &mut task,
            )
            .await;
            if ended.is_err() {
                // Pending supervisor only: abort/rejoin before writer drain.
                task.abort();
                let _ = task.await;
            }
            let store_path = core.store.path();
            let states = store_path.parent().unwrap().join("op-sender-state");
            let no_actor_file = !states.join("race-original.lock").exists()
                && !states.join("race-replacement.lock").exists();
            core.request_shutdown();
            let writers_settled = core.blocking_writes_stopped().await;
            if !writers_settled {
                let _ = home.keep();
            }
            assert!(writers_settled, "uncertain writers retain backing state");
            assert!(
                reached,
                "actual preflight completed before the held Gate wait"
            );
            assert!(
                on_time
                    && matches!(ended, Ok(Ok(Err(error))) if error.data.kind == ErrorKind::Conflict)
            );
            assert!(
                no_actor_file,
                "the fresh post-wait mismatch precedes actor-file creation"
            );
        }
    }
}
