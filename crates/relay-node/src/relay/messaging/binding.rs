//! Endpoint binding proof verification and thread ordering for DM history.

use super::{text, DirectMessage};
use crate::relay::delivery::policy::Attachment;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// The agent id a desktop address carries: `name@<machine prefix>-<id>`,
/// as `Registration::direct_address` mints it. The id is the immutable
/// part; the machine prefix is only a label.
pub(super) fn address_agent_id(address: &str) -> Option<(&str, &str)> {
    let (name, machine) = address.split_once('@')?;
    let (_, id) = machine.rsplit_once('-')?;
    (!name.is_empty() && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        .then_some((name, id))
}

/// Whether `conversation` lists an agent with the name `address` goes by
/// or the agent id it carries: only such a conversation can prove it
/// ([`endpoint_binding`] needs a message from a listed agent, which sends
/// under its own name, or the id in the address).
pub(super) fn may_prove(conversation: &Value, address: &str) -> bool {
    let name = address.split('@').next().unwrap_or_default();
    let id = address_agent_id(address).map(|(_, id)| id);
    conversation["participants"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|p| {
            p["agent_name"].as_str() == Some(name)
                || id.is_some_and(|id| text(&p["agent_id"]).as_deref() == Some(id))
        })
}

/// The immutable `(agent id, address)` this history proves for `address`
/// in `conversation`, or `None`: Relaycast must list exactly two
/// participants with distinct ids, and either the address itself names the
/// peer's immutable agent id and name, or a message attributes `address`
/// to the peer's id and name. A reply an agent sends through the desktop
/// socket carries no address, so the id the address embeds is what proves
/// a desktop agent's conversation.
pub fn endpoint_binding(
    conversation: &Value,
    messages: &[Value],
    address: &str,
    me: &str,
) -> Option<(String, String)> {
    let participants: HashSet<(String, String)> = conversation["participants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((text(&p["agent_id"])?, text(&p["agent_name"])?)))
        .collect();
    let ids: HashSet<&String> = participants.iter().map(|(id, _)| id).collect();
    if participants.len() != 2 || ids.len() != 2 {
        return None;
    }
    if let Some((name, id)) = address_agent_id(address) {
        if name != me && participants.contains(&(id.to_string(), name.to_string())) {
            return Some((id.to_string(), address.to_string()));
        }
    }
    messages.iter().find_map(|item| {
        if item["agent_address"] != address {
            return None;
        }
        let id = text(&item["agent_id"])?;
        let name = text(&item["agent_name"])?;
        (name != me && participants.contains(&(id.clone(), name)))
            .then(|| (id, address.to_string()))
    })
}

fn created_at_ms(value: &Option<String>) -> Option<i64> {
    value
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|d| d.timestamp_millis())
}

/// A message's text, then a `📎 name` line for each file it carries, so
/// the macOS and Linux conversations both show that a file came with it.
fn with_attachment_names(item: &Value) -> String {
    let mut text = item["text"].as_str().unwrap_or_default().to_string();
    for attachment in Attachment::list(&[item]) {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("📎 ");
        text.push_str(&attachment.display_name());
    }
    text
}

fn append_thread<'a>(
    message: &'a DirectMessage,
    children: &HashMap<&str, Vec<&'a DirectMessage>>,
    seen: &mut HashSet<&'a str>,
    result: &mut Vec<DirectMessage>,
) {
    if !seen.insert(message.id.as_str()) {
        return;
    }
    result.push(message.clone());
    for child in children.get(message.id.as_str()).into_iter().flatten() {
        append_thread(child, children, seen, result);
    }
}

/// Messages in reading order: roots oldest first, each followed by its
/// replies, without duplicates. Malformed cycles are harmless.
pub fn threaded(items: &[Value], me: &str) -> Vec<DirectMessage> {
    let mut by_id: Vec<DirectMessage> = Vec::new();
    let mut seen_ids = HashSet::new();
    for item in items {
        let Some(id) = text(&item["id"]) else {
            continue;
        };
        if !seen_ids.insert(id.clone()) {
            continue;
        }
        let sender = item["agent_name"].as_str().unwrap_or_default().to_string();
        by_id.push(DirectMessage {
            mine: sender == me,
            id,
            sender,
            sender_id: text(&item["agent_id"]),
            sender_address: text(&item["agent_address"]),
            text: with_attachment_names(item),
            created_at: text(&item["created_at"]),
            thread_id: text(&item["thread_id"]),
        });
    }
    by_id.sort_by(|a, b| {
        let (at, bt) = (created_at_ms(&a.created_at), created_at_ms(&b.created_at));
        (at.is_none(), at, &a.id).cmp(&(bt.is_none(), bt, &b.id))
    });
    let ids: HashSet<&str> = by_id.iter().map(|m| m.id.as_str()).collect();
    let mut children: HashMap<&str, Vec<&DirectMessage>> = HashMap::new();
    for message in &by_id {
        if let Some(parent) = message.thread_id.as_deref() {
            children.entry(parent).or_default().push(message);
        }
    }
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for message in &by_id {
        let root = message
            .thread_id
            .as_deref()
            .is_none_or(|parent| !ids.contains(parent));
        if root {
            append_thread(message, &children, &mut seen, &mut result);
        }
    }
    for message in &by_id {
        append_thread(message, &children, &mut seen, &mut result);
    }
    result
}
