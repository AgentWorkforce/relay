//! Spawn target listing and advertised account projection for native spawn control.
use super::{malformed, segment};
use crate::relay::contract::spawn_control::{
    SpawnControlAccount, SpawnControlTarget, SpawnTargets,
};
use crate::relay::daemon::Core;
use crate::relay::diagnostic_http::HttpClient;
use crate::relay::protocol::RpcError;
use crate::relay::workspace::{KeyKind, Workspace};
use serde_json::Value;
use std::sync::Arc;

/// The longest account path or label read from a listing.
const MAX_ACCOUNT_TEXT: usize = 4096;

fn field(value: &Value, name: &str) -> Result<String, RpcError> {
    let value = value[name].as_str().ok_or_else(malformed)?;
    segment(value).map_err(|_| malformed())?;
    Ok(value.to_string())
}

pub(super) fn target(value: &Value) -> Result<SpawnControlTarget, RpcError> {
    let count = |name| value[name].as_u64().ok_or_else(malformed);
    let capabilities = value["capabilities"]
        .as_array()
        .ok_or_else(malformed)?
        .iter()
        .filter_map(|v| v.as_str().or_else(|| v["name"].as_str()))
        .filter(|v| {
            // The account marker too: a caller checks it before naming one.
            *v == crate::relay::spawn::wire::ACCOUNT_CAPABILITY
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
                (valid(label) && crate::relay::spawn::account::bare_name(path)).then(|| {
                    SpawnControlAccount {
                        harness: harness.name().to_string(),
                        path: path.to_string(),
                        label: label.to_string(),
                        default: account["default"] == true,
                    }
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
pub(super) async fn with_own_accounts(
    core: &Arc<Core>,
    workspace: &Workspace,
    listed: &mut SpawnTargets,
) {
    let own = crate::relay::spawn::node::enrolled_name(
        &core.config.app_data_dir,
        &workspace.base_url,
        &core.own_spawn_node_name(),
    );
    for target in listed.targets.iter_mut().filter(|t| t.name == own) {
        let (core, capabilities) = (core.clone(), target.capabilities.clone());
        let read = crate::relay::spawn::account::Lookups::shared()
            .run(
                "spawn.targets".into(),
                crate::relay::spawn::account::LOOKUP_TIMEOUT,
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
            crate::relay::spawn::account::offered(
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
pub(super) async fn targets(kind: KeyKind, http: &HttpClient) -> Result<SpawnTargets, RpcError> {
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
