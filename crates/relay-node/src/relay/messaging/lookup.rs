//! Exact-address and name conversation lookup with proof caching.

use super::{
    endpoint_binding, find_conversation, may_prove, text, Checked, Listed, PersonIdentity, Proven,
    DETAILS_KEPT, HISTORY_LIMIT, PROOF_TTL,
};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::sdk_gaps;
use serde_json::Value;
use std::collections::HashSet;
use std::time::Instant;

pub(super) struct ConversationLookup<'a> {
    pub(super) http: &'a crate::relay::diagnostic_http::HttpClient,
    pub(super) identity: &'a PersonIdentity,
    pub(super) scope: &'a WorkspaceScope,
    pub(super) peer: &'a Endpoint,
    pub(super) miss_key: &'a (String, String, String),
    pub(super) preferred: Option<&'a str>,
    pub(super) conversations: Vec<Listed>,
}

impl Core {
    /// Whether conversation `id` (listed as `candidate`) proved the address
    /// `key` names within [`PROOF_TTL`] and still has the agent it proved
    /// as a participant.
    pub(super) fn proven(
        &self,
        key: &(String, String, String),
        id: &str,
        candidate: &Value,
    ) -> bool {
        let state = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(proven) = state.proven.get(key) else {
            return false;
        };
        proven.conversation == id
            && proven.at.elapsed() < PROOF_TTL
            && candidate["participants"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|p| p["agent_id"].as_str() == Some(proven.agent_id.as_str()))
    }

    fn sort_lookup_conversations(
        &self,
        peer: &Endpoint,
        miss_key: &(String, String, String),
        preferred: Option<&str>,
        conversations: &mut [Listed],
    ) {
        // The conversation proved before first, then those whose other side
        // goes by the address's name: an address is `<name>@<machine>`, so
        // the conversation it names is almost always one of them, and the
        // walk back for proof through other agents' long conversations is
        // left for when none of them proves it.
        let named = match peer {
            Endpoint::Address(address) => address.split('@').next(),
            _ => None,
        };
        let proven_id = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .proven
            .get(miss_key)
            .map(|p| p.conversation.clone());
        conversations.sort_by_key(|c| {
            let id = c.conversation["id"].as_str();
            let names_it = named.is_some_and(|name| {
                c.conversation["participants"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|p| p["agent_name"].as_str() == Some(name))
            });
            (
                proven_id.as_deref() != id,
                preferred.is_none() || id != preferred,
                !names_it,
            )
        });
    }

    fn prune_checked_conversations(
        &self,
        miss_key: &(String, String, String),
        conversations: &[Listed],
    ) {
        // Conversations no longer listed are not remembered.
        let listed: HashSet<String> = conversations
            .iter()
            .filter_map(|c| text(&c.conversation["id"]))
            .collect();
        let mut state = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.checked.len() >= DETAILS_KEPT {
            state.checked.clear();
        }
        if let Some(checked) = state.checked.get_mut(miss_key) {
            checked.retain(|id, _| listed.contains(id));
        }
    }

    fn is_checked_unchanged(
        &self,
        miss_key: &(String, String, String),
        id: &str,
        checked_now: &Checked,
    ) -> bool {
        self.messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .checked
            .get(miss_key)
            .and_then(|checked| checked.get(id))
            .is_some_and(|checked| checked.covers(checked_now))
    }

    fn record_proven(&self, miss_key: &(String, String, String), id: String, agent_id: String) {
        self.messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .proven
            .insert(
                miss_key.clone(),
                Proven {
                    conversation: id,
                    agent_id,
                    at: Instant::now(),
                },
            );
    }

    fn record_checked(&self, miss_key: &(String, String, String), id: String, checked: Checked) {
        self.messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .checked
            .entry(miss_key.clone())
            .or_default()
            .insert(id, checked);
    }

    /// Walks back through a conversation's pages until `address` is bound
    /// to the peer's immutable agent id or history ends. Returns the agent
    /// id and the newest page when found.
    async fn find_address_proof(
        &self,
        http: &crate::relay::diagnostic_http::HttpClient,
        scope: &WorkspaceScope,
        id: &str,
        candidate: &Value,
        address: &str,
        me: &str,
    ) -> Result<Option<(String, Vec<Value>)>, Box<relaycast::RelayError>> {
        let first = self
            .person_read(scope, sdk_gaps::dm_messages(http, id, HISTORY_LIMIT, None))
            .await?;
        let mut proof = endpoint_binding(candidate, &first, address, me);
        let mut older: Option<Vec<Value>> = None;
        let mut seen = HashSet::new();
        // The address-bearing message may be older than the latest page: walk
        // back until it is found or the conversation ends.
        while proof.is_none() {
            let page = older.as_ref().unwrap_or(&first);
            if (page.len() as u32) < HISTORY_LIMIT {
                break;
            }
            let Some(cursor) = page.last().and_then(|m| text(&m["id"])) else {
                break;
            };
            if !seen.insert(cursor.clone()) {
                break;
            }
            let page = self
                .person_read(
                    scope,
                    sdk_gaps::dm_messages(http, id, HISTORY_LIMIT, Some(&cursor)),
                )
                .await?;
            proof = endpoint_binding(candidate, &page, address, me);
            older = Some(page);
        }
        Ok(proof.map(|(agent_id, _)| (agent_id, first)))
    }

    async fn select_address_conversation(
        &self,
        http: &crate::relay::diagnostic_http::HttpClient,
        identity: &PersonIdentity,
        scope: &WorkspaceScope,
        address: &str,
        miss_key: &(String, String, String),
        conversations: &[Listed],
    ) -> Result<(Option<String>, Option<Vec<Value>>), Box<relaycast::RelayError>> {
        self.prune_checked_conversations(miss_key, conversations);
        for listed in conversations {
            let candidate = &listed.conversation;
            let Some(id) = text(&candidate["id"]) else {
                continue;
            };
            // A conversation whose other side has neither the address's name
            // nor the agent id it carries cannot hold its proof: it is not
            // read. An agent you never wrote to is then answered without
            // reading any.
            if !may_prove(candidate, address) {
                continue;
            }
            // A conversation read without proof is read again only once the
            // listing shows it changed. What was read before an error stays
            // read, so a retry goes on from there. A kept listing can be up
            // to LISTING_TTL old, so a change it does not show yet is read
            // once it is listed again. A miss is cached only off a listing
            // the call read from Relaycast (`history_as`), so a conversation
            // started elsewhere is found at most EXACT_MISS_TTL after it
            // started, and sooner on anything that forgets misses.
            let checked = Checked::of(listed);
            if self.is_checked_unchanged(miss_key, &id, &checked) {
                continue;
            }
            // Proved for this address within PROOF_TTL, by this identity in
            // this workspace, and its peer still the agent proved: the proof
            // is not walked for again on every read (a long conversation's
            // proof can be many pages back). Sign-out or another account
            // forgets it.
            if self.proven(miss_key, &id, candidate) {
                return Ok((Some(id), None));
            }
            // An address that embeds the peer's agent id is proved by the
            // participants alone: no message has to be read.
            if endpoint_binding(candidate, &[], address, &identity.name).is_some() {
                return Ok((Some(id), None));
            }
            if let Some((agent_id, first)) = self
                .find_address_proof(http, scope, &id, candidate, address, &identity.name)
                .await?
            {
                self.record_proven(miss_key, id.clone(), agent_id);
                return Ok((Some(id), Some(first)));
            }
            self.record_checked(miss_key, id, checked);
        }
        Ok((None, None))
    }

    /// The conversation `peer` names among `conversations` (the one
    /// `preferred` first), and its newest page when the lookup read it.
    pub(super) async fn select_conversation(
        &self,
        lookup: ConversationLookup<'_>,
    ) -> Result<(Option<String>, Option<Vec<Value>>), Box<relaycast::RelayError>> {
        let ConversationLookup {
            http,
            identity,
            scope,
            peer,
            miss_key,
            preferred,
            mut conversations,
        } = lookup;
        self.sort_lookup_conversations(peer, miss_key, preferred, &mut conversations);
        match peer {
            Endpoint::Address(address) => {
                self.select_address_conversation(
                    http,
                    identity,
                    scope,
                    address,
                    miss_key,
                    &conversations,
                )
                .await
            }
            Endpoint::Name(name) => {
                let conversations: Vec<Value> =
                    conversations.into_iter().map(|c| c.conversation).collect();
                Ok((
                    find_conversation(&conversations, &identity.name, name),
                    None,
                ))
            }
        }
    }
}
