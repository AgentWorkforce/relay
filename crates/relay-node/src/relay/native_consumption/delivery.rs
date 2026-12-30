//! Delivery-time observation, ticket issuance, and retry loop for explicit
//! native consumption evidence (`super::NativeRead`).

use super::{
    input_recipient_matches, text_digest, NativeRead, ReadBinding, ReadTurn, Store,
};
use crate::relay::cloud_session::CloudAccount;
use crate::relay::daemon::Core;
use crate::relay::message_pointer::{self, Kept};
use crate::relay::sdk_gaps;
use crate::relay::store::{Registration, StoreError};
#[cfg(test)]
use std::collections::BTreeSet;

#[cfg(test)]
fn input_gate_note(reason: &str) {
    if std::env::var("RECEIPTS_OWNED_NATIVE_QA").as_deref() == Ok("yes") {
        eprintln!("native QA: input receipt gate: {reason}");
    }
}

impl Core {
    pub(crate) async fn input_observation_account(
        &self,
        registration: &Registration,
    ) -> Option<CloudAccount> {
        if registration.target.kind != crate::relay::store::SessionKind::Codex
            || registration.spawn.is_some()
        {
            #[cfg(test)]
            input_gate_note("unsupported target or managed spawn");
            return None;
        }
        let Some(account) = self.native_continuation_account() else {
            #[cfg(test)]
            input_gate_note("no current account");
            return None;
        };
        let credential = self
            .store
            .read(|store| store.credential_for_agent_id(&registration.agent_id));
        #[cfg(test)]
        if let Some((current, _)) = &credential {
            note_changed_registration_fields(current, registration);
        }
        let Some((current, token)) =
            credential.filter(|(current, _)| input_recipient_matches(current, registration))
        else {
            #[cfg(test)]
            input_gate_note("recipient credential missing or registration changed");
            return None;
        };
        let workspace = self.relaycast_registration_scope(&current, &token);
        let capability = workspace.operation("native-input-capability");
        if self.relaycast_backoff.write_paused(&workspace)
            || !self.relaycast_write_allowed(&capability)
        {
            #[cfg(test)]
            input_gate_note("workspace or capability backoff");
            return None;
        }
        let discovery = async {
            let http = sdk_gaps::http(&current.base_url, &token)?;
            sdk_gaps::supports_delivery_settlement(&http).await
        }
        .await;
        // Discovery is an optional operation, not a workspace message pause.
        match &discovery {
            Ok(_) => self.relaycast_backoff.record_success(&capability),
            Err(error) => {
                let _ = self.relaycast_backoff.record_error(&capability, error);
            }
        }
        #[cfg(test)]
        if !matches!(discovery, Ok(true)) {
            input_gate_note("capability unavailable");
        }
        #[cfg(test)]
        if !self.native_account_current(&account) {
            input_gate_note("account changed during discovery");
        }
        (matches!(discovery, Ok(true)) && self.native_account_current(&account)).then_some(account)
    }

    /// Save the original ingress after confirmed injection, keeping Read
    /// unknown until the provider records a completed full input item.
    pub(crate) fn record_input_observation(
        &self,
        registration: &Registration,
        delivery: &crate::relay::delivery::policy::Delivery,
        text: &str,
        account: &CloudAccount,
    ) -> Result<bool, StoreError> {
        if registration.target.kind != crate::relay::store::SessionKind::Codex
            || crate::relay::delivery::policy::MessageRef::in_text(text).as_deref()
                != Some(&crate::relay::delivery::policy::MessageRef::of(
                    &delivery.message_id,
                ))
        {
            return Ok(false);
        }
        self.persist_input_observation(registration, delivery, text, account)
    }

    pub(crate) fn has_native_read_binding(&self, registration: &Registration, kept: &Kept) -> bool {
        self.binding_for_read(registration, kept).is_some()
    }

    fn binding_for_read(&self, registration: &Registration, kept: &Kept) -> Option<ReadBinding> {
        if !kept.has_current_seal() {
            return None;
        }
        let digest = text_digest(&kept.text);
        let binding = self.store.read(|store| {
            if !credential_current(store, registration) {
                return None;
            }
            let mut matching = store
                .native_reads
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|row| {
                    row.binding.base_url == registration.base_url
                        && !row.conflicted
                        && row.binding.accepted.session_id == registration.target.id
                        && row.binding.kept_matches_digest(kept, &digest)
                        && bound_recipient_current(store, &row.binding, registration)
                });
            let binding = matching.next()?.binding.clone();
            matching.next().is_none().then_some(binding)
        })?;
        self.native_account_current(&binding.account())
            .then_some(binding)
    }

    pub(crate) fn native_read_ticket(
        &self,
        registration: &Registration,
        kept: &Kept,
        turn: &ReadTurn,
    ) -> Option<String> {
        let binding = self.binding_for_read(registration, kept)?;
        if turn.session_id != binding.accepted.session_id {
            return None;
        }
        message_pointer::authenticate(&binding.ticket_bytes(turn))
    }

    pub(crate) fn acknowledge_native_read(
        &self,
        registration: &Registration,
        kept: &Kept,
        turn: &ReadTurn,
        ticket: &str,
    ) -> Result<bool, StoreError> {
        let Some(binding) = self.binding_for_read(registration, kept) else {
            return Ok(false);
        };
        if turn.session_id != binding.accepted.session_id
            || !message_pointer::authentic(&binding.ticket_bytes(turn), ticket)
        {
            return Ok(false);
        }
        self.store.update_latest(|store| {
            // The binding lookup checked the account; recheck the recipient
            // at the durable boundary. Submission fences account scope again.
            if !credential_current(store, registration)
                || !bound_recipient_current(store, &binding, registration)
            {
                return false;
            }
            store.acknowledge_native_read(&binding, turn)
        })
    }

    async fn observe_pending_inputs(&self) {
        for row in self.pending_input_rows() {
            if self.stopping() {
                return;
            }
            self.observe_one_input(row).await;
        }
    }

    fn pending_input_rows(&self) -> Vec<NativeRead> {
        self.store.read(|store| {
            let eligible: Vec<_> = store
                .native_reads
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|row| {
                    !row.conflicted && row.consumption.is_none() && row.binding.input_text.is_some()
                })
                .collect();
            if eligible.is_empty() {
                return Vec::new();
            }
            let start = self
                .native_input_cursor
                .fetch_add(8, std::sync::atomic::Ordering::Relaxed)
                % eligible.len();
            let count = eligible.len().min(8);
            eligible
                .into_iter()
                .cycle()
                .skip(start)
                .take(count)
                .cloned()
                .collect::<Vec<_>>()
        })
    }

    async fn observe_one_input(&self, row: NativeRead) {
        let binding = &row.binding;
        let Some((registration, _)) = self
            .store
            .read(|store| store.credential_for_agent_id(&binding.recipient_id))
        else {
            return;
        };
        if registration.base_url != binding.base_url
            || registration.target.id != binding.accepted.session_id
            || !self.native_account_current(&binding.account())
        {
            return;
        }
        let Some(text) = binding.input_text.as_ref() else {
            return;
        };
        if text_digest(text) != binding.text_sha256 {
            return;
        }
        let injector = self.plugins.injector.clone();
        let target = registration.target.clone();
        let message = binding.accepted.message_id.clone();
        let text = text.clone();
        let input_store = binding.input_store.clone();
        let Ok(Some(turn)) = tokio::task::spawn_blocking(move || {
            injector.consumed_input_in_store(&target, &message, &text, input_store.as_ref())
        })
        .await
        else {
            return;
        };
        let _ = self.store.update_latest(|store| {
            if !credential_current(store, &registration)
                || !bound_recipient_current(store, binding, &registration)
                || !store
                    .native_reads
                    .as_deref()
                    .unwrap_or_default()
                    .contains(&row)
            {
                return false;
            }
            store.record_consumption(binding, &registration.target.id, &turn)
        });
    }

    pub(crate) async fn retry_native_consumptions(&self) {
        if self.store.read(Store::has_expired_native_confirmations) {
            let _ = self
                .store
                .update_latest(|store| store.prune_native_confirmations());
        }
        for attempt in self.pending_consumptions() {
            if self.stopping() {
                return;
            }
            self.retry_one_consumption(attempt).await;
        }
        self.observe_pending_inputs().await;
    }

    fn pending_consumptions(&self) -> Vec<NativeRead> {
        self.store.read(|store| {
            store
                .native_reads
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|row| !row.conflicted && !row.confirmed && row.consumption.is_some())
                .cloned()
                .collect::<Vec<_>>()
        })
    }

    async fn retry_one_consumption(&self, attempt: NativeRead) {
        let binding = &attempt.binding;
        let Some((registration, token)) = self
            .store
            .read(|store| store.credential_for_agent_id(&binding.recipient_id))
        else {
            return;
        };
        if registration.base_url != binding.base_url
            || registration.target.id != binding.accepted.session_id
            || !self.native_account_current(&binding.account())
        {
            return;
        }
        let lock = self.agent_locks.get(&registration.name);
        let _agent = lock.lock().await;
        if !self.consumption_current(&attempt, &registration) || self.store.flush().is_err() {
            return;
        }
        let scope = self.relaycast_registration_scope(&registration, &token);
        let lock = self
            .agent_locks
            .get(&format!("settlements:{}", scope.key()));
        let _settlement = lock.lock().await;
        if !self.relaycast_write_allowed(&scope) {
            return;
        }
        let Ok(http) = sdk_gaps::http(&binding.base_url, &token) else {
            return;
        };
        let discovery = sdk_gaps::supports_delivery_settlement(&http).await;
        self.observe_relaycast_result(&scope, &discovery);
        if !matches!(discovery, Ok(true))
            || !self.relaycast_write_allowed(&scope)
            || !self.consumption_current(&attempt, &registration)
        {
            return;
        }
        let Some(consumption) = attempt.consumption.as_ref() else {
            return;
        };
        let result =
            sdk_gaps::consume_native_delivery(&http, &binding.delivery_id, consumption).await;
        self.observe_relaycast_write_result(&scope, &result);
        if result.is_ok_and(|record| confirms_consumption(&record, &attempt)) {
            let _ = self.store.update(|store| {
                if let Some(row) = store
                    .native_reads
                    .as_mut()
                    .and_then(|rows| rows.iter_mut().find(|row| **row == attempt))
                {
                    row.confirmed = true;
                }
            });
        }
    }

    fn consumption_current(&self, attempt: &NativeRead, registration: &Registration) -> bool {
        self.native_account_current(&attempt.binding.account())
            && self.store.read(|store| {
                credential_current(store, registration)
                    && bound_recipient_current(store, &attempt.binding, registration)
                    && store
                        .native_reads
                        .as_deref()
                        .unwrap_or_default()
                        .contains(attempt)
                    && store
                        .pending_native_settlements
                        .as_deref()
                        .unwrap_or_default()
                        .iter()
                        .any(|settlement| {
                            settlement.confirmed
                                && settlement.base_url == attempt.binding.base_url
                                && settlement.recipient_id == attempt.binding.recipient_id
                                && settlement.delivery_id == attempt.binding.delivery_id
                                && settlement.acceptance.as_ref() == Some(&attempt.binding.accepted)
                        })
            })
    }
}

#[cfg(test)]
fn note_changed_registration_fields(current: &Registration, registration: &Registration) {
    if current == registration
        || std::env::var("RECEIPTS_OWNED_NATIVE_QA").as_deref() != Ok("yes")
    {
        return;
    }
    if let (Ok(a), Ok(b)) = (
        serde_json::to_value(current),
        serde_json::to_value(registration),
    ) {
        if let (Some(a_obj), Some(b_obj)) = (a.as_object(), b.as_object()) {
            let fields: BTreeSet<_> = a_obj
                .keys()
                .chain(b_obj.keys())
                .filter(|key| a[*key] != b[*key])
                .collect();
            eprintln!("native QA: changed registration fields: {fields:?}");
        }
    }
}

fn credential_current(store: &Store, registration: &Registration) -> bool {
    store
        .credential_for_agent_id(&registration.agent_id)
        .is_some_and(|(current, _)| current == *registration)
}

fn bound_recipient_current(store: &Store, binding: &ReadBinding, caller: &Registration) -> bool {
    store
        .credential_for_agent_id(&binding.recipient_id)
        .is_some_and(|(recipient, _)| {
            recipient.target == caller.target && recipient.base_url == binding.base_url
        })
}

pub(super) fn confirms_consumption(record: &serde_json::Value, attempt: &NativeRead) -> bool {
    let Some(consumption) = &attempt.consumption else {
        return false;
    };
    let Ok(serde_json::Value::Object(expected)) = serde_json::to_value(consumption) else {
        return false;
    };
    record["kind"] == "explicit_consume"
        && record["delivery_id"] == attempt.binding.delivery_id
        && record["recipient_agent_id"] == attempt.binding.recipient_id
        && record["recorded_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(at).is_ok())
        && expected
            .iter()
            .all(|(key, value)| record.get(key) == Some(value))
}
