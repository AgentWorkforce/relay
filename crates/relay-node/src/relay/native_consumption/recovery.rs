//! Write-ahead intent and recovery of native input handovers.
use super::*;
use crate::relay::delivery::policy::{Delivery, MessageRef};
use fs2::FileExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecoveredInput {
    #[serde(default = "confirmed_legacy_handover")]
    handover_confirmed: bool,
    scope: String,
    attempt: PendingNativeSettlement,
    binding: ReadBinding,
}

fn confirmed_legacy_handover() -> bool {
    true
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
            handover_confirmed: true,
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
        if !self.handover_confirmed
            || !self.valid()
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
        .expect("strings and derived plain structs always serialize"),
    )
}
// A pending original must fence the delivery even after its target changes.
// The original session/gate remains frozen in the entry, never in its lookup.
fn journal_path(core: &Core, base: &str, recipient: &str, delivery: &str) -> PathBuf {
    journal_root(core).join(journal_name(base, recipient, delivery))
}
fn journal_name(base: &str, recipient: &str, delivery: &str) -> String {
    let key = serde_json::to_string(&("relay.native-input-recovery.v1", base, recipient, delivery))
        .expect("a tuple of strings always serializes");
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
    /// Reserve before dispatch. Failure is ordinary-delivery fallback only
    /// after this exact key was positively observed absent; existing or unreadable
    /// originals always remain fenced by recover_input_handoff.
    pub(crate) async fn prepare_input_observation(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        text: &str,
        account: &CloudAccount,
    ) -> Result<bool, StoreError> {
        if registration.target.kind != crate::relay::store::SessionKind::Codex
            || MessageRef::in_text(text).as_deref() != Some(&MessageRef::of(&delivery.message_id))
        {
            return Ok(false);
        }
        let path = journal_path(
            self,
            &registration.base_url,
            &registration.agent_id,
            &delivery.id,
        );
        if load(&path)?.is_some() {
            return Err(failed(&path, "original input already reserved"));
        }
        let injector = self.plugins.injector.clone();
        let target = registration.target.clone();
        let message = delivery.message_id.clone();
        let input_store =
            tokio::task::spawn_blocking(move || injector.prepare_input_store(&target, &message))
                .await
                .unwrap_or(Some(crate::relay::inject::InputStore::Unavailable));
        if matches!(
            input_store,
            Some(crate::relay::inject::InputStore::Unavailable)
        ) {
            self.plugins.injector.abandon_input_store_preparation(
                &registration.target,
                &delivery.message_id,
                false,
            );
            return Ok(false);
        }
        let reserve = || -> Result<bool, StoreError> {
            let root = journal_root(self);
            let lock = crate::platform::fs::open_private_lock(&root.join("journal.lock"))
                .map_err(|e| failed(&path, e))?;
            lock.lock_exclusive().map_err(|e| failed(&path, e))?;
            if load(&path)?.is_some() {
                return Err(failed(&path, "original input already reserved"));
            }
            let files = std::fs::read_dir(&root).map_err(|e| failed(&path, e))?;
            if files
                .filter_map(Result::ok)
                .filter(|f| f.path().extension().is_some_and(|e| e == "json"))
                .take(MAX_READS)
                .count()
                >= MAX_READS
            {
                return Ok(false);
            }
            let Some(mut entry) = RecoveredInput::new(registration, delivery, text, account) else {
                return Ok(false);
            };
            entry.handover_confirmed = false;
            entry.binding.input_store = input_store
                .clone()
                .map(crate::relay::inject::InputStore::checked);
            entry.binding.ingress_seal =
                message_pointer::authenticate(&entry.binding.ingress_bytes())
                    .ok_or_else(|| failed(&path, "could not bind original input store"))?;
            self.write_input_recovery(&path, &entry)?;
            self.native_unsaved_inputs
                .lock()
                .expect("unsaved input lock holder panicked")
                .insert(path.clone(), entry);
            Ok(true)
        };
        let result = match reserve() {
            Ok(saved) => Ok(saved),
            Err(error) => match load(&path) {
                Ok(None) => Ok(false),
                _ => Err(error),
            },
        };
        if !matches!(result, Ok(true)) {
            self.plugins.injector.abandon_input_store_preparation(
                &registration.target,
                &delivery.message_id,
                false,
            );
        }
        result
    }

    fn write_input_recovery(&self, path: &Path, entry: &RecoveredInput) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec(entry)
            .map_err(|_| failed(path, "could not encode delivery confirmation"))?;
        crate::platform::fs::write_atomic(path, &bytes).map_err(|error| failed(path, error))
    }

    /// A known rejection may be retried. Accepted/uncertain input is observed
    /// after restart and is never sent again just because a save was lost.
    pub(crate) fn finish_input_attempt(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        outcome: &crate::relay::inject::InjectOutcome,
    ) {
        use crate::relay::inject::InjectOutcome;
        let path = journal_path(
            self,
            &registration.base_url,
            &registration.agent_id,
            &delivery.id,
        );
        match outcome {
            InjectOutcome::Retry(_) | InjectOutcome::Waiting(_) | InjectOutcome::Refused(_) => {
                if !matches!(outcome, InjectOutcome::Waiting(_)) {
                    self.plugins.injector.abandon_input_store_preparation(
                        &registration.target,
                        &delivery.message_id,
                        true,
                    );
                }
                let _ = std::fs::remove_file(&path);
                self.native_unsaved_inputs
                    .lock()
                    .expect("unsaved input lock holder panicked")
                    .remove(&path);
            }
            InjectOutcome::Delivered => {}
            _ => {
                let memory = self
                    .native_unsaved_inputs
                    .lock()
                    .expect("unsaved input lock holder panicked")
                    .get(&path)
                    .cloned();
                if let Ok(Some(mut entry)) = memory.map(Some).map(Ok).unwrap_or_else(|| load(&path))
                {
                    entry.binding.input_store = self
                        .plugins
                        .injector
                        .input_store(&registration.target, &delivery.message_id)
                        .map(crate::relay::inject::InputStore::checked);
                    if let Some(seal) =
                        message_pointer::authenticate(&entry.binding.ingress_bytes())
                    {
                        entry.binding.ingress_seal = seal;
                        self.native_unsaved_inputs
                            .lock()
                            .expect("unsaved input lock holder panicked")
                            .insert(path.clone(), entry.clone());
                        let _ = self.write_input_recovery(&path, &entry);
                    }
                }
            }
        }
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
        let lock = crate::platform::fs::open_private_lock(&lock_path).ok();
        if let Some(lock) = &lock {
            let _ = lock.lock_exclusive();
        }
        let memory = self
            .native_unsaved_inputs
            .lock()
            .expect("unsaved input lock holder panicked")
            .get(&path)
            .cloned();
        let mut entry = match memory.map(Some).map(Ok).unwrap_or_else(|| load(&path))? {
            Some(entry) if entry.matches(registration, delivery, text, account) => entry,
            Some(_) => return Err(failed(&path, "conflicting original input")),
            None => {
                let Some(entry) = RecoveredInput::new(registration, delivery, text, account) else {
                    return Ok(false);
                };
                entry
            }
        };
        entry.handover_confirmed = true;
        entry.binding.input_store = self
            .plugins
            .injector
            .input_store(&registration.target, &delivery.message_id)
            .map(crate::relay::inject::InputStore::checked);
        entry.binding.ingress_seal = message_pointer::authenticate(&entry.binding.ingress_bytes())
            .ok_or_else(|| failed(&path, "could not bind original input store"))?;
        // The durable pre-dispatch intent fences a restart; the exact confirmed
        // payload also survives a publication failure in this running Core.
        self.native_unsaved_inputs
            .lock()
            .expect("unsaved input lock holder panicked")
            .insert(path.clone(), entry.clone());
        let _ = self.write_input_recovery(&path, &entry);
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
        if entry.scope != authority_scope(registration)
            || !self
                .store
                .read(|store| input_recipient_current(store, registration))
        {
            return Ok(false);
        }
        if !entry.handover_confirmed {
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
            self.native_unsaved_inputs
                .lock()
                .expect("unsaved input lock holder panicked")
                .remove(path);
            self.plugins
                .injector
                .input_store_persisted(&registration.target, &entry.attempt.message_id);
        }
        Ok(admitted)
    }

    async fn observe_uncertain_input(
        &self,
        path: &Path,
        entry: &RecoveredInput,
        registration: &Registration,
        resume_delivery: Option<&Delivery>,
    ) -> RecoveredInput {
        if entry.handover_confirmed
            || entry.scope != authority_scope(registration)
            || !self.native_account_current(&entry.binding.account())
            || !self
                .store
                .read(|store| input_recipient_current(store, registration))
        {
            return entry.clone();
        }
        let Some(text) = entry.binding.input_text.clone() else {
            return entry.clone();
        };
        // An owner delegate line in the recorded text advances an untaken
        // offer only on a current verdict; a restarted core holds none, so
        // it asks Cloud again for this exact message first.
        if let Some(delivery) = resume_delivery {
            self.refresh_owner_delegate(registration, delivery, &text)
                .await;
        }
        let injector = self.plugins.injector.clone();
        let target = registration.target.clone();
        let message = entry.attempt.message_id.clone();
        let input_store = entry.binding.input_store.clone();
        let resume = resume_delivery.cloned();
        let core = self.arc();
        let original = registration.clone();
        let account = entry.binding.account();
        let Ok(permit) = self.incumbent_admission(registration) else {
            return entry.clone();
        };
        let proof = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            // Recheck on the blocking thread that may finish an untaken
            // offer, immediately before the original route is called. An
            // owner delegate line in the recorded text needs its verdict
            // still current, as a fresh hand-over does
            // (`Core::owner_delegate_lapsed`); without it the offer is only
            // observed, never advanced.
            let resume_untaken_offer = resume.as_ref().is_some_and(|delivery| {
                core.as_ref().is_some_and(|core| {
                    !core.stopping()
                        && core.native_account_current(&account)
                        && core
                            .store
                            .read(|store| input_recipient_current(store, &original))
                        && core.hand_over_held(&original, delivery).is_none()
                        && !core.owner_delegate_lapsed(&delivery.id, &text)
                })
            });
            matches!(
                injector.progress_input_handoff(
                    &target,
                    &message,
                    &text,
                    input_store.as_ref(),
                    resume_untaken_offer
                ),
                Some(crate::relay::inject::InjectOutcome::Delivered)
            ) || injector
                .consumed_input_in_store(&target, &message, &text, input_store.as_ref())
                .is_some_and(|turn| !turn.trim().is_empty())
        })
        .await;
        if !matches!(proof, Ok(true)) {
            return entry.clone();
        }
        let mut confirmed = entry.clone();
        confirmed.handover_confirmed = true;
        self.native_unsaved_inputs
            .lock()
            .expect("unsaved input lock holder panicked")
            .insert(path.into(), confirmed.clone());
        let _ = self.write_input_recovery(path, &confirmed);
        confirmed
    }

    /// Presence alone fences reinjection, including unreadable or temporarily
    /// unauthorised originals. Never replace one with a new account or session.
    pub(crate) async fn recover_input_handoff(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> bool {
        let path = journal_path(
            self,
            &registration.base_url,
            &registration.agent_id,
            &delivery.id,
        );
        let memory = self
            .native_unsaved_inputs
            .lock()
            .expect("unsaved input lock holder panicked")
            .get(&path)
            .cloned();
        match memory.map(Some).map(Ok).unwrap_or_else(|| load(&path)) {
            Ok(None) => false,
            Err(_) => true,
            Ok(Some(entry)) => {
                if entry.attempt.delivery_id == delivery.id
                    && entry.attempt.message_id == delivery.message_id
                {
                    let entry = self
                        .observe_uncertain_input(&path, &entry, registration, Some(delivery))
                        .await;
                    let _ = self.install_recovered_input(&path, &entry, registration);
                }
                true
            }
        }
    }

    pub(crate) async fn recover_input_handoffs(&self) {
        let mut paths: Vec<_> = std::fs::read_dir(journal_root(self))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|file| file.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.extend(
            self.native_unsaved_inputs
                .lock()
                .expect("unsaved input lock holder panicked")
                .keys()
                .cloned(),
        );
        paths.sort();
        paths.dedup();
        if paths.is_empty() {
            return;
        }
        let start = self
            .native_recovery_cursor
            .fetch_add(8, std::sync::atomic::Ordering::Relaxed)
            % paths.len();
        let count = paths.len().min(8);
        for path in paths.into_iter().cycle().skip(start).take(count) {
            let memory = self
                .native_unsaved_inputs
                .lock()
                .expect("unsaved input lock holder panicked")
                .get(&path)
                .cloned();
            let Ok(Some(entry)) = memory.map(Some).map(Ok).unwrap_or_else(|| load(&path)) else {
                continue;
            };
            let Some((registration, _)) = self
                .store
                .read(|store| store.credential_for_agent_id(&entry.attempt.recipient_id))
            else {
                continue;
            };
            let Ok(_permit) = self.incumbent_admission(&registration) else {
                continue;
            };
            let entry = self
                .observe_uncertain_input(&path, &entry, &registration, None)
                .await;
            let _ = self.install_recovered_input(&path, &entry, &registration);
        }
    }
}
