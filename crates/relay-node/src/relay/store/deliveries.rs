use super::{
    Store, PENDING_REFUSAL_MARKER, REFUSED_DELIVERY_MARKER, REMEMBERED_DELIVERIES,
    SETTLED_REFUSAL_MARKER,
};
use crate::relay::workspace::Secret;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// A workspace-key rotation whose saved-copy rewrite has not landed: the
/// superseded key, the origin it was found at, and the workspace id the
/// replacement must verify to again. Recorded before verification so a
/// failed check or a daemon stop cannot strand the saved copies — a later
/// refresh resolves it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingKeyMigration {
    #[serde(rename = "baseURL")]
    pub base_url: String,
    #[serde(rename = "oldKey")]
    pub old_key: Secret,
    #[serde(rename = "workspaceID")]
    pub workspace_id: String,
}

/// A refused delivery whose non-retryable settlement has not been confirmed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRefusal {
    #[serde(rename = "deliveryID")]
    pub delivery_id: String,
    #[serde(rename = "agentID")]
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A confirmed native handoff committed to the v1 protocol before any HTTP write.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingNativeSettlement {
    pub delivery_id: String,
    pub recipient_id: String,
    pub base_url: String,
    pub session_id: String,
    pub message_id: String,
    pub acceptance: Option<crate::relay::sdk_gaps::NativeDeliveryAcceptance>,
    #[serde(default)]
    pub confirmed: bool,
    /// The server gave its final answer that it will never record this
    /// evidence. Kept so the input is not offered again, never sent again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rejected: bool,
    #[serde(default)]
    pub ready_to_submit: bool,
}

impl Store {
    pub(crate) fn retire_refusals(&mut self, agent_id: &str) {
        if let Some(pending) = &mut self.pending_refusal_settlements {
            pending.retain(|p| p.agent_id != agent_id);
        }
        self.trim_injected_history();
    }

    /// A concurrent save cannot recreate settlements for a removed agent.
    /// Keep handled history, but retire work whose credentials were removed.
    pub(super) fn retire_unregistered_refusals(&mut self, sources: &[&Store]) {
        let known: HashSet<String> = sources.iter().flat_map(|s| s.agent_ids()).collect();
        let kept: HashSet<String> = self.agent_ids().collect();
        if let Some(pending) = &mut self.pending_refusal_settlements {
            pending.retain(|p| !known.contains(&p.agent_id) || kept.contains(&p.agent_id));
        }
        // Every merge branch, including clone shortcuts, must remove
        // compatibility metadata for work whose credential was retired.
        self.trim_injected_history();
    }

    pub fn was_injected(&self, delivery_id: &str) -> bool {
        if self.native_input_terminal(delivery_id)
            == Some(crate::relay::owner_input::NativeTerminal::Injected)
        {
            return true;
        }
        self.injected_delivery_ids
            .iter()
            .any(|id| id == delivery_id)
    }

    pub fn was_in_doubt(&self, delivery_id: &str) -> bool {
        if self
            .native_input_terminal(delivery_id)
            .is_some_and(|terminal| terminal >= crate::relay::owner_input::NativeTerminal::InDoubt)
        {
            return true;
        }
        self.in_doubt_delivery_ids
            .iter()
            .any(|id| id == delivery_id)
    }

    /// Confirmed HTTP settlement is per delivery, not inferred from an absent
    /// pending row: older stores can hold several unjournaled refusals.
    pub(crate) fn was_refusal_settled(&self, delivery_id: &str) -> bool {
        self.refused_delivery_ids
            .iter()
            .chain(&self.injected_delivery_ids)
            .any(|id| id.strip_prefix(SETTLED_REFUSAL_MARKER) == Some(delivery_id))
    }

    pub(super) fn settled_refusal_ids(&self) -> HashSet<String> {
        self.refused_delivery_ids
            .iter()
            .chain(&self.injected_delivery_ids)
            .filter_map(|id| id.strip_prefix(SETTLED_REFUSAL_MARKER))
            .map(str::to_owned)
            .collect()
    }

    pub fn was_refused(&self, delivery_id: &str) -> bool {
        if self.native_input_terminal(delivery_id)
            == Some(crate::relay::owner_input::NativeTerminal::Refused)
        {
            return true;
        }
        self.refused_delivery_ids.iter().any(|id| id == delivery_id)
            || self
                .injected_delivery_ids
                .iter()
                .any(|id| id.strip_prefix(REFUSED_DELIVERY_MARKER) == Some(delivery_id))
            || self
                .pending_refusal_settlements
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|pending| pending.delivery_id == delivery_id)
    }

    /// A terminal local outcome: never offer it to the session again.
    pub fn was_handled(&self, delivery_id: &str) -> bool {
        self.was_injected(delivery_id)
            || self.was_in_doubt(delivery_id)
            || self.was_refused(delivery_id)
    }

    /// Persist the exact attempt and the no-reinjection marker together.
    pub fn record_native_settlement(&mut self, attempt: PendingNativeSettlement) -> bool {
        let pending = self.pending_native_settlements.get_or_insert_with(Vec::new);
        if let Some(existing) = pending.iter_mut().find(|existing| {
            existing.delivery_id == attempt.delivery_id
                && existing.recipient_id == attempt.recipient_id
                && existing.base_url == attempt.base_url
        }) {
            if existing.session_id != attempt.session_id
                || existing.message_id != attempt.message_id
            {
                return false;
            }
            if existing.ready_to_submit && attempt.acceptance.is_none() {
                existing.ready_to_submit = false;
                return true;
            }
            if existing.acceptance.is_none() && attempt.acceptance.is_some() {
                existing.acceptance = attempt.acceptance;
                self.record_injected(&attempt.delivery_id);
                return true;
            }
            return existing == &attempt;
        }
        let delivery_id = attempt.delivery_id.clone();
        let accepted = attempt.acceptance.is_some();
        pending.push(attempt);
        if accepted {
            self.record_injected(&delivery_id);
        }
        true
    }

    pub fn record_injected(&mut self, delivery_id: &str) {
        self.record_owner_input_terminal(
            delivery_id,
            crate::relay::owner_input::NativeTerminal::Injected,
        );
        if !self
            .injected_delivery_ids
            .iter()
            .any(|id| id == delivery_id)
        {
            self.injected_delivery_ids.push(delivery_id.into());
        }
        self.trim_injected_history();
    }

    pub fn record_in_doubt(&mut self, delivery_id: &str) {
        self.record_injected(delivery_id);
        remember(&mut self.in_doubt_delivery_ids, delivery_id);
        self.record_owner_input_terminal(
            delivery_id,
            crate::relay::owner_input::NativeTerminal::InDoubt,
        );
    }

    pub fn record_refused(&mut self, delivery_id: &str) {
        if !self.refused_delivery_ids.iter().any(|id| id == delivery_id) {
            self.refused_delivery_ids.push(delivery_id.into());
        }
        self.trim_refusal_history();
        // A plain ID protects older injectors; a versioned local marker in
        // the same established field keeps restart settlement fail-only.
        self.record_in_doubt(delivery_id);
        self.record_owner_input_terminal(
            delivery_id,
            crate::relay::owner_input::NativeTerminal::Refused,
        );
    }

    /// Rehydrate pending rows only when an older writer omitted the journal.
    /// An explicit empty journal does not restore old rows; per-delivery
    /// confirmation markers independently prevent settled work reappearing.
    pub(super) fn restore_pending_refusals(&mut self) {
        let settled = self.settled_refusal_ids();
        if let Some(pending) = &mut self.pending_refusal_settlements {
            pending.retain(|entry| !settled.contains(&entry.delivery_id));
            return;
        }
        let mut seen = HashSet::new();
        let pending: Vec<PendingRefusal> = self
            .injected_delivery_ids
            .iter()
            .filter_map(|id| id.strip_prefix(PENDING_REFUSAL_MARKER))
            .filter_map(|id| serde_json::from_str::<PendingRefusal>(id).ok())
            .filter(|p| !settled.contains(&p.delivery_id) && seen.insert(p.delivery_id.clone()))
            .collect();
        if !pending.is_empty() {
            self.pending_refusal_settlements = Some(pending);
        }
    }

    pub fn has_pending_refusal(&self, agent_id: &str) -> bool {
        self.pending_refusal_settlements
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|pending| pending.agent_id == agent_id)
    }

    pub fn queue_refusal(&mut self, delivery_id: &str, agent_id: &str) {
        self.queue_refusal_with_reason(delivery_id, agent_id, None);
    }

    pub fn queue_refusal_with_reason(
        &mut self,
        delivery_id: &str,
        agent_id: &str,
        reason: Option<&str>,
    ) {
        self.record_refused(delivery_id);
        let list = self
            .pending_refusal_settlements
            .get_or_insert_with(Vec::new);
        if !list
            .iter()
            .any(|pending| pending.delivery_id == delivery_id)
        {
            list.push(PendingRefusal {
                delivery_id: delivery_id.into(),
                agent_id: agent_id.into(),
                reason: reason.map(str::to_owned),
            });
        }
        self.trim_injected_history();
    }

    /// Only the caller that received a successful non-retryable HTTP
    /// settlement records confirmation. Credential retirement is not one.
    pub(crate) fn confirm_refusal_settlement(&mut self, delivery_id: &str) {
        if self.was_refused(delivery_id) && !self.was_refusal_settled(delivery_id) {
            self.record_refused(delivery_id);
            self.refused_delivery_ids.retain(|id| id != delivery_id);
            self.refused_delivery_ids.push(delivery_id.into());
            self.refused_delivery_ids
                .push(format!("{SETTLED_REFUSAL_MARKER}{delivery_id}"));
        }
        self.settle_refusal(delivery_id);
    }

    /// Keep confirmation beside its refusal in a field older writers know.
    /// They may shorten this window to 1,000 strings, but remove the real ID
    /// before its confirmation, never the reverse. Current writers retain
    /// 1,000 real refusals plus at most one confirmation per refusal.
    pub(super) fn trim_refusal_history(&mut self) {
        let settled = self.settled_refusal_ids();
        let mut ids: Vec<String> = self
            .refused_delivery_ids
            .iter()
            .filter(|id| !id.starts_with(SETTLED_REFUSAL_MARKER))
            .cloned()
            .collect();
        if ids.len() > REMEMBERED_DELIVERIES {
            ids.drain(..ids.len() - REMEMBERED_DELIVERIES);
        }
        self.refused_delivery_ids = ids
            .into_iter()
            .flat_map(|id| {
                let marker = settled
                    .contains(&id)
                    .then(|| format!("{SETTLED_REFUSAL_MARKER}{id}"));
                std::iter::once(id).chain(marker)
            })
            .collect();
    }

    pub fn settle_refusal(&mut self, delivery_id: &str) {
        self.pending_refusal_settlements
            .get_or_insert_with(Vec::new)
            .retain(|pending| pending.delivery_id != delivery_id);
        self.trim_injected_history();
    }
}

fn remember(list: &mut Vec<String>, id: &str) {
    if !list.iter().any(|existing| existing == id) {
        list.push(id.into());
    }
    if list.len() > REMEMBERED_DELIVERIES {
        list.drain(..list.len() - REMEMBERED_DELIVERIES);
    }
}

#[cfg(test)]
#[path = "deliveries/refusal_settlement_tests.rs"]
mod refusal_settlement_tests;
