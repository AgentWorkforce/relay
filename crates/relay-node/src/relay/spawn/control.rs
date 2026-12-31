//! Fixed native Relaycast operations authenticated inside the same-user core.
//! This is deliberately not an HTTP proxy: callers supply no URL, token, headers or output schema.
use crate::relay::contract::spawn_control::*;
use crate::relay::contract::{answer, method};
#[cfg(test)]
use crate::relay::daemon::SpawnRequest;
use crate::relay::daemon::{
    CallContext, ConnectionCaller, Core, ExternalCaller, SpawnCall, SpawnCallers,
};
use crate::relay::diagnostic_http::HttpClient;
use crate::relay::protocol::{ErrorKind, RefusalReason, RpcError};
use crate::relay::sdk_gaps;
use crate::relay::store::{Registration, Store};
use crate::relay::workspace::{Secret, Workspace};
use serde_json::{json, Value};
use std::sync::Arc;

mod actions;
mod claims;
mod release;
mod targets;

#[cfg(test)]
use crate::relay::workspace::KeyKind;
use actions::{invocation, invoke};
#[cfg(test)]
use actions::{local_spawn_identity, session_provenance};
use release::release;
#[cfg(test)]
use release::{release_target, release_target_ownership, ReleaseOwnership};
#[cfg(test)]
use targets::target;
use targets::{targets, with_own_accounts};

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
            let Some(plugin) = plugin else {
                return Err(unbound());
            };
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

#[cfg(test)]
mod tests;
