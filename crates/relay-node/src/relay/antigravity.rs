//! Antigravity: kernel-held conversations, transcript-witnessed caller
//! identification, and lifecycle-hook delivery (`~/.gemini/config/hooks.json`).
//!
//! Two hosts run Antigravity conversations, and both read that hooks file:
//! - the desktop app, whose bundled `language_server` keeps its conversations
//!   in `~/.gemini/antigravity`;
//! - the `agy` CLI, which is its own language server and keeps its
//!   conversations in `~/.gemini/antigravity-cli`.
//!
//! Passive history acquisition remains in RelayHistory's `antigravity` provider.
use crate::relay::codex::turn_hook::{ProbeClaim, TurnInbox};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub mod call;
pub mod caller;
mod delivery;
mod hook_proof;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod live_tests;
mod programs;
pub mod proof;
mod receipts;
mod sessions;
pub(crate) use sessions::{activity, hook_with_advisory, owners};
mod settings;
mod shell;
mod sidecar_settings;
#[cfg(test)]
mod tests;
mod wake;

pub use delivery::{
    claim_input, release_input, send, send_connect, InputClaim, InputTaken, CONNECT_BINDING,
};
pub use proof::Host;
pub use receipts::final_answer;
pub use sessions::{discover, hook_answer, session};
pub use settings::{AntigravitySettings, QUESTION_FLAG, SETTING as DIRECT_DELIVERY_SETTING};
/// Antigravity's ask-the-user tool, as its hooks name it (`ask_question`,
/// agy 1.6.1): its `PreToolUse` hands the question to question escalation
/// (`relay::question`).
pub const QUESTION_TOOL: &str = "ask_question";
pub use wake::wake_candidate;

#[derive(Clone)]
pub struct AntigravityConfig {
    pub home: PathBuf,
    pub data_dir: PathBuf,
    /// The `agy` CLI's own data folder (`~/.gemini/antigravity-cli`).
    pub cli_data_dir: PathBuf,
    pub config_dir: PathBuf,
    inbox: Arc<TurnInbox>,
    /// Input claims (`claim_input`) whose release could not be recorded,
    /// by claim id, retried before that message is claimed again.
    input_releases: Arc<Mutex<HashMap<String, ProbeClaim>>>,
    /// Recent sidecar nudges by claim ID. The hook still owns each message.
    wake_attempts: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    /// Which chat each `run_command` that calls Agent Relay is (`call`).
    calls: Arc<Mutex<call::Calls>>,
    helper: Arc<RwLock<PathBuf>>,
    build: Arc<RwLock<crate::relay::outbound::Build>>,
}

impl std::fmt::Debug for AntigravityConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AntigravityConfig")
            .field("home", &self.home)
            .field("data_dir", &self.data_dir)
            .field("cli_data_dir", &self.cli_data_dir)
            .field("config_dir", &self.config_dir)
            .finish()
    }
}

impl AntigravityConfig {
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> Self {
        let data_dir = env("ANTIGRAVITY_APP_DATA_DIR")
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".gemini").join("antigravity"));
        let cli_data_dir = home.join(".gemini").join("antigravity-cli");
        let config_dir = home.join(".gemini").join("config");
        let state = home
            .join(".agentworkforce")
            .join("desktop")
            .join("antigravity");
        Self {
            home: home.into(),
            data_dir,
            cli_data_dir,
            config_dir,
            inbox: Arc::new(TurnInbox::open(state.join("claims.json")).retain_claims()),
            input_releases: Arc::default(),
            wake_attempts: Arc::default(),
            calls: Arc::default(),
            helper: Arc::new(RwLock::new(
                std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-relay-node")),
            )),
            build: Arc::new(RwLock::new(crate::relay::outbound::Build::Production)),
        }
    }

    /// The desktop app's conversations folder.
    pub fn conversations(&self) -> PathBuf {
        self.conversations_of(Host::Desktop)
    }

    /// The desktop app's brain folder.
    pub fn brain(&self) -> PathBuf {
        self.brain_of(Host::Desktop)
    }

    /// The desktop app's conversation summaries.
    pub fn summaries_db(&self) -> PathBuf {
        self.summaries_db_of(Host::Desktop)
    }

    /// The data folder `host` keeps its conversations in.
    pub fn data_dir_of(&self, host: Host) -> &Path {
        match host {
            Host::Desktop => &self.data_dir,
            Host::Cli => &self.cli_data_dir,
        }
    }

    pub fn conversations_of(&self, host: Host) -> PathBuf {
        self.data_dir_of(host).join("conversations")
    }

    pub fn brain_of(&self, host: Host) -> PathBuf {
        self.data_dir_of(host).join("brain")
    }

    pub fn summaries_db_of(&self, host: Host) -> PathBuf {
        self.data_dir_of(host).join("conversation_summaries.db")
    }

    /// The folder of per-conversation presence locks: a runtime holds
    /// `presence/<uuid>.lock` open for as long as a conversation is open in
    /// it, idle or not. The CLI always has; the desktop app does from 2.38,
    /// whose `language_server` also closes an idle conversation's database.
    pub fn presence_of(&self, host: Host) -> Option<PathBuf> {
        Some(self.data_dir_of(host).join("presence"))
    }

    /// Which host's folder holds the conversation `sid`, for reads that have
    /// no live runtime to ask (receipts, final answers). The CLI's folder
    /// holds it when it has the conversation's database or its presence lock
    /// (a CLI chat can be open with only its lock). A conversation in neither
    /// folder is read as the desktop's, as before the CLI was known. One in
    /// both is ambiguous, and a folder whose files cannot be inspected
    /// (other than by being absent) fails closed: both are `None`.
    pub fn host_of_conversation(&self, sid: &str) -> Option<Host> {
        if !crate::relay::store::is_uuid(sid) {
            return None;
        }
        let exists = |path: PathBuf| match std::fs::metadata(path) {
            Ok(meta) => Some(meta.is_file()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        };
        let desktop = exists(
            self.conversations_of(Host::Desktop)
                .join(format!("{sid}.db")),
        )?;
        let cli = exists(self.conversations_of(Host::Cli).join(format!("{sid}.db")))?
            || match self.presence_of(Host::Cli) {
                Some(dir) => exists(dir.join(format!("{sid}.lock")))?,
                None => false,
            };
        match (desktop, cli) {
            (true, true) => None,
            (false, true) => Some(Host::Cli),
            _ => Some(Host::Desktop),
        }
    }

    pub fn hooks_file(&self) -> PathBuf {
        self.config_dir.join("hooks.json")
    }

    pub fn state(&self) -> PathBuf {
        self.home
            .join(".agentworkforce")
            .join("desktop")
            .join("antigravity")
    }

    pub fn set_helper(&self, executable: PathBuf) {
        *self.helper.write().unwrap_or_else(|e| e.into_inner()) = executable;
    }

    pub fn set_build(&self, build: crate::relay::outbound::Build) {
        *self.build.write().unwrap_or_else(|e| e.into_inner()) = build;
    }

    fn build(&self) -> crate::relay::outbound::Build {
        self.build.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn helper(&self) -> PathBuf {
        self.helper
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn calls(&self) -> std::sync::MutexGuard<'_, call::Calls> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn enabled(&self) -> bool {
        settings::installed_state(self).unwrap_or(false)
    }

    fn prepare(&self) -> std::io::Result<()> {
        crate::platform::fs::create_private_dir_all(&self.state())
    }
}

#[cfg(not(test))]
pub(super) const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(test)]
pub(super) const LOCK_TIMEOUT: Duration = Duration::from_millis(100);

/// Aliases share their owner's hook inbox. A replaced registration is not an
/// alias and cannot acquire the replacement's delivery binding.
pub(crate) fn delivery_registration(
    store: &crate::relay::store::Store,
    registration: &crate::relay::store::Registration,
) -> Option<crate::relay::store::Registration> {
    if registration.target.kind != crate::relay::store::SessionKind::Antigravity {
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
