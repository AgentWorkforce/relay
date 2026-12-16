//! Write-ahead recovery of confirmed input handovers when the main store fails.
use super::*;
use crate::relay::delivery::policy::{Delivery, MessageRef};
use fs2::FileExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecoveredInput {
    scope: String,
    attempt: PendingNativeSettlement,
    binding: ReadBinding,
}

impl RecoveredInput {
    pub(super) fn new(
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
            crate::relay::delivery::policy::MessageRef::of(&delivery.message_id),
            text,
        ) else {
            return None;
        };
        binding.input_text = Some(text.into());
        Some(Self {
            scope: authority_scope(registration),
            attempt,
            binding,
        })
    }

    fn matches(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        account: &CloudAccount,
    ) -> bool {
        self.valid()
            && self.scope == authority_scope(registration)
            && self.attempt.base_url == registration.base_url
            && self.attempt.recipient_id == registration.agent_id
            && self.attempt.session_id == registration.target.id
            && self.attempt.delivery_id == delivery.id
            && self.attempt.message_id == delivery.message_id
            && self.binding.account() == *account
            && self.binding.input_text.as_deref() == Some(text)
    }

    fn valid(&self) -> bool {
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

    pub(super) fn install(&self, store: &mut Store, registration: &Registration) -> bool {
        if !self.valid()
            || self.scope != authority_scope(registration)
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

fn journal_root(core: &Core) -> PathBuf {
    core.config.app_data_dir.join("native-input-recovery")
}
fn authority_scope(registration: &Registration) -> String {
    text_digest(
        &serde_json::to_string(&(
            "relay.native-input-authority.v1",
            &registration.base_url,
            &registration.agent_id,
            &registration.target,
            &registration.gate,
        ))
        .unwrap(),
    )
}
// A pending original must fence the delivery even after its target changes.
// The original session/gate remains frozen in the entry, never in its lookup.
fn journal_path(core: &Core, base: &str, recipient: &str, delivery: &str) -> PathBuf {
    journal_root(core).join(journal_name(base, recipient, delivery))
}
fn journal_name(base: &str, recipient: &str, delivery: &str) -> String {
    let key = serde_json::to_string(&("relay.native-input-recovery.v1", base, recipient, delivery))
        .unwrap();
    format!("{}.json", text_digest(&key))
}
fn failed(path: &Path, error: impl std::fmt::Display) -> StoreError {
    StoreError::Write {
        path: path.into(),
        reason: error.to_string(),
    }
}
fn load(path: &Path) -> Result<Option<RecoveredInput>, StoreError> {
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

impl Core {
    pub(crate) fn input_recovery_ready(&self) -> bool {
        let root = journal_root(self);
        let Ok(_lock) = crate::platform::fs::open_private_lock(&root.join("journal.lock")) else {
            return false;
        };
        let Ok(files) = std::fs::read_dir(root) else {
            return false;
        };
        files
            .filter_map(Result::ok)
            .filter(|file| file.path().extension().is_some_and(|ext| ext == "json"))
            .take(MAX_READS)
            .count()
            < MAX_READS
    }

    pub(super) fn persist_input_observation(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        account: &CloudAccount,
    ) -> Result<bool, StoreError> {
        // Avoid replacing an already admitted first event on a direct replay.
        let existing = self.store.read(|store| {
            store
                .native_reads
                .as_deref()
                .unwrap_or_default()
                .iter()
                .find(|row| {
                    row.binding.base_url == registration.base_url
                        && row.binding.recipient_id == registration.agent_id
                        && row.binding.delivery_id == delivery.id
                })
                .cloned()
        });
        if let Some(row) = existing {
            return Ok(!row.conflicted
                && row.binding.accepted.message_id == delivery.message_id
                && row.binding.accepted.session_id == registration.target.id
                && row.binding.account() == *account
                && row.binding.input_text.as_deref() == Some(text));
        }
        let path = journal_path(
            self,
            &registration.base_url,
            &registration.agent_id,
            &delivery.id,
        );
        let lock_path = journal_root(self).join("journal.lock");
        let lock = crate::platform::fs::open_private_lock(&lock_path)
            .map_err(|error| failed(&path, error))?;
        lock.lock_exclusive()
            .map_err(|error| failed(&path, error))?;
        let entry = match load(&path)? {
            Some(entry) if entry.matches(registration, delivery, text, account) => entry,
            Some(_) => return Err(failed(&path, "conflicting original input")),
            None => {
                let Some(mut entry) = RecoveredInput::new(registration, delivery, text, account)
                else {
                    return Ok(false);
                };
                entry.binding.input_store = self
                    .plugins
                    .injector
                    .input_store(&registration.target, &delivery.message_id)
                    .map(crate::relay::inject::InputStore::checked);
                entry.binding.ingress_seal =
                    message_pointer::authenticate(&entry.binding.ingress_bytes())
                        .ok_or_else(|| failed(&path, "could not bind original input store"))?;
                let bytes = serde_json::to_vec(&entry)
                    .map_err(|_| failed(&path, "could not encode delivery confirmation"))?;
                crate::platform::fs::write_atomic(&path, &bytes)
                    .map_err(|error| failed(&path, error))?;
                entry
            }
        };
        self.install_recovered_input(&path, &entry, registration)
    }

    fn install_recovered_input(
        &self,
        path: &Path,
        entry: &RecoveredInput,
        registration: &Registration,
    ) -> Result<bool, StoreError> {
        if !self.native_account_current(&entry.binding.account()) {
            return Ok(false);
        }
        let admitted = self
            .store
            .update_latest(|store| entry.install(store, registration))?;
        let saved = self
            .native_settlement_reservation(registration, &entry.attempt.delivery_id)
            .is_some_and(|row| row.acceptance == entry.attempt.acceptance);
        if saved {
            let _ = std::fs::remove_file(path);
        }
        Ok(admitted)
    }

    /// Presence alone fences reinjection, including unreadable or temporarily
    /// unauthorised originals. Never replace one with a new account or session.
    pub(crate) fn recover_input_handoff(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        if registration.target.kind != crate::relay::store::SessionKind::Codex
            || registration.spawn.is_some()
        {
            return false;
        }
        let path = journal_path(
            self,
            &registration.base_url,
            &registration.agent_id,
            &delivery.id,
        );
        match load(&path) {
            Ok(None) => false,
            Err(_) => true,
            Ok(Some(entry)) => {
                if entry.attempt.delivery_id == delivery.id
                    && entry.attempt.message_id == delivery.message_id
                {
                    let _ = self.install_recovered_input(&path, &entry, registration);
                }
                true
            }
        }
    }

    pub(crate) fn recover_input_handoffs(&self) {
        let Ok(files) = std::fs::read_dir(journal_root(self)) else {
            return;
        };
        let mut paths: Vec<_> = files
            .filter_map(Result::ok)
            .map(|file| file.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.sort();
        if paths.is_empty() {
            return;
        }
        let start = self
            .native_recovery_cursor
            .fetch_add(8, std::sync::atomic::Ordering::Relaxed)
            % paths.len();
        let count = paths.len().min(8);
        for path in paths.into_iter().cycle().skip(start).take(count) {
            let Ok(Some(entry)) = load(&path) else {
                continue;
            };
            let Some((registration, _)) = self
                .store
                .read(|store| store.credential_for_agent_id(&entry.attempt.recipient_id))
            else {
                continue;
            };
            let _ = self.install_recovered_input(&path, &entry, &registration);
        }
    }
}
