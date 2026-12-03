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
    pub(crate) async fn sender_proof_status(
        &self,
        request: SenderProofStatusParams,
    ) -> Result<SenderProofStatus, RpcError> {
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
            let local_agent_id = core
                .store
                .update_current(|s| local_actor_named(s, &request.name))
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
            let states = SenderStates::new(private);
            let _actor = states.lock(&local_agent_id).map_err(recovery_error)?;
            core.check_sender_recovery_identity(&request.name, &local_agent_id)?;
            states.settle().map_err(recovery_error)?;
            let state = states.load(&local_agent_id).map_err(recovery_error)?;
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
