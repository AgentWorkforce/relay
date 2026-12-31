//! What a spawn node advertises about its configured harnesses and live state,
//! and the node identity used to build `node.register` and `node.heartbeat`.

use super::super::lifecycle::WorkCounts;
use super::super::resources::Resources;
use super::{
    Billing, HarnessId, ModelOptions, ACCOUNT_CAPABILITY, APPROVAL_DEFAULT_CAPABILITY,
    APPROVAL_PROFILE_CAPABILITY, ERROR_DETAILS_CAPABILITY, ERROR_DETAILS_KIND, FORK_CAPABILITY,
    MODEL_OPTIONS_CAPABILITY, NODE_KIND, RELEASE, WIRE_VERSION,
};
use crate::relay::state::{ProcessEvidence, SpawnSlots, UnfinishedWork, WorkEvidence};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// One offered harness, as configured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessConfigured {
    pub supports_effort: bool,
    pub harness: HarnessId,
    pub billing: Billing,
    pub full_access: bool,
    /// The logins a spawn may choose (`account`): the config folders the
    /// owner shares, the default first. Empty for a harness with no
    /// choice, which then lists none.
    pub accounts: Vec<super::super::account::SpawnAccount>,
    /// Its default login can host an agent (`Spawner::is_available`), so
    /// a spawn without `account`, and a fork, can run. `false` for a
    /// harness offered only under a shared login (`Spawner::offered`).
    pub default_login: bool,
}

/// What this node offers in every spawn capability. Most fields are stable
/// between edits; recent folder suggestions change as spawns are saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Configured {
    pub max_agents: u32,
    /// This computer's name, as agent metadata shows it.
    pub machine: String,
    /// Whether workspace owners and admins may spawn here, not only the
    /// node's owner. Cloud enforces it.
    pub teammates: bool,
    /// Owner/name keys of the repositories this computer offers to work in.
    pub repositories: Vec<String>,
    /// Newest-first absolute working folders used by saved spawns. `None`
    /// means the person has not opted into publishing paths to teammates;
    /// `Some(empty)` means they opted in but no saved spawn has a folder.
    pub recent_folders: Option<Vec<String>>,
    /// The harnesses offered, in order.
    pub harnesses: Vec<HarnessConfigured>,
}

/// One agent on this node, as the live advertisement lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveAgent {
    pub name: String,
    pub agent_id: String,
    pub harness: String,
    pub holds_slot: bool,
    pub process: ProcessEvidence,
    pub work: WorkEvidence,
}

/// A place taken back from an agent that ended without being released.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reclaimed {
    pub name: String,
    pub agent_id: String,
    pub unfinished: UnfinishedWork,
}

/// Measured for one frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Live {
    /// ISO-8601, when it was measured.
    pub observed_at: String,
    pub slots: SpawnSlots,
    /// Agents holding places, by what their harness is doing.
    pub work: WorkCounts,
    pub resources: Resources,
    pub agents: Vec<LiveAgent>,
    pub reclaimed: Vec<Reclaimed>,
    /// Each offered harness's subscription usage, already in its bounded
    /// wire form (`usage::HarnessUsage::to_json`), by harness id. A harness
    /// missing here advertises no `usage`.
    pub usage: BTreeMap<&'static str, Value>,
}

/// Everything the node says about itself in one frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Advertisement {
    pub configured: Configured,
    pub live: Live,
}

fn evidence(state: &impl serde::Serialize, at: &Option<String>) -> Value {
    json!({"state": state, "at": at})
}

impl Advertisement {
    fn configured_for(&self, harness: &HarnessConfigured) -> Value {
        let mut configured = json!({
            "harness": harness.harness.name(),
            "billing": harness.billing.name(),
            "full_access": harness.full_access,
            "max_agents": self.configured.max_agents,
            "repositories": self.configured.repositories,
            "node_kind": NODE_KIND,
            "machine": self.configured.machine,
            "teammates": self.configured.teammates,
        });
        let efforts = ModelOptions::efforts(harness.harness);
        if !efforts.is_empty()
            && (harness.harness != crate::relay::harness::droid::ID
                || crate::relay::harness::droid::unavailable_reason().is_none())
        {
            let efforts = if harness.supports_effort {
                efforts
            } else {
                &[]
            };
            configured["model_options"] = json!({"version":1,"reasoning_efforts":efforts});
        }
        if let Some(folders) = &self.configured.recent_folders {
            configured["recent_folders"] = json!(folders);
        }
        if !harness.accounts.is_empty() {
            configured["accounts"] = harness
                .accounts
                .iter()
                .map(super::super::account::SpawnAccount::to_json)
                .collect();
        }
        configured
    }

    fn live_node(&self, harness: HarnessId) -> Value {
        let (slots, work) = (&self.live.slots, &self.live.work);
        let mut live = json!({
            "observed_at": self.live.observed_at,
            "slots": {
                "max": slots.max,
                "held": slots.held,
                "reserved": slots.reserved,
                "free": slots.free(),
                "working": work.working,
                "idle": work.idle,
                "waiting": work.waiting,
                "unknown": work.unknown,
            },
            "resources": self.live.resources.to_json(),
        });
        if let Some(usage) = self.live.usage.get(harness.name()) {
            live["usage"] = usage.clone();
        }
        live
    }

    fn live_agents(&self) -> Value {
        json!({
            "observed_at": self.live.observed_at,
            "agents": self.live.agents.iter().map(|agent| json!({
                "name": agent.name,
                "agent_id": agent.agent_id,
                "harness": agent.harness,
                "holds_slot": agent.holds_slot,
                "process": evidence(&agent.process.state, &agent.process.at),
                "work": evidence(&agent.work.state, &agent.work.at),
            })).collect::<Vec<_>>(),
            "reclaimed": self.live.reclaimed.iter().map(|reclaimed| json!({
                "name": reclaimed.name,
                "agent_id": reclaimed.agent_id,
                "ended_at": reclaimed.unfinished.ended_at,
                "turn_in_progress": reclaimed.unfinished.turn_in_progress,
                "pending_deliveries": reclaimed.unfinished.pending_deliveries,
            })).collect::<Vec<_>>(),
        })
    }

    /// `spawn:<harness>` for each offered harness, and `release`. A bare
    /// `spawn` is never advertised: Relaycast would pin every spawn in the
    /// workspace to this node.
    pub fn capabilities(&self) -> Vec<Value> {
        self.configured
            .harnesses
            .iter()
            .map(|harness| {
                json!({
                    "name": harness.harness.capability(),
                    "kind": "capacity",
                    "metadata": {
                        "configured": self.configured_for(harness),
                        "live": self.live_node(harness.harness),
                    },
                })
            })
            .chain([
                json!({
                    "name": RELEASE,
                    "kind": "capacity",
                    "metadata": {"live": self.live_agents()},
                }),
                json!({"name": ERROR_DETAILS_CAPABILITY, "kind": ERROR_DETAILS_KIND}),
                json!({"name": APPROVAL_PROFILE_CAPABILITY, "kind": "capacity"}),
                json!({"name": APPROVAL_DEFAULT_CAPABILITY, "kind": "capacity"}),
                json!({"name": MODEL_OPTIONS_CAPABILITY, "kind": "capacity"}),
                json!({"name": ACCOUNT_CAPABILITY, "kind": "capacity"}),
                json!({"name": super::super::orchestrator::OWNER_CAPABILITY, "kind": "capacity"}),
            ])
            .chain(self.fork_capability())
            .collect()
    }

    /// `relay:spawn-fork:v1` with the offered harnesses that can start as a
    /// copy of a session, and the `machine` its agents' `host` metadata
    /// names, so a requester finds the node holding an agent. An older node
    /// never lists it and ignores `fork_from`, so a requester must find it
    /// before asking for a fork.
    fn fork_capability(&self) -> Option<Value> {
        let harnesses: Vec<&str> = self
            .configured
            .harnesses
            .iter()
            // A fork names no login, so it runs under the default one.
            .filter(|harness| harness.default_login)
            .map(|harness| harness.harness)
            .filter(|harness| crate::relay::spawn::fork::supported(*harness))
            .map(HarnessId::name)
            .collect();
        (!harnesses.is_empty()).then(|| {
            json!({
                "name": FORK_CAPABILITY,
                "kind": "capacity",
                "metadata": {"harnesses": harnesses, "machine": self.configured.machine},
            })
        })
    }

    /// Slot utilization is unknown without a finite cap, never fabricated as zero.
    fn load(&self) -> Option<f64> {
        let max = self.configured.max_agents;
        (max != 0).then(|| (self.live.slots.held as f64 / max as f64).min(1.0))
    }
}

/// Everything that names this node on every frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeIdentity {
    pub node_id: String,
    pub name: String,
    /// New for every connection; Relaycast refuses a second live instance.
    pub instance_id: String,
    pub version: String,
}

impl NodeIdentity {
    fn provider(&self) -> Value {
        json!({"name": "broker", "instance_id": self.instance_id})
    }

    fn version(&self) -> String {
        format!("relay-desktop/{}", self.version)
    }

    /// The first frame on the socket. Tags and repositories are only read
    /// here, so changing them reconnects the node.
    pub fn register(&self, id: &str, advertisement: &Advertisement) -> Value {
        json!({
            "v": WIRE_VERSION,
            "type": "node.register",
            "id": id,
            "name": self.name,
            "node_id": self.node_id,
            "provider": self.provider(),
            "capabilities": advertisement.capabilities(),
            "max_agents": advertisement.configured.max_agents,
            "tags": [],
            "repo_keys": advertisement.configured.repositories,
            "version": self.version(),
            "resume_cursor": null,
        })
    }

    /// The keepalive, carrying the whole advertisement again: Relaycast
    /// replaces the capabilities, their metadata and the maximum with each
    /// one. `handlers_live` is what makes Cloud offer this node as a spawn
    /// target; `active_agents` counts held places, idle agents included.
    pub fn heartbeat(&self, advertisement: &Advertisement) -> Value {
        json!({
            "v": WIRE_VERSION,
            "type": "node.heartbeat",
            "provider": self.provider(),
            "name": self.name,
            "node_id": self.node_id,
            "capabilities": advertisement.capabilities(),
            "max_agents": advertisement.configured.max_agents,
            "version": self.version(),
            "load": advertisement.load(),
            "load_reported": advertisement.load().is_some(),
            "active_agents": advertisement.live.slots.held,
            "handlers_live": true,
        })
    }
}
