//! Runtime state accessors, workspace discovery, push pump, and shutdown methods on [`Core`].

use super::Core;
use crate::relay::backoff::{BackoffNotice, WorkspaceScope};
use crate::relay::push::{PushSignal, PushTarget};
use crate::relay::state::{Hub, Level, Status, Verification};
use crate::relay::store::Registration;
use crate::relay::workspace::{self, Secret, Workspace};
use crate::relay::{app_store, daemon::Config};
use anyhow::Result;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

impl Core {
    /// This core, for work that outlives the call that starts it.
    pub(crate) fn arc(&self) -> Option<Arc<Core>> {
        self.me.upgrade()
    }

    /// The workspace last discovered.
    pub fn workspace(&self) -> Option<Workspace> {
        self.workspace
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn hub(&self) -> &Hub {
        &self.hub
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn status(&self) -> Status {
        self.hub.snapshot()
    }

    pub fn relaycast_scope(&self, base_url: &str, key: &Secret) -> WorkspaceScope {
        let label = self
            .workspace()
            .filter(|workspace| workspace.base_url == base_url && workspace.key == *key)
            .and_then(|_| {
                let workspace = self.status().workspace;
                workspace.workspace_name.or(workspace.workspace_id)
            })
            .unwrap_or_else(|| "this workspace".into());
        WorkspaceScope::credential(base_url, key, label)
    }

    pub(crate) fn relaycast_registration_scope(
        &self,
        registration: &Registration,
        agent_token: &Secret,
    ) -> WorkspaceScope {
        if registration.gate.is_some() {
            return self.relaycast_gate_scope(&registration.base_url);
        }
        let key = self
            .key_for(registration)
            .unwrap_or_else(|| agent_token.clone());
        self.relaycast_scope(&registration.base_url, &key)
    }

    /// The one backoff scope of every agent enrolled through the gate at
    /// `gate_url`: Relaycast's 429s pass through the gate for its one
    /// workspace, not for one agent's rotating token. Keyed by the gate
    /// alone, so it is the same before and after the device token is first
    /// read (a delivery read after a restart can come first).
    pub(crate) fn relaycast_gate_scope(&self, gate_url: &str) -> WorkspaceScope {
        let label = self
            .workspace()
            .filter(|workspace| {
                workspace.gate_url.as_deref() == Some(gate_url) || workspace.base_url == gate_url
            })
            .and_then(|_| {
                let workspace = self.status().workspace;
                workspace.workspace_name.or(workspace.workspace_id)
            })
            .unwrap_or_else(|| "this workspace".into());
        WorkspaceScope::id(gate_url, "relaygate", label)
    }

    pub(crate) fn relaycast_workspace_id_scope(
        &self,
        base_url: &str,
        workspace_id: &str,
        label: impl Into<String>,
    ) -> WorkspaceScope {
        WorkspaceScope::id(base_url, workspace_id, label)
    }

    pub(crate) fn relaycast_poll_allowed(&self, workspace: &WorkspaceScope) -> bool {
        self.relaycast_backoff.allowed(workspace)
    }

    pub(crate) fn relaycast_write_allowed(&self, workspace: &WorkspaceScope) -> bool {
        self.relaycast_backoff.allowed_write(workspace)
    }

    pub fn observe_relaycast_result<T>(
        &self,
        workspace: &WorkspaceScope,
        result: &relaycast::Result<T>,
    ) {
        match result {
            Ok(_) => self.relaycast_backoff.record_success(workspace),
            Err(error) => {
                if let Some(notice) = self.relaycast_backoff.record_error(workspace, error) {
                    self.report_relaycast_backoff(workspace, &notice);
                }
                self.schedule_verification_after_refusal(workspace, error);
            }
        }
    }

    pub(super) fn report_relaycast_backoff(
        &self,
        workspace: &WorkspaceScope,
        notice: &BackoffNotice,
    ) {
        self.hub
            .activity(Level::Warning, notice.message(workspace.label()));
    }

    /// The workspace this daemon uses now: the `agent-relay` CLI's when it
    /// selects one, else the signed-in account's (`workspace::resolve`).
    /// `None` when neither names one or the one selected may not be used.
    pub fn discover(&self) -> Option<Workspace> {
        self.discovery().ok().flatten()
    }

    /// Like [`Core::discover`], with the printable reason the selected
    /// workspace may not be used: the CLI's, or in a build for its own site
    /// the account's.
    fn discovery(&self) -> Result<Option<Workspace>, workspace::Refusal> {
        let env = |key: &str| self.config.env.get(key).cloned();
        workspace::resolve_for_site(
            app_store::load_cloud(&self.config.app_data_dir).as_ref(),
            &env,
            &self.config.home,
            crate::relay::links::built_in_site_url(),
        )
    }

    /// The local half of `refresh_workspace`: records the workspace
    /// discovery finds now, and answers whether Relaycast is still to be
    /// asked about it. Nothing here waits on the network.
    pub fn rediscover_workspace(&self) -> bool {
        let (found, problem) = match self.discovery() {
            Ok(found) => (found, None),
            Err(refusal) => (None, Some(refusal.activity())),
        };
        let new_problem = {
            let mut reported = self
                .discovery_problem
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let new = problem.is_some() && *reported != problem;
            *reported = problem.clone();
            new
        };
        if let (true, Some(problem)) = (new_problem, &problem) {
            self.hub.activity(Level::Warning, problem.clone());
        }
        let changed = {
            let mut current = self.workspace.lock().unwrap_or_else(|e| e.into_inner());
            let changed = *current != found;
            *current = found.clone();
            changed
        };
        if changed {
            self.publish_rediscovered_workspace(found.as_ref());
            match &found {
                Some(workspace) => self.hub.activity(
                    Level::Info,
                    format!(
                        "Using the Agent Relay workspace from {} at {}.",
                        workspace.source.describe(),
                        workspace.base_url
                    ),
                ),
                // A refused selection was reported above.
                None if problem.is_some() => {}
                None => self.hub.activity(
                    Level::Warning,
                    "Run `relay init` or sign in to use an Agent Relay workspace.",
                ),
            }
            // The spawn node follows the workspace. At start the first agent
            // sync can run before discovery, and nothing else would bring
            // the node up once the workspace is found.
            self.sync_spawn_node_soon();
        } else if found.as_ref().is_some_and(Workspace::is_gate_only) && self.spawn_node_outdated()
        {
            // A gate-only install's node follows the desktop's relay-node
            // credential (`CloudAccess::relay_node_credential`), which can
            // be minted, replaced or forgotten while the workspace stays
            // the same: the desktop rediscovers to have it read again.
            self.sync_spawn_node_soon();
        }
        let verification = self.status().workspace.verification;
        found.is_some()
            && (changed
                || matches!(
                    verification,
                    Verification::Pending | Verification::Unreachable
                ))
    }

    /// Reconciles the spawn node in the background, when there is a
    /// runtime to do it on.
    pub(crate) fn sync_spawn_node_soon(&self) {
        if let (Some(core), Ok(runtime)) = (self.arc(), tokio::runtime::Handle::try_current()) {
            runtime.spawn(async move { core.sync_spawn_node().await });
        }
    }

    /// Keeps one push channel per target (the delivery runtime's call). A
    /// stopped channel leaves the snapshot through its `Stopped` signal.
    pub async fn sync_push(&self, targets: Vec<PushTarget>) {
        self.push.lock().await.sync(targets).await;
    }

    /// Folds push signals into the status snapshot, handing wakes to
    /// `on_wake`, for the daemon's life.
    pub async fn pump_push_signals(
        self: Arc<Core>,
        mut signals: mpsc::UnboundedReceiver<PushSignal>,
        on_wake: impl Fn(String, Option<serde_json::Value>) + Send + 'static,
    ) {
        while let Some(signal) = signals.recv().await {
            match signal {
                PushSignal::State { agent, state } => {
                    self.hub.update(|status| {
                        status.push.insert(agent, state);
                    });
                }
                PushSignal::Stopped { agent } => {
                    self.hub.update(|status| {
                        status.push.remove(&agent);
                    });
                }
                PushSignal::Wake { agent, frame } => on_wake(agent, frame),
                PushSignal::Presence { target, sent_at } => {
                    self.record_push_presence(&target, sent_at);
                }
                PushSignal::Backoff { workspace, notice } => {
                    self.report_relaycast_backoff(&workspace, &notice);
                }
            }
        }
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    pub fn shutdown_requested(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Whether shutdown was requested: no new work starts.
    pub(crate) fn stopping(&self) -> bool {
        *self.shutdown.borrow()
    }

    /// Stops every push channel and tells clients the daemon is going.
    pub async fn stop(&self) {
        self.shutdown.send_replace(true);
        // Leased provider credentials never outlive the core.
        self.credential_leases.close();
        self.hub.shutting_down();
        self.push.lock().await.stop().await;
        self.stop_spawn_node().await;
    }
}
