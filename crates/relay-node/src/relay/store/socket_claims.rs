//! The automatic answer a socket send claims before it sends, and the
//! narrow undo of one send's own claim when that send is refused before
//! anything may have reached Relaycast.
//!
//! A claim is undone only while it is still exclusively that send's: any
//! other send that reaches the same answer meanwhile (and so relies on it
//! staying claimed) makes the claim permanent, as does any send attempt
//! whose outcome is not a clear refusal.

use super::{Destination, Reply, Store};
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::protocol::RpcError;
use std::collections::BTreeMap;

/// The claims still held by sends in flight, by (agent id, message id):
/// how to restore each one. Kept in memory alone and never saved, so never
/// part of what tells one store from another.
#[derive(Clone, Debug, Default)]
pub struct HeldSocketClaims {
    next: u64,
    held: BTreeMap<(String, String), Held>,
}

impl PartialEq for HeldSocketClaims {
    fn eq(&self, _: &HeldSocketClaims) -> bool {
        true
    }
}

impl Eq for HeldSocketClaims {}

#[derive(Clone, Copy, Debug)]
struct Held {
    ticket: u64,
    prior: Prior,
}

/// What the claimed answer was before the claim.
#[derive(Clone, Copy, Debug)]
enum Prior {
    /// A queued answer, with its earlier claim mark.
    Queued(Option<bool>),
    /// No answer was written yet; the claim recorded one, already claimed.
    Unwritten,
}

/// What the queued-answer search found.
enum Queued {
    /// A queued answer, now claimed; its message id and earlier mark.
    Claimed(String, Option<bool>),
    /// The answer this send replaces, already claimed by another send.
    Taken(String),
    None,
}

/// One send's own claim, identified by the ticket it was taken with.
#[derive(Debug)]
pub(crate) struct SocketClaim {
    agent_id: String,
    message_id: String,
    ticket: u64,
}

impl HeldSocketClaims {
    fn hold(&mut self, agent_id: &str, message_id: String, prior: Prior) -> SocketClaim {
        self.next += 1;
        let ticket = self.next;
        self.held.insert(
            (agent_id.into(), message_id.clone()),
            Held { ticket, prior },
        );
        SocketClaim {
            agent_id: agent_id.into(),
            message_id,
            ticket,
        }
    }

    /// Ends `claim`'s hold, returning it when it was still that claim's.
    fn take(&mut self, claim: &SocketClaim) -> Option<Held> {
        let key = (claim.agent_id.clone(), claim.message_id.clone());
        match self.held.get(&key) {
            Some(held) if held.ticket == claim.ticket => self.held.remove(&key),
            _ => None,
        }
    }

    /// The answer `written` was just written for while a send's claim
    /// recorded it unwritten: the claim now stands for that answer, so an
    /// undo restores it queued rather than removing it.
    pub(super) fn adopt_written(&mut self, existing: &mut Reply, written: Reply) {
        let key = (existing.agent_id.clone(), existing.message_id.clone());
        if let Some(held) = self.held.get_mut(&key) {
            if matches!(held.prior, Prior::Unwritten) && existing.claimed == Some(true) {
                held.prior = Prior::Queued(written.claimed);
                *existing = Reply {
                    claimed: Some(true),
                    ..written
                };
            }
        }
    }
}

impl Store {
    /// Retire the agent's pending answers and any in-flight undo authority
    /// together. Re-enabling automatic replies must not revive old work.
    pub(crate) fn retire_automatic_answers(&mut self, agent_id: &str) {
        self.held_socket_claims
            .held
            .retain(|(agent, _), _| agent != agent_id);
        for reply in self.replies.iter_mut().flatten() {
            if reply.agent_id == agent_id {
                reply.claimed = Some(true);
            }
        }
    }

    /// Claims the automatic answer a socket send replaces, before the send.
    /// `reply_to` names the exact turn; a plain DM answers the latest
    /// injection from that endpoint, so repeated sends never consume an
    /// older opportunity. True when something was claimed.
    ///
    /// A session can answer while injection is still running, before the
    /// automatic answer is written. When that answer will be written, the
    /// claim records it now, already claimed, so the later write does not
    /// queue a second one.
    pub fn claim_socket_reply(
        &mut self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> bool {
        self.claim_socket_reply_held(agent_id, endpoint, reply_to)
            .is_some()
    }

    /// [`Store::claim_socket_reply`], keeping what the claim replaced so
    /// that only this claim can be undone. Reaching an answer another send
    /// already claimed makes that send's claim permanent.
    pub(crate) fn claim_socket_reply_held(
        &mut self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> Option<SocketClaim> {
        let (message_id, prior) = match self.claim_queued_socket_reply(agent_id, endpoint, reply_to)
        {
            Queued::Claimed(message_id, prior) => (message_id, Prior::Queued(prior)),
            Queued::Taken(message_id) => {
                self.held_socket_claims
                    .held
                    .remove(&(agent_id.to_string(), message_id));
                return None;
            }
            Queued::None => (
                self.claim_unwritten_socket_reply(agent_id, endpoint, reply_to?)?,
                Prior::Unwritten,
            ),
        };
        Some(self.held_socket_claims.hold(agent_id, message_id, prior))
    }

    /// Undoes `claim` when it is still exclusively that send's and its
    /// answer is still claimed. True when the answer was restored.
    pub(crate) fn release_socket_claim(&mut self, claim: &SocketClaim) -> bool {
        let Some(held) = self.held_socket_claims.take(claim) else {
            return false;
        };
        let Some(replies) = self.replies.as_mut() else {
            return false;
        };
        let Some(index) = replies.iter().rposition(|reply| {
            reply.agent_id == claim.agent_id
                && reply.message_id == claim.message_id
                && reply.claimed == Some(true)
        }) else {
            return false;
        };
        match held.prior {
            Prior::Queued(prior) => replies[index].claimed = prior,
            Prior::Unwritten => {
                replies.remove(index);
                if replies.is_empty() {
                    self.replies = None;
                }
            }
        }
        true
    }

    /// Makes `claim` permanent: a send may have reached Relaycast.
    pub(crate) fn keep_socket_claim(&mut self, claim: &SocketClaim) {
        self.held_socket_claims.take(claim);
    }

    /// Records a not-yet-written automatic answer for `parent`, already
    /// claimed. Its message id when one was recorded.
    fn claim_unwritten_socket_reply(
        &mut self,
        agent_id: &str,
        endpoint: &Endpoint,
        parent: &str,
    ) -> Option<String> {
        if self
            .replies
            .iter()
            .flatten()
            .any(|reply| reply.agent_id == agent_id && reply.message_id == parent)
        {
            return None;
        }
        let automatic = self.registrations.iter().any(|registration| {
            registration.agent_id == agent_id && registration.answers_requester_finally()
        });
        if !automatic {
            return None;
        }
        let (sender_name, sender_address) = match endpoint {
            Endpoint::Name(name) => (Some(name.clone()), None),
            Endpoint::Address(address) => (None, Some(address.clone())),
        };
        self.replies.get_or_insert_with(Vec::new).push(Reply {
            agent_id: agent_id.into(),
            message_id: parent.into(),
            destination: Destination::thread(parent),
            claimed: Some(true),
            sender_name,
            sender_address,
            channel_id: None,
            routing_version: Some(1),
        });
        Some(parent.into())
    }

    /// Marks an automatic answer that is already queued.
    fn claim_queued_socket_reply(
        &mut self,
        agent_id: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> Queued {
        let Some(replies) = self.replies.as_mut() else {
            return Queued::None;
        };
        let index = match reply_to {
            Some(parent) => replies
                .iter()
                .rposition(|r| r.agent_id == agent_id && r.message_id == parent),
            None => replies.iter().rposition(|r| {
                r.agent_id == agent_id
                    && match endpoint {
                        Endpoint::Name(name) => r.sender_name.as_deref() == Some(name.as_str()),
                        Endpoint::Address(address) => {
                            r.sender_address.as_deref() == Some(address.as_str())
                        }
                    }
            }),
        };
        let Some(index) = index else {
            return Queued::None;
        };
        let reply = &mut replies[index];
        if reply.claimed == Some(true) {
            return Queued::Taken(reply.message_id.clone());
        }
        let prior = reply.claimed.replace(true);
        Queued::Claimed(reply.message_id.clone(), prior)
    }
}

/// A send's own claim on the automatic answer it replaces. Dropping it
/// makes the claim permanent; only [`OwnSocketClaim::release`] undoes it.
#[must_use]
pub struct OwnSocketClaim<'a> {
    core: &'a Core,
    claim: Option<SocketClaim>,
}

impl OwnSocketClaim<'_> {
    /// Undoes this send's claim, for a send refused before anything may
    /// have reached Relaycast. Leaves the answer claimed when another send
    /// relies on it, or when it was answered or changed meanwhile.
    pub fn release(mut self) -> bool {
        let Some(claim) = self.claim.take() else {
            return false;
        };
        match self
            .core
            .store
            .update(|store| store.release_socket_claim(&claim))
        {
            Ok(released) => released,
            Err(error) => {
                eprintln!("Could not restore a refused send's automatic answer: {error}");
                // The answer stays claimed: never a second message.
                let _ = self
                    .core
                    .store
                    .update(|store| store.keep_socket_claim(&claim));
                false
            }
        }
    }
}

impl Drop for OwnSocketClaim<'_> {
    fn drop(&mut self) {
        if let Some(claim) = self.claim.take() {
            // In memory only: nothing is saved.
            let _ = self
                .core
                .store
                .update(|store| store.keep_socket_claim(&claim));
        }
    }
}

impl Core {
    /// Before a session sends through the relay-send socket as `agent`:
    /// claims the automatic final answer that send replaces (the exact turn
    /// for `reply_to`, else the latest from `endpoint`), on disk, so the
    /// answer loop never sends a second one. When the claim cannot be saved
    /// nothing may be sent.
    pub fn claim_socket_reply(
        &self,
        agent: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> Result<(), RpcError> {
        self.claim_own_socket_reply(agent, endpoint, reply_to)
            .map(drop)
    }

    /// [`Core::claim_socket_reply`], returning the send's own claim so a
    /// send refused before anything may have been sent can undo it.
    pub fn claim_own_socket_reply(
        &self,
        agent: &str,
        endpoint: &Endpoint,
        reply_to: Option<&str>,
    ) -> Result<OwnSocketClaim<'_>, RpcError> {
        let Some((registration, _)) = self.agent_credential(agent) else {
            return Ok(OwnSocketClaim {
                core: self,
                claim: None,
            });
        };
        // Read in the same change as the claim: during a rename the old
        // name still sends, but its answers are already the new agent's.
        self.store
            .update(|store| {
                let owner = store.reply_owner(&registration).agent_id.clone();
                store.claim_socket_reply_held(&owner, endpoint, reply_to)
            })
            .map(|claim| OwnSocketClaim { core: self, claim })
            .map_err(|error| {
                RpcError::new(
                    crate::relay::protocol::ErrorKind::StoreFailed,
                    format!("Could not save reply state, so nothing was sent. {error}"),
                )
            })
    }
}
