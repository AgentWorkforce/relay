use crate::platform::fs::write_atomic;
use crate::relay::cloud_session::{self, CloudError};
use crate::relay::store::CloudSession;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Identity {
    pub workspace_id: String,
    pub grant_id: String,
    pub agent_id: String,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Config {
    pub identity: Identity,
    pub install_id: String,
    pub session: CloudSession,
}

impl Config {
    pub fn read(path: &Path) -> anyhow::Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        Ok(write_atomic(path, &serde_json::to_vec(self)?)?)
    }
}

pub(super) struct Cloud {
    path: PathBuf,
    state: Arc<Mutex<SessionState>>,
}

struct SessionState {
    config: Config,
    dirty: bool,
}

impl SessionState {
    fn save(&mut self, path: &Path) -> anyhow::Result<()> {
        self.config.save(path)?;
        self.dirty = false;
        Ok(())
    }
}

impl Cloud {
    pub fn new(path: PathBuf, config: Config) -> Self {
        Self {
            path,
            state: Arc::new(Mutex::new(SessionState {
                config,
                dirty: false,
            })),
        }
    }

    pub async fn save(&self) -> anyhow::Result<()> {
        self.state.lock().await.save(&self.path)
    }

    pub async fn finish_refresh(&self) {
        let _guard = self.state.lock().await;
    }

    pub async fn describe(&self) -> Result<Binding, CloudError> {
        let binding: Binding = serde_json::from_value(self.call("describe", &[]).await?)
            .map_err(|_| CloudError::Unreachable)?;
        if binding.agent_id != self.state.lock().await.config.identity.agent_id {
            return Err(CloudError::Rejected);
        }
        Ok(binding)
    }

    pub async fn call(
        &self,
        operation: &str,
        delivery_ids: &[String],
    ) -> Result<Value, CloudError> {
        let (mut session, body) = {
            let mut state = self.state.lock().await;
            if state.dirty {
                state
                    .save(&self.path)
                    .map_err(|_| CloudError::Unreachable)?;
            }
            let config = &state.config;
            (
                config.session.clone(),
                json!({ "identity": config.identity, "receiver_id": config.install_id,
                    "operation": operation, "delivery_ids": delivery_ids }),
            )
        };
        let now = crate::relay::state::now_ms();
        if !cloud_session::access_is_fresh(&session, Duration::from_secs(60), now) {
            session = self.refresh(&session).await?;
        }
        match request(&session, &body).await {
            Err(CloudError::Rejected) => request(&self.refresh(&session).await?, &body).await,
            answer => answer,
        }
    }

    async fn refresh(&self, replaced: &CloudSession) -> Result<CloudSession, CloudError> {
        let mut state = self.state.clone().lock_owned().await;
        let replaced = replaced.clone();
        let path = self.path.clone();
        // Hold the lease through both remote rotation and local persistence.
        // A stopped caller can drop its response future while this operation
        // still owns the lease. Receiver shutdown waits for that lease.
        tokio::spawn(async move {
            if state.config.session == replaced {
                state.config.session = cloud_session::refresh(&state.config.session).await?;
                state.dirty = true;
            }
            state.save(&path).map_err(|_| CloudError::Unreachable)?;
            Ok(state.config.session.clone())
        })
        .await
        .map_err(|_| CloudError::Unreachable)?
    }
}

async fn request(session: &CloudSession, body: &Value) -> Result<Value, CloudError> {
    cloud_session::api(
        &session.site_url,
        &session.access_token,
        "POST",
        "/muse-hooks",
        Some(body.clone()),
    )
    .await
}

#[derive(Deserialize)]
pub(super) struct Binding {
    pub agent_id: String,
    pub name: String,
    pub address: String,
    pub relay_workspace_id: String,
    pub base_url: String,
}

/// Worth retrying as is. A Cloudflare Access block is: it comes from the
/// service-token configuration or the Access policy, which the operator can
/// fix without a new device sign-in.
pub(super) fn transient(error: &CloudError) -> bool {
    matches!(
        error,
        CloudError::Unreachable
            | CloudError::AccessBlocked(_)
            | CloudError::Status {
                status: 429 | 500..=599,
                ..
            }
    )
}

pub(super) fn needs_setup(error: &CloudError) -> bool {
    matches!(
        error,
        CloudError::SignedOut
            | CloudError::Rejected
            | CloudError::Status {
                status: 403 | 409 | 424,
                ..
            }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An Access block is fixed by configuration, not a device sign-in, so
    /// the receiver retries it instead of writing `setup-required`.
    #[test]
    fn an_access_block_is_retried_without_a_new_sign_in() {
        let blocked = CloudError::AccessBlocked("blocked by Cloudflare Access".into());
        assert!(transient(&blocked));
        assert!(!needs_setup(&blocked));
    }
}
