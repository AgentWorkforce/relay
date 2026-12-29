//! Fixed native Relaycast operations authenticated inside the same-user core.
//! This is deliberately not an HTTP proxy: callers supply no URL, token, headers or output schema.
use crate::relay::contract::spawn_control::*;
use crate::relay::contract::{answer, method};
use crate::relay::daemon::{
    CallContext, ConnectionCaller, Core, ExternalCaller, SpawnCall, SpawnCallers, SpawnRequest,
};
use crate::relay::diagnostic_http::HttpClient;
use crate::relay::protocol::{ErrorKind, RefusalReason, RpcError};
use crate::relay::sdk_gaps;
use crate::relay::store::{Registration, Store};
use crate::relay::workspace::{KeyKind, Secret, Workspace};
use relaycast::RequestOptions;
use serde_json::{json, Value};
use std::sync::Arc;
mod claims;

pub(crate) async fn call(
    core: &Arc<Core>,
    context: &CallContext,
    name: &str,
    raw: Value,
) -> Option<Result<Value, RpcError>> {
    match name {
        method::SpawnTargets::NAME => Some(
            answer::<method::SpawnTargets, _>(raw, |_| async {
                let workspace = workspace(core)?;
                let mut listed = targets(workspace.kind(), &workspace_http(&workspace)?).await?;
                with_own_accounts(core, &workspace, &mut listed).await;
                Ok(listed)
            })
            .await,
        ),
        method::SpawnInvoke::NAME => Some(match resolve(core, context, &raw) {
            Ok(resolved) => {
                answer::<method::SpawnInvoke, _>(raw, |params| async {
                    invoke(core, context, resolved, params).await
                })
                .await
            }
            Err(error) => Err(error),
        }),
        method::SpawnInvocation::NAME => Some(match resolve(core, context, &raw) {
            Ok(resolved) => {
                answer::<method::SpawnInvocation, _>(raw, |params| async {
                    invocation(core, context, resolved, params).await
                })
                .await
            }
            Err(error) => Err(error),
        }),
        method::SpawnRelease::NAME => Some(match resolve(core, context, &raw) {
            Ok(resolved) => {
                answer::<method::SpawnRelease, _>(raw, |params| async {
                    release(core, context, resolved, params).await
                })
                .await
            }
            Err(error) => Err(error),
        }),
        method::SpawnClaimRetry::NAME => Some(
            answer::<method::SpawnClaimRetry, _>(raw, |_| async {
                core.retry_spawn_claim();
                Ok(crate::relay::contract::Done {})
            })
            .await,
        ),
        _ => None,
    }
}

/// A params object that still carries a caller credential. Service callers
/// authenticate their bridge connection instead (`spawn_callers.challenge`).
fn legacy_credential() -> RpcError {
    RpcError::new(ErrorKind::Refused, "legacy_credential_refused")
}
/// A call that names no session caller on a connection bound to no service
/// caller, or whose connection stopped being a session's before it ran.
fn unbound() -> RpcError {
    RpcError::refused_because(RefusalReason::ServiceUnknown, "caller_unbound")
}
fn invalid() -> RpcError {
    RpcError::invalid_params("Native spawn input is invalid.")
}
fn refused() -> RpcError {
    RpcError::new(
        ErrorKind::Refused,
        "The exact active local spawn identity is required.",
    )
}
fn not_owner() -> RpcError {
    RpcError::refused_because(
        RefusalReason::NotOwner,
        "This caller did not start that agent.",
    )
}
fn outside_scope() -> RpcError {
    RpcError::refused_because(
        RefusalReason::OutsideScope,
        "That harness or folder is outside this caller's limits.",
    )
}
fn malformed() -> RpcError {
    RpcError::new(
        ErrorKind::Internal,
        "Agent Relay returned an unreadable native spawn result.",
    )
}

fn segment(value: &str) -> Result<(), RpcError> {
    if value.is_empty()
        || value.len() > 200
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
    {
        return Err(invalid());
    }
    Ok(())
}

fn key(value: &str) -> Result<(), RpcError> {
    segment(value)?;
    if value.len() < 16 {
        return Err(invalid());
    }
    Ok(())
}

fn active(registration: &Registration, workspace: &Workspace) -> bool {
    registration.archived_at.is_none()
        && registration.missing_since.is_none()
        && in_workspace(registration, workspace)
}

/// Whether `registration` belongs to `workspace`, running or not. A spawned
/// worker that crashed or ended keeps its registration and name until it
/// is released, so its exact identity must stay readable and releasable.
fn in_workspace(registration: &Registration, workspace: &Workspace) -> bool {
    registration.base_url == workspace.base_url
        && registration.workspace_key.as_ref() == Some(&workspace.key)
}

fn caller_token(store: &Store, workspace: &Workspace, name: &str) -> Result<Secret, RpcError> {
    segment(name)?;
    if !store
        .registrations
        .iter()
        .any(|r| r.name == name && active(r, workspace))
    {
        return Err(refused());
    }
    store
        .tokens
        .get(name)
        .filter(|token| !token.expose().is_empty())
        .cloned()
        .ok_or_else(refused)
}

fn workspace(core: &Core) -> Result<Workspace, RpcError> {
    core.workspace().ok_or_else(|| {
        RpcError::new(
            ErrorKind::NotSignedIn,
            "An active Agent Relay workspace is required.",
        )
    })
}
fn workspace_http(workspace: &Workspace) -> Result<HttpClient, RpcError> {
    sdk_gaps::workspace_http(workspace)
        .map_err(|e| RpcError::from_relaycast_for(workspace.kind(), &e))
}

/// How a `spawn.*` call's bridge connection resolved, before its params
/// were read.
enum Resolved {
    /// Not a service caller connection: the session path, unchanged. The
    /// plugin, when there is one, to ask again before the side effect.
    Session {
        recheck: Option<Arc<dyn SpawnCallers>>,
    },
    External {
        caller: ExternalCaller,
        plugin: Arc<dyn SpawnCallers>,
    },
}

/// Resolves a `spawn.*` call from `context` and the raw params, once and
/// before they are read: a params value that is neither an object nor
/// absent is invalid; a `caller_secret` key is a legacy credential on any
/// connection; a call without a `connection_id` (the core's own) or without
/// the plugin takes the session path; otherwise the plugin says. A bound
/// connection may not name a session caller (`caller_name`), and a session
/// call must.
fn resolve(core: &Core, context: &CallContext, raw: &Value) -> Result<Resolved, RpcError> {
    let empty = serde_json::Map::new();
    let object = match raw {
        Value::Null => &empty,
        Value::Object(object) => object,
        _ => {
            return Err(RpcError::invalid_params(
                "The parameters do not match this method.",
            ))
        }
    };
    if object.contains_key("caller_secret") {
        return Err(legacy_credential());
    }
    let named = object.contains_key("caller_name");
    let plugin = core.plugins.spawn_callers.clone();
    let resolution = match (&plugin, context.connection_id) {
        (Some(plugin), Some(_)) => plugin.connection(context),
        _ => ConnectionCaller::NotExternal,
    };
    match resolution {
        ConnectionCaller::NotExternal if named => Ok(Resolved::Session {
            recheck: plugin.filter(|_| context.connection_id.is_some()),
        }),
        ConnectionCaller::NotExternal => Err(unbound()),
        ConnectionCaller::Bound(_) if named => Err(legacy_credential()),
        ConnectionCaller::Bound(caller) => {
            if caller.token.expose().is_empty() || segment(&caller.agent_id).is_err() {
                return Err(refused());
            }
            let plugin = plugin.unwrap_or_else(|| unreachable!("only a plugin binds"));
            Ok(Resolved::External { caller, plugin })
        }
        ConnectionCaller::Refused(error) => Err(error),
    }
}

/// Who calls a native spawn control: a session registration, named alone,
/// or the service caller its connection is bound to.
enum Caller {
    Session {
        agent_id: String,
        token: Secret,
        recheck: Option<Arc<dyn SpawnCallers>>,
        /// The session's own identity, from the registration this core
        /// authenticated it by: sent as the spawn's `owner`.
        orchestrator: crate::relay::store::SpawnOrchestrator,
    },
    External {
        caller: ExternalCaller,
        plugin: Arc<dyn SpawnCallers>,
    },
}

impl Caller {
    fn agent_id(&self) -> &str {
        match self {
            Caller::Session { agent_id, .. } => agent_id,
            Caller::External { caller, .. } => &caller.agent_id,
        }
    }

    fn http(&self, workspace: &Workspace) -> Result<HttpClient, RpcError> {
        let token = match self {
            Caller::Session { token, .. } => token,
            Caller::External { caller, .. } => &caller.token,
        };
        sdk_gaps::http(&workspace.base_url, token).map_err(|e| RpcError::from_relaycast(&e))
    }

    fn external(&self) -> Option<&ExternalCaller> {
        match self {
            Caller::Session { .. } => None,
            Caller::External { caller, .. } => Some(caller),
        }
    }

    /// Runs `run` as `call`: a session caller's directly, once its
    /// connection is still not a service caller's; an external caller's only
    /// once the plugin admits it, and its receipt only once the plugin
    /// recorded it. A success the plugin could not record is answered with
    /// the plugin's error, so no receipt goes out that the plugin does not
    /// hold; the same request again recovers it (see
    /// [`SpawnCallers::record`]).
    async fn admitted<F>(
        &self,
        call: SpawnCall<'_>,
        run: F,
    ) -> Result<SpawnControlInvocation, RpcError>
    where
        F: std::future::Future<Output = Result<SpawnControlInvocation, RpcError>>,
    {
        let (caller, plugin) = match self {
            Caller::Session { recheck, .. } => {
                if let Some(plugin) = recheck {
                    let context = CallContext {
                        peer_pid: call.peer_pid,
                        connection_id: call.connection_id,
                    };
                    if !matches!(plugin.connection(&context), ConnectionCaller::NotExternal) {
                        return Err(unbound());
                    }
                }
                return run.await;
            }
            Caller::External { caller, plugin } => (caller, plugin),
        };
        let permit = plugin.admit(caller, &call)?;
        let outcome = run.await;
        match (plugin.record(permit, &outcome), outcome) {
            (Err(error), Ok(_)) => Err(error),
            (_, outcome) => outcome,
        }
    }
}

/// The caller a resolved call acts as: a bound service caller, or the
/// session registration `name` names, exactly as before the plugin existed
/// (an active registration in `workspace` and its token).
fn caller_in(
    core: &Core,
    workspace: &Workspace,
    resolved: Resolved,
    name: Option<&str>,
) -> Result<Caller, RpcError> {
    let recheck = match resolved {
        Resolved::External { caller, plugin } => return Ok(Caller::External { caller, plugin }),
        Resolved::Session { recheck } => recheck,
    };
    let name = name.ok_or_else(unbound)?;
    let (agent_id, token, orchestrator) = core.store.read(|store| {
        let token = caller_token(store, workspace, name)?;
        let registration = store
            .registrations
            .iter()
            .find(|r| r.name == name && active(r, workspace))
            .ok_or_else(refused)?;
        let orchestrator =
            crate::relay::spawn::orchestrator::of_session(registration, &core.machine_prefix);
        Ok::<_, RpcError>((registration.agent_id.clone(), token, orchestrator))
    })?;
    Ok(Caller::Session {
        agent_id,
        token,
        recheck,
        orchestrator,
    })
}

fn scoped_harness(caller: &ExternalCaller, harness: &str) -> Result<(), RpcError> {
    if let Some(harnesses) = &caller.harnesses {
        if !harnesses.iter().any(|allowed| allowed == harness) {
            return Err(outside_scope());
        }
    }
    Ok(())
}

/// The directory an external caller may launch in. Restricted paths are
/// resolved once and the resolved path is the one sent to Relaycast, so a
/// caller cannot swap an allowed symlink while the request is in flight.
fn scoped_directory(
    caller: &ExternalCaller,
    directory: &str,
) -> Result<std::path::PathBuf, RpcError> {
    let Some(roots) = &caller.directory_roots else {
        return Ok(directory.into());
    };
    let directory = std::fs::canonicalize(directory).map_err(|_| outside_scope())?;
    let allowed = roots
        .iter()
        .any(|root| std::fs::canonicalize(root).is_ok_and(|root| directory.starts_with(root)));
    allowed.then_some(directory).ok_or_else(outside_scope)
}

fn field(value: &Value, name: &str) -> Result<String, RpcError> {
    let value = value[name].as_str().ok_or_else(malformed)?;
    segment(value).map_err(|_| malformed())?;
    Ok(value.to_string())
}

fn target(value: &Value) -> Result<SpawnControlTarget, RpcError> {
    let count = |name| value[name].as_u64().ok_or_else(malformed);
    let capabilities = value["capabilities"]
        .as_array()
        .ok_or_else(malformed)?
        .iter()
        .filter_map(|v| v.as_str().or_else(|| v["name"].as_str()))
        .filter(|v| {
            // The account marker too: a caller checks it before naming one.
            *v == super::wire::ACCOUNT_CAPABILITY
                || v.strip_prefix("spawn:")
                    .and_then(crate::relay::harness::HarnessId::from_name)
                    .is_some()
        })
        .map(str::to_string)
        .collect();
    let accounts = advertised_accounts(value);
    let reserved = value
        .get("reserved_agents")
        .map(Value::as_u64)
        .unwrap_or(Some(0));
    Ok(SpawnControlTarget {
        id: field(value, "id")?,
        name: field(value, "name")?,
        live: value["live"] == true,
        handlers_live: value["handlers_live"] == true,
        stale: value["live"] != true || value["active_agents_stale"] == true || reserved.is_none(),
        capabilities,
        active_agents: count("active_agents")?,
        reserved_agents: reserved.unwrap_or(0),
        max_agents: count("max_agents")?,
        accounts,
    })
}

/// The longest account path or label read from a listing.
const MAX_ACCOUNT_TEXT: usize = 4096;

/// The logins each `spawn:<harness>` capability lists in
/// `metadata.configured.accounts`. Read leniently: an entry that is not a
/// bare folder name (`.claude-work`, never a path) with a label is left
/// out, never the whole target.
fn advertised_accounts(value: &Value) -> Vec<SpawnControlAccount> {
    let Some(capabilities) = value["capabilities"].as_array() else {
        return Vec::new();
    };
    capabilities
        .iter()
        .filter_map(|capability| {
            let harness = capability["name"]
                .as_str()?
                .strip_prefix("spawn:")
                .and_then(crate::relay::harness::HarnessId::from_name)?;
            let listed = capability["metadata"]["configured"]["accounts"].as_array()?;
            Some(listed.iter().filter_map(move |account| {
                let path = account["path"].as_str()?;
                let label = account["label"].as_str()?;
                let valid = |text: &str| {
                    !text.is_empty() && text.len() <= MAX_ACCOUNT_TEXT && !text.contains('\0')
                };
                (valid(label) && super::account::bare_name(path)).then(|| SpawnControlAccount {
                    harness: harness.name().to_string(),
                    path: path.to_string(),
                    label: label.to_string(),
                    default: account["default"] == true,
                })
            }))
        })
        .flatten()
        .collect()
}

/// This computer's own node lists the logins this core offers now, from
/// its own folders, whatever the listing carried: the only node a native
/// spawn may target (`invoke`), and the one whose folders are known here.
/// Read off the async workers and bounded (`account::Lookups`): a watched
/// folder on a volume that stalls keeps the listing's own entries instead.
async fn with_own_accounts(core: &Arc<Core>, workspace: &Workspace, listed: &mut SpawnTargets) {
    let own = super::node::enrolled_name(
        &core.config.app_data_dir,
        &workspace.base_url,
        &core.own_spawn_node_name(),
    );
    for target in listed.targets.iter_mut().filter(|t| t.name == own) {
        let (core, capabilities) = (core.clone(), target.capabilities.clone());
        let read = super::account::Lookups::shared()
            .run(
                "spawn.targets".into(),
                super::account::LOOKUP_TIMEOUT,
                move || own_accounts(&core, &capabilities),
            )
            .await;
        if let Ok(accounts) = read {
            target.accounts = accounts;
        }
    }
}

/// The logins offered for each harness in `capabilities` (`spawn:<harness>`):
/// only those an agent can be started under (`account::offered`).
fn own_accounts(core: &Core, capabilities: &[String]) -> Vec<SpawnControlAccount> {
    capabilities
        .iter()
        .filter_map(|capability| {
            capability
                .strip_prefix("spawn:")
                .and_then(crate::relay::harness::HarnessId::from_name)
        })
        .flat_map(|harness| {
            super::account::offered(
                core.plugins.spawner.as_ref(),
                harness,
                crate::relay::paths::home().ok().as_deref(),
            )
            .into_iter()
            .map(move |account| SpawnControlAccount {
                harness: harness.name().to_string(),
                path: account.path.to_string_lossy().into_owned(),
                label: account.label,
                default: account.default,
            })
        })
        .collect()
}
/// The live spawn targets, listed with a workspace credential of `kind`.
async fn targets(kind: KeyKind, http: &HttpClient) -> Result<SpawnTargets, RpcError> {
    let data: Value = http
        .get(
            "/v1/nodes",
            Some(&[("status", "online"), ("limit", "100")]),
            None,
        )
        .await
        .map_err(|e| RpcError::from_relaycast_for(kind, &e))?;
    Ok(SpawnTargets {
        targets: data
            .as_array()
            .ok_or_else(malformed)?
            .iter()
            .map(target)
            .collect::<Result<_, _>>()?,
    })
}

fn receipt(data: &Value) -> Result<SpawnControlInvocation, RpcError> {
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
fn error_code(data: &Value) -> Option<String> {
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

async fn invoke(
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
    let own = super::node::enrolled_name(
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
        if !super::account::valid_request(account) {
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
        .is_some_and(|id| !super::orchestrator::valid_task_id(id))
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
        scoped_harness(external, &params.harness)?;
        // Relaycast's strict spawn contract takes no other input fields, so
        // a task here could not reach the node: refused, never dropped.
        if params.task_id.is_some() {
            return Err(invalid());
        }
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
        let options = || {
            Some(RequestOptions::with_idempotency_key(
                params.idempotency_key.clone(),
            ))
        };
        let directory = match scoped_directory(external, &params.directory) {
            Ok(directory) => directory,
            Err(scope_error) => {
                let replay: relaycast::Result<Value> = http
                    .post(
                        "/v1/actions/spawn/replay",
                        Some(json!({"logical_request": logical})),
                        options(),
                    )
                    .await;
                return match replay {
                    Ok(result) => strict_spawn_receipt(&result),
                    Err(error) if error.is_not_found() => Err(scope_error),
                    Err(error) => Err(RpcError::from_relaycast(&error)),
                };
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
            .post("/v1/actions/spawn/strict-invoke", Some(body), options())
            .await
            .map_err(|error| RpcError::from_relaycast(&error))?;
        return strict_spawn_receipt(&result);
    }

    // Session calls retain their local workspace target preflight.
    {
        let workspace_client = workspace_http(workspace)?;
        let listed = targets(workspace.kind(), &workspace_client).await?;
        if !listed.targets.iter().any(|t| {
            t.id == params.node_id
                && t.name == params.node_name
                && t.live
                && t.handlers_live
                && !t.stale
                && t.capabilities.contains(&harness.capability())
        }) {
            return Err(refused());
        }
    }
    let directory = params.directory.as_str();
    let mut body = json!({"input": {"name": params.name, "cli": params.harness, "task": params.task, "target_node": params.node_name, "worker_cwd": directory, "verify_ready": true}});
    if let Some(account) = &params.account {
        body["input"]["account"] = json!(account);
    }
    // The calling session's own identity, for the task tree; the node
    // verifies it against Relaycast's record of who invoked the spawn.
    if let Some(input) = session_provenance(caller, params) {
        body["input"]
            .as_object_mut()
            .expect("the input is an object")
            .extend(input);
    }
    let result: Value = http
        .post(
            "/v1/actions/spawn/invoke",
            Some(body),
            Some(RequestOptions::with_idempotency_key(
                params.idempotency_key.clone(),
            )),
        )
        .await
        .map_err(|e| RpcError::from_relaycast(&e))?;
    receipt(&result)
}

/// The `owner` (a session caller's own identity) and `task_id` a spawn's
/// input carries; none for a service caller.
fn session_provenance(
    caller: &Caller,
    params: &SpawnInvokeParams,
) -> Option<serde_json::Map<String, Value>> {
    let Caller::Session { orchestrator, .. } = caller else {
        return None;
    };
    let mut input = serde_json::Map::new();
    input.insert("owner".into(), super::orchestrator::wire(orchestrator));
    if let Some(task_id) = &params.task_id {
        input.insert("task_id".into(), json!(task_id));
    }
    Some(input)
}

async fn invocation(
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

fn local_spawn_identity(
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

/// Whether the worker to release is exactly one this computer saved, in
/// `workspace`; whether it still runs does not matter.
fn release_target(store: &Store, workspace: &Workspace, params: &SpawnReleaseParams) -> bool {
    release_targets(store, workspace, params).next().is_some()
}

/// [`release_target`], narrowed to a worker whose recorded requester or
/// launcher (as Relaycast reported it, never the caller's word) is
/// `requester_id`. Only
/// external callers that may release just their own agents are held to it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ReleaseOwnership {
    Owned,
    Other,
    Unknown(String),
}

fn release_target_ownership(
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

async fn release(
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
            Some(RequestOptions::with_idempotency_key(
                params.idempotency_key.clone(),
            )),
        )
        .await
        .map_err(|e| RpcError::from_relaycast(&e))?;
    receipt(&data)
}

#[cfg(test)]
mod tests;
