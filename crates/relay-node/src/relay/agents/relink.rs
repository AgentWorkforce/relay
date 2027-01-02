//! Relinking a running Desktop chat onto a verified destination workspace.

use super::*;

fn validate_relink_existing(
    session: &DiscoveredSession,
    existing: &Registration,
) -> Result<(), RpcError> {
    if !session.live
        || existing.spawn.is_some()
        || existing.archived_at.is_some()
        || existing.gate.is_some()
        || is_managed(session.target.kind)
    {
        return Err(RpcError::new(
            ErrorKind::Refused,
            "Relink requires a running Desktop chat with its own local registration. Restart a managed or spawned agent through its launcher.",
        ));
    }
    Ok(())
}

fn validate_relink_displaced_attachments(existing: &Registration) -> Result<(), RpcError> {
    if existing.webhook.is_some() {
        return Err(RpcError::new(
            ErrorKind::Refused,
            "Revoke this chat's webhook before relinking, then create a new webhook in the destination workspace.",
        ));
    }
    if existing
        .integrations
        .as_ref()
        .is_some_and(|entries| !entries.is_empty())
    {
        return Err(RpcError::new(
            ErrorKind::Refused,
            "Unsubscribe this chat's provider integrations before relinking, then subscribe again in the destination workspace.",
        ));
    }
    Ok(())
}

impl Core {
    fn relink_refused(&self, expected_workspace: &str) -> RpcError {
        RpcError::new(
            ErrorKind::Refused,
            format!(
                "Sign in to Agent Relay on {} and connect workspace {expected_workspace} before relinking.",
                self.host_label()
            ),
        )
    }

    fn relink_owner_matching(&self, expected_workspace: &str) -> Result<AgentOwner, RpcError> {
        self.agent_owner()
            .filter(|owner| {
                owner
                    .workspace_id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(expected_workspace))
            })
            .ok_or_else(|| self.relink_refused(expected_workspace))
    }

    async fn verified_relink_workspace(
        &self,
        expected_workspace: &str,
        owner: &AgentOwner,
    ) -> Result<workspace::Workspace, RpcError> {
        let status = self.refresh_workspace().await;
        let workspace = self
            .workspace()
            .filter(|workspace| {
                workspace.source.is_cloud()
                    && !workspace.is_gate_only()
                    && status.verification == crate::relay::state::Verification::Verified
                    && status.base_url.as_deref() == Some(workspace.base_url.as_str())
                    && workspace
                        .workspace_id
                        .as_ref()
                        .is_none_or(|id| Some(id) == status.workspace_id.as_ref())
            })
            .filter(|workspace| {
                self.store.read(|store| {
                    store.cloud.as_ref().is_some_and(|cloud| {
                        cloud
                            .account_workspace_id
                            .as_deref()
                            .is_some_and(|id| id.eq_ignore_ascii_case(expected_workspace))
                            && cloud.base_url == workspace.base_url
                            && cloud.key == workspace.key
                    })
                })
            })
            .ok_or_else(|| self.relink_refused(expected_workspace))?;
        if self.agent_owner().as_ref() != Some(owner) {
            return Err(self.relink_refused(expected_workspace));
        }
        Ok(workspace)
    }

    fn update_relinked_workspace_key(
        &self,
        existing: &Registration,
        workspace: &workspace::Workspace,
        owner: &AgentOwner,
        expected_workspace: &str,
    ) -> Result<Registration, RpcError> {
        let same_owner = self.agent_owner().as_ref() == Some(owner);
        self.store
            .update_latest(|store| {
                if !same_owner
                    || store.agent_owners.get(&existing.agent_id) != Some(owner)
                    || !store.cloud.as_ref().is_some_and(|cloud| {
                        cloud.account_workspace_id == owner.workspace_id
                            && cloud.base_url == workspace.base_url
                            && cloud.key == workspace.key
                    })
                {
                    return Err(self.relink_refused(expected_workspace));
                }
                let current = store
                    .registrations
                    .iter_mut()
                    .find(|row| row.target == existing.target)
                    .ok_or_else(busy)?;
                if current.agent_id != existing.agent_id
                    || current.base_url != existing.base_url
                    || current.workspace_key != existing.workspace_key
                    || current.display_name() != existing.display_name()
                    || current.archived_at.is_some()
                    || current.spawn.is_some()
                    || current.gate.is_some()
                {
                    return Err(busy());
                }
                // The verified destination sees this exact caller. This
                // does not authorize rewriting any sibling or cleanup key.
                current.workspace_key = Some(workspace.key.clone());
                Ok(current.clone())
            })
            .map_err(|error| {
                RpcError::new(
                    ErrorKind::StoreFailed,
                    format!("Could not save the relinked registration. {error}"),
                )
            })?
    }

    async fn relink_existing_agent_if_live(
        &self,
        existing: &Registration,
        workspace: &workspace::Workspace,
        owner: &AgentOwner,
        expected_workspace: &str,
    ) -> Result<Option<Registered>, RpcError> {
        if existing.base_url != workspace.base_url {
            return Ok(None);
        }
        let roster = sdk_gaps::workspace_http(workspace).map_err(|error| {
            relaycast_error(&error, "Could not verify the destination relay.".into())
        })?;
        let live = sdk_gaps::get_agent(&roster, &existing.name)
            .await
            .map_err(|error| {
                relaycast_error(
                    &error,
                    "Could not verify the existing agent on the destination relay.".into(),
                )
            })?;
        if live
            .as_ref()
            .is_some_and(|agent| agent["id"].as_str() == Some(existing.agent_id.as_str()))
        {
            let current =
                self.update_relinked_workspace_key(existing, workspace, owner, expected_workspace)?;
            self.sync_agents().await;
            self.hub.invalidated(Listing::Agents);
            self.agents_changed();
            return Ok(Some(Registered {
                address: current.link_address(&self.machine_prefix),
                name: current.display_name().to_owned(),
                already_registered: true,
            }));
        }
        // Only the name we will register can conflict. A renamed chat's
        // original name may belong to somebody else in the destination.
        if live.is_some() && existing.name == existing.display_name() {
            return Err(RpcError::new(
                ErrorKind::Conflict,
                format!(
                    "@{} is already registered as a different agent on the destination relay.",
                    existing.name
                ),
            ));
        }
        Ok(None)
    }

    /// Repair one running Desktop chat on the account workspace explicitly
    /// chosen by its caller. Register on the destination before replacing
    /// the local credential. Never write to the displaced relay.
    pub(crate) async fn relink_session(
        &self,
        session: &DiscoveredSession,
        expected_workspace: &str,
    ) -> Result<Registered, RpcError> {
        let owner = self.relink_owner_matching(expected_workspace)?;
        let lock = self.target_locks.get(&session.target.key());
        let _changing = lock.lock().await;
        let workspace = self
            .verified_relink_workspace(expected_workspace, &owner)
            .await?;

        self.store.reload().map_err(|error| {
            RpcError::new(
                ErrorKind::StoreFailed,
                format!("Could not refresh the local relay registration. {error}"),
            )
        })?;
        let existing = self
            .store
            .read(|store| store.registration_for(&session.target).cloned())
            .ok_or_else(|| {
                RpcError::new(
                    ErrorKind::Refused,
                    "This chat has no local Relay registration yet. Register this chat with its intended name, then call join_relay.",
                )
            })?;
        validate_relink_existing(session, &existing)?;
        self.verify_not_fleet_owned(&session.target).await?;

        if let Some(registered) = self
            .relink_existing_agent_if_live(&existing, &workspace, &owner, expected_workspace)
            .await?
        {
            return Ok(registered);
        }
        validate_relink_displaced_attachments(&existing)?;

        let route_binding = self.registration_route_binding(session).await?;
        let name = existing.display_name();
        self.claim_name(name)?;
        let result = self
            .create_registration(NewRegistration {
                session,
                name,
                description: None,
                added_by_session: true,
                auto_activated: existing.auto_activated == Some(true),
                workspace: &workspace,
                route_binding,
                relink: Some((&existing, &owner)),
            })
            .await;
        self.release_name(name);
        let registration = result?;
        self.sync_agents().await;
        self.hub.invalidated(Listing::Agents);
        Ok(Registered {
            address: registration.direct_address(&self.machine_prefix),
            name: registration.name,
            already_registered: false,
        })
    }
}
