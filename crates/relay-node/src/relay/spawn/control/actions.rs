//! Spawn invoke, status lookup, and exact release actions for native spawn control.
use super::targets::targets;
use super::{
    caller_in, in_workspace, invalid, key, malformed, outside_scope, refused, scoped_directory,
    scoped_harness, segment, workspace, workspace_http, Caller, Resolved,
};
use crate::relay::contract::spawn_control::{
    SpawnControlAction, SpawnControlInvocation, SpawnInvocationParams, SpawnInvokeParams,
};
use crate::relay::daemon::{CallContext, Core, ExternalCaller, SpawnCall, SpawnRequest};
use crate::relay::diagnostic_http::HttpClient;
use crate::relay::protocol::{ErrorKind, RpcError};
use crate::relay::store::Store;
use crate::relay::workspace::Workspace;
use relaycast::RequestOptions;
use serde_json::{json, Value};

pub(super) fn receipt(data: &Value) -> Result<SpawnControlInvocation, RpcError> {
    let id = data
        .get("invocation_id")
        .or_else(|| data.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(malformed)?;
    segment(id).map_err(|_| malformed())?;
    let status = data["status"]
        .as_str()
        .filter(|s| ["pending", "dispatched", "running", "completed", "failed"].contains(s))
        .ok_or_else(malformed)?;
    let output = &data["output"];
    let code = error_code(data);
    Ok(SpawnControlInvocation {
        id: id.into(),
        agent_id: None,
        status: status.into(),
        node_id: data
            .get("dispatched_node_id")
            .or_else(|| data.get("handler_node_id"))
            .and_then(Value::as_str)
            .filter(|s| segment(s).is_ok())
            .map(str::to_string),
        name: output["name"]
            .as_str()
            .filter(|s| segment(s).is_ok())
            .map(str::to_string),
        spawned: output["spawned"] == true,
        ready: output["ready"] == true,
        released: output["released"] == true,
        task_unconfirmed: output["warning"] == "spawn_task_unconfirmed"
            || output["warning"]["code"] == "spawn_task_unconfirmed",
        error_code: code,
    })
}

const STRICT_SPAWN_REPLAY_RESUME_SCHEMA: &str = "relay.spawn.invoke.logical-replay-resume/1";
const STRICT_SPAWN_REPLAY_RESUME_CAPABILITY: &str = "relay.spawn.replay-resume/1";

fn strict_spawn_receipt(data: &Value) -> Result<SpawnControlInvocation, RpcError> {
    if data["spawn_contract_applied"] != STRICT_SPAWN_REPLAY_RESUME_SCHEMA
        || data["spawn_replay_capability_applied"] != STRICT_SPAWN_REPLAY_RESUME_CAPABILITY
    {
        return Err(malformed());
    }
    receipt(data)
}

/// Only stable allowlisted codes cross the bridge. Legacy plain errors append
/// free-form reasons; structured details are projected to their code alone.
pub(super) fn error_code(data: &Value) -> Option<String> {
    let known = |candidate: &str| {
        [
            "spawn_failed",
            "spawn_invalid_input",
            "spawn_harness_unavailable",
            "spawn_harness_unsupported",
            "spawn_capacity_exceeded",
            "capacity_changed",
            "spawn_target_unavailable",
            "spawn_target_offline",
            "spawn_agent_name_in_use",
            "spawn_disabled",
            "spawn_account_refused",
            "release_identity_mismatch",
            "release_failed",
            "handler_unavailable",
            "capability_mismatch",
        ]
        .contains(&candidate)
    };
    let plain = data["error"]
        .as_str()
        .map(|error| error.split(':').next().unwrap_or("").trim())
        .filter(|code| known(code));
    let structured = data["error_details"]["code"]
        .as_str()
        .filter(|code| known(code));
    plain.or(structured).map(str::to_string)
}

pub(super) async fn invoke(
    core: &Core,
    context: &CallContext,
    resolved: Resolved,
    params: SpawnInvokeParams,
) -> Result<SpawnControlInvocation, RpcError> {
    for value in [&params.node_id, &params.node_name, &params.name] {
        segment(value)?;
    }
    key(&params.idempotency_key)?;
    let workspace = workspace(core)?;
    // Only this computer's own node, under the name it enrolled with (an
    // alternate when another node held its own; on a gate-only install the
    // name Control bound the desktop's relay-node credential to): status
    // and release bind a worker to the exact identity its local
    // registration saved, which a spawn on another computer never leaves
    // here.
    let own = crate::relay::spawn::node::enrolled_name(
        &core.config.app_data_dir,
        &workspace.base_url,
        &core.own_spawn_node_name(),
    );
    if params.node_name != own {
        return Err(RpcError::new(
            ErrorKind::Refused,
            "Native spawn starts agents only on this computer's own spawn node.",
        ));
    }
    let harness =
        crate::relay::harness::HarnessId::from_name(&params.harness).ok_or_else(invalid)?;
    if params.task.trim().is_empty()
        || params.task.len() > 64 * 1024
        || !std::path::Path::new(&params.directory).is_absolute()
        || params.directory.contains('\0')
    {
        return Err(invalid());
    }
    // Empty is the default login, as the node reads it: sent as absent.
    let mut params = params;
    if params.account.as_deref() == Some("") {
        params.account = None;
    }
    if let Some(account) = &params.account {
        if !crate::relay::spawn::account::valid_request(account) {
            return Err(invalid());
        }
    }
    // Empty is no task, as the node reads it. Anything else must be one the
    // node would accept, so the spawn is never refused after it is sent.
    if params.task_id.as_deref() == Some("") {
        params.task_id = None;
    }
    if params
        .task_id
        .as_deref()
        .is_some_and(|id| !crate::relay::spawn::orchestrator::valid_task_id(id))
    {
        return Err(invalid());
    }
    // Whether the login is offered is the node's to say, when it spawns
    // (`spawn_account_refused`): checking it here would also refuse the
    // replay of a spawn already made under a login since turned off.
    let caller = caller_in(core, &workspace, resolved, params.caller_name.as_deref())?;
    let call = SpawnCall {
        peer_pid: context.peer_pid,
        connection_id: context.connection_id,
        workspace: &workspace,
        request: SpawnRequest::Invoke(&params),
    };
    caller
        .admitted(call, invoke_as(&caller, &workspace, harness, &params))
        .await
}

async fn invoke_as(
    caller: &Caller,
    workspace: &Workspace,
    harness: crate::relay::harness::HarnessId,
    params: &SpawnInvokeParams,
) -> Result<SpawnControlInvocation, RpcError> {
    let http = caller.http(workspace)?;
    if let Some(external) = caller.external() {
        return invoke_external(&http, external, params).await;
    }
    invoke_session(&http, caller, workspace, harness, params).await
}

pub(super) fn idempotency_options(idempotency_key: &str) -> Option<RequestOptions> {
    Some(RequestOptions::with_idempotency_key(
        idempotency_key.to_string(),
    ))
}

fn logical_spawn_request(params: &SpawnInvokeParams) -> Value {
    let mut logical = json!({
        "schema": STRICT_SPAWN_REPLAY_RESUME_SCHEMA,
        "target_node_id": params.node_id,
        "target_node": params.node_name,
        "name": params.name,
        "cli": params.harness,
        "task": params.task,
        "directory": params.directory,
        "verify_ready": true,
    });
    // Only when chosen, so a spawn without one is the request it was.
    if let Some(account) = &params.account {
        logical["account"] = json!(account);
    }
    logical
}

async fn invoke_external(
    http: &HttpClient,
    external: &ExternalCaller,
    params: &SpawnInvokeParams,
) -> Result<SpawnControlInvocation, RpcError> {
    scoped_harness(external, &params.harness)?;
    // Relaycast's strict spawn contract takes no other input fields, so
    // a task here could not reach the node: refused, never dropped.
    if params.task_id.is_some() {
        return Err(invalid());
    }
    let logical = logical_spawn_request(params);
    let directory = match scoped_directory(external, &params.directory) {
        Ok(directory) => directory,
        Err(scope_error) => {
            return replay_external_spawn(http, &logical, &params.idempotency_key, scope_error)
                .await;
        }
    };
    let directory = directory.to_str().ok_or_else(outside_scope)?;
    let mut body = json!({"input": {
        "spawn_contract": STRICT_SPAWN_REPLAY_RESUME_SCHEMA,
        "target_node_id": params.node_id,
        "target_node": params.node_name,
        "name": params.name,
        "cli": params.harness,
        "task": params.task,
        "worker_cwd": directory,
        "verify_ready": true,
        "logical_request": logical,
    }});
    if let Some(account) = &params.account {
        body["input"]["account"] = json!(account);
    }
    let result: Value = http
        .post(
            "/v1/actions/spawn/strict-invoke",
            Some(body),
            idempotency_options(&params.idempotency_key),
        )
        .await
        .map_err(|error| RpcError::from_relaycast(&error))?;
    strict_spawn_receipt(&result)
}

async fn replay_external_spawn(
    http: &HttpClient,
    logical: &Value,
    idempotency_key: &str,
    scope_error: RpcError,
) -> Result<SpawnControlInvocation, RpcError> {
    let replay: relaycast::Result<Value> = http
        .post(
            "/v1/actions/spawn/replay",
            Some(json!({"logical_request": logical})),
            idempotency_options(idempotency_key),
        )
        .await;
    match replay {
        Ok(result) => strict_spawn_receipt(&result),
        Err(error) if error.is_not_found() => Err(scope_error),
        Err(error) => Err(RpcError::from_relaycast(&error)),
    }
}

async fn ensure_session_target(
    workspace: &Workspace,
    harness: crate::relay::harness::HarnessId,
    params: &SpawnInvokeParams,
) -> Result<(), RpcError> {
    let workspace_client = workspace_http(workspace)?;
    let listed = targets(workspace.kind(), &workspace_client).await?;
    let ready = listed.targets.iter().any(|t| {
        t.id == params.node_id
            && t.name == params.node_name
            && t.live
            && t.handlers_live
            && !t.stale
            && t.capabilities.contains(&harness.capability())
    });
    if !ready {
        return Err(refused());
    }
    Ok(())
}

async fn invoke_session(
    http: &HttpClient,
    caller: &Caller,
    workspace: &Workspace,
    harness: crate::relay::harness::HarnessId,
    params: &SpawnInvokeParams,
) -> Result<SpawnControlInvocation, RpcError> {
    // Session calls retain their local workspace target preflight.
    ensure_session_target(workspace, harness, params).await?;
    let directory = params.directory.as_str();
    let mut body = json!({"input": {
        "name": params.name,
        "cli": params.harness,
        "task": params.task,
        "target_node": params.node_name,
        "worker_cwd": directory,
        "verify_ready": true,
    }});
    if let Some(account) = &params.account {
        body["input"]["account"] = json!(account);
    }
    // The calling session's own identity, for the task tree; the node
    // verifies it against Relaycast's record of who invoked the spawn.
    if let Some(input) = session_provenance(caller, params) {
        if let Some(object) = body["input"].as_object_mut() {
            object.extend(input);
        }
    }
    let result: Value = http
        .post(
            "/v1/actions/spawn/invoke",
            Some(body),
            idempotency_options(&params.idempotency_key),
        )
        .await
        .map_err(|e| RpcError::from_relaycast(&e))?;
    receipt(&result)
}

/// The `owner` (a session caller's own identity) and `task_id` a spawn's
/// input carries; none for a service caller.
pub(super) fn session_provenance(
    caller: &Caller,
    params: &SpawnInvokeParams,
) -> Option<serde_json::Map<String, Value>> {
    let Caller::Session { orchestrator, .. } = caller else {
        return None;
    };
    let mut input = serde_json::Map::new();
    input.insert(
        "owner".into(),
        crate::relay::spawn::orchestrator::wire(orchestrator),
    );
    if let Some(task_id) = &params.task_id {
        input.insert("task_id".into(), json!(task_id));
    }
    Some(input)
}

pub(super) async fn invocation(
    core: &Core,
    context: &CallContext,
    resolved: Resolved,
    params: SpawnInvocationParams,
) -> Result<SpawnControlInvocation, RpcError> {
    segment(&params.invocation_id)?;
    let workspace = workspace(core)?;
    let caller = caller_in(core, &workspace, resolved, params.caller_name.as_deref())?;
    let call = SpawnCall {
        peer_pid: context.peer_pid,
        connection_id: context.connection_id,
        workspace: &workspace,
        request: SpawnRequest::Status(&params),
    };
    caller
        .admitted(call, invocation_as(core, &caller, &workspace, &params))
        .await
}

async fn invocation_as(
    core: &Core,
    caller: &Caller,
    workspace: &Workspace,
    params: &SpawnInvocationParams,
) -> Result<SpawnControlInvocation, RpcError> {
    let action = match params.action {
        SpawnControlAction::Spawn => "spawn",
        SpawnControlAction::Release => "release",
    };
    let path = format!("/v1/actions/{action}/invocations/{}", params.invocation_id);
    let data: Value = caller
        .http(workspace)?
        .get(&path, None, None)
        .await
        .map_err(|e| RpcError::from_relaycast(&e))?;
    let receipt = receipt(&data)?;
    if receipt.id != params.invocation_id {
        return Err(malformed());
    }
    if action == "spawn" {
        return core
            .store
            .read(|store| local_spawn_identity(receipt, store, workspace));
    }
    Ok(receipt)
}

pub(super) fn local_spawn_identity(
    mut receipt: SpawnControlInvocation,
    store: &Store,
    workspace: &Workspace,
) -> Result<SpawnControlInvocation, RpcError> {
    let mut found = store.registrations.iter().filter(|registration| {
        in_workspace(registration, workspace)
            && registration
                .spawn
                .as_ref()
                .is_some_and(|spawn| spawn.invocation_id == receipt.id)
    });
    if let Some(registration) = found.next() {
        if found.next().is_some() {
            return Err(refused());
        }
        receipt.agent_id = Some(registration.agent_id.clone());
        receipt.name = Some(registration.name.clone());
        receipt.node_id = registration
            .spawn
            .as_ref()
            .map(|spawn| spawn.node_id.clone());
    }
    Ok(receipt)
}
