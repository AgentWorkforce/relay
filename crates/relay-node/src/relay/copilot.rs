//! Copilot desktop and VS Code: kernel-held sessions and lifecycle-hook delivery.
//! History acquisition remains in RelayHistory's `copilot` provider.
use crate::relay::codex::turn_hook::TurnInbox;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
/// Copilot's ask-the-user tool, as its hooks name it (`ask_user`, Copilot
/// runtime 1.0.94): its `preToolUse` hands the question to question
/// escalation (`relay::question`).
pub const QUESTION_TOOL: &str = "ask_user";

mod desktop;
pub mod proof;
mod settings;
pub use settings::CopilotSettings;
mod sessions;
pub use sessions::{discover, hook_answer, session};
mod receipts;
pub(crate) use receipts::final_message;
pub(crate) use sessions::recorded_owner;
pub(crate) mod stop_wait;
pub use receipts::{context_accepted, final_answer};
mod delivery;
pub use delivery::send;
mod held;

#[derive(Clone)]
pub struct CopilotConfig {
    pub home: PathBuf,
    pub data_dir: PathBuf,
    inbox: Arc<TurnInbox>,
    helper: Arc<RwLock<PathBuf>>,
    held: Arc<held::Held>,
}
impl std::fmt::Debug for CopilotConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CopilotConfig")
            .field("home", &self.home)
            .field("data_dir", &self.data_dir)
            .finish()
    }
}
impl CopilotConfig {
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> Self {
        let data_dir = env("COPILOT_HOME")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".copilot"));
        let state = home.join(".agentworkforce/desktop/copilot");
        Self {
            home: home.into(),
            data_dir,
            inbox: Arc::new(TurnInbox::open(state.join("claims.json")).retain_claims()),
            helper: Arc::new(RwLock::new(
                std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-relay-node")),
            )),
            held: Arc::default(),
        }
    }
    pub fn sessions(&self) -> PathBuf {
        self.data_dir.join("session-state")
    }
    pub fn state(&self) -> PathBuf {
        self.home.join(".agentworkforce/desktop/copilot")
    }
    pub fn hooks_file(&self) -> PathBuf {
        self.data_dir.join("hooks").join("agent-relay.json")
    }
    pub(super) fn legacy_dev_hooks_file(&self) -> PathBuf {
        self.data_dir.join("hooks").join("agent-relay-dev.json")
    }
    /// The embedder chooses the installed helper, independently of user hook JSON.
    pub fn set_helper(&self, executable: PathBuf) {
        *self.helper.write().unwrap_or_else(|e| e.into_inner()) = executable;
    }
    fn helper(&self) -> PathBuf {
        self.helper
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn enabled(&self) -> bool {
        settings::installed_state(self).unwrap_or(false)
    }
    fn prepare(&self) -> std::io::Result<()> {
        crate::platform::fs::create_private_dir_all(&self.state())
    }
}

#[cfg(test)]
mod tests;

/// Aliases share their owner's hook inbox. A replaced registration is not an
/// alias and cannot acquire the replacement's delivery binding.
pub(crate) fn delivery_registration(
    store: &crate::relay::store::Store,
    registration: &crate::relay::store::Registration,
) -> Option<crate::relay::store::Registration> {
    if registration.target.kind != crate::relay::store::SessionKind::Copilot {
        return Some(registration.clone());
    }
    let owner = store.registration_for(&registration.target)?;
    if registration.agent_id == owner.agent_id && registration.registered_at != owner.registered_at
    {
        return None;
    }
    owner
        .agent_ids()
        .contains(&registration.agent_id)
        .then(|| owner.clone())
}
