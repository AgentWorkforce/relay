//! The Relaycast node frames a spawn node sends and reads. Relaycast's
//! fleet wire (`packages/types/src/fleet-wire.ts`) is strict about what a
//! node sends, so every outgoing frame here is built whole; incoming frames
//! are read leniently, since Relaycast may add fields.
//!
//! ```text
//! POST /v1/nodes (workspace key) {node_id, name, machine_id, kind:"ws", role:"broker"} ─▶ nt_live_…
//! wss://…/v1/node/ws (Authorization: Bearer nt_live_…)
//!   → node.register {provider:{name:"broker"}, capabilities:[spawn:codex, spawn:claude, release],
//!                    max_agents, repo_keys}
//!   ← reply ok
//!   → inventory.sync {agents:[…]}                     on connect, every 60 s, and when places change
//!   → node.heartbeat {handlers_live:true, active_agents, load, capabilities, …}
//!                                                     every 12 s, and when places change
//!   ← action.invoke {action:"spawn:codex", input:{name, cli, task, worker_cwd?, account?}}
//!   → agent.register {name, invocation_id}  ← reply {agent_id, token}
//!   → action.result {output:{spawned:true, ready:true, name}} | {error}
//!   ← deliver {agent, …}                              read and acked over HTTP
//! ```
//!
//! Each `spawn:<harness>` capability carries `metadata.configured` (what the
//! person or an agent set: billing, full access, maximum agents,
//! repositories, whether teammates may spawn here; privacy-gated recent
//! folders; the shared logins a spawn may choose, `accounts`
//! (`[{path, label, default}]`); and what the node is: `node_kind`
//! `desktop` on `machine`) and
//! `metadata.live` (measured for this frame: places and resources, stamped
//! `observed_at`, and the harness's subscription usage when the host
//! measured it, `usage`). `release` carries the agents it can release with their
//! lifecycle, and the places reclaimed from agents that ended unreleased.
//! Relaycast's heartbeat and inventory frames are strict, so capability
//! metadata is the one place for these.

use super::lifecycle::WorkCounts;
use super::resources::Resources;
use crate::relay::state::{ProcessEvidence, SpawnSlots, UnfinishedWork, WorkEvidence};
use crate::relay::workspace::Secret;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod action;
pub use action::*;

/// The capacity this node offers. A bare `spawn` must never be advertised:
/// Relaycast would pin every spawn in the workspace to this node.
pub const RELEASE: &str = "release";
/// Spawns here accept `fork_from` for the harnesses its metadata lists.
pub const FORK_CAPABILITY: &str = "relay:spawn-fork:v1";
/// This node parses and enforces per-spawn `approval_profile` values.
/// Older nodes ignore that input, so callers must find this marker before
/// sending an explicit policy. The marker grants no approval authority.
pub const APPROVAL_PROFILE_CAPABILITY: &str = "relay:spawn-approval-profile:v1";
/// This node resolves an omitted `approval_profile` itself
/// (`ApprovalProfile::resolve`): `full_access` where its owner has full access
/// on for the harness (`metadata.configured.full_access`), else `requester`,
/// with approvable prompts sent to the spawning agent and not to the machine
/// owner. Its spawn answers carry `approval_profile`,
/// `approval_profile_source` and, without full access, `prompts_to`. Callers
/// describe an omitted profile only for nodes that advertise this; older
/// nodes keep their earlier default. It grants no approval authority.
pub const APPROVAL_DEFAULT_CAPABILITY: &str = "relay:spawn-approval-default:v1";
/// Claude and Codex accept model and reasoning_effort on this node.
pub const MODEL_OPTIONS_CAPABILITY: &str = "relay:spawn-model-options:v1";
/// This node reads a spawn's `account`: the config folder (Claude's
/// `CLAUDE_CONFIG_DIR`, Codex's `CODEX_HOME`) whose login the agent runs
/// under, one of the folders its `spawn:<harness>` capability lists in
/// `metadata.configured.accounts`. An older node ignores `account` and
/// spawns under its default login, so a caller must find this marker before
/// naming one. It grants nothing: the node refuses any folder its owner has
/// not shared (`spawn_account_refused`).
pub const ACCOUNT_CAPABILITY: &str = "relay:spawn-account:v1";
/// What kind of node this is, in each `spawn:<harness>` capability's
/// `metadata.configured.node_kind`: a person's desktop.
pub const NODE_KIND: &str = "desktop";

/// The most working folders a node publishes after the person opts into
/// teammate spawning. A bounded list keeps capability heartbeats small.
pub const MAX_RECENT_FOLDERS: usize = 10;

/// Relaycast's frame version.
pub const WIRE_VERSION: u64 = 1;

/// A harness a spawn node offers, by the id Relaycast routes it by
/// (`spawn:<id>`): one of the harnesses this core knows (`relay::harness`).
pub use crate::relay::harness::HarnessId;

/// How one spawn handles harness permission prompts. An absent profile is
/// resolved by the node when it spawns (`ApprovalProfile::resolve`):
/// `full_access` where the machine owner has full access on for the
/// harness, otherwise `requester`, so an agent spawned by another agent
/// never sends per-command prompts to the machine owner by default. A
/// profile limits only the spawning agent: with **Approvals from workspace
/// leaders** (`spawn_leader_approvals`) on, listed workspace leaders may
/// approve or deny the session's approvable requests whatever the profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalProfile {
    /// Keep prompts with the signed-in machine owner: the spawning agent may
    /// not answer them. With `spawn_leader_approvals` on, the session's
    /// approve/deny requests also go to the workspace leaders, who may
    /// approve or deny them; choices, forms, input and local verification
    /// stay with the owner.
    Interactive,
    /// Also let the immutable agent that requested the spawn answer over its
    /// authenticated Relay DM.
    Requester,
    /// Launch without prompts, but only when the machine owner already
    /// enabled full access for this harness.
    FullAccess,
}

impl ApprovalProfile {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "interactive" => Some(Self::Interactive),
            "requester" => Some(Self::Requester),
            "full_access" => Some(Self::FullAccess),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Requester => "requester",
            Self::FullAccess => "full_access",
        }
    }

    /// The profile a spawn runs under: the one it asked for, else
    /// `full_access` when the machine owner has full access on for its
    /// harness (`full_access`), else `requester`. An omitted profile never
    /// resolves to `interactive`: prompts of a spawned agent go to the agent
    /// that spawned it, not to the machine owner, unless the owner asks for
    /// them (`interactive`, or approvals from the spawning agent turned off).
    pub fn resolve(requested: Option<Self>, full_access: bool) -> Self {
        requested.unwrap_or(if full_access {
            Self::FullAccess
        } else {
            Self::Requester
        })
    }
}

/// Adds to a spawn's answer the approval profile it runs under (`effective`)
/// and whether the caller asked for it (`requested`) or the node chose it,
/// and, when the node chose one without full access, says so with what
/// turns it on: the spawned agent will ask the agent that spawned it before
/// acting where its harness would ask.
pub fn with_approval_profile(
    mut output: Value,
    harness: Option<HarnessId>,
    requested: Option<ApprovalProfile>,
    effective: ApprovalProfile,
    spawner_answers: bool,
) -> Value {
    output["approval_profile"] = json!(effective.name());
    output["approval_profile_source"] = json!(if requested.is_some() {
        "requested"
    } else {
        "node_default"
    });
    // Where the agent's approvable prompts go without full access: the
    // machine owner for `interactive`; else, for the harnesses that send them
    // over Relay (Codex, Claude), the spawning agent while it may answer them
    // here (`spawner_answers`: approvals from it on, and an account), or the
    // machine owner; the other harnesses refuse, or cannot be asked, what
    // would ask.
    let routed = harness.is_some_and(|harness| {
        harness == crate::relay::harness::codex::ID || harness == crate::relay::harness::claude::ID
    });
    if effective != ApprovalProfile::FullAccess {
        output["prompts_to"] = json!(match effective {
            ApprovalProfile::Interactive => "machine_owner",
            _ if routed && spawner_answers => "spawning_agent",
            _ if routed => "machine_owner",
            _ => "refused",
        });
    }
    if let Some(harness) =
        harness.filter(|_| requested.is_none() && effective != ApprovalProfile::FullAccess)
    {
        let label = harness.label();
        let full_access_offered = harness.descriptor().full_access.is_some();
        let without = if routed && spawner_answers {
            "this agent's permission prompts go to the agent that spawned it, unless the machine owner turns approvals from spawning agents off"
        } else if routed {
            "this agent's permission prompts go to the machine owner, as spawning agents cannot answer them here (approvals from them are off, or no account is signed in)"
        } else {
            "actions this agent's harness would ask about are refused or cannot be answered remotely"
        };
        output["full_access_available"] = json!(false);
        output["full_access_note"] = json!(if full_access_offered {
            format!(
                "Full access was off for {label} on this computer when this agent was spawned, so {without}. The machine owner can turn on \"{label}: full access\" once in Agent Relay Desktop settings (Spawning) to run later spawned {label} agents without prompts."
            )
        } else {
            format!("{label} has no full access mode on this computer, so {without}.")
        });
    }
    output
}

/// `POST /v1/nodes`: enrolls (or re-enrolls) this computer's spawn node.
/// No `machine_id`: Relaycast could match it to a broker node this computer
/// also runs, and an agent here is addressed by the node's name.
pub fn enroll_body(node_id: &str, name: &str, version: &str) -> Value {
    json!({
        "node_id": node_id,
        "name": name,
        "kind": "ws",
        "role": "broker",
        "version": format!("relay-desktop/{version}"),
    })
}

/// How a harness's use is paid for, as the person states it. Agent Relay
/// does not check it; a requester may weigh it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Billing {
    #[default]
    Unspecified,
    /// A plan's seat, such as ChatGPT or Claude Max: its limits are shared
    /// with the person's own use.
    Subscription,
    /// Metered API usage.
    Api,
}

impl Billing {
    pub const ALL: [Billing; 3] = [Billing::Unspecified, Billing::Subscription, Billing::Api];

    pub fn name(self) -> &'static str {
        match self {
            Billing::Unspecified => "unspecified",
            Billing::Subscription => "subscription",
            Billing::Api => "api",
        }
    }

    pub fn from_name(name: &str) -> Option<Billing> {
        Billing::ALL
            .into_iter()
            .find(|billing| billing.name() == name)
    }
}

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
    pub accounts: Vec<super::account::SpawnAccount>,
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
                .map(super::account::SpawnAccount::to_json)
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
                json!({"name": super::orchestrator::OWNER_CAPABILITY, "kind": "capacity"}),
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

/// Whether `key` is a repository key Relaycast accepts: `owner/name`, no
/// path or URL.
pub fn valid_repo_key(key: &str) -> bool {
    let part = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    (3..=201).contains(&key.len())
        && matches!(key.split_once('/'), Some((owner, name)) if part(owner) && part(name))
}

/// One agent this node hosts, as `inventory.sync` lists it. An agent left
/// out is marked offline by Relaycast.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InventoryAgent {
    pub agent_id: String,
    pub name: String,
    pub invocation_id: String,
    pub session_ref: String,
}

pub fn inventory_sync(id: &str, agents: &[InventoryAgent]) -> Value {
    json!({
        "v": WIRE_VERSION,
        "type": "inventory.sync",
        "id": id,
        "agents": agents.iter().map(|agent| json!({
            "agent_id": agent.agent_id,
            "name": agent.name,
            "invocation_id": agent.invocation_id,
            "session_ref": agent.session_ref,
        })).collect::<Vec<_>>(),
    })
}

/// Creates the spawned agent on this node. Relaycast stamps
/// `metadata.fleet = {node_id, invocation_id}` from the socket, which is
/// what Cloud checks before it calls the spawn ready. It joins #general
/// when `general` (the `auto_join_general` setting).
pub fn agent_register(
    id: &str,
    name: &str,
    invocation_id: &str,
    session_ref: &str,
    general: bool,
) -> Value {
    json!({
        "v": WIRE_VERSION,
        "type": "agent.register",
        "id": id,
        "name": name,
        "invocation_id": invocation_id,
        "session_ref": session_ref,
        "resumable": true,
        "auto_join_general": general,
    })
}

/// Takes over `agent_id`, an agent this node registered (its origin), for
/// the spawn `invocation_id`: Relaycast rebinds it to the node, stamps the
/// invocation and answers as `agent.register` does, with a new token. The
/// only way to use a name an agent of this node still holds.
pub fn agent_recover(
    id: &str,
    name: &str,
    agent_id: &str,
    invocation_id: &str,
    session_ref: &str,
) -> Value {
    json!({
        "v": WIRE_VERSION,
        "type": "agent.recover",
        "id": id,
        "name": name,
        "expected_agent_id": agent_id,
        "invocation_id": invocation_id,
        "session_ref": session_ref,
        "resumable": true,
    })
}

/// Takes an agent off this node when the node itself ends it (not for an
/// engine-dispatched release, which Relaycast completes from the result).
pub fn agent_deregister(id: &str, agent_id: &str, name: &str) -> Value {
    json!({
        "v": WIRE_VERSION,
        "type": "agent.deregister",
        "id": id,
        "agent_id": agent_id,
        "name": name,
    })
}

/// The gate for `error_details`: Relaycast's strict `action.result` schema
/// takes only `error` or `output`. The node advertises this capability at
/// `node.register` and sends details only on a connection whose register
/// reply carries the server-authored `spawn_error_details_contract` naming
/// it. `accepted_capabilities` cannot be the gate: Relaycast marks every
/// capability accepted, unknown names included.
pub const ERROR_DETAILS_CAPABILITY: &str = "relay:spawn-error-details-v1";
/// Its kind: `capacity`, so an engine that does not know it never
/// materializes it as an invokable action.
const ERROR_DETAILS_KIND: &str = "capacity";
/// The register reply field a Relaycast that takes `error_details` sets.
const ERROR_DETAILS_CONTRACT_FIELD: &str = "spawn_error_details_contract";

/// Whether a `node.register` reply's data says Relaycast takes
/// `error_details` on `action.result`.
pub fn error_details_agreed(reply_data: &Value) -> bool {
    reply_data[ERROR_DETAILS_CONTRACT_FIELD] == ERROR_DETAILS_CAPABILITY
}

/// Whether `frame` is Relaycast's answer to the request `id`, and the data
/// or the refusal it carries.
pub fn reply_to<'a>(frame: &'a Value, id: &str) -> Option<Result<&'a Value, Refusal>> {
    if frame["id"].as_str() != Some(id) {
        return None;
    }
    match frame["type"].as_str() {
        Some("reply") if frame["ok"] != false => Some(Ok(&frame["data"])),
        Some("reply") | Some("error") => Some(Err(Refusal {
            code: frame["code"]
                .as_str()
                .or_else(|| frame["error"]["code"].as_str())
                .unwrap_or("refused")
                .to_string(),
            message: frame["message"]
                .as_str()
                .or_else(|| frame["error"]["message"].as_str())
                .unwrap_or("Relaycast refused the request.")
                .to_string(),
        })),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: String,
    pub message: String,
}

/// The agent Relaycast created: its id and token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredAgent {
    pub agent_id: String,
    pub token: String,
}

pub fn registered_agent(data: &Value) -> Option<RegisteredAgent> {
    let text = |key: &str| {
        data[key]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    Some(RegisteredAgent {
        agent_id: text("agent_id")?,
        token: text("token")?,
    })
}

/// An `action.invoke` this node owns.
#[derive(Clone, Debug, PartialEq)]
pub enum Invoke {
    Spawn(SpawnRequest),
    Release(ReleaseRequest),
    /// Anything else, answered `handler_unavailable`.
    Other {
        invocation_id: String,
    },
}

/// Explicit per-agent overrides. A missing field keeps the harness default.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

impl ModelOptions {
    pub fn omitted(&self) -> bool {
        self == &Self::default()
    }

    fn efforts(harness: HarnessId) -> &'static [&'static str] {
        match harness.name() {
            "claude" | "devin" => &["low", "medium", "high", "xhigh", "max"],
            "codex" => &[
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent",
            ],
            "grok" => &["low", "medium", "high", "xhigh"],
            "agy" => &["none", "low", "medium", "high", "xhigh", "max"],
            "muse" => &[
                "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
            ],
            "opencode" => &[
                "none",
                "off",
                "minimal",
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent",
            ],
            "droid" => &[
                "none", "dynamic", "off", "minimal", "low", "medium", "high", "xhigh", "max",
            ],
            _ => &[],
        }
    }

    pub(crate) fn flags(&self, effort_flag: &str) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(model) = &self.model {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(effort) = &self.reasoning_effort {
            args.extend([effort_flag.into(), effort.clone()]);
        }
        args
    }

    pub(crate) fn valid_for(&self, harness: HarnessId) -> bool {
        self.omitted() || Self::parse(&json!(self), harness).is_ok()
    }

    fn parse(input: &Value, harness: HarnessId) -> Result<Self, &'static str> {
        let mut options = Self::default();
        if let Some(value) = input.get("model") {
            let model = value.as_str().unwrap_or_default();
            let (id, punctuation): (&str, &[u8]) = if harness.name() == "claude" {
                (model.strip_suffix("[1m]").unwrap_or(model), b"._-:@/")
            } else if harness.name() == "codex" {
                (model, b"._-")
            } else {
                (model, b"._-:@/")
            };
            if harness.name() == "opencode"
                && (!model.contains('/')
                    || model
                        .split('/')
                        .any(|part| part.is_empty() || matches!(part, "." | "..")))
            {
                return Err("spawn_invalid_input: OpenCode requires provider/model");
            }
            if model.len() > 128
                || !id.starts_with(|c: char| c.is_ascii_alphanumeric())
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || punctuation.contains(&c))
            {
                return Err("spawn_invalid_input: invalid model identifier");
            }
            options.model = Some(model.to_owned());
        }
        if let Some(value) = input.get("reasoning_effort") {
            let effort = value.as_str().unwrap_or_default();
            if !Self::efforts(harness).contains(&effort) {
                return Err("spawn_invalid_input: unsupported reasoning_effort");
            }
            options.reasoning_effort = Some(effort.to_owned());
        }
        if !options.omitted() && Self::efforts(harness).is_empty() {
            return Err("spawn_invalid_input: unsupported model options");
        }
        Ok(options)
    }
}

/// What Cloud asks to start: `spawn_relay_agent`'s input, passed through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnRequest {
    pub model_options: ModelOptions,
    pub invocation_id: String,
    pub harness: HarnessId,
    pub name: String,
    pub task: String,
    /// Absolute; `None` for the person's home folder, or for a fork, the
    /// folder of the session it copies.
    pub directory: Option<PathBuf>,
    /// The agent on this computer whose session the new agent starts as a
    /// copy of (`fork_from`), continuing its conversation.
    pub fork_from: Option<String>,
    /// Per-spawn approval policy. `None` lets the node choose
    /// (`ApprovalProfile::resolve`): full access where the machine owner has
    /// it on for the harness, otherwise `requester`. It limits only
    /// the spawning agent: with `spawn_leader_approvals` on, workspace
    /// leaders may approve or deny under any profile, `interactive`
    /// included.
    pub approval_profile: Option<ApprovalProfile>,
    /// The one-time `sh_lt_` credential Control added for this launch on a
    /// gate-only install (`input.launch_credential`), for the agent's
    /// relaygate registration. Read once from the frame, taken out of the
    /// request when the spawn is answered, and presented by the node to
    /// relaygate once, inside the launch and before the harness starts
    /// (`Core::register_launch_at_gate`); dropped as soon as that returns.
    /// Never handed to the agent's process and never kept anywhere else:
    /// not in the intent, the ledger or any file, and never logged (its
    /// `Debug` shows only the prefix). `None` when Control sent none: a
    /// spawn exactly as before.
    pub launch_credential: Option<Secret>,
    /// The config folder whose login the agent runs under (`account`): its
    /// bare name under the home folder, as `metadata.configured.accounts`
    /// lists it, or an absolute path from any caller. `None` is the
    /// harness's default login, a spawn as before. Read here only as a
    /// path; the node checks it against the folders its owner shares
    /// (`spawn::account::resolve`) before anything starts.
    pub account: Option<PathBuf>,
    /// The agent or orchestrator the input says spawned this one
    /// (`owner`): only a claim until the node checks it against Relaycast's
    /// record of the invocation (`orchestrator::stamp`). `None` when omitted.
    pub owner: Option<crate::relay::store::SpawnOrchestrator>,
    /// The Relay task this spawn works on (`task_id`); `None` when omitted.
    pub task_id: Option<String>,
}

/// What a launch credential starts with.
pub const LAUNCH_CREDENTIAL_PREFIX: &str = "sh_lt_";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseRequest {
    pub invocation_id: String,
    pub name: String,
    pub expected_agent_id: Option<String>,
}

/// The longest task accepted, as Cloud's own limit.
pub const MAX_TASK_BYTES: usize = 8192;

/// Reads an `action.invoke`. `Err` carries the invocation id and the error
/// to answer with, for an invoke this node owns but cannot accept.
pub fn invoke(frame: &Value) -> Option<Result<Invoke, (String, String)>> {
    if frame["type"] != "action.invoke" {
        return None;
    }
    let invocation_id = frame["invocation_id"].as_str()?.to_string();
    let action = frame["action"].as_str().unwrap_or_default();
    let input = &frame["input"];
    if action == RELEASE {
        return Some(match valid_name(input["name"].as_str()) {
            Some(name) => Ok(Invoke::Release(ReleaseRequest {
                invocation_id,
                name,
                expected_agent_id: input["expected_agent_id"].as_str().map(str::to_string),
            })),
            None => Err((invocation_id, "release_failed: invalid agent name".into())),
        });
    }
    let Some(harness_name) = action.strip_prefix("spawn:") else {
        return Some(Ok(Invoke::Other { invocation_id }));
    };
    let fail = |error: &str| Some(Err((invocation_id.clone(), error.to_string())));
    let Some(harness) = HarnessId::from_name(harness_name) else {
        return fail(&format!(
            "spawn_harness_unsupported: this computer cannot spawn {harness_name} yet"
        ));
    };
    // The harness the action names wins; a `cli` that disagrees is a
    // request this node will not guess at.
    let cli = input["cli"]
        .as_str()
        .or_else(|| input["provider"].as_str())
        .or_else(|| input["command"].as_str());
    if cli.is_some_and(|cli| cli != harness.name()) {
        return fail("spawn_invalid_input: cli does not match the spawn action");
    }
    let model_options = match ModelOptions::parse(input, harness) {
        Ok(options) => options,
        Err(reason) => return fail(reason),
    };
    let Some(name) = valid_name(input["name"].as_str()) else {
        return fail("spawn_invalid_input: invalid agent name");
    };
    let task = input["task"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    if task.len() > MAX_TASK_BYTES {
        return fail("spawn_invalid_input: task is longer than 8192 bytes");
    }
    let directory = match input["worker_cwd"].as_str().or(input["cwd"].as_str()) {
        None | Some("") => None,
        Some(path) if Path::new(path).is_absolute() => Some(PathBuf::from(path)),
        Some(_) => return fail("spawn_invalid_input: worker_cwd must be an absolute path"),
    };
    // A value that is present but not a name is refused, not read as a plain
    // spawn: that would start an empty agent the caller believes is a fork.
    let fork_from = match &input["fork_from"] {
        serde_json::Value::Null => None,
        serde_json::Value::String(source) if source.is_empty() => None,
        serde_json::Value::String(source) => match valid_name(Some(source)) {
            Some(source) if source != name => Some(source),
            _ => return fail("spawn_invalid_input: fork_from must name another agent"),
        },
        _ => return fail("spawn_invalid_input: fork_from must name another agent"),
    };
    let approval_profile = match &input["approval_profile"] {
        Value::Null => None,
        Value::String(profile) => match ApprovalProfile::from_name(profile) {
            Some(profile) => Some(profile),
            None => {
                return fail(
                    "spawn_invalid_input: approval_profile must be interactive, requester or full_access",
                )
            }
        },
        _ => {
            return fail(
                "spawn_invalid_input: approval_profile must be interactive, requester or full_access",
            )
        }
    };
    // Absent is a spawn as before. A value that is not a launch credential
    // is refused rather than handed to the agent or dropped: the agent
    // could not register at the gate with it.
    let launch_credential = match &input["launch_credential"] {
        serde_json::Value::Null => None,
        serde_json::Value::String(credential)
            if credential.len() > LAUNCH_CREDENTIAL_PREFIX.len()
                && credential.starts_with(LAUNCH_CREDENTIAL_PREFIX) =>
        {
            Some(Secret::new(credential.clone()))
        }
        _ => return fail("spawn_invalid_input: launch_credential is not a launch credential"),
    };
    // Absent, `null` or empty is the default login. A bare folder name
    // (`.claude-work`) is read against this computer's home, an absolute
    // path as itself; any other relative path is refused, never read
    // against some working folder.
    let account = match &input["account"] {
        Value::Null => None,
        Value::String(path) if path.is_empty() => None,
        Value::String(path) if super::account::valid_request(path) => Some(PathBuf::from(path)),
        _ => return fail(super::account::INVALID),
    };
    // A fork resumes its source's transcript, which is in the source's own
    // login; another login could not find it.
    if account.is_some() && fork_from.is_some() {
        return fail("spawn_invalid_input: account cannot be combined with fork_from");
    }
    // Both optional: a spawn without them is the spawn it was, and one the
    // node cannot read is ignored, never refused (`orchestrator`).
    let owner = super::orchestrator::claimed_owner(input);
    let task_id = super::orchestrator::task_id(input);
    Some(Ok(Invoke::Spawn(SpawnRequest {
        model_options,
        invocation_id,
        harness,
        name,
        task,
        directory,
        fork_from,
        approval_profile,
        launch_credential,
        account,
        owner,
        task_id,
    })))
}

/// Cloud's own rule for a spawned agent's name.
pub(crate) fn valid_name(name: Option<&str>) -> Option<String> {
    let name = name?;
    let bytes = name.as_bytes();
    let valid = (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    valid.then(|| name.to_string())
}

/// The agent a `deliver` frame is for.
pub fn delivery_agent(frame: &Value) -> Option<&str> {
    (frame["type"] == "deliver")
        .then(|| frame["agent"].as_str())
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::harness::{self, claude, codex};

    fn identity() -> NodeIdentity {
        NodeIdentity {
            node_id: "node_desktop_1".into(),
            name: "mac-desktop".into(),
            instance_id: "broker_abc".into(),
            version: "1.2.3".into(),
        }
    }

    pub(crate) fn advertisement(harnesses: &[HarnessId], held: u32) -> Advertisement {
        use crate::relay::state::{ProcessLiveness, WorkState};
        Advertisement {
            configured: Configured {
                max_agents: 8,
                machine: "Test-Mac-Mini".into(),
                teammates: true,
                repositories: vec!["AgentWorkforce/relay-desktop".into()],
                recent_folders: Some(vec!["/Users/me/src/relay-desktop".into()]),
                harnesses: harnesses
                    .iter()
                    .map(|harness| HarnessConfigured {
                        supports_effort: true,
                        harness: *harness,
                        billing: Billing::Subscription,
                        full_access: *harness == codex::ID,
                        accounts: Vec::new(),
                        default_login: true,
                    })
                    .collect(),
            },
            live: Live {
                observed_at: "2026-10-14T10:00:00Z".into(),
                slots: SpawnSlots {
                    max: 8,
                    held,
                    reserved: 1,
                },
                work: WorkCounts {
                    idle: held,
                    ..WorkCounts::default()
                },
                resources: Resources {
                    cpus: 10,
                    load_1m: Some(1.5),
                    memory_total_bytes: Some(64),
                    memory_available_bytes: Some(32),
                },
                agents: vec![LiveAgent {
                    name: "w1".into(),
                    agent_id: "a1".into(),
                    harness: "codex".into(),
                    holds_slot: true,
                    process: ProcessEvidence {
                        state: ProcessLiveness::Running,
                        at: Some("2026-10-14T09:59:55Z".into()),
                    },
                    work: WorkEvidence {
                        state: WorkState::Idle,
                        at: Some("2026-10-14T09:59:55Z".into()),
                    },
                }],
                reclaimed: vec![Reclaimed {
                    name: "w0".into(),
                    agent_id: "a0".into(),
                    unfinished: UnfinishedWork {
                        ended_at: "2026-10-14T09:00:00Z".into(),
                        turn_in_progress: true,
                        pending_deliveries: Some(2),
                    },
                }],
                usage: BTreeMap::new(),
            },
        }
    }

    #[test]
    fn each_harness_carries_only_its_own_subscription_usage() {
        let mut advertisement = advertisement(&harness::ids(), 0);
        let usage = json!({"source": "claude-oauth-usage", "used_percent": 100.0,
            "exhausted": true, "limited_until": "2026-12-02T02:00:00Z", "windows": []});
        advertisement.live.usage.insert("claude", usage.clone());
        for frame in [
            identity().register("node_register_1", &advertisement),
            identity().heartbeat(&advertisement),
        ] {
            let live = |name: &str| {
                frame["capabilities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|c| c["name"] == name)
                    .unwrap()["metadata"]["live"]
                    .clone()
            };
            assert_eq!(live("spawn:claude")["usage"], usage);
            assert_eq!(live("spawn:claude")["slots"]["max"], 8);
            assert!(live("spawn:codex").get("usage").is_none());
            assert!(live("release").get("usage").is_none());
        }
    }

    #[test]
    fn registration_advertises_capacity_for_each_harness_and_release_never_bare_spawn() {
        let frame = identity().register("node_register_1", &advertisement(&harness::ids(), 0));
        assert_eq!(frame["type"], "node.register");
        assert_eq!(frame["provider"]["name"], "broker");
        let names: Vec<&str> = frame["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "spawn:codex",
                "spawn:claude",
                "spawn:opencode",
                "spawn:grok",
                "spawn:muse",
                "spawn:devin",
                "spawn:droid",
                "spawn:agy",
                "release",
                "relay:spawn-error-details-v1",
                "relay:spawn-approval-profile:v1",
                "relay:spawn-approval-default:v1",
                "relay:spawn-model-options:v1",
                "relay:spawn-account:v1",
                "relay:spawn-owner:v1",
                "relay:spawn-fork:v1"
            ]
        );
        assert!(frame["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["kind"] == "capacity"));
        assert_eq!(frame["max_agents"], 8);
        assert_eq!(frame["tags"], json!([]));
        assert_eq!(frame["repo_keys"], json!(["AgentWorkforce/relay-desktop"]));
    }

    // Where an answer says prompts go follows what this node will do now:
    // the spawning agent only while it may answer them here.
    #[test]
    fn an_answer_says_where_prompts_go_without_full_access() {
        use crate::relay::harness::{codex, opencode};
        let answer = |harness, requested, effective, spawner| {
            with_approval_profile(json!({}), Some(harness), requested, effective, spawner)
        };
        let full = answer(codex::ID, None, ApprovalProfile::FullAccess, true);
        assert!(full.get("prompts_to").is_none());
        assert_eq!(full["approval_profile_source"], "node_default");
        let routed = answer(codex::ID, None, ApprovalProfile::Requester, true);
        assert_eq!(routed["prompts_to"], "spawning_agent");
        assert_eq!(routed["full_access_available"], false);
        let off = answer(codex::ID, None, ApprovalProfile::Requester, false);
        assert_eq!(off["prompts_to"], "machine_owner");
        assert!(off["full_access_note"]
            .as_str()
            .unwrap()
            .contains("go to the machine owner"));
        let refused = answer(opencode::ID, None, ApprovalProfile::Requester, true);
        assert_eq!(refused["prompts_to"], "refused");
        let asked = answer(
            codex::ID,
            Some(ApprovalProfile::Interactive),
            ApprovalProfile::Interactive,
            true,
        );
        assert_eq!(asked["prompts_to"], "machine_owner");
        assert_eq!(asked["approval_profile_source"], "requested");
        assert!(asked.get("full_access_note").is_none());
    }

    #[test]
    fn model_declarations_match_launch_validation_on_registration_and_heartbeat() {
        let ad = advertisement(&harness::ids(), 0);
        for frame in [
            identity().register("node_register_1", &ad),
            identity().heartbeat(&ad),
        ] {
            for (cap, id) in frame["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .zip(harness::ids())
            {
                assert_eq!(cap["name"], id.capability());
                let options = &cap["metadata"]["configured"]["model_options"];
                if id == harness::droid::ID && harness::droid::unavailable_reason().is_some() {
                    assert!(options.is_null());
                    continue;
                }
                assert_eq!(options["version"], 1);
                for effort in options["reasoning_efforts"].as_array().unwrap() {
                    assert!(ModelOptions::parse(&json!({"reasoning_effort":effort}), id).is_ok());
                }
            }
        }
    }

    #[test]
    fn older_devin_installs_advertise_only_model_selection() {
        let mut ad = advertisement(&[harness::devin::ID], 0);
        ad.configured.harnesses[0].supports_effort = false;
        assert_eq!(
            ad.capabilities()[0]["metadata"]["configured"]["model_options"],
            json!({"version":1,"reasoning_efforts":[]})
        );
    }

    #[test]
    fn registration_and_heartbeat_advertise_enforced_approval_profiles() {
        let advertisement = advertisement(&harness::ids(), 0);
        for frame in [
            identity().register("node_register_1", &advertisement),
            identity().heartbeat(&advertisement),
        ] {
            for marker in [APPROVAL_PROFILE_CAPABILITY, APPROVAL_DEFAULT_CAPABILITY] {
                let markers: Vec<&Value> = frame["capabilities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|capability| capability["name"] == marker)
                    .collect();
                assert_eq!(markers.len(), 1, "{marker}");
                assert_eq!(markers[0]["kind"], "capacity");
            }
        }
    }

    #[test]
    fn configured_and_live_facts_ride_apart_in_capability_metadata() {
        let frame = identity().heartbeat(&advertisement(&harness::ids(), 2));
        let codex = &frame["capabilities"][0]["metadata"];
        assert_eq!(
            codex["configured"],
            json!({"harness": "codex", "billing": "subscription", "full_access": true,
                "model_options":{"version":1,"reasoning_efforts":["low","medium","high","xhigh","max","ultra","persistent"]},
                "max_agents": 8, "repositories": ["AgentWorkforce/relay-desktop"],
                "recent_folders": ["/Users/me/src/relay-desktop"],
                "node_kind": "desktop", "machine": "Test-Mac-Mini", "teammates": true})
        );
        assert_eq!(codex["live"]["observed_at"], "2026-10-14T10:00:00Z");
        assert_eq!(
            codex["live"]["slots"],
            json!({"max": 8, "held": 2, "reserved": 1, "free": 5, "working": 0, "idle": 2,
                "waiting": 0, "unknown": 0})
        );
        assert_eq!(codex["live"]["resources"]["cpus"], 10);
        let claude = &frame["capabilities"][1]["metadata"];
        assert_eq!(claude["configured"]["full_access"], false);
        let release = &frame["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "release")
            .unwrap()["metadata"]["live"];
        assert_eq!(
            release["agents"][0],
            json!({"name": "w1", "agent_id": "a1", "harness": "codex", "holds_slot": true,
                "process": {"state": "running", "at": "2026-10-14T09:59:55Z"},
                "work": {"state": "idle", "at": "2026-10-14T09:59:55Z"}})
        );
        assert_eq!(
            release["reclaimed"][0],
            json!({"name": "w0", "agent_id": "a0", "ended_at": "2026-10-14T09:00:00Z",
                "turn_in_progress": true, "pending_deliveries": 2})
        );
        assert!(frame.get("repo_keys").is_none() && frame.get("tags").is_none());
    }

    #[test]
    fn configured_omits_private_folders_when_publication_is_not_enabled() {
        let mut advertisement = advertisement(&[codex::ID], 0);
        advertisement.configured.teammates = false;
        advertisement.configured.recent_folders = None;
        let configured =
            &identity().heartbeat(&advertisement)["capabilities"][0]["metadata"]["configured"];
        assert!(configured.get("recent_folders").is_none());
    }

    #[test]
    fn a_heartbeat_says_handlers_are_live_and_reports_held_places_as_load() {
        let frame = identity().heartbeat(&advertisement(&[claude::ID], 2));
        assert_eq!(frame["handlers_live"], true);
        assert_eq!(frame["active_agents"], 2);
        assert_eq!(frame["max_agents"], 8);
        assert_eq!(frame["load"], 0.25);
        assert_eq!(frame["load_reported"], true);
        assert_eq!(frame["capabilities"][0]["name"], "spawn:claude");
    }

    #[test]
    fn forking_is_advertised_for_the_offered_harnesses_that_can_fork() {
        let fork = |harnesses: &[HarnessId]| {
            identity().heartbeat(&advertisement(harnesses, 0))["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == FORK_CAPABILITY)
                .cloned()
        };
        let all = fork(&harness::ids()).unwrap();
        assert_eq!(all["kind"], "capacity");
        assert_eq!(
            all["metadata"]["harnesses"],
            json!(["codex", "claude", "grok"])
        );
        assert_eq!(all["metadata"]["machine"], "Test-Mac-Mini");
        assert_eq!(
            fork(&[crate::relay::harness::grok::ID]).unwrap()["metadata"]["harnesses"],
            json!(["grok"])
        );
        assert_eq!(fork(&[crate::relay::harness::opencode::ID]), None);
    }

    #[test]
    fn a_harness_offered_only_under_a_shared_login_is_not_advertised_for_forks() {
        // A fork names no login, so it would run under the default one,
        // which cannot host an agent here.
        let mut advertisement = advertisement(&[codex::ID, claude::ID], 0);
        advertisement.configured.harnesses[0].default_login = false;
        let frame = identity().heartbeat(&advertisement);
        let capabilities = frame["capabilities"].as_array().unwrap();
        // Still offered for a spawn that names that login.
        assert!(capabilities.iter().any(|c| c["name"] == "spawn:codex"));
        let fork = capabilities
            .iter()
            .find(|c| c["name"] == FORK_CAPABILITY)
            .unwrap();
        assert_eq!(fork["metadata"]["harnesses"], json!(["claude"]));
        advertisement.configured.harnesses[1].default_login = false;
        let frame = identity().heartbeat(&advertisement);
        assert!(!frame["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == FORK_CAPABILITY));
    }

    #[test]
    fn unlimited_capacity_uses_the_documented_sentinel_without_inventing_utilization() {
        let mut ad = advertisement(&[claude::ID], 40);
        ad.configured.max_agents = 0;
        ad.live.slots.max = 0;
        ad.live.slots.reserved = 20;
        assert_eq!(identity().register("r", &ad)["max_agents"], 0);
        let frame = identity().heartbeat(&ad);
        assert_eq!(frame["max_agents"], 0);
        assert_eq!(frame["active_agents"], 40);
        assert_eq!(frame["load"], Value::Null);
        assert_eq!(frame["load_reported"], false);
        let slots = &frame["capabilities"][0]["metadata"]["live"]["slots"];
        assert_eq!(slots["free"], Value::Null);
        assert_eq!(slots["reserved"], 20);
    }

    #[test]
    fn repository_keys_are_owner_and_name_only() {
        for good in ["a/b", "AgentWorkforce/relay-desktop", "o_1/n.2-x"] {
            assert!(valid_repo_key(good), "{good}");
        }
        for bad in [
            "ab",
            "a/b/c",
            "/a/b",
            "../x",
            "a/..",
            "https://x/y",
            "a b/c",
            "a/",
        ] {
            assert!(!valid_repo_key(bad), "{bad}");
        }
        assert_eq!(Billing::from_name("api"), Some(Billing::Api));
        assert_eq!(Billing::from_name("free"), None);
    }

    #[test]
    fn a_detailed_failure_keeps_the_code_as_the_error_and_drops_unknown_counts() {
        let failure = SpawnFailure {
            code: CAPACITY_EXCEEDED,
            message: "full".into(),
            node: "mac-desktop".into(),
            harness: Some(codex::ID),
            active: Some(8),
            reserved: Some(0),
            max: Some(8),
            observed_at: "2026-10-14T10:00:00Z".into(),
            retryable: true,
        };
        assert_eq!(
            action_failure("inv_1", &failure, true),
            json!({"v": 1, "type": "action.result", "invocation_id": "inv_1",
                "error": "spawn_capacity_exceeded",
                "error_details": {"code": "spawn_capacity_exceeded", "message": "full",
                    "node": "mac-desktop", "harness": "codex", "active": 8, "reserved": 0,
                    "max": 8, "observed_at": "2026-10-14T10:00:00Z", "retryable": true}})
        );
        let unknown = SpawnFailure {
            code: TARGET_UNAVAILABLE,
            harness: None,
            active: None,
            reserved: None,
            max: None,
            retryable: true,
            ..failure
        };
        let details = &action_failure("inv_1", &unknown, true)["error_details"];
        assert_eq!(details["code"], "spawn_target_unavailable");
        assert!(details.get("active").is_none() && details.get("harness").is_none());
    }

    #[test]
    fn a_legacy_broker_receives_the_redacted_reason_without_unknown_fields() {
        let failure = SpawnFailure {
            code: HARNESS_UNAVAILABLE,
            message: "Credentials rejected api_key=private-value".into(),
            node: "desktop".into(),
            harness: Some(codex::ID),
            active: None,
            reserved: None,
            max: None,
            observed_at: "2026-10-19T00:00:00Z".into(),
            retryable: false,
        };
        let frame = action_failure("inv_1", &failure, false);
        assert_eq!(
            frame["error"],
            "spawn_harness_unavailable: Credentials rejected [redacted]"
        );
        assert!(frame.get("error_details").is_none());
    }

    #[test]
    fn details_are_sent_only_when_relaycast_names_the_contract() {
        let agreed = json!({"node": {}, "accepted_capabilities": [],
            "spawn_error_details_contract": "relay:spawn-error-details-v1"});
        assert!(error_details_agreed(&agreed));
        // Today's Relaycast: every capability "accepted", no contract field.
        let current = json!({"node": {}, "accepted_capabilities": [
            {"name": "relay:spawn-error-details-v1", "kind": "capacity", "accepted": true}]});
        assert!(!error_details_agreed(&current));
        let other = json!({"spawn_error_details_contract": "relay:spawn-error-details-v2"});
        assert!(!error_details_agreed(&other));
        assert!(!error_details_agreed(
            &json!({"spawn_error_details_contract": true})
        ));
        assert!(!error_details_agreed(&Value::Null));

        let failure = SpawnFailure {
            code: CAPACITY_EXCEEDED,
            message: "full".into(),
            node: "mac-desktop".into(),
            harness: Some(codex::ID),
            active: Some(1),
            reserved: Some(0),
            max: Some(1),
            observed_at: "2026-10-14T10:00:00Z".into(),
            retryable: true,
        };
        assert_eq!(
            action_failure("inv_1", &failure, false),
            json!({"v": 1, "type": "action.result", "invocation_id": "inv_1",
                "error": "spawn_capacity_exceeded: full"})
        );
    }

    #[test]
    fn a_spawn_invoke_is_read_with_the_harness_from_the_action() {
        // An absolute folder on this platform.
        let repo = if cfg!(windows) {
            r"C:\tmp\repo"
        } else {
            "/tmp/repo"
        };
        let frame = json!({"v": 1, "type": "action.invoke", "invocation_id": "inv_1",
            "action": "spawn:codex", "input": {"name": "w1", "cli": "codex", "task": " fix CI ",
            "target_node": "mac-desktop", "worker_cwd": repo, "verify_ready": true,
            "approval_profile": "requester"}});
        let Some(Ok(Invoke::Spawn(request))) = invoke(&frame) else {
            panic!("not a spawn")
        };
        assert_eq!(request.harness, codex::ID);
        assert_eq!(request.name, "w1");
        assert_eq!(request.task, "fix CI");
        assert_eq!(request.directory, Some(PathBuf::from(repo)));
        assert_eq!(request.fork_from, None);
        assert_eq!(request.approval_profile, Some(ApprovalProfile::Requester));
        // No launch credential sent: none read, a spawn as before.
        assert_eq!(request.launch_credential, None);
    }

    fn spawn_with(input: Value) -> Option<Result<Invoke, (String, String)>> {
        invoke(&json!({"type": "action.invoke", "invocation_id": "inv_1",
            "action": "spawn:claude", "input": input}))
    }

    #[test]
    fn an_account_is_read_as_a_bare_name_or_an_absolute_folder_and_absent_is_the_default_login() {
        let folder = if cfg!(windows) {
            r"C:\Users\me\.claude-work"
        } else {
            "/Users/me/.claude-work"
        };
        for (account, expected) in [
            (None, None),
            (Some(Value::Null), None),
            (Some(json!("")), None),
            (Some(json!(folder)), Some(PathBuf::from(folder))),
            (
                Some(json!(".claude-work")),
                Some(PathBuf::from(".claude-work")),
            ),
        ] {
            let mut input = json!({"name": "w1", "task": "go"});
            if let Some(account) = account {
                input["account"] = account;
            }
            let Some(Ok(Invoke::Spawn(request))) = spawn_with(input) else {
                panic!("not a spawn")
            };
            assert_eq!(request.account, expected);
        }
    }

    #[test]
    fn an_owner_and_task_id_are_read_when_given_and_absent_or_unreadable_is_a_spawn_as_before() {
        let Some(Ok(Invoke::Spawn(plain))) = spawn_with(json!({"name": "w1", "task": "go"})) else {
            panic!("not a spawn")
        };
        assert_eq!((plain.owner, plain.task_id), (None, None));
        let Some(Ok(Invoke::Spawn(request))) = spawn_with(json!({"name": "w1", "task": "go",
            "task_id": "task-1",
            "owner": {"name": "lead", "agent_id": "agent_lead", "verified": true,
                "agent_ref": {"session": {"source": "claude-terminal", "sessionId": "s1"},
                    "registrationRef": "agent_lead", "relayAddress": "lead@desk"}}}))
        else {
            panic!("not a spawn")
        };
        assert_eq!(request.task_id.as_deref(), Some("task-1"));
        let owner = request.owner.unwrap();
        assert_eq!(owner.agent_id.as_deref(), Some("agent_lead"));
        assert!(!owner.verified, "never vouched for by the input");
        assert_eq!(
            owner.agent_ref.unwrap().session.unwrap().source,
            "claude-terminal"
        );
        let Some(Ok(Invoke::Spawn(ignored))) = spawn_with(json!({"name": "w1", "task": "go",
            "owner": "lead", "task_id": 1}))
        else {
            panic!("an unreadable owner or task never refuses the spawn")
        };
        assert_eq!((ignored.owner, ignored.task_id), (None, None));
        let advertisement = advertisement(&[codex::ID], 0);
        assert!(advertisement
            .capabilities()
            .iter()
            .any(|capability| capability["name"] == super::super::orchestrator::OWNER_CAPABILITY));
    }

    #[test]
    fn a_relative_or_malformed_account_or_one_with_a_fork_is_refused() {
        for account in [
            json!("work/.claude-work"),
            json!("~/.claude-work"),
            json!("../.claude-work"),
            json!(".."),
            json!("."),
            json!("a\\b"),
            json!("x\0y"),
            json!(42),
            json!({"path": "/Users/me/.claude-work"}),
        ] {
            assert!(
                matches!(
                    spawn_with(json!({"name": "w1", "task": "go", "account": account})),
                    Some(Err((_, error))) if error == super::super::account::INVALID
                ),
                "{account}"
            );
        }
        let folder = if cfg!(windows) {
            r"C:\me\.claude-2"
        } else {
            "/me/.claude-2"
        };
        assert!(matches!(
            spawn_with(json!({"name": "w2", "task": "go", "fork_from": "w1", "account": folder})),
            Some(Err((_, error))) if error.contains("account cannot be combined with fork_from")
        ));
    }

    #[test]
    fn each_harness_lists_its_shared_logins_and_the_node_says_it_reads_account() {
        let mut advertisement = advertisement(&[codex::ID, claude::ID], 0);
        advertisement.configured.harnesses[1].accounts = vec![
            super::super::account::SpawnAccount::new(".claude".into(), true, true),
            super::super::account::SpawnAccount::new(".claude-work".into(), false, true),
        ];
        let frame = identity().heartbeat(&advertisement);
        let capabilities = frame["capabilities"].as_array().unwrap();
        // Codex offers no choice here: it lists none.
        assert!(capabilities[0]["metadata"]["configured"]
            .get("accounts")
            .is_none());
        assert_eq!(
            capabilities[1]["metadata"]["configured"]["accounts"],
            json!([
                {"path": ".claude", "label": ".claude", "default": true},
                {"path": ".claude-work", "label": ".claude-work", "default": false},
            ])
        );
        assert!(capabilities
            .iter()
            .any(|capability| capability["name"] == ACCOUNT_CAPABILITY));
    }

    #[test]
    fn advertised_approval_profiles_are_parsed_and_omission_keeps_the_node_default() {
        for (profile, expected) in [
            (json!("interactive"), Some(ApprovalProfile::Interactive)),
            (json!("requester"), Some(ApprovalProfile::Requester)),
            (json!("full_access"), Some(ApprovalProfile::FullAccess)),
            (Value::Null, None),
        ] {
            let mut input = json!({"name": "w1", "task": "go"});
            if !profile.is_null() {
                input["approval_profile"] = profile;
            }
            let Some(Ok(Invoke::Spawn(request))) = invoke(&json!({
                "type": "action.invoke", "invocation_id": "inv_1", "action": "spawn:codex", "input": input
            })) else {
                panic!("not a spawn")
            };
            assert_eq!(request.approval_profile, expected);
        }
    }

    #[test]
    fn model_options_are_checked_before_launch() {
        let parse = |action: &str, model: Value, effort: &str| {
            invoke(&json!({
                "type": "action.invoke", "invocation_id": "inv_1", "action": action,
                "input": {"name": "w1", "task": "go", "model": model, "reasoning_effort": effort}
            }))
            .unwrap()
        };
        for (action, model, effort) in [
            ("spawn:claude", "fable", "high"),
            ("spawn:claude", "opus[1m]", "high"),
            ("spawn:claude", "us.anthropic.claude-v1:0", "max"),
            ("spawn:claude", "claude-sonnet@20250514", "high"),
            ("spawn:codex", "gpt-6.3-astra", "ultra"),
            ("spawn:agy", "gemini", "none"),
            ("spawn:grok", "grok-4.5", "low"),
            ("spawn:muse", "spark", "minimal"),
            ("spawn:opencode", "openrouter/org/model:free", "high"),
            ("spawn:devin", "swe", "xhigh"),
            ("spawn:droid", "custom:m", "off"),
        ] {
            let Ok(Invoke::Spawn(request)) = parse(action, json!(model), effort) else {
                panic!("expected spawn")
            };
            assert_eq!(request.model_options.model.as_deref(), Some(model));
            assert_eq!(
                request.model_options.reasoning_effort.as_deref(),
                Some(effort)
            );
        }
        for model in [
            json!("--help"),
            json!("a b"),
            json!("opus[2m]"),
            json!("opus[1m]extra"),
            json!(""),
            json!(true),
            Value::Null,
        ] {
            assert!(parse("spawn:claude", model, "high").is_err());
        }
        assert!(parse("spawn:codex", json!("opus[1m]"), "high").is_err());
        assert!(parse("spawn:claude", json!("fable"), "ultra").is_err());
        for model in ["missing-provider", "p/", "p/../m", "p//m"] {
            assert!(parse("spawn:opencode", json!(model), "high").is_err());
        }
        for harness in crate::relay::harness::ids() {
            assert!(!ModelOptions::efforts(harness).is_empty());
        }
        assert!(parse("spawn:grok", json!("grok"), "max").is_err());
    }

    #[test]
    fn an_invalid_approval_profile_is_refused_instead_of_silently_dropped() {
        for profile in [json!("always"), json!(true), json!({"mode": "requester"})] {
            assert!(matches!(
                invoke(&json!({"type": "action.invoke", "invocation_id": "inv_1",
                    "action": "spawn:codex", "input": {"name": "w1", "task": "go",
                    "approval_profile": profile}})),
                Some(Err((_, error))) if error.contains("approval_profile")
            ));
        }
    }

    /// Control's launch credential is read from the spawn's input, and a
    /// value that is not one is refused, never presented to relaygate.
    #[test]
    fn a_launch_credential_is_read_once_from_the_spawn_input() {
        let spawn = |input: Value| {
            invoke(&json!({"type": "action.invoke", "invocation_id": "inv_1",
                "action": "spawn:claude", "input": input}))
        };
        let Some(Ok(Invoke::Spawn(request))) =
            spawn(json!({"name": "w1", "task": "go", "launch_credential": "sh_lt_fixture0123"}))
        else {
            panic!("not a spawn")
        };
        assert_eq!(
            request.launch_credential,
            Some(Secret::new("sh_lt_fixture0123"))
        );
        // Its `Debug` (anything that prints the request) never shows it.
        assert!(!format!("{request:?}").contains("fixture0123"));
        let Some(Ok(Invoke::Spawn(request))) =
            spawn(json!({"name": "w1", "launch_credential": null}))
        else {
            panic!("not a spawn")
        };
        assert_eq!(request.launch_credential, None);
        for credential in [
            json!(""),
            json!("sh_lt_"),
            json!("rk_live_fixture"),
            json!(7),
            json!({"token": "sh_lt_fixture"}),
        ] {
            assert!(matches!(
                spawn(json!({"name": "w1", "launch_credential": credential})),
                Some(Err((_, error))) if error.starts_with("spawn_invalid_input")
            ));
        }
    }

    #[test]
    fn a_fork_names_another_valid_agent() {
        let spawn = |input: Value| {
            invoke(&json!({"type": "action.invoke", "invocation_id": "inv_1",
                "action": "spawn:claude", "input": input}))
        };
        let Some(Ok(Invoke::Spawn(request))) =
            spawn(json!({"name": "planner-fork", "task": "go on", "fork_from": "planner"}))
        else {
            panic!("not a spawn")
        };
        assert_eq!(request.fork_from.as_deref(), Some("planner"));
        for source in [
            json!("planner-fork"),
            json!("-planner"),
            json!("plan ner"),
            json!({"name": "planner"}),
            json!(7),
            json!(["planner"]),
        ] {
            assert!(matches!(
                spawn(json!({"name": "planner-fork", "fork_from": source})),
                Some(Err((_, error))) if error.starts_with("spawn_invalid_input")
            ));
        }
    }

    #[test]
    fn a_spawn_with_a_relative_folder_a_bad_name_or_a_mismatched_cli_is_refused() {
        let spawn = |input: Value| {
            invoke(&json!({"type": "action.invoke", "invocation_id": "inv_1",
                "action": "spawn:claude", "input": input}))
        };
        for input in [
            json!({"name": "w1", "worker_cwd": "repo"}),
            json!({"name": "-w1"}),
            json!({"name": "w 1"}),
            json!({"name": "w1", "cli": "codex"}),
        ] {
            assert!(matches!(spawn(input), Some(Err((id, _))) if id == "inv_1"));
        }
        assert!(matches!(
            invoke(&json!({"type": "action.invoke", "invocation_id": "inv_2",
                "action": "spawn:gemini", "input": {"name": "w1"}})),
            Some(Err((_, error))) if error.starts_with("spawn_harness_unsupported")
        ));
    }

    #[test]
    fn a_release_and_an_unknown_action_are_told_apart() {
        let release = invoke(&json!({"type": "action.invoke", "invocation_id": "inv_3",
            "action": "release", "input": {"name": "w1", "expected_agent_id": "a1",
            "delete_agent": true}}));
        assert_eq!(
            release,
            Some(Ok(Invoke::Release(ReleaseRequest {
                invocation_id: "inv_3".into(),
                name: "w1".into(),
                expected_agent_id: Some("a1".into()),
            })))
        );
        assert_eq!(
            invoke(&json!({"type": "action.invoke", "invocation_id": "inv_4", "action": "task"})),
            Some(Ok(Invoke::Other {
                invocation_id: "inv_4".into()
            }))
        );
        assert_eq!(invoke(&json!({"type": "deliver"})), None);
    }

    #[test]
    fn replies_are_matched_by_id_and_refusals_carry_the_code() {
        let ok = json!({"v": 1, "id": "agent_register_1", "type": "reply", "ok": true,
            "data": {"agent_id": "a1", "name": "w1", "token": "at_live_x"}});
        let data = reply_to(&ok, "agent_register_1").unwrap().unwrap();
        assert_eq!(
            registered_agent(data),
            Some(RegisteredAgent {
                agent_id: "a1".into(),
                token: "at_live_x".into()
            })
        );
        assert!(reply_to(&ok, "other").is_none());
        let refused = json!({"v": 1, "id": "r", "type": "error", "ok": false,
            "code": "agent_already_exists", "message": "taken"});
        assert_eq!(
            reply_to(&refused, "r").unwrap().unwrap_err().code,
            "agent_already_exists"
        );
    }

    #[test]
    fn results_match_the_broker_shapes_cloud_reads() {
        assert_eq!(
            action_output("inv_1", spawned("w1", None)),
            json!({"v": 1, "type": "action.result", "invocation_id": "inv_1",
                "output": {"spawned": true, "ready": true, "name": "w1"}})
        );
        // The caller learns where its agent works: the folder it asked for,
        // or the machine default the node applied when it named none.
        assert_eq!(
            spawned("w1", Some(Path::new("/srv/repo")))["worker_cwd"],
            "/srv/repo"
        );
        let warned = spawned_unconfirmed("w1", Some(Path::new("/srv/repo")), "none");
        assert_eq!(warned["warning"]["code"], "spawn_task_unconfirmed");
        assert_eq!(warned["worker_cwd"], "/srv/repo");
        assert_eq!(warned["spawned"], true);
        assert_eq!(
            action_error("inv_1", "spawn_failed: x")["error"],
            "spawn_failed: x"
        );
        assert!(action_error("inv_1", "x").get("output").is_none());
    }
}
