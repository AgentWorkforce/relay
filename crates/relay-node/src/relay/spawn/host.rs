//! Running the spawn node for the core: starting and stopping it with the
//! settings and the workspace, what it advertises, and the core as the node
//! sees it (`CoreHost`).

use super::lifecycle::{self, NodeSeen, WorkCounts};
use super::node::{NodeConfig, NodeHost, NodeInfo, NodeLink, SpawnNode, GATE_ONLY_UNAVAILABLE};

/// How a gate-only install's unavailable reason starts, the desktop's own
/// included.
const GATE_ONLY_UNAVAILABLE_PREFIX: &str = "Spawning is unavailable on this computer: ";
use super::node_name;
use super::resources;
use super::wire::{
    self, Advertisement, Configured, HarnessConfigured, HarnessId, InventoryAgent, Invoke, Live,
    LiveAgent, SpawnFailure, MAX_RECENT_FOLDERS,
};
use crate::relay::cloud_session::RelayNodeCredential;
use crate::relay::daemon::Core;
use crate::relay::harness;
use crate::relay::push::PushState;
use crate::relay::state::{Level, SpawnSlots, SpawnState, SpawnStatus};
use crate::relay::store::Store;
use crate::relay::workspace::{is_node_key, validated_base_url, Secret};
use chrono::Utc;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use tokio::sync::Notify;

impl Core {
    /// Starts a single-flight refresh of privacy-safe folder suggestions.
    /// The connection keeps serving heartbeats and frames from its last cache
    /// while filesystem checks run on the blocking pool.
    fn refresh_spawn_folder_suggestions(self: &Arc<Self>) {
        if !self.spawn_settings().allow_teammates {
            self.ledger().lock().recent_folders.clear();
            return;
        }
        let ledger = self.ledger();
        {
            let mut state = ledger.lock();
            if state.refreshing_folders {
                return;
            }
            state.refreshing_folders = true;
        }
        let candidates = self.store.read(Store::spawn_folder_candidates);
        let home: PathBuf = self.config.home.components().collect();
        let core = Arc::clone(self);
        tokio::spawn(async move {
            let folders = tokio::task::spawn_blocking(move || {
                existing_spawn_folders(candidates, &home, MAX_RECENT_FOLDERS)
            })
            .await;
            let publish = core.spawn_settings().allow_teammates;
            let ledger = core.ledger();
            let changed = {
                let mut state = ledger.lock();
                state.refreshing_folders = false;
                match folders {
                    Ok(folders) if publish && folders != state.recent_folders => {
                        state.recent_folders = folders;
                        true
                    }
                    Ok(_) if !publish => {
                        state.recent_folders.clear();
                        false
                    }
                    _ => false,
                }
            };
            if changed {
                ledger.changed.notify_one();
            }
        });
    }

    /// The node this computer should run now, if any: spawns are on, there
    /// is a workspace, and a harness it can spawn is installed. On a
    /// gate-only install, also the desktop's relay-node credential for
    /// Control's bridge ([`CloudAccess::relay_node_credential`]).
    ///
    /// [`CloudAccess::relay_node_credential`]: crate::relay::cloud_session::CloudAccess::relay_node_credential
    pub(crate) fn wanted_spawn_node(&self) -> Result<NodeConfig, Option<String>> {
        let settings = self.spawn_settings();
        if !settings.accept {
            return Err(None);
        }
        let workspace = self
            .workspace()
            .ok_or_else(|| Some("No Agent Relay workspace on this computer.".to_string()))?;
        // A gate-only install keeps the node token in Control, which
        // bridges the node's socket for a node holding a relay-node
        // credential (`sh_wk_…` with its Control origin). The desktop mints
        // that credential and hands it over here, in memory: it is the
        // node's alone, never the workspace's, so nothing that saves or
        // compares the workspace key (spawn intents, registrations) ever
        // holds it, and it goes nowhere but Control. Without one there is
        // no bridge to spawn through: reported as unavailable, in the
        // desktop's words when it gave a reason, never hidden.
        let desktop_credential = workspace.is_gate_only();
        let (workspace_key, control_url, name) = if desktop_credential {
            let node = gate_node_credential(self.plugins.cloud.relay_node_credential())?;
            let name = self.bound_node_name(&node);
            (node.token, Some(node.control_url), name)
        } else {
            (
                workspace.key,
                workspace.control_url,
                node_name(&self.machine_prefix),
            )
        };
        let harnesses = self.plugins.spawner.offered();
        if harnesses.is_empty() {
            return Err(Some(
                "No agent command line Agent Relay can spawn is installed on this computer.".into(),
            ));
        }
        Ok(NodeConfig {
            base_url: workspace.base_url,
            workspace_key,
            control_url,
            node_name: name,
            version: self.config.version.clone(),
            app_data_dir: self.config.app_data_dir.clone(),
            harnesses,
            repositories: settings.repositories,
            desktop_credential,
            chosen_name: settings.node_name,
        })
    }

    /// The name this computer's spawn node is configured under (before any
    /// alternate it took): on a gate-only install with the desktop's
    /// relay-node credential, the name Control bound it to; otherwise the
    /// computer's own ([`node_name`]).
    pub(crate) fn own_spawn_node_name(&self) -> String {
        match self
            .workspace()
            .filter(|w| w.is_gate_only())
            .map(|_| gate_node_credential(self.plugins.cloud.relay_node_credential()))
        {
            Some(Ok(node)) => self.bound_node_name(&node),
            _ => node_name(&self.machine_prefix),
        }
    }

    /// The name `node` is bound to, or the computer's own when it names none.
    fn bound_node_name(&self, node: &RelayNodeCredential) -> String {
        Some(node.node_name.trim())
            .filter(|name| !name.is_empty())
            .map_or_else(|| node_name(&self.machine_prefix), str::to_string)
    }

    /// Whether the spawn node, or the reason there is none, is not what
    /// [`Core::wanted_spawn_node`] asks for now. A gate-only install's
    /// node follows the desktop's relay-node credential, which a
    /// rediscovery of an unchanged workspace does not see change.
    pub(crate) fn spawn_node_outdated(&self) -> bool {
        let wanted = self.wanted_spawn_node();
        // A reconciliation holding the lock may have read the state before
        // the change: one more is harmless.
        let Ok(running) = self.spawn_node.try_lock() else {
            return true;
        };
        match (running.as_ref(), wanted) {
            (Some(node), Ok(config)) => node.config() != &config,
            (None, Err(error)) => self.status().spawn.map(|spawn| spawn.error) != Some(error),
            _ => true,
        }
    }

    /// Starts, replaces or stops the spawn node to match the settings and
    /// the workspace.
    pub async fn sync_spawn_node(&self) {
        let mut running = self.spawn_node.lock().await;
        // Read the desired state only after this reconciliation owns the
        // lock. A pass that snapshots an old workspace before waiting here
        // must not replace the node a newer pass just started.
        let wanted = self.wanted_spawn_node();
        if let (Some(node), Ok(config)) = (running.as_ref(), &wanted) {
            if node.config() == config {
                // The maximum or teammates may have changed: a heartbeat
                // carries them at once.
                self.spawn_places_changed();
                return;
            }
        }
        self.clear_subscription_usage();
        if let Some(node) = running.take() {
            node.stop().await;
        }
        match wanted {
            Ok(config) => {
                let host = Arc::new(CoreHost(self.me.clone()));
                let results = self.ledger().results.clone();
                *running = Some(SpawnNode::start_with(config, host, results));
                // Reconcile with the sessions that really run before the
                // first inventory goes far.
                self.schedule_spawn_observation(true);
            }
            Err(error) => {
                self.hub.update(|status| {
                    status.spawn = Some(SpawnStatus {
                        error,
                        harness_descriptors: Some(harness::published()),
                        ..SpawnStatus::default()
                    })
                });
                self.ledger().lock().node = None;
                self.mirror_spawned_push(SpawnState::Off);
            }
        }
    }

    pub(crate) async fn stop_spawn_node(&self) {
        self.clear_subscription_usage();
        if let Some(node) = self.spawn_node.lock().await.take() {
            node.stop().await;
        }
    }

    /// Spawned agents have no push channel of their own: the node's
    /// connection stands in for theirs.
    fn mirror_spawned_push(&self, state: SpawnState) {
        let names: Vec<String> = self.store.read(|store| {
            store
                .registrations
                .iter()
                .filter(|r| r.spawn.is_some())
                .map(|r| r.name.clone())
                .collect()
        });
        self.hub.update(|status| {
            for name in names {
                match state {
                    SpawnState::Live => {
                        status.push.insert(name, PushState::Live);
                    }
                    SpawnState::Connecting => {
                        status.push.insert(name, PushState::Connecting);
                    }
                    SpawnState::Waiting | SpawnState::Off => {
                        status.push.remove(&name);
                    }
                }
            }
        });
    }

    /// Each offered harness's subscription usage from the host's snapshot
    /// (`spawn::usage`), in its bounded wire form. Read from memory, so it
    /// never holds a heartbeat up; a harness the host has nothing for is
    /// left out rather than reported as unused.
    fn subscription_usage(
        &self,
        harnesses: &[HarnessId],
        now: chrono::DateTime<Utc>,
    ) -> std::collections::BTreeMap<&'static str, Value> {
        let Some(source) = &self.plugins.subscription_usage else {
            return Default::default();
        };
        self.store.read(|store| {
            let settings = super::settings::SpawnSettings::of(store);
            let offered: Vec<_> = harnesses
                .iter()
                .copied()
                .filter(|id| {
                    settings.accept
                        && settings.share_usage
                        && settings.billing(*id) != super::wire::Billing::Api
                })
                .collect();
            source.set_offered(&offered);
            offered
                .into_iter()
                .filter_map(|harness| {
                    let usage = source.usage(harness)?.to_json(now)?;
                    Some((harness.name(), usage))
                })
                .collect()
        })
    }

    pub(crate) fn clear_subscription_usage(&self) {
        if let Some(source) = &self.plugins.subscription_usage {
            source.set_offered(&[]);
        }
    }

    /// Keep version probes off the node connection. Initially advertise
    /// model-only support and publish another heartbeat when that changes.
    fn advertised_effort(&self, harness: HarnessId) -> bool {
        if harness != crate::relay::harness::devin::ID {
            return true;
        }
        let ledger = self.ledger();
        let mut state = ledger.lock();
        let cached = state.devin_effort;
        if state.probing_devin {
            return cached;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return cached;
        };
        state.probing_devin = true;
        drop(state);
        let spawner = self.plugins.spawner.clone();
        runtime.spawn(async move {
            let supported = tokio::task::spawn_blocking(move || spawner.supports_effort(harness))
                .await
                .unwrap_or(false);
            let mut state = ledger.lock();
            state.probing_devin = false;
            if state.devin_effort != supported {
                state.devin_effort = supported;
                drop(state);
                ledger.changed.notify_one();
            }
        });
        cached
    }

    /// What the node says about itself now: the configured facts, and the
    /// live ones measured for this frame.
    pub(super) fn spawn_advertisement(
        &self,
        harnesses: &[HarnessId],
        repositories: &[String],
    ) -> Advertisement {
        let settings = self.spawn_settings();
        let recent_folders = settings
            .allow_teammates
            .then(|| self.ledger().lock().recent_folders.clone());
        // Another account owns the node: it offers no spawns until released.
        let harnesses = if self.spawns_blocked() {
            &[]
        } else {
            harnesses
        };
        let registrations = self.spawned_registrations();
        let now = Utc::now();
        let ledger = self.ledger();
        let mut state = ledger.lock();
        let slots = self.slots_in(&state);
        let mut work = WorkCounts::default();
        let mut agents = Vec::new();
        for registration in &registrations {
            let record = state
                .agents
                .get(&registration.name)
                .cloned()
                .unwrap_or_default();
            let (process, evidence) = (record.process_evidence(now), record.work_evidence(now));
            if record.holds_slot() {
                work.add(evidence.state);
            }
            agents.push(LiveAgent {
                name: registration.name.clone(),
                agent_id: registration.agent_id.clone(),
                harness: registration
                    .spawn
                    .as_ref()
                    .map(|s| s.harness.clone())
                    .unwrap_or_default(),
                holds_slot: record.holds_slot(),
                process,
                work: evidence,
            });
        }
        state.advertised_free = slots.free();
        let reclaimed = state.reclaimed.iter().cloned().collect();
        drop(state);
        Advertisement {
            configured: Configured {
                max_agents: settings.max_agents,
                machine: self.host_label(),
                teammates: settings.allow_teammates,
                repositories: repositories.to_vec(),
                recent_folders,
                harnesses: harnesses
                    .iter()
                    .map(|harness| HarnessConfigured {
                        supports_effort: self.advertised_effort(*harness),
                        harness: *harness,
                        billing: settings.billing(*harness),
                        full_access: settings.full_access(*harness),
                        accounts: super::account::offered(
                            self.plugins.spawner.as_ref(),
                            *harness,
                            crate::relay::paths::home().ok().as_deref(),
                        ),
                        default_login: self.plugins.spawner.is_available(*harness),
                    })
                    .collect(),
            },
            live: Live {
                observed_at: lifecycle::iso(now),
                slots,
                work,
                resources: resources::sample(),
                agents,
                reclaimed,
                usage: self.subscription_usage(harnesses, now),
            },
        }
    }
}

/// The core, as the spawn node sees it.
pub(super) struct CoreHost(pub(super) Weak<Core>);

impl NodeHost for CoreHost {
    fn invoke(&self, link: NodeLink, invoke: Invoke) -> BoxFuture<'static, Value> {
        let core = self.0.upgrade();
        Box::pin(async move {
            let Some(core) = core else {
                return match invoke {
                    Invoke::Spawn(r) => wire::action_failure(
                        &r.invocation_id,
                        &SpawnFailure {
                            code: wire::TARGET_UNAVAILABLE,
                            message: "Agent Relay on this computer is stopping".into(),
                            node: link.node.node_name.clone(),
                            harness: Some(r.harness),
                            active: None,
                            reserved: None,
                            max: None,
                            observed_at: lifecycle::iso(Utc::now()),
                            retryable: true,
                        },
                        link.error_details,
                    ),
                    Invoke::Release(r) => {
                        wire::action_error(&r.invocation_id, "release_failed: stopping")
                    }
                    Invoke::Other { invocation_id } => {
                        wire::action_error(&invocation_id, "handler_unavailable")
                    }
                };
            };
            match invoke {
                Invoke::Spawn(request) => core.answer_spawn(link, request).await,
                Invoke::Release(request) => core.answer_release(request).await,
                Invoke::Other { invocation_id } => {
                    wire::action_error(&invocation_id, "handler_unavailable")
                }
            }
        })
    }

    fn inventory(&self, node: &NodeInfo) -> Vec<InventoryAgent> {
        self.0
            .upgrade()
            .map(|core| {
                core.save_unsaved();
                core.carry_over_spawned(node);
                core.spawned_inventory(node)
            })
            .unwrap_or_default()
    }

    fn deliver(&self, agent: &str, frame: Value) {
        let Some(core) = self.0.upgrade() else {
            return;
        };
        let ours = core.store.read(|store| {
            store
                .registrations
                .iter()
                .any(|r| r.name == agent && r.spawn.is_some())
        });
        if ours {
            core.wake(agent.to_string(), Some(frame));
        }
    }

    fn state(&self, mut status: SpawnStatus) {
        let Some(core) = self.0.upgrade() else {
            return;
        };
        let state = status.state;
        if state != SpawnState::Live {
            core.clear_subscription_usage();
        }
        {
            let ledger = core.ledger();
            let mut ledger = ledger.lock();
            let now = Utc::now();
            ledger.node = match (state, ledger.node) {
                (SpawnState::Live, _) => Some(NodeSeen::Reached(now)),
                (SpawnState::Waiting, Some(NodeSeen::Down(since))) => Some(NodeSeen::Down(since)),
                (SpawnState::Waiting, _) => Some(NodeSeen::Down(now)),
                (SpawnState::Connecting, seen) => seen,
                (SpawnState::Off, _) => None,
            };
        }
        if state != SpawnState::Off {
            status.slots = Some(core.spawn_slots());
        }
        status.harness_descriptors = Some(harness::published());
        core.dress_spawn_status(&mut status);
        core.hub.update(|snapshot| snapshot.spawn = Some(status));
        core.mirror_spawned_push(state);
        if state == SpawnState::Live {
            // Anything sent while the node was down.
            let names: Vec<String> = core.store.read(|store| {
                store
                    .registrations
                    .iter()
                    .filter(|r| r.spawn.is_some())
                    .map(|r| r.name.clone())
                    .collect()
            });
            for name in names {
                core.request_drain(&name);
            }
        }
    }

    fn advertisement(&self, harnesses: &[HarnessId], repositories: &[String]) -> Advertisement {
        match self.0.upgrade() {
            Some(core) => core.spawn_advertisement(harnesses, repositories),
            None => Advertisement {
                configured: Configured {
                    max_agents: lifecycle::DEFAULT_MAX_AGENTS,
                    machine: String::new(),
                    teammates: false,
                    repositories: repositories.to_vec(),
                    recent_folders: None,
                    harnesses: Vec::new(),
                },
                live: Live {
                    observed_at: lifecycle::iso(Utc::now()),
                    slots: SpawnSlots::default(),
                    work: WorkCounts::default(),
                    resources: resources::Resources::default(),
                    agents: Vec::new(),
                    reclaimed: Vec::new(),
                    usage: Default::default(),
                },
            },
        }
    }

    fn prepare_advertisement(&self) {
        if let Some(core) = self.0.upgrade() {
            core.refresh_spawn_folder_suggestions();
        }
    }

    fn heartbeat_sent(&self) {
        if let Some(core) = self.0.upgrade() {
            core.ledger().lock().node = Some(NodeSeen::Reached(Utc::now()));
        }
    }

    fn changed(&self) -> Arc<Notify> {
        self.0
            .upgrade()
            .map(|core| core.ledger().changed.clone())
            .unwrap_or_default()
    }

    fn claim_now(&self) -> Arc<Notify> {
        self.0
            .upgrade()
            .map(|core| core.ledger().claim_now.clone())
            .unwrap_or_default()
    }

    fn claim(&self, node: &NodeInfo, token: &Secret) {
        if let Some(core) = self.0.upgrade() {
            core.check_spawn_claim(node, token);
        }
    }

    fn refused(&self, message: String) {
        if let Some(core) = self.0.upgrade() {
            core.hub.activity(Level::Warning, message);
        }
    }

    fn sent(&self, frame: &Value) {
        let invocation = frame["invocation_id"].as_str();
        if let (Some(core), Some(invocation)) = (self.0.upgrade(), invocation) {
            core.release_result_sent(invocation);
            core.failed_spawn_result_sent(invocation);
        }
    }

    fn connected(&self, link: NodeLink) -> BoxFuture<'static, ()> {
        let core = self.0.upgrade();
        Box::pin(async move {
            if let Some(core) = core {
                core.restore_spawn_origins(&link.node).await;
                core.recover_spawns(&link).await;
            }
        })
    }
}

fn existing_spawn_folders(candidates: Vec<String>, home: &Path, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    candidates
        .into_iter()
        .filter(|folder| Path::new(folder) != home && Path::new(folder).is_dir())
        .take(limit)
        .collect()
}

/// The relay-node credential a gate-only install's node reaches Control's
/// bridge with: the desktop's, when it is one (`sh_wk_…`) with a bare https
/// Control origin. Otherwise why spawning is unavailable: the desktop's own
/// reason (`Err(Some(…))`), or [`GATE_ONLY_UNAVAILABLE`].
fn gate_node_credential(
    held: Result<RelayNodeCredential, Option<String>>,
) -> Result<RelayNodeCredential, Option<String>> {
    let unavailable = || Some(GATE_ONLY_UNAVAILABLE.to_string());
    match held {
        Ok(node) => {
            let control_url = validated_base_url(&node.control_url)
                .filter(|_| is_node_key(node.token.expose()))
                .ok_or_else(unavailable)?;
            Ok(RelayNodeCredential {
                control_url,
                ..node
            })
        }
        Err(Some(reason)) if !reason.trim().is_empty() => Err(Some(format!(
            "{GATE_ONLY_UNAVAILABLE_PREFIX}{}",
            reason.trim()
        ))),
        Err(_) => Err(unavailable()),
    }
}

#[cfg(test)]
mod folder_tests {
    use super::*;

    #[test]
    fn suggestions_exclude_home_and_missing_paths_before_the_limit() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let missing = root.path().join("missing").to_string_lossy().into_owned();
        let mut existing = Vec::new();
        for index in 0..11 {
            let folder = root.path().join(format!("folder-{index}"));
            std::fs::create_dir(&folder).unwrap();
            existing.push(folder.to_string_lossy().into_owned());
        }
        let candidates = [
            vec![home.to_string_lossy().into_owned(), missing],
            existing.clone(),
        ]
        .concat();

        assert_eq!(
            existing_spawn_folders(candidates, &home, 10),
            existing[..10]
        );
        assert!(existing_spawn_folders(existing, &home, 0).is_empty());
    }
}
