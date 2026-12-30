//! Data types, paths, bindings, and outcome helpers for managed native Claude.

#[cfg(test)]
use crate::relay::daemon::Core;
use crate::relay::inject::InjectOutcome;
use crate::relay::{
    daemon::Config,
    delivery::policy::{Delivery, MessageRef},
    store::{Registration, SessionKind},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

pub(super) const FRAME_LIMIT: usize = 256 * 1024;

pub(super) fn hash(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}

pub(super) fn canonical_uuid(value: &str) -> bool {
    crate::relay::store::is_uuid(value)
        && !value.bytes().any(|b| b.is_ascii_uppercase())
        && value != "00000000-0000-0000-0000-000000000000"
}

pub(super) fn eligible(r: &Registration) -> bool {
    r.target.kind == SessionKind::ClaudeTerminal
        && r.spawn.is_none()
        && canonical_uuid(&r.target.id)
}

#[derive(Clone)]
pub(super) struct Paths {
    pub(super) home: PathBuf,
    pub(super) registry: PathBuf,
    pub(super) journal: PathBuf,
}

impl Paths {
    #[cfg(test)]
    pub(super) fn new(core: &Core) -> Self {
        Self::from_config(&core.config)
    }

    pub(super) fn from_config(config: &Config) -> Self {
        let home = std::fs::canonicalize(&config.home).unwrap_or_else(|_| config.home.clone());
        let state = config
            .env
            .get("XDG_STATE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"));
        Self {
            home,
            registry: state.join("agent-relay/native-headless"),
            journal: config.app_data_dir.join("managed-native-claude"),
        }
    }

    pub(super) fn descriptor(&self, sid: &str) -> PathBuf {
        self.registry
            .join(format!("{}.json", hash(format!("claude\0{sid}"))))
    }

    pub(super) fn record(&self, input: &Input) -> PathBuf {
        self.journal
            .join(hash(&input.binding.session_id))
            .join(format!("{}.json", input.uuid))
    }

    pub(super) fn shared(&self, input: &Input) -> PathBuf {
        self.home
            .join(".agentworkforce/managed-claude-input")
            .join(hash(&input.binding.session_id))
    }

    pub(super) fn mobile(&self, input: &Input) -> PathBuf {
        self.shared(input)
            .join(format!("{}.mobile.json", input.uuid))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Descriptor {
    pub(super) version: u32,
    pub(super) kind: String,
    pub(super) session_id: String,
    pub(super) instance_id: String,
    pub(super) runtime_pid: i32,
    pub(super) child_pid: i32,
    pub(super) directory: PathBuf,
    pub(super) receipts: PathBuf,
}

impl Descriptor {
    pub(super) fn valid_for(&self, sid: &str) -> bool {
        self.version == 1
            && self.kind == "claude"
            && self.session_id == sid
            && canonical_uuid(sid)
            && canonical_uuid(&self.instance_id)
            && self.runtime_pid > 0
            && self.child_pid > 0
            && self.runtime_pid != self.child_pid
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Binding {
    pub(super) base_url: String,
    pub(super) recipient_id: String,
    pub(super) generation: Option<String>,
    pub(super) session_id: String,
    pub(super) delivery_id: String,
    pub(super) message_id: String,
    pub(super) sender_id: Option<String>,
    pub(super) content_digest: String,
}

#[derive(Clone)]
pub(super) struct Input {
    pub(super) binding: Binding,
    pub(super) uuid: String,
    pub(super) digest: String,
    pub(super) text: String,
}

impl Input {
    pub(super) fn new(r: &Registration, d: &Delivery, text: &str) -> Self {
        let uuid = MessageRef::native_uuid(&MessageRef::of(&d.message_id));
        Self {
            digest: hash(format!("{}\0{uuid}\0{text}", r.target.id)),
            uuid,
            text: text.into(),
            binding: Binding {
                base_url: r.base_url.clone(),
                recipient_id: r.agent_id.clone(),
                generation: r.owner_input_generation.clone(),
                session_id: r.target.id.clone(),
                delivery_id: d.id.clone(),
                message_id: d.message_id.clone(),
                sender_id: d.sender_id.clone(),
                // Download results and local fetch hints may change on retry.
                // Bind the stored message, independently of rendered input.
                content_digest: hash(
                    serde_json::json!([
                        d.text,
                        d.attachments
                            .iter()
                            .map(|a| (&a.file_id, &a.filename, &a.content_type, a.size_bytes))
                            .collect::<Vec<_>>()
                    ])
                    .to_string(),
                ),
            },
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) version: u32,
    pub(super) binding: Binding,
    pub(super) uuid: String,
    pub(super) digest: String,
    pub(super) descriptor: Descriptor,
    pub(super) attempted: bool,
}

impl Record {
    pub(super) fn matches(&self, input: &Input) -> bool {
        self.version == 1
            && self.binding == input.binding
            && self.uuid == input.uuid
            && self.descriptor.valid_for(&input.binding.session_id)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MobileClaim {
    pub(super) binding: Binding,
    pub(super) journal: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub(super) version: u32,
    pub(super) session_id: String,
    pub(super) uuid: String,
    pub(super) digest: String,
    pub(super) instance_id: String,
    pub(super) state: String,
}

#[derive(Debug)]
pub(super) enum Offer {
    Absent,
    Ready,
    Outcome(InjectOutcome),
}

pub(crate) enum Observation {
    Absent,
    MobileClaimed,
    Outcome(InjectOutcome),
}

pub(super) fn waiting() -> InjectOutcome {
    InjectOutcome::Waiting("Waiting for the exact managed Claude input channel.".into())
}

pub(super) fn refused() -> InjectOutcome {
    InjectOutcome::Refused("The managed Claude channel or input binding changed.".into())
}

pub(super) fn uncertain() -> InjectOutcome {
    InjectOutcome::InDoubt(
        "Managed Claude may have accepted this input; it will not be sent again.".into(),
    )
}
