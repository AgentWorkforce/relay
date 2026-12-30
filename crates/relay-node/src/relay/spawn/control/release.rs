//! Exact release validation and execution for native spawn control.
use super::actions::{idempotency_options, receipt};
use super::claims;
use super::{
    caller_in, in_workspace, key, not_owner, segment, workspace, Caller, Resolved,
};
use crate::relay::contract::spawn_control::{SpawnControlInvocation, SpawnReleaseParams};
use crate::relay::daemon::{CallContext, Core, SpawnCall, SpawnRequest};
use crate::relay::protocol::RpcError;
use crate::relay::store::{Registration, Store};
use crate::relay::workspace::Workspace;
use serde_json::{json, Value};

/// Whether the worker to release is exactly one this computer saved, in
/// `workspace`; whether it still runs does not matter.
pub(super) fn release_target(
    store: &Store,
    workspace: &Workspace,
    params: &SpawnReleaseParams,
) -> bool {
    release_targets(store, workspace, params).next().is_some()
}

/// [`release_target`], narrowed to a worker whose recorded requester or
/// launcher (as Relaycast reported it, never the caller's word) is
/// `requester_id`. Only
/// external callers that may release just their own agents are held to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ReleaseOwnership {
    Owned,
    Other,
    Unknown(String),
}

pub(super) fn release_target_ownership(
    store: &Store,
    workspace: &Workspace,
    params: &SpawnReleaseParams,
    requester_id: &str,
) -> Option<ReleaseOwnership> {
    let spawn = release_targets(store, workspace, params)
        .next()?
        .spawn
        .as_ref()?;
    Some(match spawn.requester.as_ref() {
        Some(_) if spawn.asked_by(requester_id) => ReleaseOwnership::Owned,
        Some(_) => ReleaseOwnership::Other,
        None => ReleaseOwnership::Unknown(spawn.invocation_id.clone()),
    })
}

fn release_targets<'a>(
    store: &'a Store,
    workspace: &'a Workspace,
    params: &'a SpawnReleaseParams,
) -> impl Iterator<Item = &'a Registration> {
    store.registrations.iter().filter(move |r| {
        r.name == params.name
            && r.agent_id == params.expected_agent_id
            && in_workspace(r, workspace)
            && r.spawn
                .as_ref()
                .is_some_and(|s| s.node_id == params.node_id && s.node_name == params.node_name)
    })
}

pub(super) async fn release(
    core: &Core,
    context: &CallContext,
    resolved: Resolved,
    params: SpawnReleaseParams,
) -> Result<SpawnControlInvocation, RpcError> {
    for value in [
        &params.node_id,
        &params.node_name,
        &params.name,
        &params.expected_agent_id,
    ] {
        segment(value)?;
    }
    key(&params.idempotency_key)?;
    let workspace = workspace(core)?;
    let caller = caller_in(core, &workspace, resolved, params.caller_name.as_deref())?;
    let call = SpawnCall {
        peer_pid: context.peer_pid,
        connection_id: context.connection_id,
        workspace: &workspace,
        request: SpawnRequest::Release(&params),
    };
    caller
        .admitted(call, release_as(core, &caller, &workspace, &params))
        .await
}

async fn release_as(
    core: &Core,
    caller: &Caller,
    workspace: &Workspace,
    params: &SpawnReleaseParams,
) -> Result<SpawnControlInvocation, RpcError> {
    let http = caller.http(workspace)?;
    let (exact, ownership) = core.store.read(|store| {
        let ownership = caller
            .external()
            .filter(|external| external.owns_only)
            .and_then(|external| {
                release_target_ownership(store, workspace, params, &external.agent_id)
            });
        (release_target(store, workspace, params), ownership)
    });
    let owns_only = caller.external().is_some_and(|caller| caller.owns_only);
    let owner_verified = match ownership {
        Some(ReleaseOwnership::Owned) => true,
        Some(ReleaseOwnership::Other) => return Err(not_owner()),
        Some(ReleaseOwnership::Unknown(invocation_id)) => {
            crate::relay::spawn::report_back::requester(
                workspace,
                &core.config.app_data_dir,
                &invocation_id,
            )
            .await
            .is_some_and(|asked| asked.includes(caller.agent_id()))
        }
        None => false,
    };
    if exact && owns_only && !owner_verified {
        return Err(not_owner());
    }
    let ownership = match (owns_only, owner_verified) {
        (false, _) => claims::Ownership::Unrestricted,
        (true, true) => claims::Ownership::Verified,
        (true, false) => claims::Ownership::ClaimOnly,
    };
    claims::release(
        &core.config.app_data_dir,
        workspace,
        caller.agent_id(),
        params,
        exact,
        ownership,
    )?;
    let body = json!({"name": params.name, "expected_agent_id": params.expected_agent_id, "delete_agent": true, "reason": "Released through native desktop spawn controls"});
    let data: Value = http
        .post(
            "/v1/agents/release-exact",
            Some(body),
            idempotency_options(&params.idempotency_key),
        )
        .await
        .map_err(|e| RpcError::from_relaycast(&e))?;
    receipt(&data)
}
