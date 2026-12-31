//! Subscription cleanup and recovery for unfinished or removed integrations.

use super::*;

pub(super) fn needs_cleanup(entry: &Integration) -> bool {
    entry.ready != Some(true) || entry.terminal == Some(true)
}

fn find_subscription_entry(
    registration: &Registration,
    provider: &str,
    resource: &str,
) -> Option<Integration> {
    // The same subscription may be named another way than it was made:
    // `owner/repo#123` and that pull request's address are one resource.
    let glob = relayfile_glob(provider, resource);
    registration
        .integrations
        .iter()
        .flatten()
        .find(|i| {
            i.provider == provider
                && (i.resource == resource
                    || i.path_glob.as_deref() == Some(resource)
                    || (glob.is_some() && i.path_glob == glob))
        })
        .cloned()
}

fn collect_cloud_ids(cloud_rows: &[Value], entry: &Integration) -> HashSet<String> {
    let mut ids: HashSet<String> = cloud_rows
        .iter()
        .filter(|row| {
            entry.inbound_url.is_some() && row["url"].as_str() == entry.inbound_url.as_deref()
        })
        .filter_map(row_id)
        .collect();
    ids.extend(entry.cloud_subscription_id.clone());
    ids
}

fn collect_outbound_ids(
    outbound: &[relaycast::types::EventSubscription],
    entry: &Integration,
) -> HashSet<String> {
    let mut ids: HashSet<String> = outbound
        .iter()
        .filter(|s| {
            entry.writeback_url.is_some() && Some(s.url.as_str()) == entry.writeback_url.as_deref()
        })
        .map(|s| s.id.clone())
        .collect();
    ids.extend(entry.subscription_id.clone());
    ids
}

fn collect_hook_ids(hooks: &[sdk_gaps::ListedWebhook], entry: &Integration) -> HashSet<String> {
    // Subscriptions made by earlier versions also created a Relaycast
    // webhook per subscription.
    let mut ids: HashSet<String> = hooks
        .iter()
        .filter(|hook| hook.name == entry.webhook_name())
        .map(|hook| hook.id.clone())
        .collect();
    ids.extend(entry.webhook_id.clone());
    ids
}

fn channel_in_use_by_others(
    current: &Registration,
    entry: &Integration,
    cloud_rows: &[Value],
    cloud_ids: &HashSet<String>,
) -> bool {
    current
        .integration_channel_id
        .as_ref()
        .is_some_and(|channel_id| {
            let marker = format!("/inbound/{}/{channel_id}", entry.workspace_id);
            cloud_rows.iter().any(|row| {
                let (Some(url), Some(id)) = (row["url"].as_str(), row_id(row)) else {
                    return false;
                };
                Some(url) != entry.inbound_url.as_deref()
                    && !cloud_ids.contains(&id)
                    && url.contains(&marker)
            })
        })
}

fn already_unsubscribed(provider: &str, resource: &str) -> IntegrationChange {
    IntegrationChange {
        subscribed: false,
        event_types: Vec::new(),
        provider: provider.into(),
        resource: resource.into(),
        path_glob: None,
        already_unsubscribed: true,
    }
}

impl Core {
    /// Retries recovery records left by interrupted or failed setup/cleanup.
    /// This makes cleanup self-healing; a different unfinished resource never
    /// prevents a new subscription while this retry waits for a cloud service.
    pub(crate) async fn retry_unfinished_integrations(&self) {
        let pending: Vec<(String, String, String)> = self.store.read(|store| {
            store
                .registrations
                .iter()
                .flat_map(|registration| {
                    registration
                        .integrations
                        .iter()
                        .flatten()
                        .filter_map(|entry| {
                            needs_cleanup(entry).then(|| {
                                (
                                    registration.name.clone(),
                                    entry.provider.clone(),
                                    entry.resource.clone(),
                                )
                            })
                        })
                })
                .collect()
        });
        for (name, provider, resource) in pending {
            if let Err(error) = self
                .unsubscribe_integration(&name, &provider, &resource)
                .await
            {
                if error.data.kind != ErrorKind::Busy {
                    self.hub.activity(
                        crate::relay::state::Level::Warning,
                        format!(
                            "Will retry cleanup of @{name}'s {provider} subscription: {}",
                            error.message
                        ),
                    );
                }
            }
        }
    }

    /// Undoes every step of a subscription (or of an unfinished one),
    /// including steps whose answer was lost. On failure the recovery
    /// record is kept, so cleaning up again continues where this stopped.
    pub async fn unsubscribe_integration(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
    ) -> Result<IntegrationChange, RpcError> {
        let resource = resource.trim();
        let (registration, _) = self.integration_target(name)?;
        let lock = self.target_locks.get(&registration.target.key());
        let (Ok(_changing), Ok(_integrating)) = (lock.try_lock(), self.integration_lock.try_lock())
        else {
            return Err(RpcError::new(
                ErrorKind::Busy,
                "Another integration or agent change is running.",
            ));
        };
        // Read again under the lock: a change that finished meanwhile is
        // what this undoes.
        let held = registration;
        let (registration, _) = self.integration_target(name)?;
        if registration.target != held.target {
            return Err(RpcError::new(
                ErrorKind::Busy,
                format!("@{name} changed meanwhile. Try again."),
            ));
        }
        // Boxed: the cleanup's state lives on the heap, so every caller up to
        // the outbound router (one future per request) stays small.
        Box::pin(self.unsubscribe_integration_held(name, provider, resource, false)).await
    }

    /// [`Core::unsubscribe_integration`] for a caller that already holds the
    /// agent's target lock and the integration lock (agent removal).
    ///
    /// `agent_leaving`: the agent itself is deleted from Relaycast next,
    /// which ends its channel memberships, so its integration channel is
    /// not left with the agent's own token. That token may already be
    /// revoked while the workspace key still works; leaving with it would
    /// fail on every pass and the agent could never be removed.
    pub(crate) async fn unsubscribe_integration_held(
        &self,
        name: &str,
        provider: &str,
        resource: &str,
        agent_leaving: bool,
    ) -> Result<IntegrationChange, RpcError> {
        let resource = resource.trim();
        let (registration, key) = self.integration_target(name)?;
        let Some(entry) = find_subscription_entry(&registration, provider, resource) else {
            return Ok(already_unsubscribed(provider, resource));
        };
        let files = self.relayfile(&entry.workspace_id).await?;
        let base = &registration.base_url;
        let agent_id = &registration.agent_id;
        let mut pending = entry.clone();
        pending.ready = Some(false);
        self.save_integration(agent_id, &pending)?;
        let channel_name = registration
            .integration_channel_name
            .clone()
            .unwrap_or_else(|| format!("agent-events-{agent_id}"));
        let (cloud_rows, cloud_ids) = self
            .remove_remote_subscription(&files, base, &key, &entry)
            .await?;
        let mut current = self.find_registration_by_agent_id(agent_id)?;
        if let Some(list) = current.integrations.as_mut() {
            list.retain(|i| i.id != entry.id);
        }
        // The shared channel stays while anything else still posts into it.
        let others_use_channel =
            channel_in_use_by_others(&current, &entry, &cloud_rows, &cloud_ids);
        if !current.has_integrations() && !others_use_channel && !agent_leaving {
            self.leave_integration_channel(name, base, &channel_name)
                .await?;
            // Keep the reserved channel identity as a routing tombstone: queue
            // reads already in flight (and later leftover pages) must still
            // take integration admission rather than ordinary post batching.
            // A new subscription always calls subscription_channel again to
            // verify/rejoin membership before marking its filter ready.
            current.integration_channel_name = Some(channel_name);
            current.integrations = None;
        }
        self.store
            .update(|store| store.update(current))
            .map_err(|e| RpcError::store(&e))?;
        self.hub.invalidated(Listing::Agents);
        Ok(IntegrationChange {
            subscribed: false,
            event_types: entry.effective_event_types().to_vec(),
            provider: provider.into(),
            resource: resource.into(),
            path_glob: None,
            already_unsubscribed: false,
        })
    }

    async fn remove_remote_subscription(
        &self,
        files: &Relayfile,
        base: &str,
        key: &Secret,
        entry: &Integration,
    ) -> Result<(Vec<Value>, HashSet<String>), RpcError> {
        // Lists recover creates whose answer or local save was lost.
        let cloud_rows = files.subscriptions().await?;
        let http = sdk_gaps::http(base, key)
            .map_err(|e| relaycast(&e, "Cleanup could not reach Agent Relay."))?;
        let hooks = sdk_gaps::list_webhooks(&http)
            .await
            .map_err(|e| relaycast(&e, "Cleanup could not read the workspace's webhooks."))?;
        let outbound = client::list_subscriptions(base, key)
            .await
            .map_err(|e| relaycast(&e, "Cleanup could not read the workspace's subscriptions."))?;
        let cloud_ids = collect_cloud_ids(&cloud_rows, entry);
        for id in &cloud_ids {
            files.delete_subscription(id).await?;
        }
        for id in &collect_outbound_ids(&outbound, entry) {
            client::delete_subscription(base, key, id)
                .await
                .map_err(|e| relaycast(&e, "Could not remove the reply subscription."))?;
        }
        for id in &collect_hook_ids(&hooks, entry) {
            client::delete_webhook(base, key, id)
                .await
                .map_err(|e| relaycast(&e, "Could not remove the integration webhook."))?;
        }
        Ok((cloud_rows, cloud_ids))
    }

    fn find_registration_by_agent_id(&self, agent_id: &str) -> Result<Registration, RpcError> {
        self.store
            .read(|s| {
                s.registrations
                    .iter()
                    .find(|r| r.agent_id == agent_id)
                    .cloned()
            })
            .ok_or_else(|| RpcError::new(ErrorKind::NotFound, "The agent no longer exists."))
    }

    async fn leave_integration_channel(
        &self,
        name: &str,
        base: &str,
        channel_name: &str,
    ) -> Result<(), RpcError> {
        let token = self
            .store
            .read(|s| s.tokens.get(name).cloned())
            .ok_or_else(|| {
                RpcError::new(
                    ErrorKind::Refused,
                    "The agent's token is missing; could not leave its integration channel.",
                )
            })?;
        client::leave_channel(base, &token, channel_name)
            .await
            .map_err(|e| relaycast(&e, "Could not leave the integration channel."))
    }
}
