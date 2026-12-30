//! Reading `action.invoke` and `deliver` frames sent to a spawn node.

use super::{ApprovalProfile, HarnessId, RELEASE};
use crate::relay::workspace::Secret;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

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

    pub(super) fn efforts(harness: HarnessId) -> &'static [&'static str] {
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

    pub(super) fn parse(input: &Value, harness: HarnessId) -> Result<Self, &'static str> {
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
        return Some(parse_release_invoke(invocation_id, input));
    }
    let Some(harness_name) = action.strip_prefix("spawn:") else {
        return Some(Ok(Invoke::Other { invocation_id }));
    };
    Some(parse_spawn_invoke(invocation_id, harness_name, input))
}

fn parse_release_invoke(invocation_id: String, input: &Value) -> Result<Invoke, (String, String)> {
    match valid_name(input["name"].as_str()) {
        Some(name) => Ok(Invoke::Release(ReleaseRequest {
            invocation_id,
            name,
            expected_agent_id: input["expected_agent_id"].as_str().map(str::to_string),
        })),
        None => Err((invocation_id, "release_failed: invalid agent name".into())),
    }
}

fn parse_spawn_invoke(
    invocation_id: String,
    harness_name: &str,
    input: &Value,
) -> Result<Invoke, (String, String)> {
    let err = |reason: String| (invocation_id.clone(), reason);
    let harness = HarnessId::from_name(harness_name).ok_or_else(|| {
        err(format!(
            "spawn_harness_unsupported: this computer cannot spawn {harness_name} yet"
        ))
    })?;
    // The harness the action names wins; a `cli` that disagrees is a
    // request this node will not guess at.
    let cli = input["cli"]
        .as_str()
        .or_else(|| input["provider"].as_str())
        .or_else(|| input["command"].as_str());
    if cli.is_some_and(|cli| cli != harness.name()) {
        return Err(err(
            "spawn_invalid_input: cli does not match the spawn action".into(),
        ));
    }
    let model_options = ModelOptions::parse(input, harness).map_err(|r| err(r.to_string()))?;
    let name = valid_name(input["name"].as_str())
        .ok_or_else(|| err("spawn_invalid_input: invalid agent name".into()))?;
    let task = input["task"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    if task.len() > MAX_TASK_BYTES {
        return Err(err(
            "spawn_invalid_input: task is longer than 8192 bytes".into(),
        ));
    }
    let directory = parse_spawn_directory(input).map_err(|r| err(r.to_string()))?;
    let fork_from = parse_fork_from(input, &name).map_err(|r| err(r.to_string()))?;
    let approval_profile = parse_approval_profile(input).map_err(|r| err(r.to_string()))?;
    let launch_credential = parse_launch_credential(input).map_err(|r| err(r.to_string()))?;
    let account = parse_account(input, fork_from.as_deref()).map_err(|r| err(r.to_string()))?;
    // Both optional: a spawn without them is the spawn it was, and one the
    // node cannot read is ignored, never refused (`orchestrator`).
    let owner = super::super::orchestrator::claimed_owner(input);
    let task_id = super::super::orchestrator::task_id(input);
    Ok(Invoke::Spawn(SpawnRequest {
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
    }))
}

fn parse_spawn_directory(input: &Value) -> Result<Option<PathBuf>, &'static str> {
    match input["worker_cwd"].as_str().or(input["cwd"].as_str()) {
        None | Some("") => Ok(None),
        Some(path) if Path::new(path).is_absolute() => Ok(Some(PathBuf::from(path))),
        Some(_) => Err("spawn_invalid_input: worker_cwd must be an absolute path"),
    }
}

/// A value that is present but not a name is refused, not read as a plain
/// spawn: that would start an empty agent the caller believes is a fork.
fn parse_fork_from(input: &Value, name: &str) -> Result<Option<String>, &'static str> {
    match &input["fork_from"] {
        Value::Null => Ok(None),
        Value::String(source) if source.is_empty() => Ok(None),
        Value::String(source) => match valid_name(Some(source)) {
            Some(source) if source != name => Ok(Some(source)),
            _ => Err("spawn_invalid_input: fork_from must name another agent"),
        },
        _ => Err("spawn_invalid_input: fork_from must name another agent"),
    }
}

fn parse_approval_profile(input: &Value) -> Result<Option<ApprovalProfile>, &'static str> {
    match &input["approval_profile"] {
        Value::Null => Ok(None),
        Value::String(profile) => ApprovalProfile::from_name(profile).map(Some).ok_or(
            "spawn_invalid_input: approval_profile must be interactive, requester or full_access",
        ),
        _ => Err(
            "spawn_invalid_input: approval_profile must be interactive, requester or full_access",
        ),
    }
}

/// Absent is a spawn as before. A value that is not a launch credential
/// is refused rather than handed to the agent or dropped: the agent
/// could not register at the gate with it.
fn parse_launch_credential(input: &Value) -> Result<Option<Secret>, &'static str> {
    match &input["launch_credential"] {
        Value::Null => Ok(None),
        Value::String(credential)
            if credential.len() > LAUNCH_CREDENTIAL_PREFIX.len()
                && credential.starts_with(LAUNCH_CREDENTIAL_PREFIX) =>
        {
            Ok(Some(Secret::new(credential.clone())))
        }
        _ => Err("spawn_invalid_input: launch_credential is not a launch credential"),
    }
}

/// Absent, `null` or empty is the default login. A bare folder name
/// (`.claude-work`) is read against this computer's home, an absolute
/// path as itself; any other relative path is refused, never read
/// against some working folder.
fn parse_account(input: &Value, fork_from: Option<&str>) -> Result<Option<PathBuf>, &'static str> {
    let account = match &input["account"] {
        Value::Null => None,
        Value::String(path) if path.is_empty() => None,
        Value::String(path) if super::super::account::valid_request(path) => {
            Some(PathBuf::from(path))
        }
        _ => return Err(super::super::account::INVALID),
    };
    // A fork resumes its source's transcript, which is in the source's own
    // login; another login could not find it.
    if account.is_some() && fork_from.is_some() {
        return Err("spawn_invalid_input: account cannot be combined with fork_from");
    }
    Ok(account)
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
