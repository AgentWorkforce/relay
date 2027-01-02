//! Restore an existing Desktop registration's Relaycast owner from the owner
//! captured when this Desktop registered the immutable agent ID.
//!
//! Only the registered agent is recovered. Desktop syncs that one to Cloud
//! (`link_address`), whatever a rename shows. An alias made while the owner
//! was missing keeps its own metadata.

use crate::relay::cloud_session::{AgentOwner, CloudAccount};
use crate::relay::daemon::Core;
use crate::relay::node_credential::rejects_credential;
use crate::relay::sdk_gaps;
use crate::relay::state::{Level, Verification};
use crate::relay::store::{Registration, Store, Target};
use crate::relay::workspace::{Secret, Workspace};
use relaycast::RelayError;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

/// How one attempt ended.
enum Recovery {
    /// Relaycast names the registered owner after this attempt.
    Recovered,
    /// Nothing to recover, or Relaycast refused: another try with the same
    /// registration and account changes nothing. A sign-in or a reopened
    /// chat starts a new attempt.
    Settled,
    /// Nothing was decided: signed out, unverified, paused or out of reach.
    Pending,
}

/// A stale pass must leave the current, still recoverable row queued for a
/// fresh attempt. A removed or unprovable row has no retry to preserve.
#[derive(PartialEq, Eq)]
enum Candidate {
    Ready(AgentOwner, Secret, Target),
    Changed,
    Settled,
}

fn candidate_for(
    store: &Store,
    snapshot: &Registration,
    account: &CloudAccount,
    workspace: &Workspace,
    machine_prefix: &str,
) -> Candidate {
    let Some(row) = store
        .registrations
        .iter()
        .find(|row| row.agent_id == snapshot.agent_id)
    else {
        return Candidate::Settled;
    };
    let Some((owner, token)) = recoverable_owner(store, row, account, workspace, machine_prefix)
    else {
        return Candidate::Settled;
    };
    let Some(target) = published_target(row, row.registered_target.as_ref()) else {
        return Candidate::Settled;
    };
    if row.name != snapshot.name
        || row.target != snapshot.target
        || row.machine_prefix != snapshot.machine_prefix
        || row.cleared != snapshot.cleared
        || row.registered_target != snapshot.registered_target
    {
        return Candidate::Changed;
    }
    Candidate::Ready(owner.clone(), token.clone(), target.clone())
}

/// A settled attempt may clear only retries that began no later than it did.
/// Two discovery/registration paths can race to recover the same agent.
fn finish_recovery_attempt(
    pending: &mut BTreeMap<String, u64>,
    agent_id: &str,
    sequence: u64,
    outcome: &Recovery,
) {
    if matches!(outcome, Recovery::Pending) {
        pending
            .entry(agent_id.to_owned())
            .and_modify(|newest| *newest = (*newest).max(sequence))
            .or_insert(sequence);
    } else if pending
        .get(agent_id)
        .is_some_and(|newest| *newest <= sequence)
    {
        pending.remove(agent_id);
    }
}

impl Core {
    /// Tells the account of each recovered owner as it comes back.
    pub(super) async fn recover_desktop_owners(&self) {
        let registrations = self.store.read(|store| {
            store
                .registrations
                .iter()
                .filter(|row| store.agent_owners.contains_key(&row.agent_id))
                .cloned()
                .collect::<Vec<_>>()
        });
        for registration in registrations {
            if self.recover_desktop_owner(&registration).await {
                self.agents_changed();
            }
        }
    }

    pub(super) fn recover_desktop_owner_soon(&self, registration: &Registration) {
        if !self
            .store
            .read(|store| store.agent_owners.contains_key(&registration.agent_id))
        {
            return;
        }
        let Some(core) = self.arc() else { return };
        let registration = registration.clone();
        tokio::spawn(async move {
            if core.recover_desktop_owner(&registration).await {
                core.agents_changed();
            }
        });
    }

    /// Starts another attempt for every recovery an earlier one left
    /// undecided. Each leaves the list here and returns to it if it is
    /// undecided again, so a slow attempt is never started twice.
    pub(super) fn retry_desktop_owners(&self) {
        let pending = std::mem::take(
            &mut *self
                .desktop_recovery_pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (agent_id, _) in pending {
            let registration = self.store.read(|store| {
                let mut rows = store.registrations.iter();
                rows.find(|row| row.agent_id == agent_id).cloned()
            });
            if let Some(registration) = registration {
                self.recover_desktop_owner_soon(&registration);
            }
        }
    }

    /// Whether the owner was recovered; an undecided attempt is kept for
    /// [`Core::retry_desktop_owners`].
    async fn recover_desktop_owner(&self, registration: &Registration) -> bool {
        let sequence = self
            .desktop_recovery_sequence
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let outcome = self.try_recover_desktop_owner(registration).await;
        let mut pending = self
            .desktop_recovery_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish_recovery_attempt(&mut pending, &registration.agent_id, sequence, &outcome);
        matches!(outcome, Recovery::Recovered)
    }

    /// The token proves the exact agent and its address. The historical
    /// owner, independent of the token, must match the current account.
    /// Relaycast checks the row and its owner again in the same update.
    async fn try_recover_desktop_owner(&self, registration: &Registration) -> Recovery {
        let Some(account) = self.plugins.cloud.account() else {
            return Recovery::Pending;
        };
        let generation = self.plugins.cloud.identity_sync_generation();
        let Some(workspace) = self.workspace() else {
            return Recovery::Pending;
        };
        let Some(workspace_id) = workspace.workspace_id.as_deref() else {
            return Recovery::Pending;
        };
        let verified = || {
            let status = self.status().workspace;
            status.verification == Verification::Verified
                && status.workspace_id.as_deref() == Some(workspace_id)
                && status.base_url.as_deref() == Some(workspace.base_url.as_str())
        };
        if !verified() || !self.plugins.cloud.may_sync_identities() {
            return Recovery::Pending;
        }
        let candidate = || {
            self.store.read(|store| {
                candidate_for(
                    store,
                    registration,
                    &account,
                    &workspace,
                    &self.machine_prefix,
                )
            })
        };
        let (owner, token, published_target) = match candidate() {
            Candidate::Ready(owner, token, target) => (owner, token, target),
            Candidate::Changed => return Recovery::Pending,
            Candidate::Settled => return Recovery::Settled,
        };
        let scope = self.relaycast_scope(&workspace.base_url, &workspace.key);
        if !self.relaycast_poll_allowed(&scope) {
            return Recovery::Pending;
        }
        let Ok(agent) = sdk_gaps::http(&workspace.base_url, &token) else {
            return Recovery::Settled;
        };
        let result = agent.get::<Value>("/v1/agent", None, None).await;
        // A refused agent token says nothing about the workspace key, which
        // `observe_relaycast_result` would have checked again for it.
        if !result.as_ref().is_err_and(rejects_credential) {
            self.observe_relaycast_result(&scope, &result);
        }
        let record = match result {
            Ok(record) => record,
            Err(error) => return after(&error),
        };
        let address = registration.direct_address(&self.machine_prefix);
        if !owner_missing(&record, registration, &published_target, &address, &owner) {
            return Recovery::Settled;
        }
        // Only the write excludes this agent's other roster updates: a slow
        // read must not hold up its presence, or the pass that publishes it.
        let roster_lock = self.roster_locks.get(&registration.name);
        let _publishing = roster_lock.lock().await;
        if !self.relaycast_write_allowed(&scope)
            || !verified()
            || self.workspace().as_ref() != Some(&workspace)
            || self.plugins.cloud.account().as_ref() != Some(&account)
            || self.plugins.cloud.identity_sync_generation() != generation
            || !self.plugins.cloud.may_sync_identities()
            || candidate()
                != Candidate::Ready(owner.clone(), token.clone(), published_target.clone())
        {
            // Changed while Relaycast was asked: the next pass starts over.
            return Recovery::Pending;
        }

        // Never downgrade a refused or unavailable service verification to
        // the historical workspace-key route. Only an explicit rollout cohort
        // uses this path until the product has independent history.
        match std::env::var("RELAY_DESKTOP_OWNER_RECOVERY").as_deref() {
            Ok("service") => {
                let Some(source_id) = self
                    .store
                    .read(|store| store.desktop_sync_source_id.clone())
                else {
                    return Recovery::Pending;
                };
                let path = format!(
                    "/workspaces/{}/messaging/desktop-identities",
                    crate::relay::cloud_session::segment(&account.workspace_id)
                );
                let body = recovery_request(
                    registration,
                    &published_target,
                    &token,
                    &source_id,
                    workspace_id,
                    &address,
                );
                let cloud = &self.plugins.cloud;
                let Ok(answer) = cloud
                    .request_for_account(&account, generation, "PUT", path, body)
                    .await
                else {
                    return Recovery::Pending;
                };
                if cloud.account().as_ref() != Some(&account)
                    || cloud.identity_sync_generation() != generation
                    || !cloud.may_sync_identities()
                {
                    return Recovery::Pending;
                }
                return service_outcome(answer.status, answer.inner(), &registration.agent_id);
            }
            Ok("legacy") | Err(std::env::VarError::NotPresent) => {}
            _ => return Recovery::Settled,
        }

        let Ok(client) = sdk_gaps::workspace_http(&workspace) else {
            return Recovery::Settled;
        };
        let result = client
            .post::<Value>(
                &format!(
                    "/v1/agents/{}/desktop-owner-recovery",
                    crate::relay::cloud_session::segment(&registration.name)
                ),
                Some(json!({
                    "expected_agent_id": registration.agent_id,
                    "expected_address": address,
                    "expected_session_id": published_target.id,
                    "expected_session_kind": published_target.kind.as_str(),
                    "expected_workspace_id": workspace_id,
                    "cloud_user_id": owner.user_id,
                    "cloud_workspace_id": account.workspace_id,
                })),
                None,
            )
            .await;
        self.observe_relaycast_write_result(&scope, &result);
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(error) => return after(&error),
        };
        if receipt["agent_id"].as_str() != Some(registration.agent_id.as_str()) {
            return Recovery::Settled;
        }
        match receipt["recovered"].as_bool() {
            Some(true)
                if receipt["audit_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty()) =>
            {
                self.hub.activity(
                    Level::Info,
                    format!("Restored the registered owner of @{}.", registration.name),
                );
                Recovery::Recovered
            }
            Some(false) => Recovery::Recovered,
            _ => Recovery::Settled,
        }
    }
}

fn recovery_request(
    registration: &Registration,
    published_target: &Target,
    token: &Secret,
    source_id: &str,
    workspace_id: &str,
    address: &str,
) -> Value {
    json!({
        "source_id": source_id,
        "owner_recovery": {
            "agent_id": registration.agent_id,
            "name": registration.name,
            "address": address,
            "session_id": published_target.id,
            "session_kind": published_target.kind.as_str(),
            "relay_workspace_id": workspace_id,
            "credential_hash": crate::relay::people::identity_hash(token.expose()),
        },
    })
}

fn service_outcome(status: u16, receipt: &Value, agent_id: &str) -> Recovery {
    match status {
        200 if receipt["agent_id"].as_str() == Some(agent_id)
            && receipt["recovered"].is_boolean()
            && receipt["audit_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty()) =>
        {
            Recovery::Recovered
        }
        400..=499 if !matches!(status, 408 | 425 | 429) => Recovery::Settled,
        _ => Recovery::Pending,
    }
}

/// A refusal stands until something here changes. An outage, a rate limit
/// or an unreadable answer decided nothing.
fn after(error: &RelayError) -> Recovery {
    match error {
        RelayError::Api { status, .. }
            if (400..500).contains(status) && !matches!(status, 408 | 425 | 429) =>
        {
            Recovery::Settled
        }
        _ => Recovery::Pending,
    }
}

fn owner_missing(
    record: &Value,
    registration: &Registration,
    published_target: &crate::relay::store::Target,
    address: &str,
    owner: &AgentOwner,
) -> bool {
    let metadata = &record["metadata"];
    let unset = |field: &str| metadata[field].is_null() || metadata[field].as_str() == Some("");
    record["id"].as_str() == Some(registration.agent_id.as_str())
        && record["name"].as_str() == Some(registration.name.as_str())
        && record["address"].as_str() == Some(address)
        && metadata["source"] == "relay-desktop"
        && metadata["session_kind"] == published_target.kind.as_str()
        && metadata["session_id"].as_str() == Some(published_target.id.as_str())
        && unset("owner_hash")
        && (unset("cloud_user_id") || metadata["cloud_user_id"].as_str() == Some(&owner.user_id))
        && (unset("cloud_workspace_id")
            || metadata["cloud_workspace_id"].as_str() == owner.workspace_id.as_deref())
}

fn published_target<'a>(
    registration: &'a Registration,
    registered_target: Option<&'a crate::relay::store::Target>,
) -> Option<&'a crate::relay::store::Target> {
    match registration.cleared {
        None => Some(&registration.target),
        Some(_) => registered_target.filter(|original| original.kind == registration.target.kind),
    }
}

fn registration_eligible_for_owner_recovery(
    registration: &Registration,
    workspace: &Workspace,
    machine_prefix: &str,
) -> bool {
    registration.spawn.is_none()
        && registration.gate.is_none()
        && registration.archived_at.is_none()
        && registration.missing_since.is_none()
        && registration.machine_prefix.as_deref() == Some(machine_prefix)
        && registration.base_url == workspace.base_url
        && registration.workspace_key.as_ref() == Some(&workspace.key)
        && !workspace.is_gate_only()
        && !workspace.node_scoped()
        && workspace.source.is_cloud()
}

fn cloud_binding_matches_owner(
    cloud: &crate::relay::store::CloudWorkspace,
    owner: &AgentOwner,
    account: &CloudAccount,
    workspace: &Workspace,
) -> bool {
    let cloud_workspace = Some(account.workspace_id.as_str());
    let relay_workspace = workspace.workspace_id.as_deref();
    cloud.gate_url.is_none()
        && cloud.base_url == workspace.base_url
        && cloud.key == workspace.key
        && relay_workspace.is_some_and(|id| !id.is_empty())
        && cloud.workspace_id.as_deref() == relay_workspace
        && cloud.account_workspace_id.as_deref() == cloud_workspace
        && owner.workspace_id.as_deref() == cloud_workspace
        && !owner.user_id.is_empty()
        && Some(owner.user_id.as_str()) == account.user_id.as_deref()
}

fn recoverable_owner<'a>(
    store: &'a Store,
    registration: &Registration,
    account: &CloudAccount,
    workspace: &Workspace,
    machine_prefix: &str,
) -> Option<(&'a AgentOwner, &'a Secret)> {
    let cloud = store.cloud.as_ref()?;
    let owner = store.agent_owners.get(&registration.agent_id)?;
    if !registration_eligible_for_owner_recovery(registration, workspace, machine_prefix)
        || !cloud_binding_matches_owner(cloud, owner, account, workspace)
    {
        return None;
    }
    let token = store.tokens.get(&registration.name)?;
    (!token.expose().is_empty()).then_some((owner, token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::{CloudWorkspace, SessionKind};
    use crate::relay::workspace::WorkspaceSource;

    #[test]
    fn service_recovery_requires_a_matching_receipt_even_for_a_retry() {
        let mut receipt = json!({"agent_id": "a", "recovered": false, "audit_id": "receipt"});
        assert!(matches!(
            service_outcome(200, &receipt, "a"),
            Recovery::Recovered
        ));
        assert!(matches!(
            service_outcome(200, &receipt, "other"),
            Recovery::Pending
        ));
        receipt["audit_id"] = Value::Null;
        assert!(matches!(
            service_outcome(200, &receipt, "a"),
            Recovery::Pending
        ));
        assert!(matches!(
            service_outcome(409, &receipt, "a"),
            Recovery::Settled
        ));
        for status in [408, 425, 429, 500, 503] {
            assert!(matches!(
                service_outcome(status, &receipt, "a"),
                Recovery::Pending
            ));
        }
    }

    #[test]
    fn service_recovery_sends_the_original_session_and_no_account_or_token() {
        let row: Registration = serde_json::from_value(json!({
            "name": "claude-chat",
            "agentID": "agent",
            "target": {"kind": "claude-terminal", "id": "replacement"},
            "baseURL": "https://cast.test",
            "registeredAt": "2026-12-26T00:00:00Z",
            "workspaceKey": "rk_live_here",
            "machinePrefix": "test-desk"
        }))
        .unwrap();
        let body = recovery_request(
            &row,
            &Target::new(SessionKind::ClaudeTerminal, "original"),
            &Secret::new("agent-secret"),
            "source",
            "relay-workspace",
            "claude-chat@host",
        );
        assert_eq!(
            body,
            json!({
                "source_id": "source",
                "owner_recovery": {
                    "agent_id": "agent",
                    "name": "claude-chat",
                    "address": "claude-chat@host",
                    "session_id": "original",
                    "session_kind": "claude-terminal",
                    "relay_workspace_id": "relay-workspace",
                    "credential_hash": crate::relay::people::identity_hash("agent-secret"),
                }
            })
        );
    }

    #[test]
    fn an_older_settled_attempt_does_not_erase_a_newer_pending_retry() {
        let mut pending = BTreeMap::new();
        finish_recovery_attempt(&mut pending, "agent", 2, &Recovery::Pending);
        finish_recovery_attempt(&mut pending, "agent", 1, &Recovery::Settled);
        assert_eq!(pending.get("agent"), Some(&2));
        finish_recovery_attempt(&mut pending, "agent", 3, &Recovery::Settled);
        assert!(!pending.contains_key("agent"));
    }

    #[test]
    fn a_later_stale_snapshot_keeps_the_current_rows_pending_retry() {
        let original: Registration = serde_json::from_value(json!({
            "name": "claude-chat",
            "agentID": "agent",
            "target": {"kind": "claude-terminal", "id": "original"},
            "baseURL": "https://cast.test",
            "registeredAt": "2026-12-26T00:00:00Z",
            "workspaceKey": "rk_live_here",
            "machinePrefix": "test-desk"
        }))
        .unwrap();
        let mut current = original.clone();
        current.target = Target::new(SessionKind::ClaudeTerminal, "successor");
        current.registered_target = Some(original.target.clone());
        current.cleared = Some(100);
        let key = Secret::new("rk_live_here");
        let workspace = Workspace {
            key: key.clone(),
            base_url: "https://cast.test".into(),
            workspace_id: Some("rw_here".into()),
            source: WorkspaceSource::Cloud,
            control_url: None,
            gate_url: None,
        };
        let account = CloudAccount {
            site_url: "https://agentrelay.test".into(),
            workspace_id: "cloud-here".into(),
            user_id: Some("person".into()),
        };
        let owner = AgentOwner {
            user_id: "person".into(),
            workspace_id: Some(account.workspace_id.clone()),
        };
        let mut store = Store {
            cloud: Some(CloudWorkspace {
                key,
                base_url: workspace.base_url.clone(),
                workspace_id: workspace.workspace_id.clone(),
                account_workspace_id: Some(account.workspace_id.clone()),
                ..Default::default()
            }),
            registrations: vec![current.clone()],
            ..Default::default()
        };
        store.agent_owners.insert("agent".into(), owner.clone());
        store
            .tokens
            .insert(current.name.clone(), Secret::new("token"));

        let mut pending = BTreeMap::new();
        finish_recovery_attempt(&mut pending, "agent", 2, &Recovery::Pending);
        assert!(matches!(
            candidate_for(&store, &original, &account, &workspace, "test-desk"),
            Candidate::Changed
        ));
        finish_recovery_attempt(&mut pending, "agent", 3, &Recovery::Pending);
        assert_eq!(pending.get("agent"), Some(&3));
        assert!(matches!(
            candidate_for(&store, &current, &account, &workspace, "test-desk"),
            Candidate::Ready(_, _, _)
        ));

        // A legacy moved row without proof of its original published binding
        // has no recoverable retry, even when the old snapshot differs.
        store.registrations[0].registered_target = None;
        assert!(matches!(
            candidate_for(&store, &original, &account, &workspace, "test-desk"),
            Candidate::Settled
        ));
    }

    #[test]
    fn a_prefix_change_retries_only_while_the_current_row_is_recoverable() {
        let snapshot: Registration = serde_json::from_value(json!({
            "name": "antigravity-chat",
            "agentID": "agent",
            "target": {"kind": "antigravity", "id": "conversation"},
            "baseURL": "https://cast.test",
            "registeredAt": "2026-12-26T00:00:00Z",
            "workspaceKey": "rk_live_here",
            "machinePrefix": "old-desk"
        }))
        .unwrap();
        let key = Secret::new("rk_live_here");
        let workspace = Workspace {
            key: key.clone(),
            base_url: "https://cast.test".into(),
            workspace_id: Some("rw_here".into()),
            source: WorkspaceSource::Cloud,
            control_url: None,
            gate_url: None,
        };
        let account = CloudAccount {
            site_url: "https://agentrelay.test".into(),
            workspace_id: "cloud-here".into(),
            user_id: Some("person".into()),
        };
        let mut store = Store {
            cloud: Some(CloudWorkspace {
                key,
                base_url: workspace.base_url.clone(),
                workspace_id: workspace.workspace_id.clone(),
                account_workspace_id: Some(account.workspace_id.clone()),
                ..Default::default()
            }),
            registrations: vec![snapshot.clone()],
            ..Default::default()
        };
        store.agent_owners.insert(
            "agent".into(),
            AgentOwner {
                user_id: "person".into(),
                workspace_id: Some(account.workspace_id.clone()),
            },
        );
        store
            .tokens
            .insert(snapshot.name.clone(), Secret::new("token"));

        store.registrations[0].machine_prefix = Some("new-desk".into());
        assert_ne!(
            snapshot.direct_address("new-desk"),
            store.registrations[0].direct_address("new-desk"),
        );
        assert!(matches!(
            candidate_for(&store, &snapshot, &account, &workspace, "new-desk"),
            Candidate::Changed
        ));
        assert!(matches!(
            candidate_for(
                &store,
                &store.registrations[0],
                &account,
                &workspace,
                "new-desk"
            ),
            Candidate::Ready(_, _, _)
        ));

        store.registrations[0].machine_prefix = Some("foreign-desk".into());
        assert!(matches!(
            candidate_for(&store, &snapshot, &account, &workspace, "new-desk"),
            Candidate::Settled
        ));
    }
}
