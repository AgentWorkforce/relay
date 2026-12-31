//! Persistence and bounded retention for the local Claude delivery policy.

use crate::platform::fs as private_fs;
use crate::relay::delivery::policy::{with_attachments, Delivery};
use crate::relay::store::Registration;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::Path;

pub(super) const FILE: &str = "claude-delivery-policy.json";
pub(super) const KEPT_DECISIONS: usize = 1_000;
pub(super) const KEPT_HELD: usize = 1_000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Held {
    pub(super) id: String,
    pub(super) agent: String,
    pub(super) session_id: String,
    pub(super) sender: String,
    pub(super) sender_name: String,
    pub(super) text: String,
    pub(super) held_at_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Saved {
    pub(super) workspace: Option<String>,
    pub(super) restricted: bool,
    pub(super) ask_first_sessions: BTreeSet<String>,
    pub(super) allowed_senders: BTreeMap<String, String>,
    pub(super) held: BTreeMap<String, Held>,
    pub(super) approved: BTreeSet<String>,
    pub(super) dismissed: BTreeSet<String>,
    pub(super) consumed: BTreeMap<String, super::PriorOutcome>,
    pub(super) decision_agents: BTreeMap<String, String>,
}

pub(super) fn load_saved(path: &Path) -> Saved {
    let fail_closed = || Saved {
        restricted: true,
        ..Saved::default()
    };
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| fail_closed()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Saved::default(),
        Err(_) => fail_closed(),
    }
}

pub(super) fn save_saved(path: &Path, saved: &Saved) -> Result<(), String> {
    let parent = path.parent().ok_or("The policy path has no directory.")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    private_fs::set_mode(parent, 0o700).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("json.new");
    let bytes = serde_json::to_vec(saved).map_err(|e| e.to_string())?;
    let mut file = private_fs::private(
        fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true),
    )
    .open(&temporary)
    .map_err(|e| e.to_string())?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    // Closed before the rename, so no handle of this core outlives it.
    drop(file);
    fs::rename(&temporary, path).map_err(|e| e.to_string())?;
    private_fs::set_mode(path, 0o600).map_err(|e| e.to_string())
}

pub(super) fn held_entry(registration: &Registration, delivery: &Delivery) -> Held {
    let sender_name = delivery
        .sender
        .clone()
        .unwrap_or_else(|| "Unknown sender".into());
    let sender = delivery.sender_address.clone().unwrap_or_default();
    Held {
        id: delivery.id.clone(),
        agent: registration.name.clone(),
        session_id: registration.target.id.clone(),
        sender,
        sender_name,
        text: with_attachments(
            delivery.text.clone().unwrap_or_default(),
            &delivery.attachments,
        ),
        held_at_ms: crate::relay::state::now_ms(),
    }
}

pub(super) fn remove_delivery_id(saved: &mut Saved, id: &str) -> bool {
    let mut changed = false;
    changed |= saved.held.remove(id).is_some();
    changed |= saved.approved.remove(id);
    changed |= saved.dismissed.remove(id);
    changed |= saved.consumed.remove(id).is_some();
    changed |= saved.decision_agents.remove(id).is_some();
    changed
}

pub(super) fn trim(values: &mut BTreeSet<String>) {
    while values.len() > KEPT_DECISIONS {
        if let Some(first) = values.first().cloned() {
            values.remove(&first);
        }
    }
}

pub(super) fn trim_decision_agents(saved: &mut Saved) {
    saved.decision_agents.retain(|id, _| {
        saved.approved.contains(id)
            || saved.dismissed.contains(id)
            || saved.consumed.contains_key(id)
    });
}

pub(super) fn trim_held(values: &mut BTreeMap<String, Held>) {
    while values.len() > KEPT_HELD {
        let oldest = values
            .values()
            .min_by(|a, b| a.held_at_ms.cmp(&b.held_at_ms).then(a.id.cmp(&b.id)))
            .map(|held| held.id.clone());
        if let Some(id) = oldest {
            values.remove(&id);
        }
    }
}
