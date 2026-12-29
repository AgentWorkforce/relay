//! Relaycast write admission and serialized delivery settlement.

use super::*;

impl Core {
    pub fn observe_relaycast_write_result<T>(
        &self,
        workspace: &WorkspaceScope,
        result: &relaycast::Result<T>,
    ) {
        match result {
            Ok(_) => self.relaycast_backoff.record_write_success(workspace),
            Err(error) => {
                if let Some(notice) = self.relaycast_backoff.record_write_error(workspace, error) {
                    self.report_relaycast_backoff(workspace, &notice);
                }
                // A refused presence or registration write is often the first
                // sign the account key was rotated and its grace has lapsed.
                self.schedule_verification_after_refusal(workspace, error);
            }
        }
    }

    /// Settlement retries keep their durable outcome and stay queued at
    /// Relaycast until writes are admitted again. Serialize this lane so
    /// multiple agent queues observe a denial before starting siblings.
    pub(crate) async fn relaycast_ack(
        &self,
        workspace: &WorkspaceScope,
        base: &str,
        token: &Secret,
        id: &str,
    ) -> bool {
        let lock = self
            .agent_locks
            .get(&format!("settlements:{}", workspace.key()));
        let _settling = lock.lock().await;
        if !self.relaycast_write_allowed(workspace) {
            return false;
        }
        let result = client::ack(base, token, id).await;
        self.observe_relaycast_write_result(workspace, &result);
        if result.is_ok() {
            let _ = self.store.update(|store| {
                if let Some(recipient) = store
                    .credentials()
                    .into_iter()
                    .find(|(r, saved)| r.base_url == base && saved == token)
                    .map(|(r, _)| r.agent_id)
                {
                    store.acknowledge_owner_input(base, &recipient, id);
                }
            });
        }
        result.is_ok()
    }

    pub(crate) async fn relaycast_fail(
        &self,
        workspace: &WorkspaceScope,
        base: &str,
        token: &Secret,
        id: &str,
        reason: &str,
        retryable: bool,
    ) -> bool {
        let lock = self
            .agent_locks
            .get(&format!("settlements:{}", workspace.key()));
        let _settling = lock.lock().await;
        self.relaycast_fail_while_locked(workspace, base, token, id, reason, retryable)
            .await
    }

    /// A durable terminal outcome can wait for another pass. Do not let a
    /// busy workspace suspend scans of unrelated pending outcomes.
    pub(crate) async fn try_relaycast_fail(
        &self,
        workspace: &WorkspaceScope,
        base: &str,
        token: &Secret,
        id: &str,
        reason: &str,
        retryable: bool,
    ) -> bool {
        let lock = self
            .agent_locks
            .get(&format!("settlements:{}", workspace.key()));
        #[cfg(test)]
        self.reached_retry_checkpoint(
            id,
            crate::relay::delivery::RetryCheckpoint::RefusalWorkspace,
        );
        let Ok(_settling) = lock.try_lock() else {
            return false;
        };
        self.relaycast_fail_while_locked(workspace, base, token, id, reason, retryable)
            .await
    }

    async fn relaycast_fail_while_locked(
        &self,
        workspace: &WorkspaceScope,
        base: &str,
        token: &Secret,
        id: &str,
        reason: &str,
        retryable: bool,
    ) -> bool {
        if !self.relaycast_write_allowed(workspace) {
            return false;
        }
        let result = client::fail(base, token, id, reason, retryable).await;
        self.observe_relaycast_write_result(workspace, &result);
        result.is_ok()
    }
}
