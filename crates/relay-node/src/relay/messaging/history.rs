//! DM history reading, message hydration, detail cache, and listing cache.

use super::lookup::ConversationLookup;
use super::{
    account_key, direct_conversations, text, threaded, DirectMessage, Listed, ListingKey,
    PersonIdentity, DETAILS_KEPT, EXACT_MISS_TTL, HISTORY_LIMIT,
};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::contract::directory::{History, MessagingOwner};
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::protocol::RpcError;
use crate::relay::sdk_gaps;
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

impl Core {
    /// Your conversation with `endpoint`, in reading order; empty before the
    /// first message, and for an exact address without proof. `before`
    /// pages back from a message id.
    pub async fn history(
        self: &Arc<Self>,
        endpoint: &Endpoint,
        before: Option<&str>,
    ) -> Result<History, RpcError> {
        self.history_for(None, endpoint, before).await
    }

    /// Your conversation with `endpoint`, as `history`, read only as
    /// `expect` when it is given (`MessagingOwner`).
    pub async fn history_for(
        self: &Arc<Self>,
        expect: Option<&MessagingOwner>,
        endpoint: &Endpoint,
        before: Option<&str>,
    ) -> Result<History, RpcError> {
        let identity = self.person_identity_as(expect, false).await?;
        let scope = self.person_scope(&identity);
        self.person_read_allowed(&scope)?;
        let result = match self.history_as(&identity, endpoint, before).await {
            Err(error) if error.is_auth_rejection() => {
                // Nothing read with the refused token is used again.
                self.messaging
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .drop_listing();
                let fresh = self
                    .person_identity_refused_as(expect, &identity.token)
                    .await?;
                self.history_as(&fresh, endpoint, before)
                    .await
                    .map(|m| (fresh, m))
            }
            other => other.map(|m| (identity, m)),
        };
        let (identity, messages) = result.map_err(|e| self.person_error(&scope, &e))?;
        // Read as the account meant, which may have been signed out of
        // while it was read: then none of it is handed out.
        self.owner_still_signed_in(expect)?;
        Ok(History {
            identity: identity.name,
            messages,
        })
    }

    async fn history_as(
        self: &Arc<Self>,
        identity: &PersonIdentity,
        peer: &Endpoint,
        before: Option<&str>,
    ) -> relaycast::Result<Vec<DirectMessage>> {
        let http = sdk_gaps::http(&identity.base_url, &identity.token)?;
        let scope = self.person_scope(identity);
        let pending = self.person_deliveries(identity, &scope).await;
        if pending.is_none() {
            // The poll failed (a workspace pause, a refused token): the
            // listing is read, not taken from the kept copy, so its request
            // meets the same refusal and the caller gets it, not a lookup
            // over an older listing.
            self.messaging
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drop_listing();
        }
        if self.new_person_deliveries(pending.as_deref().unwrap_or_default()) {
            // Any incoming DM can be the proof an earlier lookup lacked.
            self.messaging
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .forget_misses(None);
        }
        let workspace = self
            .plugins
            .cloud
            .account()
            .map(|a| a.workspace_id)
            .unwrap_or_default();
        let miss_key = (workspace, identity.name.clone(), peer.key());
        let preferred = {
            let mut state = self
                .messaging
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if peer.is_address() {
                if let Some(missed) = state.misses.get(&miss_key) {
                    if missed.elapsed() < EXACT_MISS_TTL {
                        return Ok(Vec::new());
                    }
                    state.misses.remove(&miss_key);
                }
            }
            state
                .conversations
                .get(&(identity.name.clone(), peer.key()))
                .cloned()
        };
        let (mut conversations, mut kept) = self
            .listed_conversations(&http, identity, &scope, false)
            .await
            .map_err(|error| *error)?;
        let (selected, newest) = loop {
            let found = self
                .select_conversation(ConversationLookup {
                    http: &http,
                    identity,
                    scope: &scope,
                    peer,
                    miss_key: &miss_key,
                    preferred: preferred.as_deref(),
                    conversations,
                })
                .await
                .map_err(|error| *error)?;
            if found.0.is_some() || !kept {
                break found;
            }
            // A kept listing can be up to LISTING_TTL old and miss a
            // conversation started since: an empty answer, and a miss, rest
            // only on a listing this call read.
            self.messaging
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drop_listing();
            (conversations, kept) = self
                .listed_conversations(&http, identity, &scope, true)
                .await
                .map_err(|error| *error)?;
        };
        let Some(selected) = selected else {
            if peer.is_address() {
                self.messaging
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .misses
                    .insert(miss_key, Instant::now());
            }
            return Ok(Vec::new());
        };
        {
            let mut state = self
                .messaging
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.misses.remove(&miss_key);
            state
                .conversations
                .insert((identity.name.clone(), peer.key()), selected.clone());
        }
        // The lookup's read of the newest page is the page asked for.
        let page = match newest.filter(|_| before.is_none()) {
            Some(page) => page,
            None => {
                self.person_read(
                    &scope,
                    sdk_gaps::dm_messages(&http, &selected, HISTORY_LIMIT, before),
                )
                .await
                .map_err(|error| *error)?
            }
        };
        // Reading the history is not reading it on Relaycast: an app that
        // follows a conversation in the background would mark it read on
        // every device, the phone included. The person marks it read
        // (`messages.mark_read`) when they have seen it.
        let hydrated = self.hydrate(&http, identity, &scope, page).await?;
        Ok(threaded(&hydrated, &identity.name))
    }

    /// Fills in what DM history omits (`thread_id`, and on older servers the
    /// sender id and address) from the single-message endpoint, and adds a
    /// recent reply's parent from outside the page.
    async fn hydrate(
        &self,
        http: &crate::relay::diagnostic_http::HttpClient,
        identity: &PersonIdentity,
        scope: &WorkspaceScope,
        items: Vec<Value>,
    ) -> relaycast::Result<Vec<Value>> {
        let complete = |item: &Value| {
            ["thread_id", "agent_id", "agent_address"]
                .iter()
                .all(|key| item.get(*key).is_some_and(|value| !value.is_null()))
        };
        let valid: Vec<Value> = items
            .into_iter()
            .filter(|i| text(&i["id"]).is_some())
            .collect();
        let mut hydrated: Vec<Value> =
            futures_util::stream::iter(valid.into_iter().map(|item| async move {
                if complete(&item) {
                    return Ok(item);
                }
                let id = text(&item["id"]).unwrap_or_default();
                let metadata = self.message_detail(http, identity, scope, &id).await?;
                let mut merged = metadata.clone();
                if let (Some(merged), Some(item)) = (merged.as_object_mut(), item.as_object()) {
                    for (key, value) in item {
                        merged.insert(key.clone(), value.clone());
                    }
                    merged.insert("thread_id".into(), metadata["thread_id"].clone());
                }
                Ok::<Value, relaycast::RelayError>(merged)
            }))
            .buffered(4)
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<_, _>>()?;
        let mut ids: HashSet<String> = hydrated.iter().filter_map(|m| text(&m["id"])).collect();
        let parents: Vec<String> = hydrated
            .iter()
            .filter_map(|m| text(&m["thread_id"]))
            .collect();
        for parent in parents {
            if ids.insert(parent.clone()) {
                hydrated.push(self.message_detail(http, identity, scope, &parent).await?);
            }
        }
        Ok(hydrated)
    }

    pub(super) async fn message_detail(
        &self,
        http: &crate::relay::diagnostic_http::HttpClient,
        identity: &PersonIdentity,
        scope: &WorkspaceScope,
        id: &str,
    ) -> relaycast::Result<Value> {
        let key = (
            identity.base_url.clone(),
            identity.token.clone(),
            id.to_string(),
        );
        if let Some(cached) = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .details
            .get(&key)
        {
            return Ok(cached.clone());
        }
        // Each detail read is observed on its own: an overload answer
        // pauses the workspace, and the reads not yet sent are refused.
        let value = self
            .person_read(scope, sdk_gaps::message(http, id))
            .await
            .map_err(|error| *error)?;
        if value["id"] != id {
            return Err(relaycast::RelayError::InvalidResponse(
                "incorrect message thread metadata".into(),
            ));
        }
        let mut state = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.details.len() >= DETAILS_KEPT {
            state.details.clear();
        }
        state.details.insert(key, value.clone());
        Ok(value)
    }

    /// Your 1:1 conversations as listed, from the listing kept for this
    /// identity and token unless `fresh`, or from Relaycast; and whether
    /// they came from the kept listing.
    async fn listed_conversations(
        &self,
        http: &crate::relay::diagnostic_http::HttpClient,
        identity: &PersonIdentity,
        scope: &WorkspaceScope,
        fresh: bool,
    ) -> Result<(Vec<Listed>, bool), Box<relaycast::RelayError>> {
        let key: ListingKey = (
            self.plugins
                .cloud
                .account()
                .map(|a| account_key(&a))
                .unwrap_or_default(),
            identity.name.clone(),
            identity.base_url.clone(),
            identity.token.clone(),
        );
        let drops = {
            let mut state = self
                .messaging
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !fresh {
                if let Some(kept) = state.kept_listing(&key) {
                    return Ok((kept, true));
                }
            }
            state.listing_drops
        };
        let listing = self
            .person_read(scope, sdk_gaps::dm_conversations(http))
            .await?;
        let listed: Vec<Listed> = direct_conversations(&listing, &identity.name)
            .iter()
            .map(Listed::of)
            .collect();
        // A send or a reply that dropped the listing while it was read
        // may have changed it: this answer is returned, not kept.
        self.messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keep_listing(key, &listed, drops);
        Ok((listed, false))
    }
}
