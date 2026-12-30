//! Recovery journal record schema and disk loading for `super`.

use crate::relay::cloud_session::CloudAccount;
use crate::relay::daemon::Core;
use crate::relay::delivery::policy::{Delivery, MessageRef};
use crate::relay::native_consumption::{
    input_recipient_current, text_digest, ReadBinding,
};
use crate::relay::sdk_gaps::NativeDeliveryAcceptance;
use crate::relay::store::{PendingNativeSettlement, Registration, Store, StoreError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecoveredInput {
    #[serde(default = "confirmed_legacy_handover")]
    pub(super) handover_confirmed: bool,
    pub(super) scope: String,
    pub(super) attempt: PendingNativeSettlement,
    pub(super) binding: ReadBinding,
}

fn confirmed_legacy_handover() -> bool {
    true
}

impl RecoveredInput {
    pub(in crate::relay::native_consumption) fn new(
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        account: &CloudAccount,
    ) -> Option<Self> {
        let attempt = PendingNativeSettlement {
            delivery_id: delivery.id.clone(),
            recipient_id: registration.agent_id.clone(),
            base_url: registration.base_url.clone(),
            session_id: registration.target.id.clone(),
            message_id: delivery.message_id.clone(),
            confirmed: false,
            ready_to_submit: false,
            acceptance: Some(NativeDeliveryAcceptance {
                message_id: delivery.message_id.clone(),
                evidence_id: crate::relay::store::random_uuid(),
                adapter: "codex".into(),
                session_id: registration.target.id.clone(),
                turn_id: None,
                source_at: None,
                source_authority: None,
                observed_at: chrono::Utc::now()
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            }),
        };
        let Some(mut binding) = ReadBinding::from_acceptance(
            &attempt,
            account,
            MessageRef::of(&delivery.message_id),
            text,
        ) else {
            return None;
        };
        binding.input_text = Some(text.into());
        Some(Self {
            handover_confirmed: true,
            scope: authority_scope(registration)?,
            attempt,
            binding,
        })
    }

    pub(super) fn matches(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        account: &CloudAccount,
    ) -> bool {
        self.valid()
            && authority_scope(registration).as_deref() == Some(&self.scope)
            && self.attempt.base_url == registration.base_url
            && self.attempt.recipient_id == registration.agent_id
            && self.attempt.session_id == registration.target.id
            && self.attempt.delivery_id == delivery.id
            && self.attempt.message_id == delivery.message_id
            && self.binding.account() == *account
            && self.binding.input_text.as_deref() == Some(text)
    }

    pub(super) fn valid(&self) -> bool {
        !self.attempt.confirmed
            && !self.attempt.ready_to_submit
            && self.binding.accepted.adapter == "codex"
            && self.attempt.acceptance.as_ref() == Some(&self.binding.accepted)
            && self.attempt.base_url == self.binding.base_url
            && self.attempt.recipient_id == self.binding.recipient_id
            && self.attempt.delivery_id == self.binding.delivery_id
            && self.attempt.session_id == self.binding.accepted.session_id
            && self.attempt.message_id == self.binding.accepted.message_id
            && self.binding.input_text.as_ref().is_some_and(|text| {
                text_digest(text) == self.binding.text_sha256
                    && MessageRef::in_text(text).as_deref()
                        == Some(&MessageRef::of(&self.attempt.message_id))
            })
    }

    pub(in crate::relay::native_consumption) fn install(
        &self,
        store: &mut Store,
        registration: &Registration,
    ) -> bool {
        if !self.handover_confirmed
            || !self.valid()
            || authority_scope(registration).as_deref() != Some(&self.scope)
            || registration.target.kind != crate::relay::store::SessionKind::Codex
            || !input_recipient_current(store, registration)
            || self.attempt.base_url != registration.base_url
            || self.attempt.recipient_id != registration.agent_id
            || self.attempt.session_id != registration.target.id
        {
            return false;
        }
        let existing = store
            .pending_native_settlements
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|row| {
                row.base_url == self.attempt.base_url
                    && row.recipient_id == self.attempt.recipient_id
                    && row.delivery_id == self.attempt.delivery_id
            });
        if let Some(existing) = existing {
            if existing.acceptance != self.attempt.acceptance
                || existing.session_id != self.attempt.session_id
                || existing.message_id != self.attempt.message_id
            {
                return false;
            }
        } else if !store.record_native_settlement(self.attempt.clone()) {
            return false;
        }
        // Acceptance is durable even when Read admission has reached its cap.
        store.bind_native_read(self.binding.clone())
    }
}

pub(super) fn journal_root(core: &Core) -> PathBuf {
    core.config.app_data_dir.join("native-input-recovery")
}

pub(super) fn authority_scope(registration: &Registration) -> Option<String> {
    serde_json::to_string(&(
        "relay.native-input-authority.v1",
        &registration.base_url,
        &registration.agent_id,
        &registration.target,
        &registration.gate,
    ))
    .ok()
    .map(|encoded| text_digest(&encoded))
}

// A pending original must fence the delivery even after its target changes.
// The original session/gate remains frozen in the entry, never in its lookup.
pub(super) fn journal_path(core: &Core, base: &str, recipient: &str, delivery: &str) -> PathBuf {
    journal_root(core).join(journal_name(base, recipient, delivery))
}

pub(super) fn journal_name(base: &str, recipient: &str, delivery: &str) -> String {
    let key = serde_json::json!([
        "relay.native-input-recovery.v1",
        base,
        recipient,
        delivery
    ])
    .to_string();
    format!("{}.json", text_digest(&key))
}

pub(super) fn failed(path: &Path, error: impl std::fmt::Display) -> StoreError {
    StoreError::Write {
        path: path.into(),
        reason: error.to_string(),
    }
}

pub(super) fn load(path: &Path) -> Result<Option<RecoveredInput>, StoreError> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(path, error)),
    };
    let mut bytes = Vec::new();
    file.take(32 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| failed(path, error))?;
    if bytes.len() > 32 * 1024 * 1024 {
        return Err(failed(path, "recovery record too large"));
    }
    let entry: RecoveredInput =
        serde_json::from_slice(&bytes).map_err(|_| failed(path, "invalid recovery record"))?;
    let expected = journal_name(
        &entry.attempt.base_url,
        &entry.attempt.recipient_id,
        &entry.attempt.delivery_id,
    );
    if !entry.valid() || path.file_name() != Some(std::ffi::OsStr::new(&expected)) {
        return Err(failed(path, "inconsistent recovery record"));
    }
    Ok(Some(entry))
}
