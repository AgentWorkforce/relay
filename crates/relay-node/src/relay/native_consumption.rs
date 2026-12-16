//! Explicit trusted-helper reads, separate from delivery acceptance. No
//! HTTP GET, reply, queue ACK or inferred activity creates consume evidence.
use crate::relay::cloud_session::CloudAccount;
use crate::relay::daemon::Core;
use crate::relay::message_pointer::{self, Kept};
use crate::relay::sdk_gaps::{self, NativeDeliveryAcceptance, NativeDeliveryConsumption};
use crate::relay::store::{PendingNativeSettlement, Registration, Store, StoreError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

const MAX_READS: usize = 1_000;

#[cfg(test)]
fn input_gate_note(reason: &str) {
    if std::env::var("RECEIPTS_OWNED_NATIVE_QA").as_deref() == Ok("yes") {
        eprintln!("native QA: input receipt gate: {reason}");
    }
}

// Preparation can refresh descriptive metadata. Receipt authority follows
// the immutable recipient and original endpoint/session, not its title.
fn input_recipient_matches(current: &Registration, original: &Registration) -> bool {
    current.agent_id == original.agent_id
        && current.base_url == original.base_url
        && current.target == original.target
        && current.gate == original.gate
        && current.spawn.is_none()
        && original.spawn.is_none()
}

fn input_recipient_current(store: &Store, registration: &Registration) -> bool {
    store
        .credential_for_agent_id(&registration.agent_id)
        .is_some_and(|(current, _)| input_recipient_matches(&current, registration))
}

fn recipient_retirement_key(base: &str, recipient: &str, session: &str) -> String {
    // Names are reusable; recipient IDs are immutable within one origin.
    // A new origin or recipient ID is a distinct scope for the same session.
    let scope = serde_json::to_vec(&(
        "relay.native-read-recipient-retirement.v1",
        base,
        recipient,
        session,
    ))
    .expect("string tuple serializes");
    format!("{:x}", Sha256::digest(scope))
}

/// Evidence is monotone across legacy whole-store writers. Conflicting
/// originals or first-consumption identities disable that delivery's proof.
pub(crate) fn merge_reads(
    sides: [Option<&[NativeRead]>; 3],
    retired: Option<&BTreeSet<String>>,
) -> Option<Vec<NativeRead>> {
    if sides.iter().all(Option::is_none) {
        return None;
    }
    let mut result: Vec<NativeRead> = Vec::new();
    for row in sides.into_iter().flatten().flatten() {
        if retired.is_some_and(|keys| keys.contains(&row.binding.retirement_key())) {
            continue;
        }
        if let Some(current) = result.iter_mut().find(|current| {
            current.binding.base_url == row.binding.base_url
                && current.binding.recipient_id == row.binding.recipient_id
                && current.binding.delivery_id == row.binding.delivery_id
        }) {
            current.conflicted |= row.conflicted || current.binding != row.binding;
            match (&current.consumption, &row.consumption) {
                (Some(a), Some(b)) if a != b => current.conflicted = true,
                (None, Some(_)) => {
                    current.consumption = row.consumption.clone();
                    current.confirmed = row.confirmed;
                }
                (Some(_), Some(_)) => current.confirmed |= row.confirmed,
                _ => {}
            }
        } else {
            result.push(row.clone());
        }
    }
    prune_reads(&mut result);
    Some(result)
}

fn prune_reads(reads: &mut Vec<NativeRead>) {
    let now = chrono::Utc::now().timestamp_millis();
    reads.retain(|row| {
        row.conflicted
            || (row.consumption.is_some() && !row.confirmed)
            || chrono::DateTime::parse_from_rfc3339(&row.binding.accepted.observed_at)
                .map_or(true, |at| {
                    now.saturating_sub(at.timestamp_millis()) <= message_pointer::LIFETIME_MS
                })
    });
    while reads.len() > MAX_READS {
        let Some(index) = reads
            .iter()
            .position(|row| row.confirmed && !row.conflicted)
        else {
            break;
        };
        reads.remove(index);
    }
}

/// Constructed only by a provider directory after kernel/command proof.
/// Deliberately not deserializable from a session request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReadTurn {
    pub session_id: String,
    pub turn_id: String,
    pub call_id: String,
    pub pid: i32,
    pub start: u64,
}

/// Captured by the original native ingress, never reconstructed from a
/// current message fetch or current actor credentials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadBinding {
    pub base_url: String,
    pub recipient_id: String,
    pub delivery_id: String,
    pub message_ref: String,
    pub text_sha256: String,
    pub site_url: String,
    pub workspace_id: String,
    pub user_id: String,
    pub accepted: NativeDeliveryAcceptance,
    /// Process-local seal of the original ingress scope. Persisted outbox
    /// events can retry after restart; old bindings cannot mint fresh reads.
    #[serde(default)]
    pub ingress_seal: String,
    /// Full original input for read-only observation after delivery settlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeRead {
    pub binding: ReadBinding,
    pub consumption: Option<NativeDeliveryConsumption>,
    pub confirmed: bool,
    #[serde(default)]
    pub conflicted: bool,
}

pub(crate) fn text_digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

impl ReadBinding {
    /// Stable across Core restarts and stale writers, including writers
    /// adding a new row concurrently with permanent recipient removal.
    fn retirement_key(&self) -> String {
        recipient_retirement_key(
            &self.base_url,
            &self.recipient_id,
            &self.accepted.session_id,
        )
    }
    pub(crate) fn from_acceptance(
        attempt: &PendingNativeSettlement,
        account: &CloudAccount,
        message_ref: String,
        text: &str,
    ) -> Option<Self> {
        let mut binding = Self {
            base_url: attempt.base_url.clone(),
            recipient_id: attempt.recipient_id.clone(),
            delivery_id: attempt.delivery_id.clone(),
            message_ref,
            text_sha256: text_digest(text),
            site_url: account.site_url.clone(),
            workspace_id: account.workspace_id.clone(),
            user_id: account.user_id.clone().filter(|id| !id.is_empty())?,
            accepted: attempt.acceptance.clone()?,
            ingress_seal: String::new(),
            input_text: None,
        };
        binding.ingress_seal = message_pointer::authenticate(&binding.ingress_bytes())?;
        Some(binding)
    }

    fn ingress_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(&(
            "relay.native-read-ingress.v1",
            &self.base_url,
            &self.recipient_id,
            &self.delivery_id,
            &self.message_ref,
            &self.text_sha256,
            &self.site_url,
            &self.workspace_id,
            &self.user_id,
            &self.accepted,
        ))
        .unwrap_or_default()
    }

    fn account(&self) -> CloudAccount {
        CloudAccount {
            site_url: self.site_url.clone(),
            workspace_id: self.workspace_id.clone(),
            user_id: Some(self.user_id.clone()),
        }
    }

    fn kept_matches_digest(&self, kept: &Kept, digest: &str) -> bool {
        kept.message_id == self.accepted.message_id
            && kept.message_ref == self.message_ref
            && digest == self.text_sha256
            && kept.owner
                == crate::relay::store::Target::new(
                    crate::relay::store::SessionKind::Codex,
                    &self.accepted.session_id,
                )
                .key()
            && message_pointer::authentic(&self.ingress_bytes(), &self.ingress_seal)
    }

    #[cfg(test)]
    fn kept_matches(&self, kept: &Kept) -> bool {
        kept.has_current_seal() && self.kept_matches_digest(kept, &text_digest(&kept.text))
    }

    fn ticket_bytes(&self, turn: &ReadTurn) -> Vec<u8> {
        serde_json::to_vec(&("relay.explicit-helper-read.v1", self, turn)).unwrap_or_default()
    }
}

fn expired_confirmation(attempt: &PendingNativeSettlement, reads: &[NativeRead], now: i64) -> bool {
    if !attempt.confirmed {
        return false;
    }
    let old = attempt
        .acceptance
        .as_ref()
        .and_then(|accepted| chrono::DateTime::parse_from_rfc3339(&accepted.observed_at).ok())
        .is_some_and(|at| now.saturating_sub(at.timestamp_millis()) > message_pointer::LIFETIME_MS);
    old && !reads.iter().any(|row| {
        ((row.consumption.is_some() && !row.confirmed) || row.conflicted)
            && row.binding.base_url == attempt.base_url
            && row.binding.recipient_id == attempt.recipient_id
            && row.binding.delivery_id == attempt.delivery_id
    })
}

impl Store {
    /// Called only by explicit local removal/replacement or final alias
    /// release. Missing credentials, offline sessions and HTTP failures do
    /// not prove permanent retirement and must never call this operation.
    pub(crate) fn retire_native_read_recipients(
        &mut self,
        registration: &Registration,
        ids: &[String],
    ) {
        let keys = self.native_read_recipient_scopes(registration, ids);
        self.retire_native_read_scopes(keys);
    }

    /// Replacement preserves complete scopes, not merely IDs: independent
    /// origins can issue the same recipient ID for the same local session.
    pub(crate) fn retire_replaced_native_reads(
        &mut self,
        old: &Registration,
        kept: &[Registration],
    ) {
        let kept: BTreeSet<_> = kept
            .iter()
            .flat_map(|registration| {
                self.native_read_recipient_scopes(registration, &registration.agent_ids())
            })
            .collect();
        let old = self.native_read_recipient_scopes(old, &old.agent_ids());
        self.retire_native_read_scopes(old.difference(&kept).cloned().collect());
    }

    /// Run after final name/target selection, including clone shortcuts.
    /// The current writer's process-local launch routes survive the save;
    /// displaced registrations can come from any of the three snapshots.
    pub(crate) fn retire_displaced_native_reads(&mut self, current: &Store, sources: &[&Store]) {
        let kept: BTreeSet<_> = self
            .registrations
            .iter()
            .flat_map(|registration| {
                current.native_read_recipient_scopes(registration, &registration.agent_ids())
            })
            .collect();
        let prior: BTreeSet<_> = sources
            .iter()
            .flat_map(|source| {
                source.registrations.iter().flat_map(|registration| {
                    source.native_read_recipient_scopes(registration, &registration.agent_ids())
                })
            })
            .collect();
        self.retire_native_read_scopes(prior.difference(&kept).cloned().collect());
    }

    fn native_read_recipient_scopes(
        &self,
        registration: &Registration,
        ids: &[String],
    ) -> BTreeSet<String> {
        ids.iter()
            .flat_map(|id| {
                // Resolve this registration's own launch route, never an
                // ID-only lookup that might pick another origin's recipient.
                // Alias views keep the registration's base URL.
                let effective = (id == &registration.agent_id)
                    .then(|| {
                        self.launch_gate_of(registration)
                            .map(|gate| gate.gate_url.clone())
                    })
                    .flatten();
                std::iter::once(registration.base_url.clone())
                    .chain(effective)
                    .map(|base| recipient_retirement_key(&base, id, &registration.target.id))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn retire_native_read_scopes(&mut self, keys: BTreeSet<String>) {
        if keys.is_empty() {
            return;
        }
        let retired = self.retired_native_reads.get_or_insert_with(BTreeSet::new);
        retired.extend(keys);
        if let Some(reads) = &mut self.native_reads {
            reads.retain(|row| !retired.contains(&row.binding.retirement_key()));
        }
    }

    /// No eviction of unfinished evidence. At capacity, new reads remain
    /// unknown without preventing ordinary native delivery.
    pub(crate) fn bind_native_read(&mut self, binding: ReadBinding) -> bool {
        if self
            .retired_native_reads
            .as_ref()
            .is_some_and(|keys| keys.contains(&binding.retirement_key()))
        {
            return false;
        }
        let reads = self.native_reads.get_or_insert_with(Vec::new);
        prune_reads(reads);
        if let Some(existing) = reads.iter().find(|row| {
            row.binding.base_url == binding.base_url
                && row.binding.recipient_id == binding.recipient_id
                && row.binding.delivery_id == binding.delivery_id
        }) {
            return !existing.conflicted && existing.binding == binding;
        }
        if reads.len() >= MAX_READS {
            let Some(index) = reads
                .iter()
                .position(|row| row.confirmed && !row.conflicted)
            else {
                return false;
            };
            reads.remove(index);
        }
        reads.push(NativeRead {
            binding,
            consumption: None,
            confirmed: false,
            conflicted: false,
        });
        true
    }

    pub(crate) fn has_expired_native_confirmations(&self) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        self.pending_native_settlements
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|attempt| {
                expired_confirmation(
                    attempt,
                    self.native_reads.as_deref().unwrap_or_default(),
                    now,
                )
            })
    }
    pub(crate) fn prune_native_confirmations(&mut self) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        if let Some(reads) = &mut self.native_reads {
            prune_reads(reads);
        }
        let reads = self.native_reads.as_deref().unwrap_or_default();
        let Some(pending) = self.pending_native_settlements.as_mut() else {
            return false;
        };
        let before = pending.len();
        pending.retain(|attempt| !expired_confirmation(attempt, reads, now));
        pending.len() != before
    }

    fn record_input_observation(
        &mut self,
        registration: &Registration,
        delivery: &crate::relay::delivery::policy::Delivery,
        text: &str,
        account: &CloudAccount,
    ) -> bool {
        if registration.target.kind != crate::relay::store::SessionKind::Codex
            || !input_recipient_current(self, registration)
            || crate::relay::delivery::policy::MessageRef::in_text(text).as_deref()
                != Some(&crate::relay::delivery::policy::MessageRef::of(
                    &delivery.message_id,
                ))
        {
            return false;
        }
        // Exact replay keeps both identities, timestamps and the original turn.
        if let Some(existing) = self
            .native_reads
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|row| {
                row.binding.base_url == registration.base_url
                    && row.binding.recipient_id == registration.agent_id
                    && row.binding.delivery_id == delivery.id
            })
        {
            return !existing.conflicted
                && existing.binding.accepted.message_id == delivery.message_id
                && existing.binding.accepted.session_id == registration.target.id
                && existing.binding.text_sha256 == text_digest(text)
                && existing.binding.account() == *account
                && existing.binding.input_text.as_deref() == Some(text);
        }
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
            return false;
        };
        binding.input_text = Some(text.into());
        // Publish acceptance and the no-reinjection marker atomically. Read
        // admission may fail independently without downgrading acceptance.
        if !self.record_native_settlement(attempt) {
            return false;
        }
        // Delivery acceptance survives observation-capacity exhaustion. Read
        // stays unknown, while the selected native mode never becomes an ACK.
        self.bind_native_read(binding)
    }

    fn acknowledge_native_read(&mut self, binding: &ReadBinding, turn: &ReadTurn) -> bool {
        self.record_consumption(binding, &turn.session_id, &turn.turn_id)
    }

    fn record_consumption(
        &mut self,
        binding: &ReadBinding,
        session_id: &str,
        turn_id: &str,
    ) -> bool {
        if session_id != binding.accepted.session_id || turn_id.trim().is_empty() {
            return false;
        }
        let Some(row) = self
            .native_reads
            .as_mut()
            .and_then(|rows| rows.iter_mut().find(|row| row.binding == *binding))
        else {
            return false;
        };
        if row.conflicted {
            return false;
        }
        if row.consumption.is_none() {
            // Created exactly once under the store lock, before any network
            // write. Exact retries/restart preserve ID and observed time.
            let mut evidence = binding.accepted.clone();
            evidence.evidence_id = crate::relay::store::random_uuid();
            evidence.source_at = None;
            evidence.source_authority = None;
            evidence.observed_at =
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            row.consumption = Some(NativeDeliveryConsumption {
                evidence,
                consume_turn_id: turn_id.into(),
            });
        }
        true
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
            if current != registration
                && std::env::var("RECEIPTS_OWNED_NATIVE_QA").as_deref() == Ok("yes")
            {
                let a = serde_json::to_value(current).unwrap();
                let b = serde_json::to_value(registration).unwrap();
                let fields: BTreeSet<_> = a
                    .as_object()
                    .unwrap()
                    .keys()
                    .chain(b.as_object().unwrap().keys())
                    .filter(|key| a[*key] != b[*key])
                    .collect();
                eprintln!("native QA: changed registration fields: {fields:?}");
            }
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
        if !self.relaycast_write_allowed(&workspace) || !self.relaycast_write_allowed(&capability) {
            #[cfg(test)]
            input_gate_note("workspace or capability backoff");
            return None;
        }
        let discovery = async {
            let http = sdk_gaps::http(&current.base_url, &token)?;
            sdk_gaps::supports_delivery_settlement(&http).await
        }
        .await;
        self.observe_relaycast_result(&capability, &discovery);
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
        self.store.update_latest(|store| {
            if !input_recipient_current(store, registration) {
                return false;
            }
            store.record_input_observation(registration, delivery, text, account)
        })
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
        let rows = self.store.read(|store| {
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
        });
        for row in rows {
            if self.stopping() {
                return;
            }
            let binding = &row.binding;
            let Some((registration, _)) = self
                .store
                .read(|store| store.credential_for_agent_id(&binding.recipient_id))
            else {
                continue;
            };
            if registration.base_url != binding.base_url
                || registration.target.id != binding.accepted.session_id
                || !self.native_account_current(&binding.account())
            {
                continue;
            }
            let text = binding.input_text.as_ref().unwrap();
            if text_digest(text) != binding.text_sha256 {
                continue;
            }
            let injector = self.plugins.injector.clone();
            let target = registration.target.clone();
            let message = binding.accepted.message_id.clone();
            let text = text.clone();
            let Ok(Some(turn)) = tokio::task::spawn_blocking(move || {
                injector.consumed_input(&target, &message, &text)
            })
            .await
            else {
                continue;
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
    }

    pub(crate) async fn retry_native_consumptions(&self) {
        if self.store.read(Store::has_expired_native_confirmations) {
            let _ = self
                .store
                .update_latest(|store| store.prune_native_confirmations());
        }
        let pending = self.store.read(|store| {
            store
                .native_reads
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter(|row| !row.conflicted && !row.confirmed && row.consumption.is_some())
                .cloned()
                .collect::<Vec<_>>()
        });
        for attempt in pending
            .into_iter()
            .filter(|row| !row.conflicted && !row.confirmed && row.consumption.is_some())
        {
            if self.stopping() {
                return;
            }
            let binding = &attempt.binding;
            let credential = self
                .store
                .read(|store| store.credential_for_agent_id(&binding.recipient_id));
            let Some((registration, token)) = credential else {
                continue;
            };
            if registration.base_url != binding.base_url
                || registration.target.id != binding.accepted.session_id
                || !self.native_account_current(&binding.account())
            {
                continue;
            }
            let lock = self.agent_locks.get(&registration.name);
            let _agent = lock.lock().await;
            if !self.consumption_current(&attempt, &registration) || self.store.flush().is_err() {
                continue;
            }
            let scope = self.relaycast_registration_scope(&registration, &token);
            let lock = self
                .agent_locks
                .get(&format!("settlements:{}", scope.key()));
            let _settlement = lock.lock().await;
            if !self.relaycast_write_allowed(&scope) {
                continue;
            }
            let Ok(http) = sdk_gaps::http(&binding.base_url, &token) else {
                continue;
            };
            let discovery = sdk_gaps::supports_delivery_settlement(&http).await;
            self.observe_relaycast_result(&scope, &discovery);
            if !matches!(discovery, Ok(true))
                || !self.relaycast_write_allowed(&scope)
                || !self.consumption_current(&attempt, &registration)
            {
                continue;
            }
            let result = sdk_gaps::consume_native_delivery(
                &http,
                &binding.delivery_id,
                attempt.consumption.as_ref().unwrap(),
            )
            .await;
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
        self.observe_pending_inputs().await;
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

fn confirms_consumption(record: &serde_json::Value, attempt: &NativeRead) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> (tempfile::TempDir, NativeRead, Kept, ReadTurn) {
        let dir = tempfile::tempdir().unwrap();
        let session = "019a0000-0000-7000-8000-0000000000c2";
        let account = CloudAccount {
            site_url: "https://cloud.example".into(),
            workspace_id: "workspace-1".into(),
            user_id: Some("person-1".into()),
        };
        let accepted = NativeDeliveryAcceptance {
            message_id: "message-1".into(),
            evidence_id: "accepted-evidence-1".into(),
            adapter: "codex".into(),
            session_id: session.into(),
            turn_id: Some("original-turn".into()),
            source_at: None,
            source_authority: None,
            observed_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        };
        let reservation = PendingNativeSettlement {
            delivery_id: "delivery-1".into(),
            recipient_id: "recipient-1".into(),
            base_url: "https://cast.example".into(),
            session_id: session.into(),
            message_id: accepted.message_id.clone(),
            acceptance: Some(accepted),
            confirmed: true,
            ready_to_submit: false,
        };
        let owner =
            crate::relay::store::Target::new(crate::relay::store::SessionKind::Codex, session)
                .key();
        let texts = message_pointer::DeliveredTexts::under(dir.path());
        let message_ref = texts
            .keep(&owner, "message-1", "whole synthetic message", 100)
            .unwrap();
        let kept = texts.read(&owner, &message_ref, 101).unwrap();
        let binding =
            ReadBinding::from_acceptance(&reservation, &account, message_ref, &kept.text).unwrap();
        let row = NativeRead {
            binding,
            consumption: None,
            confirmed: false,
            conflicted: false,
        };
        let turn = ReadTurn {
            session_id: session.into(),
            turn_id: "later-turn".into(),
            call_id: "exec-real".into(),
            pid: 123,
            start: 456,
        };
        (dir, row, kept, turn)
    }

    #[test]
    fn native_consumption_binds_exact_original_text_scope_and_consuming_command() {
        let (_dir, row, kept, turn) = fixture();
        assert!(row.binding.kept_matches(&kept));
        let bytes = row.binding.ticket_bytes(&turn);
        let ticket = message_pointer::authenticate(&bytes).unwrap();
        assert!(message_pointer::authentic(&bytes, &ticket));
        let mut forged = kept.clone();
        forged.text.push('!');
        assert!(!row.binding.kept_matches(&forged));
        forged = kept.clone();
        forged.seal = None;
        assert!(!row.binding.kept_matches(&forged));
        for field in ["session", "turn", "call", "pid", "start"] {
            let mut other = turn.clone();
            match field {
                "session" => other.session_id.push('x'),
                "turn" => other.turn_id.push('x'),
                "call" => other.call_id.push('x'),
                "pid" => other.pid += 1,
                _ => other.start += 1,
            }
            assert!(!message_pointer::authentic(
                &row.binding.ticket_bytes(&other),
                &ticket
            ));
        }
        for field in [
            "recipient",
            "delivery",
            "message",
            "origin",
            "workspace",
            "person",
        ] {
            let mut other = row.binding.clone();
            match field {
                "recipient" => other.recipient_id.push('x'),
                "delivery" => other.delivery_id.push('x'),
                "message" => other.accepted.message_id.push('x'),
                "origin" => other.base_url.push('x'),
                "workspace" => other.workspace_id.push('x'),
                _ => other.user_id.push('x'),
            }
            assert!(!message_pointer::authentic(
                &other.ticket_bytes(&turn),
                &ticket
            ));
            assert!(!other.kept_matches(&kept), "changed original {field}");
        }
        let mut old_binding = row.binding;
        old_binding.ingress_seal.clear();
        assert!(!old_binding.kept_matches(&kept));
    }

    #[test]
    fn native_consumption_journal_preserves_first_event_across_disk_reload_and_later_reads() {
        let (dir, row, _kept, turn) = fixture();
        let path = dir.path().join("store.json");
        let store = crate::relay::store::StoreHandle::open(path.clone(), "fixture");
        store
            .update(|s| assert!(s.bind_native_read(row.binding.clone())))
            .unwrap();
        assert!(store.read(|s| s.native_reads.as_ref().unwrap()[0].consumption.is_none()));
        assert!(store
            .update(|s| s.acknowledge_native_read(&row.binding, &turn))
            .unwrap());
        let first = store.read(|s| s.native_reads.clone().unwrap()[0].clone());
        let event = first.consumption.as_ref().unwrap();
        assert_eq!(event.evidence.turn_id, row.binding.accepted.turn_id);
        assert_eq!(event.consume_turn_id, "later-turn");
        assert_ne!(event.evidence.evidence_id, row.binding.accepted.evidence_id);
        drop(store);
        let reopened = crate::relay::store::StoreHandle::open(path, "fixture");
        let mut later = turn;
        later.turn_id = "yet-another-turn".into();
        assert!(reopened
            .update(|s| s.acknowledge_native_read(&row.binding, &later))
            .unwrap());
        assert_eq!(
            reopened.read(|s| s.native_reads.clone().unwrap()[0].clone()),
            first
        );
        let mut other_session = later;
        other_session.session_id.push('x');
        assert!(!reopened
            .update(|s| s.acknowledge_native_read(&row.binding, &other_session))
            .unwrap());
    }

    #[test]
    fn native_consumption_failed_durable_save_cannot_admit_or_submit_an_event() {
        let (dir, row, _kept, turn) = fixture();
        let path = dir.path().join("store.json");
        let store = crate::relay::store::StoreHandle::open(path.clone(), "fixture");
        store
            .update(|s| s.bind_native_read(row.binding.clone()))
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(store
            .update(|s| s.acknowledge_native_read(&row.binding, &turn))
            .is_err());
        assert!(store.read(|s| s.native_reads.as_ref().unwrap()[0].consumption.is_none()));
    }

    #[test]
    fn native_consumption_old_writer_merge_preserves_evidence_and_conflicts_fail_closed() {
        let (_dir, row, _kept, turn) = fixture();
        let mut base = Store::default();
        base.bind_native_read(row.binding.clone());
        let mut ours = base.clone();
        ours.acknowledge_native_read(&row.binding, &turn);
        let old_writer = Store::default();
        let merged = Store::merged(&base, &old_writer, &ours);
        assert_eq!(merged.native_reads, ours.native_reads);
        let mut conflict = ours.clone();
        conflict.native_reads.as_mut().unwrap()[0]
            .consumption
            .as_mut()
            .unwrap()
            .evidence
            .evidence_id = "different-first-event".into();
        let mut result = Store::merged(&base, &ours, &conflict);
        assert!(result.native_reads.as_ref().unwrap()[0].conflicted);
        assert!(!result.acknowledge_native_read(&row.binding, &turn));
        let old_again = Store::merged(&result, &old_writer, &result);
        assert!(old_again.native_reads.as_ref().unwrap()[0].conflicted);
    }

    #[test]
    fn native_consumption_retention_never_evicts_unconfirmed_or_conflicting_evidence() {
        let (_dir, row, _kept, turn) = fixture();
        let mut pending = Store::default();
        pending.bind_native_read(row.binding.clone());
        pending.acknowledge_native_read(&row.binding, &turn);
        let mut unread = row;
        unread.binding.accepted.observed_at = (chrono::Utc::now()
            - chrono::Duration::milliseconds(message_pointer::LIFETIME_MS + 1_000))
        .to_rfc3339();
        let mut queued = pending.native_reads.unwrap().remove(0);
        queued.binding.accepted.observed_at = unread.binding.accepted.observed_at.clone();
        let mut confirmed = queued.clone();
        confirmed.confirmed = true;
        let mut conflict = unread.clone();
        conflict.conflicted = true;
        let mut rows = vec![unread, queued.clone(), confirmed, conflict.clone()];
        prune_reads(&mut rows);
        assert_eq!(rows, [queued, conflict]);
    }

    fn registration(binding: &ReadBinding) -> Registration {
        serde_json::from_value(json!({
            "name":"native", "agentID":binding.recipient_id,
            "target":{"kind":"codex", "id":binding.accepted.session_id},
            "title":"Synthetic", "baseURL":binding.base_url,
            "registeredAt":"2026-12-05T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn native_consumption_full_read_journal_preserves_native_acceptance() {
        let (_dir, row, _kept, _turn) = fixture();
        let mut store = Store::default();
        let registration = registration(&row.binding);
        store.add(
            registration.clone(),
            crate::relay::workspace::Secret::new("at_fake"),
        );
        for n in 0..MAX_READS {
            let mut binding = row.binding.clone();
            binding.delivery_id = format!("full-{n}");
            assert!(store.bind_native_read(binding));
        }
        let delivery = crate::relay::delivery::policy::Delivery {
            id: "overflow".into(),
            message_id: "new-message".into(),
            ..Default::default()
        };
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nbody",
            crate::relay::delivery::policy::MessageRef::of(&delivery.message_id)
        );
        assert!(!store.record_input_observation(
            &registration,
            &delivery,
            &text,
            &row.binding.account()
        ));
        assert!(store.was_injected(&delivery.id));
        let pending = store.pending_native_settlements.as_ref().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].message_id, delivery.message_id);
        assert!(pending[0].acceptance.is_some());
        assert_eq!(store.native_reads.as_ref().unwrap().len(), MAX_READS);
    }

    #[test]
    fn native_consumption_confirmation_expiry_keeps_unfinished_and_conflicted_reads() {
        let (_dir, mut row, _kept, turn) = fixture();
        row.binding.accepted.observed_at = (chrono::Utc::now()
            - chrono::Duration::milliseconds(message_pointer::LIFETIME_MS + 1_000))
        .to_rfc3339();
        let mut store = Store::default();
        store.native_reads = Some(vec![row.clone()]);
        assert!(store.acknowledge_native_read(&row.binding, &turn));
        let attempt = PendingNativeSettlement {
            delivery_id: row.binding.delivery_id.clone(),
            recipient_id: row.binding.recipient_id.clone(),
            base_url: row.binding.base_url.clone(),
            session_id: row.binding.accepted.session_id.clone(),
            message_id: row.binding.accepted.message_id.clone(),
            acceptance: Some(row.binding.accepted.clone()),
            confirmed: true,
            ready_to_submit: false,
        };
        store.pending_native_settlements = Some(vec![attempt]);
        assert!(!store.has_expired_native_confirmations());
        store.native_reads.as_mut().unwrap()[0].confirmed = true;
        store.native_reads.as_mut().unwrap()[0].conflicted = true;
        assert!(!store.has_expired_native_confirmations());
        store.native_reads.as_mut().unwrap()[0].conflicted = false;
        assert!(store.has_expired_native_confirmations());
        assert!(store.prune_native_confirmations());
        assert!(store
            .pending_native_settlements
            .as_ref()
            .unwrap()
            .is_empty());
        assert!(store.native_reads.as_ref().unwrap().is_empty());
    }

    #[test]
    fn native_consumption_permanent_removal_frees_full_cap_without_stale_resurrection() {
        let (_dir, row, _kept, turn) = fixture();
        let mut base = Store::default();
        let registration = registration(&row.binding);
        assert!(base.add(
            registration.clone(),
            crate::relay::workspace::Secret::new("at_fake")
        ));
        for index in 0..MAX_READS {
            let mut binding = row.binding.clone();
            binding.delivery_id = format!("delivery-{index}");
            assert!(base.bind_native_read(binding.clone()));
            assert!(base.acknowledge_native_read(&binding, &turn));
        }
        let mut overflow = row.binding.clone();
        overflow.delivery_id = "over-cap".into();
        assert!(!base.bind_native_read(overflow.clone()));
        let mut removed = base.clone();
        removed.remove(&registration.name);
        assert!(removed.native_reads.as_ref().unwrap().is_empty());
        assert_eq!(removed.retired_native_reads.as_ref().unwrap().len(), 1);

        // A stale writer may even add a delivery after the removal snapshot.
        let mut concurrent = base.clone();
        concurrent.native_reads.as_mut().unwrap().pop();
        assert!(concurrent.bind_native_read(overflow.clone()));
        assert!(concurrent.acknowledge_native_read(&overflow, &turn));
        for (ours, theirs) in [(&removed, &concurrent), (&concurrent, &removed)] {
            let merged = Store::merged(&base, ours, theirs);
            assert!(merged.native_reads.as_ref().unwrap().is_empty());
            assert_eq!(merged.retired_native_reads, removed.retired_native_reads);
            // A legacy writer that omits the new journal cannot clear it.
            let legacy = Store::default();
            let mut again = Store::merged(&merged, &legacy, &merged);
            assert_eq!(again.retired_native_reads, removed.retired_native_reads);
            assert!(!again.bind_native_read(overflow.clone()));
            let mut fresh = overflow.clone();
            fresh.recipient_id = "fresh-recipient".into();
            assert!(again.bind_native_read(fresh));
            assert!(again
                .native_reads
                .as_ref()
                .unwrap()
                .iter()
                .all(|r| !r.confirmed));
        }
    }

    #[test]
    fn native_consumption_temporary_credential_gap_keeps_pending_but_replacement_retires_it() {
        let (_dir, row, _kept, turn) = fixture();
        let mut base = Store::default();
        let mut registration = registration(&row.binding);
        base.add(
            registration.clone(),
            crate::relay::workspace::Secret::new("at_fake"),
        );
        base.bind_native_read(row.binding.clone());
        base.acknowledge_native_read(&row.binding, &turn);
        let mut unavailable = base.clone();
        unavailable.tokens.clear();
        let recovered = Store::merged(&base, &unavailable, &base);
        assert_eq!(recovered.native_reads, base.native_reads);
        assert!(recovered.retired_native_reads.is_none());
        registration.agent_id = "replacement-id".into();
        assert!(unavailable.add(registration, crate::relay::workspace::Secret::new("at_new")));
        assert!(unavailable.native_reads.as_ref().unwrap().is_empty());
        assert!(!unavailable.bind_native_read(row.binding));
    }

    #[test]
    fn native_consumption_concurrent_registration_loser_is_permanently_retired() {
        for same_id_at_new_origin in [false, true] {
            let (_dir, row, _kept, turn) = fixture();
            let base = Store::default();
            let mut winner = base.clone();
            let mut loser = base.clone();
            let old = registration(&row.binding);
            let mut new = old.clone();
            new.name = "replacement".into();
            if same_id_at_new_origin {
                new.base_url = "https://other-cast.example".into();
            } else {
                new.agent_id = "replacement-id".into();
            }
            loser.add(old, crate::relay::workspace::Secret::new("at_old"));
            loser.bind_native_read(row.binding.clone());
            loser.acknowledge_native_read(&row.binding, &turn);
            winner.add(new.clone(), crate::relay::workspace::Secret::new("at_new"));
            let merged = Store::merged(&base, &winner, &loser);
            assert_eq!(merged.registration_for(&new.target), Some(&new));
            assert!(merged.native_reads.as_ref().unwrap().is_empty());
            let mut stale = loser.clone();
            stale.mobile_native_continuation = Some(false);
            let again = Store::merged(&loser, &stale, &merged);
            assert!(again.native_reads.as_ref().unwrap().is_empty());
            assert_eq!(again.retired_native_reads, merged.retired_native_reads);
        }
    }

    #[test]
    fn native_consumption_replacement_keeps_an_unchanged_effective_gate_scope() {
        let (_dir, row, _kept, turn) = fixture();
        let mut base = Store::default();
        let mut old = registration(&row.binding);
        old.spawn = Some(
            serde_json::from_value(json!({
                "nodeID":"fake-node", "nodeName":"fake-node", "invocationID":"fake-invocation",
                "harness":"codex", "gateLaunch":true
            }))
            .unwrap(),
        );
        let gate_url = "https://gate.example";
        let now = chrono::Utc::now();
        // In-memory metadata only: this fixture never launches a runtime.
        base.launch_gates.0.insert(
            old.name.clone(),
            crate::relay::store::LaunchGate {
                invocation_id: "fake-invocation".into(),
                gate_url: gate_url.into(),
                agent_id: old.agent_id.clone(),
                token: crate::relay::workspace::Secret::new("rg_fake"),
                gate: crate::relay::store::GateEnrolment::launched(
                    now,
                    now + chrono::Duration::hours(1),
                ),
            },
        );
        base.add(old.clone(), crate::relay::workspace::Secret::new("at_old"));
        base.bind_native_read(row.binding.clone());
        base.acknowledge_native_read(&row.binding, &turn);
        let mut gate_binding = row.binding;
        gate_binding.base_url = gate_url.into();
        gate_binding.delivery_id = "gate-delivery".into();
        base.bind_native_read(gate_binding.clone());
        base.acknowledge_native_read(&gate_binding, &turn);
        old.base_url = "https://other-cast.example".into();
        base.add(old, crate::relay::workspace::Secret::new("at_new"));
        let reads = base.native_reads.as_ref().unwrap();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].binding, gate_binding);
        assert!(reads[0].consumption.is_some());
        assert!(!reads[0].confirmed);
        let mut ours = base.clone();
        ours.mobile_native_continuation = Some(false);
        let mut theirs = base.clone();
        theirs.registrations[0].title = "Refreshed title".into();
        for merged in [
            Store::merged(&base, &ours, &theirs),
            Store::merged(&base, &base, &ours),
            Store::merged(&base, &ours, &base),
        ] {
            assert_eq!(merged.native_reads, base.native_reads);
            assert_eq!(merged.retired_native_reads, base.retired_native_reads);
        }
    }

    #[test]
    fn native_consumption_same_recipient_replacement_retires_only_the_old_origin() {
        let (_dir, row, _kept, turn) = fixture();
        let mut base = Store::default();
        let old = registration(&row.binding);
        base.add(old.clone(), crate::relay::workspace::Secret::new("at_old"));
        base.bind_native_read(row.binding.clone());
        base.acknowledge_native_read(&row.binding, &turn);

        // Token/metadata refresh on the same scope is not retirement.
        let mut refreshed = base.clone();
        refreshed.add(
            old.clone(),
            crate::relay::workspace::Secret::new("at_refreshed"),
        );
        assert_eq!(refreshed.native_reads, base.native_reads);
        assert!(refreshed.retired_native_reads.is_none());

        // A new origin can reuse an ID. Its evidence is a different scope.
        let mut new = old;
        new.base_url = "https://other-cast.example".into();
        assert!(refreshed.add(new.clone(), crate::relay::workspace::Secret::new("at_new")));
        assert!(refreshed.native_reads.as_ref().unwrap().is_empty());
        assert!(!refreshed.bind_native_read(row.binding.clone()));
        let mut fresh = row.binding.clone();
        fresh.base_url = new.base_url;
        assert!(refreshed.bind_native_read(fresh.clone()));
        assert!(refreshed.acknowledge_native_read(&fresh, &turn));

        let mut stale = base.clone();
        stale.mobile_native_continuation = Some(false);
        for (ours, theirs) in [(&refreshed, &stale), (&stale, &refreshed)] {
            let merged = Store::merged(&base, ours, theirs);
            assert_eq!(merged.native_reads.as_ref().unwrap().len(), 1);
            assert_eq!(merged.native_reads.as_ref().unwrap()[0].binding, fresh);
            assert!(!merged.native_reads.as_ref().unwrap()[0].confirmed);
            assert_eq!(merged.retired_native_reads, refreshed.retired_native_reads);
        }
    }

    #[test]
    fn native_consumption_origin_replacement_wins_over_concurrent_refresh() {
        let (_dir, row, _kept, turn) = fixture();
        let mut base = Store::default();
        let old = registration(&row.binding);
        base.add(old.clone(), crate::relay::workspace::Secret::new("at_old"));
        base.bind_native_read(row.binding.clone());
        base.acknowledge_native_read(&row.binding, &turn);
        let mut new = old.clone();
        new.base_url = "https://other-cast.example".into();
        let mut replacement = base.clone();
        replacement.add(
            new.clone(),
            crate::relay::workspace::Secret::new("at_replacement"),
        );
        for metadata_change in [false, true] {
            let mut refreshed = base.clone();
            let mut refresh = old.clone();
            if metadata_change {
                refresh.title = "Refreshed title".into();
            }
            refreshed.add(
                refresh,
                crate::relay::workspace::Secret::new("at_refreshed"),
            );
            let ordinary = Store::merged(&base, &refreshed, &base);
            assert_eq!(ordinary.native_reads, base.native_reads);
            assert!(ordinary.retired_native_reads.is_none());
            for (ours, theirs) in [(&refreshed, &replacement), (&replacement, &refreshed)] {
                let mut merged = Store::merged(&base, ours, theirs);
                assert_eq!(merged.registration_for(&new.target), Some(&new));
                assert_eq!(
                    merged.tokens.get(&new.name).unwrap().expose(),
                    "at_replacement"
                );
                assert!(!merged.bind_native_read(row.binding.clone()));
                let mut fresh = row.binding.clone();
                fresh.base_url = new.base_url.clone();
                fresh.delivery_id = "new-selected-delivery".into();
                assert!(merged.bind_native_read(fresh));
            }
        }
    }

    #[test]
    fn native_consumption_same_name_merge_retires_displaced_origin() {
        let (_dir, row, _kept, turn) = fixture();
        let base = Store::default();
        let mut a = base.clone();
        let mut b = base.clone();
        let old = registration(&row.binding);
        a.add(old.clone(), crate::relay::workspace::Secret::new("at_a"));
        a.bind_native_read(row.binding.clone());
        a.acknowledge_native_read(&row.binding, &turn);
        let mut other = old.clone();
        other.base_url = "https://other-cast.example".into();
        b.add(other.clone(), crate::relay::workspace::Secret::new("at_b"));
        let mut other_binding = row.binding.clone();
        other_binding.base_url = other.base_url.clone();
        b.bind_native_read(other_binding.clone());
        b.acknowledge_native_read(&other_binding, &turn);
        for (ours, theirs) in [(&a, &b), (&b, &a)] {
            let mut merged = Store::merged(&base, ours, theirs);
            let selected = &ours.registrations[0];
            assert_eq!(merged.registration_for(&selected.target), Some(selected));
            let reads = merged.native_reads.as_ref().unwrap();
            assert_eq!(reads.len(), 1);
            assert_eq!(reads[0].binding.base_url, selected.base_url);
            let lost = theirs.native_reads.as_ref().unwrap()[0].binding.clone();
            assert!(!merged.bind_native_read(lost));
            let mut fresh = ours.native_reads.as_ref().unwrap()[0].binding.clone();
            fresh.delivery_id = "new-selected-delivery".into();
            assert!(merged.bind_native_read(fresh));
        }
    }

    #[test]
    fn completed_input_outbox_observes_late_input_after_restart_without_reinjection() {
        let (_dir, row, _kept, _turn) = fixture();
        let registration = registration(&row.binding);
        let account = row.binding.account();
        let delivery = crate::relay::delivery::policy::Delivery {
            id: row.binding.delivery_id.clone(),
            message_id: row.binding.accepted.message_id.clone(),
            ..Default::default()
        };
        let text = format!(
            "[via Agent Relay — from @fixture · ref {}]\nfull body",
            crate::relay::delivery::policy::MessageRef::of(&delivery.message_id)
        );
        let mut store = Store::default();
        store.add(
            registration.clone(),
            crate::relay::workspace::Secret::new("at_fixture"),
        );
        assert!(store.record_input_observation(&registration, &delivery, &text, &account));
        assert!(store.was_handled(&delivery.id));
        let observations = store.native_reads.clone();
        let settlement = store.pending_native_settlements.clone();
        assert!(observations.as_ref().unwrap()[0].consumption.is_none());
        let mut restarted: Store =
            serde_json::from_slice(&serde_json::to_vec(&store).unwrap()).unwrap();
        assert!(restarted.record_input_observation(&registration, &delivery, &text, &account));
        assert_eq!(restarted.native_reads, observations);
        assert_eq!(restarted.pending_native_settlements, settlement);
        assert!(!restarted.record_input_observation(
            &registration,
            &delivery,
            &(text.clone() + " changed"),
            &account
        ));
        let mut other_message = delivery.clone();
        other_message.message_id = "other-message".into();
        assert!(!restarted.record_input_observation(
            &registration,
            &other_message,
            &text,
            &account
        ));
        let mut wrong = registration.clone();
        wrong.target.id = "foreign-session".into();
        assert!(!restarted.record_input_observation(&wrong, &delivery, &text, &account));
        wrong = registration.clone();
        wrong.agent_id = "foreign-recipient".into();
        assert!(!restarted.record_input_observation(&wrong, &delivery, &text, &account));
        let mut wrong_account = account.clone();
        wrong_account.workspace_id = "other-workspace".into();
        assert!(!restarted.record_input_observation(
            &registration,
            &delivery,
            &text,
            &wrong_account
        ));
        assert_eq!(restarted.native_reads, observations);
        let binding = observations.as_ref().unwrap()[0].binding.clone();
        assert!(!restarted.record_consumption(&binding, "foreign-session", "turn"));
        assert!(!restarted.record_consumption(&binding, &registration.target.id, ""));
        // Only the later exact provider input observation supplies this turn.
        assert!(restarted.record_consumption(&binding, &registration.target.id, "turn"));
        let original = restarted.native_reads.clone();
        let mut again: Store =
            serde_json::from_slice(&serde_json::to_vec(&restarted).unwrap()).unwrap();
        assert!(again.record_consumption(&binding, &registration.target.id, "later-turn"));
        assert_eq!(again.native_reads, original);
        assert_eq!(again.pending_native_settlements, settlement);
        assert!(again.was_handled(&delivery.id));
        assert_eq!(
            original.as_ref().unwrap()[0]
                .consumption
                .as_ref()
                .unwrap()
                .consume_turn_id,
            "turn"
        );
        assert!(original.as_ref().unwrap()[0]
            .binding
            .accepted
            .turn_id
            .is_none());
    }

    #[test]
    fn native_consumption_requires_exact_canonical_engine_confirmation() {
        let (_dir, mut row, _kept, turn) = fixture();
        let mut store = Store::default();
        store.bind_native_read(row.binding.clone());
        store.acknowledge_native_read(&row.binding, &turn);
        row = store.native_reads.unwrap().remove(0);
        let mut response = serde_json::to_value(row.consumption.as_ref().unwrap()).unwrap();
        response["kind"] = json!("explicit_consume");
        response["delivery_id"] = json!(row.binding.delivery_id);
        response["recipient_agent_id"] = json!(row.binding.recipient_id);
        response["recorded_at"] = json!("2026-12-05T07:01:00Z");
        assert!(confirms_consumption(&response, &row));
        for (key, value) in [
            ("kind", "native_accepted"),
            ("recipient_agent_id", "foreign"),
            ("delivery_id", "other"),
            ("turn_id", "later-turn"),
            ("consume_turn_id", "original-turn"),
            ("recorded_at", "invalid"),
        ] {
            let mut wrong = response.clone();
            wrong[key] = json!(value);
            assert!(!confirms_consumption(&wrong, &row), "{key}");
        }
    }
}

#[cfg(all(test, unix))]
mod live_qa;
