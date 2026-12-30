//! Remote agent creation, registration persistence, and rollback.

use super::*;

fn validate_relink_current(current: &Registration, expected: &Registration) -> Result<(), RpcError> {
    let unchanged = current.agent_id == expected.agent_id
        && current.base_url == expected.base_url
        && current.workspace_key == expected.workspace_key
        && current.display_name() == expected.display_name()
        && current.archived_at.is_none()
        && current.spawn.is_none()
        && current.gate.is_none()
        && current.webhook.is_none()
        && current
            .integrations
            .as_ref()
            .is_none_or(|entries| entries.is_empty());
    if !unchanged {
        return Err(busy());
    }
    Ok(())
}

fn registration_still_held_in_store(
    store: &Store,
    registration: &Registration,
    agent_id: &str,
    agent_name: &str,
    is_relink: bool,
) -> bool {
    store
        .credential_for_agent_id(agent_id)
        .is_some_and(|(current, _)| current.base_url == registration.base_url)
        || (!is_relink
            && registration.gate.is_none()
            && store
                .registrations
                .iter()
                .any(|current| current.base_url == registration.base_url && current.answers_to(agent_name)))
}

fn persist_registration_in_store(
    store: &mut Store,
    request: &NewRegistration<'_>,
    registration: &Registration,
    agent_token: &Secret,
    owner: Option<&AgentOwner>,
    repository: Option<&str>,
    same_owner: bool,
) -> Result<Registration, RpcError> {
    // Another process may have registered the target during the
    // network request. Keep its registration and clean up ours.
    let added = if let Some((expected, relink_owner)) = request.relink {
        if !same_owner
            || !store.cloud.as_ref().is_some_and(|cloud| {
                cloud.account_workspace_id == relink_owner.workspace_id
                    && cloud.base_url == request.workspace.base_url
                    && cloud.key == request.workspace.key
            })
        {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "The signed-in workspace changed during relink. Connect the intended workspace and retry.",
            ));
        }
        let Some(current) = store.registration_for(&registration.target) else {
            return Err(busy());
        };
        validate_relink_current(current, expected)?;
        // Preferences can change while the registration request is in
        // flight. Carry the latest values from this locked store read.
        let mut replacement = registration.clone();
        replacement.mcp = current.mcp.clone();
        replacement.reply_with_final_answer = current.reply_with_final_answer;
        store.add_relinked(replacement, agent_token.clone())
    } else {
        if let Some(existing) = store.registration_for(&registration.target) {
            return Err(if existing.spawn.is_some() {
                spawned_session()
            } else {
                busy()
            });
        }
        store.add(registration.clone(), agent_token.clone())
    };
    if !added {
        return Err(RpcError::new(
            ErrorKind::Conflict,
            format!(
                "@{} is already used by another session here. Turn that one off first, or choose another name.",
                registration.name
            ),
        ));
    }
    if let Some(owner) = owner {
        store
            .agent_owners
            .insert(registration.agent_id.clone(), owner.clone());
    }
    if let Some(repository) = repository {
        store
            .agent_repositories
            .insert(registration.agent_id.clone(), repository.to_owned());
    }
    store
        .registration_named(&registration.name)
        .cloned()
        .ok_or_else(|| {
            RpcError::new(
                ErrorKind::Internal,
                format!("@{} was not found after saving.", registration.name),
            )
        })
}

impl Core {
    async fn register_remote_identity(
        &self,
        request: &NewRegistration<'_>,
        owner: Option<&AgentOwner>,
        repository: Option<&str>,
    ) -> Result<
        (
            crate::relay::sdk_gaps::RegisteredAgent,
            Option<crate::relay::store::GateEnrolment>,
        ),
        RpcError,
    > {
        let name = request.name;
        match request.workspace.gate_url.as_deref() {
            // A gate-only install enrols at relaygate with the device token;
            // there is no workspace key to register with.
            Some(gate_url) => {
                let (issued, enrolment) = self
                    .enrol_at_gate(
                        gate_url,
                        name,
                        owner.map(|owner| owner.user_id.as_str()),
                    )
                    .await?;
                let agent = crate::relay::sdk_gaps::RegisteredAgent {
                    // relaygate's answer names no agent: it is the name asked for.
                    name: name.to_string(),
                    id: issued.agent_id,
                    token: issued.token,
                };
                Ok((agent, Some(enrolment)))
            }
            None => {
                let workspace_scope =
                    self.relaycast_scope(&request.workspace.base_url, &request.workspace.key);
                let mut metadata = self.metadata(
                    &request.session.target,
                    &request.session.title,
                    request.description,
                    owner,
                );
                if let Some(repository) = repository {
                    metadata.insert("repository".into(), json!(repository));
                }
                let result = client::register_agent(
                    &request.workspace.base_url,
                    &request.workspace.key,
                    name,
                    self.joining(),
                    metadata,
                )
                .await;
                self.observe_relaycast_write_result(&workspace_scope, &result);
                let agent = result.map_err(|error| {
                    if is_name_taken(&error) {
                        RpcError::new(
                            ErrorKind::Conflict,
                            format!(
                                "@{name} is already taken in this workspace. Choose another name."
                            ),
                        )
                    } else {
                        relaycast_error(
                            &error,
                            format!("Could not register @{name} on Agent Relay."),
                        )
                    }
                })?;
                Ok((agent, None))
            }
        }
    }

    fn build_registration_record(
        &self,
        request: &NewRegistration<'_>,
        agent: &crate::relay::sdk_gaps::RegisteredAgent,
        gate: Option<crate::relay::store::GateEnrolment>,
    ) -> Registration {
        Registration {
            owner_input_generation: None,
            name: agent.name.clone(),
            agent_id: agent.id.clone(),
            target: request.session.target.clone(),
            title: request.session.title.clone(),
            base_url: request.workspace.base_url.clone(),
            registered_at: iso8601_now(),
            workspace_key: gate.is_none().then(|| request.workspace.key.clone()),
            machine_prefix: Some(self.machine_prefix.clone()),
            added_by_session: Some(request.added_by_session),
            auto_activated: request.auto_activated.then_some(true),
            missing_since: None,
            archived_at: None,
            webhook: None,
            reply_with_final_answer: None,
            integration_channel_id: None,
            integration_channel_name: None,
            integrations: None,
            route_binding: request.route_binding.clone(),
            spawn: None,
            mcp: None,
            alias: None,
            retired_aliases: None,
            cleared: None,
            registered_target: None,
            gate,
            control_url: request.workspace.control_url.clone(),
        }
    }

    async fn undo_unsaved_registration(
        &self,
        registration: &Registration,
        agent: &crate::relay::sdk_gaps::RegisteredAgent,
        workspace: &workspace::Workspace,
        is_relink: bool,
    ) {
        if self.store.read(|store| {
            registration_still_held_in_store(
                store,
                registration,
                &agent.id,
                &agent.name,
                is_relink,
            )
        }) {
            return;
        }
        if registration.gate.is_some() {
            self.undo_gate_enrolment(&workspace.base_url, &agent.token, &agent.name, &agent.id)
                .await;
        } else if is_relink {
            let cleanup = PendingCleanup {
                agent_id: Some(agent.id.clone()),
                kind: CleanupKind::Agent,
                name: agent.name.clone(),
                base_url: workspace.base_url.clone(),
                workspace_key: workspace.key.clone(),
            };
            let result = client::delete_agent_if_id(
                &cleanup.base_url,
                &cleanup.workspace_key,
                &cleanup.name,
                &agent.id,
            )
            .await;
            let scope = self.relaycast_scope(&cleanup.base_url, &cleanup.workspace_key);
            self.observe_relaycast_write_result(&scope, &result);
            if result.is_err() {
                let _ = self
                    .store
                    .remember(|store| store.add_pending_cleanup(cleanup));
            }
        } else {
            self.delete_or_retry(&workspace.base_url, &workspace.key, &agent.name)
                .await;
        }
    }

    pub(super) async fn create_registration(
        &self,
        request: NewRegistration<'_>,
    ) -> Result<Registration, RpcError> {
        let owner = if let Some((_, owner)) = request.relink {
            Some(owner.clone())
        } else {
            self.registration_owner_for_session(request.session, request.workspace)
                .await?
        };
        let repository = self.repository_label(request.session.directory.as_deref());
        let (agent, gate) = self
            .register_remote_identity(&request, owner.as_ref(), repository.as_deref())
            .await?;
        let registration = self.build_registration_record(&request, &agent, gate);
        let same_owner =
            request.relink.is_none_or(|(_, owner)| self.agent_owner().as_ref() == Some(owner));
        let saved = self.store.update_latest(|store| {
            persist_registration_in_store(
                store,
                &request,
                &registration,
                &agent.token,
                owner.as_ref(),
                repository.as_deref(),
                same_owner,
            )
        });
        let is_relink = request.relink.is_some();
        match saved {
            Ok(Ok(registration)) => {
                if registration.gate.is_some() {
                    self.forget_gate_renewal(&registration.name);
                    // relaygate's register takes no metadata: it follows.
                    self.publish_gate_registration(&registration, request.description)
                        .await;
                }
                Ok(registration)
            }
            Ok(Err(error)) => {
                self.undo_unsaved_registration(&registration, &agent, request.workspace, is_relink)
                    .await;
                Err(error)
            }
            Err(error) => {
                // Without its token on disk the agent would outlive this
                // computer unreachable: take it back down, or keep retrying.
                self.undo_unsaved_registration(&registration, &agent, request.workspace, is_relink)
                    .await;
                Err(RpcError::new(
                    ErrorKind::StoreFailed,
                    format!(
                        "Could not save the registration, so @{} was removed again. {error}",
                        agent.name
                    ),
                ))
            }
        }
    }
}
