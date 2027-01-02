//! The bridge methods for what runs on this computer: its sessions and its
//! broker's fleet workers. See `docs/relay-core.md` for the contract.

use crate::relay::agents::suggested_name;
use crate::relay::contract::agents::{
    ExistingRegisterParams, LocalSession, LocalSessions, ManagedLaunchParams,
    ManagedSessionStarted, SessionNode, SessionRegistration, SessionStartedBy,
};
use crate::relay::contract::{answer, method};
use crate::relay::daemon::Core;
use crate::relay::existing_session::enablement::OpenLeaderRequest;
use crate::relay::fleet::{self, Fleet};
use crate::relay::managed_sessions::{ManagedAuthority, ManagedLaunch};
use crate::relay::protocol::RpcError;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::state::Listing;
use crate::relay::store::Target;
use crate::relay::workspace;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

mod details;
mod discovery;
mod surfaces;
pub(crate) use discovery::PresentationSnapshot;

/// Answers `method`, or `None` when this module has no such method, for a
/// caller whose connection is not known (as [`call_from`] with the default
/// context).
pub async fn call(core: &Arc<Core>, method: &str, raw: Value) -> Option<Result<Value, RpcError>> {
    call_from(
        core,
        &crate::relay::daemon::CallContext::default(),
        method,
        raw,
    )
    .await
}

/// [`call`], where `context` says which client asked.
pub async fn call_from(
    core: &Arc<Core>,
    context: &crate::relay::daemon::CallContext,
    method: &str,
    raw: Value,
) -> Option<Result<Value, RpcError>> {
    if let Some(result) =
        crate::relay::spawn::control::call(core, context, method, raw.clone()).await
    {
        return Some(result);
    }
    if let Some(result) = crate::relay::openclaw::relay_tools::call(core, method, raw.clone()).await
    {
        return Some(result);
    }
    match method {
        method::SessionsTitleCapability::NAME => Some(
            answer::<method::SessionsTitleCapability, _>(raw, |params| async move {
                crate::relay::session_titles::validate_identity(
                    &params.source,
                    &params.session_id,
                )?;
                let sessions = core.plugins.sessions.clone();
                tokio::task::spawn_blocking(move || {
                    sessions.title_capability(&params.source, &params.session_id)
                })
                .await
                .map_err(|_| {
                    RpcError::new(
                        crate::relay::protocol::ErrorKind::Internal,
                        "Could not check session title editing.",
                    )
                })
            })
            .await,
        ),
        method::SessionsTitleSet::NAME => Some(
            answer::<method::SessionsTitleSet, _>(raw, |params| async move {
                crate::relay::session_titles::set_native_title(core, params).await
            })
            .await,
        ),
        method::SessionsNavigation::NAME => Some(
            answer::<method::SessionsNavigation, _>(raw, |params| async move {
                Ok(surfaces::focus_plan(core, &params.target).await)
            })
            .await,
        ),
        method::SessionsSurfaces::NAME => Some(
            answer::<method::SessionsSurfaces, _>(raw, |params| async move {
                surfaces::surfaces(core, params).await
            })
            .await,
        ),
        method::SessionsDetails::NAME => Some(
            answer::<method::SessionsDetails, _>(raw, |params| async move {
                Ok(details::details(core, params).await)
            })
            .await,
        ),
        method::SessionsList::NAME => Some(
            answer::<method::SessionsList, _>(raw, |_| async { Ok(sessions_list(core).await) })
                .await,
        ),
        method::SessionsManagedLaunch::NAME => Some(
            answer::<method::SessionsManagedLaunch, _>(raw, |params| async move {
                managed_launch(core, params).await
            })
            .await,
        ),
        method::SessionsExistingRegister::NAME => Some(
            answer::<method::SessionsExistingRegister, _>(raw, |params| async move {
                existing_register(core, params).await
            })
            .await,
        ),
        _ => match crate::relay::spawn::handover::call(core, method, raw.clone()).await {
            Some(answer) => Some(answer),
            None => fleet::call(&this_fleet(core), method, raw).await,
        },
    }
}

/// The signed-in workspace and owner a probe-owned binding is minted for.
async fn binding_authority(core: &Arc<Core>) -> Result<ManagedAuthority, RpcError> {
    core.refresh_workspace().await;
    let workspace_id = core.verified_workspace_id().ok_or_else(|| {
        RpcError::new(
            crate::relay::protocol::ErrorKind::NotSignedIn,
            "A verified Agent Relay workspace is required for managed sessions.",
        )
    })?;
    let owner_id = core
        .agent_owner()
        .map(|owner| owner.user_id)
        .ok_or_else(|| {
            RpcError::new(
                crate::relay::protocol::ErrorKind::NotSignedIn,
                "A signed-in owner is required for managed sessions.",
            )
        })?;
    Ok(ManagedAuthority {
        workspace_id,
        owner_id,
        owner_uid: crate::relay::peer::current_uid(),
    })
}

async fn existing_register(
    core: &Arc<Core>,
    params: ExistingRegisterParams,
) -> Result<ManagedSessionStarted, RpcError> {
    if params.kind != crate::relay::store::SessionKind::GrokOpen {
        return Err(RpcError::invalid_params(
            "Only Grok supports already-open session registration.",
        ));
    }
    let authority = core.open_grok_authority().await?;
    let request = OpenLeaderRequest {
        session_id: params.session_id,
        directory: PathBuf::from(params.directory),
        workspace_id: authority.workspace_id,
        owner_id: authority.owner_id,
        owner_uid: authority.owner_uid,
    };
    let directory = core.plugins.sessions.clone();
    let session = tokio::task::spawn_blocking(move || directory.register_existing(request))
        .await
        .map_err(|_| {
            RpcError::new(
                crate::relay::protocol::ErrorKind::Internal,
                "Already-open session registration did not complete.",
            )
        })?
        .map_err(|message| RpcError::new(crate::relay::protocol::ErrorKind::Refused, message))?;
    {
        let mut snapshot = core
            .session_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snapshot.0 += 1;
        snapshot.1.retain(|row| row.target != session.target);
        snapshot.1.push(session.clone());
    }
    core.hub.invalidated(Listing::Sessions);
    Ok(ManagedSessionStarted {
        target: session.target,
        title: session.title,
        directory: session.directory,
    })
}

async fn managed_launch(
    core: &Arc<Core>,
    params: ManagedLaunchParams,
) -> Result<ManagedSessionStarted, RpcError> {
    if !matches!(
        params.kind,
        crate::relay::store::SessionKind::Grok | crate::relay::store::SessionKind::OpenCode
    ) {
        return Err(RpcError::invalid_params(
            "Only Grok and OpenCode support managed launch.",
        ));
    }
    let launch = ManagedLaunch {
        kind: params.kind,
        executable: PathBuf::from(params.executable),
        directory: PathBuf::from(params.directory),
        session_id: params.session_id,
        authority: binding_authority(core).await?,
    };
    let directory = core.plugins.sessions.clone();
    let session = tokio::task::spawn_blocking(move || directory.launch_managed(launch))
        .await
        .map_err(|_| {
            RpcError::new(
                crate::relay::protocol::ErrorKind::Internal,
                "Managed provider launch did not complete.",
            )
        })?
        .map_err(|message| RpcError::new(crate::relay::protocol::ErrorKind::Refused, message))?;
    {
        let mut snapshot = core
            .session_snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        snapshot.0 += 1;
        snapshot.1.retain(|row| row.target != session.target);
        snapshot.1.push(session.clone());
    }
    core.hub.invalidated(Listing::Sessions);
    Ok(ManagedSessionStarted {
        target: session.target,
        title: session.title,
        directory: session.directory,
    })
}

/// The fleet of this computer's relay home (`$AGENT_RELAY_HOME`, default
/// `~/.agentworkforce/relay`).
pub fn this_fleet(core: &Core) -> Fleet {
    let config = core.config();
    let env = |key: &str| config.env.get(key).cloned();
    Fleet::new(workspace::relay_home(&env, &config.home))
}

/// Every session discovery last found, plus every registered session it
/// did not (shown offline), each with its registration. Answered from the
/// last discovery pass; a request never starts one.
pub async fn sessions_list(core: &Arc<Core>) -> LocalSessions {
    cached_sessions_list(core).await
}

/// The sessions the last discovery pass found; a call never starts one.
pub fn discovered_sessions(core: &Core) -> Vec<DiscoveredSession> {
    core.session_snapshot
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .1
        .clone()
}

/// Whether a listed session of `target` runs on this computer, so its folder
/// and records are this computer's. A status report does not show that.
fn runs_here(target: &Target) -> bool {
    use crate::relay::sessions::SessionPartition;
    target.kind != crate::relay::store::SessionKind::ClaudeCloud
        && SessionPartition::for_target(target) != SessionPartition::Reports
        && !crate::relay::people::roster_metadata::REMOTE_SESSION_KINDS
            .contains(&target.kind.source())
}

/// This computer's node in the workspace it is connected to.
fn this_node(core: &Core) -> Option<SessionNode> {
    let workspace = core.workspace()?;
    let node = crate::relay::spawn::node::enrolled_node(
        &core.config.app_data_dir,
        &workspace.base_url,
        &workspace.key,
    )?;
    Some(SessionNode {
        id: node.node_id,
        name: node.node_name,
    })
}

/// Present completed discovery and unexpired presence without provider I/O.
async fn cached_sessions_list(core: &Arc<Core>) -> LocalSessions {
    let harness = core.harness_work();
    let store = core.store.snapshot();
    let questions = crate::relay::question::pending_for_status(&store);
    // Read before the rows: once it is false, they hold the whole first pass,
    // but for a provider still not done at its time limit.
    let discovering = core
        .session_snapshot
        .discovering
        .load(std::sync::atomic::Ordering::SeqCst);
    let (found, work, ended) = {
        let snapshot = core
            .session_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let work = core
            .session_snapshot
            .work
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_with_questions(&harness, &questions);
        let ended = core.session_snapshot.ended();
        (snapshot.1.clone(), work, ended)
    };
    // Runtime checks belong to background discovery, not an RPC read. If
    // discovery stalls, an expired snapshot must not promise a waiting route.
    let present = core
        .runtime_presence
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|(at, _)| at.elapsed() <= std::time::Duration::from_secs(60))
        .map(|(_, targets)| targets.clone())
        .unwrap_or_default();
    let status = core.status();
    let machine_prefix = core.machine_prefix.clone();
    let stalls = core.inbox_stalls();
    let projects = core
        .project_names
        .list(
            found
                .iter()
                .filter_map(|session| session.directory.as_deref()),
        )
        .await;
    let facts = core
        .session_snapshot
        .facts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let node = this_node(core);
    let row = |session: &DiscoveredSession, discovered: bool| {
        let facts = facts.get(&session.target).cloned().unwrap_or_default();
        // A report supplies a dated claim, never local process evidence, and
        // some providers list recent sessions that no longer run.
        let running = discovered
            && (session.live
                || present.contains(&session.target)
                || !ended.contains(&session.target))
            && crate::relay::sessions::SessionPartition::for_target(&session.target)
                != crate::relay::sessions::SessionPartition::Reports;
        let registered = store.registration_for(&session.target);
        let started_by = SessionStartedBy {
            session: facts.parent,
            agent: registered
                .and_then(|r| r.spawn.as_ref())
                .and_then(crate::relay::spawn::ledger::spawned_by),
        };
        let registration = registered.map(|r| SessionRegistration {
            name: r.name.clone(),
            alias: r.alias_name().map(str::to_owned),
            address: r.current_address(&machine_prefix),
            added_by_session: r.added_by_session == Some(true),
            push: crate::relay::agents::agent_push(&status.push, r),
            spawn: core.session_spawn(r),
            inbox_stall: stalls.get(&r.name).cloned(),
        });
        LocalSession {
            target: session.target.clone(),
            title: session.title.clone(),
            project: session
                .directory
                .as_ref()
                .and_then(|directory| projects.get(directory).cloned().flatten()),
            directory: session.directory.clone(),
            live: session.live,
            delivery_wait: (registration.is_some()
                && !session.live
                && present.contains(&session.target)
                && session.target.kind == crate::relay::store::SessionKind::Codex)
                .then(|| {
                    "Registered; waiting for a verified turn hook or desktop owner.".to_string()
                }),
            work_status: if discovered {
                work.get(&session.target).copied()
            } else {
                None
            },
            running: Some(running),
            holder: session.holder,
            updated_at_ms: session.updated_at_ms,
            created_at_ms: facts.created_at_ms,
            git: facts.git,
            node: node.clone().filter(|_| runs_here(&session.target)),
            links: facts.links,
            model: facts.model,
            started_by: (started_by != SessionStartedBy::default()).then_some(started_by),
            host: session
                .host
                .clone()
                .or_else(|| crate::relay::conductor::host(session.directory.as_deref())),
            registration,
            suggested_name: suggested_name(session),
        }
    };
    // A session archived while on the relay is gone: it is not listed while
    // its agent's removal is pending, so it never shows as on the relay.
    let archived: Vec<&Target> = store
        .registrations
        .iter()
        .filter(|r| r.archived_at.is_some())
        .map(|r| &r.target)
        .collect();
    let now = crate::relay::state::now_ms();
    let mut rows: Vec<LocalSession> = found
        .iter()
        .filter(|session| !archived.contains(&&session.target))
        .filter(|session| {
            use crate::relay::sessions::SessionPartition;
            SessionPartition::for_target(&session.target) != SessionPartition::Reports
                || session
                    .updated_at_ms
                    .is_some_and(|at| crate::relay::harness::reports::fresh(at, now))
        })
        .map(|session| row(session, true))
        .collect();
    // Only Devin sessions are hidden this way (automation sessions), so the
    // directory is asked only when a Devin registration was not found, and
    // only its Devin answers count. A failed read hides those registrations
    // rather than showing them.
    let devin = |target: &Target| target.kind == crate::relay::store::SessionKind::Devin;
    let hidden: std::collections::HashSet<Target> =
        if store.registrations.iter().any(|registration| {
            devin(&registration.target)
                && !found
                    .iter()
                    .any(|session| session.target == registration.target)
        }) {
            let sessions = core.plugins.sessions.clone();
            match tokio::task::spawn_blocking(move || sessions.hidden_sessions()).await {
                Ok(hidden) => hidden.into_iter().filter(|target| devin(target)).collect(),
                Err(_) => store
                    .registrations
                    .iter()
                    .map(|registration| registration.target.clone())
                    .filter(|target| devin(target))
                    .collect(),
            }
        } else {
            Default::default()
        };
    for registration in &store.registrations {
        if hidden.contains(&registration.target)
            || core
                .plugins
                .sessions
                .presentation_hides(&registration.target)
            || registration.archived_at.is_some()
            || found.iter().any(|s| s.target == registration.target)
        {
            continue;
        }
        rows.push(row(
            &DiscoveredSession {
                target: registration.target.clone(),
                title: registration.title.clone(),
                directory: None,
                updated_at_ms: None,
                host: None,
                live: false,
                // Registered but not found: no process holds it.
                holder: None,
            },
            false,
        ));
    }
    LocalSessions {
        sessions: rows,
        discovering,
    }
}

/// Tells clients when the sessions on this computer (with their
/// registrations) or the fleet's workers change, for the daemon's life.
pub fn watch(core: Arc<Core>) -> impl std::future::Future<Output = ()> {
    // Set here, not when the task first runs: a client may ask before it does.
    core.session_snapshot
        .discovering
        .store(true, std::sync::atomic::Ordering::SeqCst);
    discovery::watch(core)
}

/// What of `sessions.list` a client shows changing: everything but when a
/// session last wrote its state, and push state, which has its own
/// `status` events.
fn sessions_shape(listing: &Value) -> Value {
    let mut listing = listing.clone();
    for row in listing["sessions"].as_array_mut().into_iter().flatten() {
        if let Some(row) = row.as_object_mut() {
            row.remove("updated_at_ms");
        }
        if let Some(work) = row["work_status"].as_object_mut() {
            work.remove("observed_at_ms");
        }
        if let Some(registration) = row["registration"].as_object_mut() {
            registration.remove("push");
        }
    }
    listing
}

/// How often sessions and the fleet are compared.
const WATCH_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// What of a fleet listing a client shows changing: brokers, their errors,
/// and each worker's identity, state, generation and queue (not its
/// last-activity time, which moves on every read).
fn fleet_shape(listing: &Value) -> Value {
    let brokers = listing["brokers"].as_array().cloned().unwrap_or_default();
    Value::Array(
        brokers
            .iter()
            .map(|broker| {
                let workers: Vec<Value> = broker["workers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|w| json!([w["id"], w["state"], w["generation"], w["pending_messages"]]))
                    .collect();
                json!([
                    broker["node_id"],
                    broker["name"],
                    broker["workspace_id"],
                    broker["error"],
                    workers
                ])
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // Review: a session's write time and push state are not changes a
    // listing is re-fetched for; a registration is.
    #[test]
    fn the_sessions_shape_ignores_volatile_fields() {
        let row = |at: i64, push: &str, name: Option<&str>| {
            json!({"sessions": [{"target": {"kind": "codex", "id": "x"}, "live": true, "updated_at_ms": at,
                "registration": name.map(|n| json!({"name": n, "push": {"state": push}}))}]})
        };
        assert_eq!(
            sessions_shape(&row(1, "live", Some("a"))),
            sessions_shape(&row(2, "waiting", Some("a")))
        );
        assert_ne!(
            sessions_shape(&row(1, "live", Some("a"))),
            sessions_shape(&row(1, "live", None))
        );
    }

    #[test]
    fn the_fleet_shape_ignores_activity_times_but_not_brokers() {
        let listing = |at: i64, name: &str| {
            json!({"brokers": [{"node_id": "n", "name": name, "workers": [
                {"id": "n|w", "state": "idle", "generation": "1", "pending_messages": 0, "last_activity_ms": at}]}]})
        };
        assert_eq!(
            fleet_shape(&listing(1, "mac")),
            fleet_shape(&listing(9, "mac"))
        );
        assert_ne!(
            fleet_shape(&listing(1, "mac")),
            fleet_shape(&listing(1, "mini"))
        );
    }
}
