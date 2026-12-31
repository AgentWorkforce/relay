//! Sending as the signed-in person, Relaycast pacing, and conversation listings.

use super::{
    direct_conversations, is_identity_workspace, paused, person_workspace_scope, text,
    PersonIdentity, PAUSED,
};
use crate::relay::backoff::WorkspaceScope;
use crate::relay::client::{self, Sent};
use crate::relay::contract::directory::{
    Conversation, ConversationPeer, Conversations, MessagingOwner, Recipient,
};
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::protocol::RpcError;
use crate::relay::sdk_gaps;
use crate::relay::state::Listing;
use crate::relay::workspace::Secret;
use std::future::Future;

impl Core {
    /// A reply arrived for you, or your socket came up: any open
    /// conversation re-reads, and exact-address lookups may now find proof.
    pub(crate) fn person_woke(&self) {
        self.messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forget_misses(None);
        self.hub.invalidated(Listing::Messages);
    }

    /// Sends as you; `reply_to` answers beneath that message instead.
    pub async fn send_as_person(
        &self,
        endpoint: &Endpoint,
        text_: &str,
        reply_to: Option<&str>,
    ) -> Result<Sent, RpcError> {
        self.send_as_person_for(None, endpoint, text_, reply_to)
            .await
    }

    /// Sends as you, and only as `expect` when it is given
    /// (`MessagingOwner`).
    pub async fn send_as_person_for(
        &self,
        expect: Option<&MessagingOwner>,
        endpoint: &Endpoint,
        text_: &str,
        reply_to: Option<&str>,
    ) -> Result<Sent, RpcError> {
        let body = text_.trim();
        if body.is_empty() {
            return Err(RpcError::invalid_params("Type a message first."));
        }
        let send = |identity: PersonIdentity| async move {
            match reply_to {
                Some(parent) => {
                    client::reply(&identity.base_url, &identity.token, parent, body, None).await
                }
                None => {
                    client::send_dm(&identity.base_url, &identity.token, endpoint, body, None).await
                }
            }
        };
        let identity = self.person_identity_as(expect, false).await?;
        let (identity, sent) = match send(identity.clone()).await {
            Err(error) if error.is_auth_rejection() => {
                let fresh = self
                    .person_identity_refused_as(expect, &identity.token)
                    .await?;
                (fresh.clone(), send(fresh).await)
            }
            other => (identity, other),
        };
        let sent = match sent {
            Ok(sent) => sent,
            Err(error) => return Err(self.person_send_error(endpoint, &error).await),
        };
        let workspace = self
            .plugins
            .cloud
            .account()
            .map(|a| a.workspace_id)
            .unwrap_or_default();
        let mut state = self
            .messaging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(conversation) = &sent.conversation_id {
            state.conversations.insert(
                (identity.name.clone(), endpoint.key()),
                conversation.clone(),
            );
        }
        state.forget_misses(Some(&(workspace, identity.name.clone(), endpoint.key())));
        Ok(sent)
    }

    /// The Relaycast workspace that paces calls as you.
    pub(super) fn person_scope(&self, identity: &PersonIdentity) -> WorkspaceScope {
        let team = self.workspace();
        let account_key = self.account_workspace_key();
        person_workspace_scope(identity, team.as_ref(), account_key.as_ref())
    }

    /// Refuses a read as you while the workspace's Relaycast pause lasts,
    /// with the time left as the error's `Retry-After`. A read it admits
    /// after a pause is the workspace's one recheck.
    pub(super) fn person_read_allowed(&self, scope: &WorkspaceScope) -> Result<(), RpcError> {
        match self.relaycast_backoff.remaining(scope) {
            Some(wait) => Err(paused(wait)),
            None => Ok(()),
        }
    }

    /// `error`, a read as you that failed, as the caller sees it: while the
    /// workspace's pause lasts (this read or another started it), refused
    /// with the time left.
    pub(super) fn person_error(
        &self,
        scope: &WorkspaceScope,
        error: &relaycast::RelayError,
    ) -> RpcError {
        match self.relaycast_backoff.pause_left(scope) {
            Some(wait) => paused(wait),
            None => RpcError::from_relaycast(error),
        }
    }

    /// Runs one Relaycast read as you and tells the workspace pause how it
    /// went. A refused token is your own, renewed by the caller: it says
    /// nothing about the workspace key, so the workspace is not checked again.
    /// Once a pause starts, by an earlier read of the same pass or anyone
    /// else's, the read is refused without reaching Relaycast: the recheck
    /// a pass was admitted with ends with the first pacing answer.
    pub(super) async fn person_read<T>(
        &self,
        scope: &WorkspaceScope,
        read: impl Future<Output = relaycast::Result<T>>,
    ) -> Result<T, Box<relaycast::RelayError>> {
        if let Some(wait) = self.relaycast_backoff.pause_left(scope) {
            return Err(Box::new(relaycast::RelayError::Api {
                code: PAUSED.into(),
                message: "the workspace's Relaycast pause has not ended".into(),
                status: 429,
                request_id: None,
                attempts: 0,
                retry_after_ms: Some(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)),
                details: None,
            }));
        }
        let result = read.await;
        match &result {
            Err(error) if crate::relay::node_credential::rejects_credential(error) => {
                self.relaycast_backoff.record_error(scope, error);
            }
            result => self.observe_relaycast_result(scope, result),
        }
        result.map_err(Box::new)
    }

    /// The signed-in account's Relaycast workspace key: the workspace your
    /// relay identity sends in.
    fn account_workspace_key(&self) -> Option<Secret> {
        self.store
            .read(|store| store.cloud.as_ref().map(|cloud| cloud.key.clone()))
    }

    /// Whether the daemon workspace's roster is the workspace your messages
    /// go to: the same workspace (by key, not only by origin) as the
    /// signed-in account your identity sends in. A CLI workspace that is
    /// not the account's is never taken as proof about your sends.
    pub(crate) async fn roster_is_messaging_workspace(&self) -> bool {
        let Some(workspace) = self.workspace() else {
            return false;
        };
        let account_key = self.account_workspace_key();
        self.person_identity(false).await.is_ok_and(|identity| {
            is_identity_workspace(&identity, &workspace, account_key.as_ref())
        })
    }

    /// The recipient of a send to `endpoint` and what Relaycast holds for
    /// it, read just after the send; unknown when the roster cannot be read.
    pub async fn recipient_after_send(&self, endpoint: &Endpoint, sent: &Sent) -> Recipient {
        let lookup = match (endpoint, sent.to.as_deref()) {
            (Endpoint::Name(_), Some(name)) => Endpoint::Name(name.into()),
            _ => endpoint.clone(),
        };
        self.recipient(&lookup, sent.message_id.as_deref())
            .await
            .unwrap_or(Recipient {
                known: false,
                agent: None,
                message: None,
            })
    }

    /// Your 1:1 conversations, as Relaycast lists them.
    pub async fn conversations(&self) -> Result<Conversations, RpcError> {
        let identity = self.person_identity(false).await?;
        let scope = self.person_scope(&identity);
        self.person_read_allowed(&scope)?;
        let list = |identity: PersonIdentity| async move {
            let http = sdk_gaps::http(&identity.base_url, &identity.token)?;
            let scope = self.person_scope(&identity);
            self.person_read(&scope, sdk_gaps::dm_conversations(&http))
                .await
                .map_err(|error| *error)
        };
        let (identity, listing) = match list(identity.clone()).await {
            Err(error) if error.is_auth_rejection() => {
                let fresh = self.person_identity_refused(&identity.token).await?;
                (fresh.clone(), list(fresh).await)
            }
            other => (identity, other),
        };
        let listing = listing.map_err(|e| self.person_error(&scope, &e))?;
        let conversations = direct_conversations(&listing, &identity.name)
            .iter()
            .map(|c| {
                let participant = c["participants"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|p| p["agent_name"] != identity.name.as_str())
                    .and_then(|p| {
                        Some(ConversationPeer {
                            name: text(&p["agent_name"])?,
                            agent_id: text(&p["agent_id"]),
                        })
                    });
                let named = c["participant_names"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(text)
                    .find(|name| *name != identity.name)
                    .map(|name| ConversationPeer {
                        name,
                        agent_id: None,
                    });
                Conversation {
                    id: c["id"].as_str().unwrap_or_default().to_string(),
                    peer: participant.or(named),
                    last_message: c["last_message"].clone(),
                    unread_count: c["unread_count"].as_u64(),
                }
            })
            .collect();
        Ok(Conversations {
            identity: identity.name,
            conversations,
        })
    }
}
