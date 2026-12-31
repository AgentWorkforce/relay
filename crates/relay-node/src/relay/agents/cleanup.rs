//! Pending Relaycast cleanup execution and retry logic.

use super::*;

impl Core {
    /// Deletes an agent this computer no longer holds the token of; when
    /// Relaycast cannot be reached, records the deletion to retry (in memory
    /// at least, when the store cannot be saved either).
    pub(crate) async fn delete_or_retry(&self, base_url: &str, key: &Secret, name: &str) {
        let workspace = self.relaycast_scope(base_url, key);
        let result = client::delete_agent(base_url, key, name).await;
        self.observe_relaycast_write_result(&workspace, &result);
        if result.is_err() {
            let _ = self.store.remember(|store| {
                store.add_pending_cleanup(PendingCleanup {
                    agent_id: None,
                    kind: CleanupKind::Agent,
                    name: name.into(),
                    base_url: base_url.into(),
                    workspace_key: key.clone(),
                })
            });
        }
    }

    /// Deletes an agent whose removal `cleanup` already records (saved in
    /// the same store update that let go of its token), and drops the record
    /// once it is gone. It goes through `delete_agent_cleanup`, as the retry
    /// pass does: when Relaycast writes are paused, the name is held by
    /// another removal or registration, or the deletion fails, the record
    /// stays for `retry_pending_cleanups`, across a restart too.
    pub(crate) async fn delete_recorded_cleanup(&self, cleanup: PendingCleanup) {
        let workspace = self.relaycast_scope(&cleanup.base_url, &cleanup.workspace_key);
        if !self.relaycast_write_allowed(&workspace) {
            return;
        }
        let Some(result) = self.delete_agent_cleanup(&cleanup).await else {
            return;
        };
        self.observe_relaycast_write_result(&workspace, &result);
        if result.is_ok() {
            let _ = self.store.update(|store| {
                if let Some(list) = store.pending_cleanups.as_mut() {
                    list.retain(|c| *c != cleanup);
                    if list.is_empty() {
                        store.pending_cleanups = None;
                    }
                }
            });
        }
    }

    /// Carries out a recorded agent removal under its name's claim: `None`
    /// when the name is held (a registration or another removal in flight;
    /// tried again next pass). An agent answering to the name here again
    /// (a rename back, a new registration) is kept, and the removal counts
    /// as done without a DELETE.
    async fn delete_agent_cleanup(
        &self,
        cleanup: &PendingCleanup,
    ) -> Option<relaycast::Result<()>> {
        // The name is held for the removal, as a registration holds it
        // until saved: one in flight is waited out, and none starts
        // meanwhile.
        if !self.claim_cleanup_name(&cleanup.name) {
            return None;
        }
        // Re-read before the removal: the name may have been taken again
        // since the cleanup was recorded, and that agent is kept.
        let kept = self.store.read(|s| {
            if let Some(agent_id) = cleanup.agent_id.as_deref() {
                return s
                    .credential_for_agent_id(agent_id)
                    .is_some_and(|(row, _)| row.base_url == cleanup.base_url);
            }
            s.registrations
                .iter()
                .any(|r| r.answers_to(&cleanup.name) && r.base_url == cleanup.base_url)
        });
        let result = if kept {
            Ok(())
        } else if let Some(agent_id) = cleanup.agent_id.as_deref() {
            client::delete_agent_if_id(
                &cleanup.base_url,
                &cleanup.workspace_key,
                &cleanup.name,
                agent_id,
            )
            .await
        } else {
            client::delete_agent(&cleanup.base_url, &cleanup.workspace_key, &cleanup.name).await
        };
        self.release_name(&cleanup.name);
        Some(result)
    }

    /// Deletes a channel this computer created but recorded nowhere, or
    /// records it to retry.
    pub(super) async fn delete_channel_or_retry(&self, base_url: &str, key: &Secret, name: &str) {
        let workspace = self.relaycast_scope(base_url, key);
        let result = client::delete_channel(base_url, key, name).await;
        self.observe_relaycast_write_result(&workspace, &result);
        if result.is_err() {
            let _ = self.store.remember(|store| {
                store.add_pending_cleanup(PendingCleanup {
                    agent_id: None,
                    kind: CleanupKind::Channel,
                    name: name.into(),
                    base_url: base_url.into(),
                    workspace_key: key.clone(),
                })
            });
        }
    }

    /// Retries Relaycast removals that failed earlier. Only what finished is
    /// dropped: a rename may record new ones meanwhile.
    pub(crate) async fn retry_pending_cleanups(&self) {
        self.retry_name_markers().await;
        let pending = self
            .store
            .read(|s| s.pending_cleanups.clone().unwrap_or_default());
        let mut done = Vec::new();
        for cleanup in pending {
            let workspace = self.relaycast_scope(&cleanup.base_url, &cleanup.workspace_key);
            if !self.relaycast_write_allowed(&workspace) {
                continue;
            }
            let result = match cleanup.kind {
                CleanupKind::Channel => {
                    client::delete_channel(&cleanup.base_url, &cleanup.workspace_key, &cleanup.name)
                        .await
                }
                CleanupKind::Agent => match self.delete_agent_cleanup(&cleanup).await {
                    Some(result) => result,
                    None => continue,
                },
            };
            self.observe_relaycast_write_result(&workspace, &result);
            if result.is_ok() {
                done.push(cleanup);
            }
        }
        if !done.is_empty() {
            let _ = self.store.update(|store| {
                if let Some(list) = store.pending_cleanups.as_mut() {
                    list.retain(|c| !done.contains(c));
                    if list.is_empty() {
                        store.pending_cleanups = None;
                    }
                }
            });
        }
    }
}
