//! Delivery decision evaluation and status projection.

use super::{storage::Saved, ClaudeDeliveryPolicy, Decision};
use crate::relay::contract::claude_delivery::{
    ClaudeDeliverySession, ClaudeDeliveryStatus, ClaudeHeldDelivery, ClaudeSender,
};
use crate::relay::delivery::policy::Delivery;
use crate::relay::store::{Registration, SessionKind};
use std::collections::BTreeSet;

impl ClaudeDeliveryPolicy {
    pub fn decide(&self, registration: &Registration, delivery: &Delivery) -> Decision {
        let organization = self.organization();
        self.decide_under(organization, registration, delivery)
    }

    /// The organization's admins while it holds, `None` when it does not.
    fn organization(&self) -> Option<BTreeSet<String>> {
        self.organization
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// [`Self::decide`] while the organization holds messages: `None` when
    /// it does not, else what the policy decides for `delivery` into
    /// `registration` under that one reading of the hold. A reply that
    /// answers a pending request on the person's behalf (a workspace
    /// leader's) is acted on only when this is `None` or
    /// [`Decision::Deliver`], so the hold and that answer read one rule.
    pub fn organization_decision(
        &self,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Option<Decision> {
        let organization = self.organization()?;
        Some(self.decide_under(Some(organization), registration, delivery))
    }

    /// Whether the organization, while it holds messages, counts `name`
    /// among its admins: `None` when it does not hold. Its admins are
    /// listed by name and address; a name alone is matched here, so an
    /// admin listed only by address is not.
    pub fn organization_admin_name(&self, name: &str) -> Option<bool> {
        self.organization()
            .map(|admins| !name.is_empty() && admins.contains(name))
    }

    fn decide_under(
        &self,
        organization: Option<BTreeSet<String>>,
        registration: &Registration,
        delivery: &Delivery,
    ) -> Decision {
        let saved = self.saved.lock().unwrap_or_else(|p| p.into_inner());
        // A dismissal, and an injection already made, stand in every
        // harness, even after the organization lifts the rule that held the
        // message: neither is undone or repeated.
        if saved.dismissed.contains(&delivery.id) {
            return Decision::Dismiss;
        }
        if let Some(outcome) = saved.consumed.get(&delivery.id) {
            return Decision::Handled(outcome.clone());
        }
        if saved.approved.contains(&delivery.id) {
            return Decision::Deliver;
        }
        if registration.target.kind != SessionKind::ClaudeTerminal && organization.is_none() {
            return Decision::Deliver;
        }
        if let Some(admins) = organization {
            return decide_organization(&admins, delivery);
        }
        decide_local(&saved, registration, delivery)
    }

    pub fn status(&self, registrations: &[Registration]) -> ClaudeDeliveryStatus {
        let saved = self.saved.lock().unwrap_or_else(|p| p.into_inner());
        let mut sessions: Vec<_> = registrations
            .iter()
            .filter(|r| r.target.kind == SessionKind::ClaudeTerminal)
            .map(|r| ClaudeDeliverySession {
                id: r.target.id.clone(),
                agent: r.name.clone(),
                title: r.title.clone(),
                direct: !saved.ask_first_sessions.contains(&r.target.id),
            })
            .collect();
        sessions.sort_by(|a, b| a.title.cmp(&b.title).then(a.agent.cmp(&b.agent)));
        ClaudeDeliveryStatus {
            restricted: saved.restricted,
            sessions,
            allowed_senders: saved
                .allowed_senders
                .iter()
                .map(|(address, name)| ClaudeSender {
                    address: address.clone(),
                    name: name.clone(),
                })
                .collect(),
            held: saved
                .held
                .values()
                .map(|held| ClaudeHeldDelivery {
                    id: held.id.clone(),
                    agent: held.agent.clone(),
                    session_id: held.session_id.clone(),
                    sender: held.sender.clone(),
                    sender_name: held.sender_name.clone(),
                    text: held.text.clone(),
                    held_at_ms: held.held_at_ms,
                })
                .collect(),
            organization_hold: self.organization_holds(),
        }
    }
}

fn decide_organization(admins: &BTreeSet<String>, delivery: &Delivery) -> Decision {
    // Only an authenticated address proves who sent it.
    let Some(address) = delivery.sender_address.as_deref() else {
        return Decision::ReadQueue;
    };
    let admin = admins.contains(address)
        || delivery
            .sender
            .as_deref()
            .is_some_and(|name| admins.contains(name));
    // The person's own exceptions wait while the organization holds.
    if admin {
        Decision::Deliver
    } else {
        Decision::Hold
    }
}

fn decide_local(saved: &Saved, registration: &Registration, delivery: &Delivery) -> Decision {
    let asks_first = saved.ask_first_sessions.contains(&registration.target.id);
    let sender_restricted = saved.restricted;
    if (asks_first || sender_restricted) && delivery.sender_address.is_none() {
        return Decision::ReadQueue;
    }
    let allowed = delivery
        .sender_address
        .as_deref()
        .is_some_and(|sender| saved.allowed_senders.contains_key(sender));
    if asks_first || (sender_restricted && !allowed) {
        Decision::Hold
    } else {
        Decision::Deliver
    }
}
