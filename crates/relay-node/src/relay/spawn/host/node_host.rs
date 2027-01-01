//! The `NodeHost` implementation bridging `SpawnNode` back into `Core`.

use super::super::lifecycle::{self, NodeSeen, WorkCounts};
use super::super::node::{NodeHost, NodeInfo, NodeLink};
use super::super::resources;
use super::super::wire::{
    self, Advertisement, Configured, HarnessId, InventoryAgent, Invoke, Live, SpawnFailure,
};
use super::CoreHost;
use crate::relay::harness;
use crate::relay::state::{Level, SpawnSlots, SpawnState, SpawnStatus};
use crate::relay::workspace::Secret;
use chrono::Utc;
use futures_util::future::BoxFuture;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::Notify;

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
