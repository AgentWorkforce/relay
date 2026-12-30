//! Reply parent authorization and private-conversation verification for
//! `POST /send` (`relay#2331`).

use super::native_dispatch::Caller;
use super::{Outbound, OutboundError};
use crate::relay::links::Endpoint;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::spawn::drive::PairConversation;
use crate::relay::store::{Registration, ReplyBinding, ReplyRoute};
use crate::relay::workspace::Secret;
use serde_json::{Map, Value};

pub(super) struct ReplyCheck<'a> {
    pub(super) caller: &'a Caller,
    pub(super) request: &'a Map<String, Value>,
    pub(super) idempotency_key: Option<&'a str>,
    pub(super) session: &'a DiscoveredSession,
}

fn refuse_reply_binding(code: &str, why: &str) -> OutboundError {
    OutboundError::new(409, code, why)
}

fn pair_conversation_result(seen: PairConversation) -> Result<bool, OutboundError> {
    match seen {
        PairConversation::Private => Ok(true),
        PairConversation::Shared => Err(refuse_reply_binding(
            "reply_target_not_direct",
            "That reply parent's conversation has other participants, so the reply would not go only to the requested recipient. Send a new message without \"reply_to\".",
        )),
        PairConversation::Absent => Err(refuse_reply_binding(
            "reply_target_unverified",
            "The reply parent's conversation could not be confirmed as private to the requested recipient. Send a new message without \"reply_to\".",
        )),
        PairConversation::Unknown => Err(refuse_reply_binding(
            "reply_target_unverified",
            "The reply parent's conversation could not be checked: Relaycast could not be reached or refused this session's credential. Nothing was sent; try again, or send a new message without \"reply_to\".",
        )),
    }
}

impl Outbound {
    pub(super) fn resolve_reply_to(
        &self,
        request: &Map<String, Value>,
        registration: &Registration,
        has_channel: bool,
        has_files: bool,
    ) -> Result<Option<(String, ReplyRoute)>, OutboundError> {
        if has_channel && request.contains_key("reply_to") {
            return Err(OutboundError::new(
                400,
                "invalid_reply_target",
                "A channel post cannot carry \"reply_to\"; reply in its thread with \"thread_id\".",
            ));
        }
        let Some(value) = request.get("reply_to") else {
            return Ok(None);
        };
        let parent = value
            .as_str()
            .filter(|p| !p.is_empty() && p.chars().count() <= 200)
            .ok_or_else(|| {
                OutboundError::new(400, "invalid_reply_target", "The reply parent is invalid.")
            })?;
        // One read authorizes the parent and yields its route, so a parent
        // pruned meanwhile cannot pass unchecked (relay#2331).
        let Some(route) = self.core.reply_route(&registration.name, parent) else {
            return Err(OutboundError::new(
                403,
                "reply_target_not_allowed",
                "This message was not delivered to the calling session.",
            ));
        };
        // relay#2331: a reply goes beneath its parent, wherever that is, and
        // Relaycast's reply call carries no recipient. The requested
        // recipient is checked against the recorded parent below, before
        // anything is claimed, uploaded or sent; a parent whose destination
        // was not recorded is refused.
        if has_files {
            // Relaycast thread replies carry no attachments; the files would
            // upload and then silently not arrive.
            return Err(OutboundError::new(
                400,
                "invalid_files",
                "Files cannot be attached to a reply; send them in a message without \"reply_to\".",
            ));
        }
        Ok(Some((parent.to_string(), route)))
    }

    pub(super) async fn verify_reply_binding(
        &self,
        registration: &Registration,
        token: &mut Secret,
        reply_to: Option<&(String, ReplyRoute)>,
        endpoint: Option<&Endpoint>,
        check: &ReplyCheck<'_>,
    ) -> Result<Option<(ReplyRoute, bool)>, OutboundError> {
        let (Some((_, route)), Some(endpoint)) = (reply_to, endpoint) else {
            return Ok(None);
        };
        let route = self
            .core
            .with_confirmed_address(registration, route, endpoint)
            .await;
        let verified_direct = match route.binding(endpoint) {
            ReplyBinding::Mismatched => {
                return Err(refuse_reply_binding(
                    "reply_target_mismatch",
                    "That reply parent did not come from the requested recipient, so the reply would not reach them. Send a new message without \"reply_to\", or answer a channel thread with \"thread_id\".",
                ))
            }
            ReplyBinding::Unrecorded => {
                return Err(refuse_reply_binding(
                    "reply_target_unknown",
                    "Where that reply parent lives was not recorded, so the reply's destination cannot be established. Send a new message without \"reply_to\".",
                ))
            }
            ReplyBinding::Unverifiable => {
                return Err(refuse_reply_binding(
                    "reply_target_unverified",
                    "The requested recipient cannot be confirmed as this reply parent's only other participant. Reply with the sender's name in a direct conversation, or send a new message without \"reply_to\".",
                ))
            }
            ReplyBinding::SharedThread => {
                return Err(refuse_reply_binding(
                    "reply_target_not_direct",
                    "That reply parent is in a channel thread others read, so the reply would not go only to that address. Answer in the thread with \"channel\" and \"thread_id\" or the sender's name, or send a new message without \"reply_to\".",
                ))
            }
            // A verified native call is direct text only: never a
            // reply into a channel thread others read.
            ReplyBinding::Thread if check.caller.direct_only() => {
                return Err(refuse_reply_binding(
                    "reply_target_not_direct",
                    "That reply parent is in a channel thread, and this native transport sends only direct messages. Send a new message without \"reply_to\".",
                ))
            }
            ReplyBinding::Thread => false,
            ReplyBinding::DirectCandidate { peer_id, channel } => {
                self.confirm_pair_conversation(registration, token, &peer_id, &channel, check)
                    .await?
            }
        };
        Ok(Some((route, verified_direct)))
    }

    async fn confirm_pair_conversation(
        &self,
        registration: &Registration,
        token: &mut Secret,
        peer_id: &str,
        channel: &str,
        check: &ReplyCheck<'_>,
    ) -> Result<bool, OutboundError> {
        // A DM parent may be in a group, or a 1:1 a third agent joined:
        // confirm before anything is sent. The parent may have reached any of
        // this session's agents (a renamed session keeps its earlier ones),
        // so each is asked about that one conversation. Only agents at this
        // send's own Relaycast and workspace count: conversation and agent
        // ids mean nothing across servers, so another origin's answer is
        // never permission to send here.
        let mut identities: Vec<(Registration, Secret)> =
            std::iter::once((registration.clone(), token.clone()))
                .chain(
                    self.core
                        .store
                        .read(|s| s.credentials())
                        .into_iter()
                        .filter(|(other, _)| {
                            other.target == registration.target
                                && other.agent_id != registration.agent_id
                                && other.base_url == registration.base_url
                                && other.workspace_key == registration.workspace_key
                        }),
                )
                .collect();
        let mut seen = PairConversation::Unknown;
        for attempt in 0..2 {
            let (round_seen, refused) = self
                .probe_pair_identities(&identities, peer_id, channel)
                .await;
            seen = round_seen;
            // A gate agent's token may have expired or been replaced: renew
            // each refused one once and ask again before refusing. Only
            // relaygate refusing a token is renewed; an outage stays a
            // refusal.
            if matches!(seen, PairConversation::Private | PairConversation::Shared)
                || attempt > 0
                || refused.is_empty()
            {
                break;
            }
            if !self
                .renew_refused_identities(registration, token, &mut identities, refused, check)
                .await?
            {
                break;
            }
        }
        pair_conversation_result(seen)
    }

    async fn probe_pair_identities(
        &self,
        identities: &[(Registration, Secret)],
        peer_id: &str,
        channel: &str,
    ) -> (PairConversation, Vec<usize>) {
        let mut seen = PairConversation::Unknown;
        // Identities whose token relaygate refused.
        let mut refused = Vec::new();
        for (index, (identity, secret)) in identities.iter().enumerate() {
            let (answer, unauthenticated) = self
                .core
                .pair_conversation_checked(identity, secret, peer_id, Some(channel))
                .await;
            if unauthenticated {
                refused.push(index);
            }
            match answer {
                PairConversation::Private | PairConversation::Shared => return (answer, refused),
                other if seen == PairConversation::Unknown => seen = other,
                _ => {}
            }
        }
        (seen, refused)
    }

    async fn renew_refused_identities(
        &self,
        registration: &Registration,
        token: &mut Secret,
        identities: &mut [(Registration, Secret)],
        refused: Vec<usize>,
        check: &ReplyCheck<'_>,
    ) -> Result<bool, OutboundError> {
        let mut renewed = false;
        for index in refused {
            if index == 0 {
                // This session's sender, under the lock already held.
                check.caller.recheck(
                    self,
                    check.request,
                    check.idempotency_key,
                    check.session,
                    registration,
                )?;
                if registration.gate.is_some()
                    && self
                        .core
                        .renew_gate_locked(&registration.name, Some(token))
                        .await
                        == crate::relay::agents::Renewal::Renewed
                {
                    *token = self.current_gate_token(registration)?;
                    identities[0].1 = token.clone();
                    renewed = true;
                }
                continue;
            }
            if self
                .renew_earlier_identity(registration, &mut identities[index], check)
                .await?
            {
                renewed = true;
            }
        }
        Ok(renewed)
    }

    /// An earlier identity of the session: its own lock, taken only if free,
    /// so two sends never wait on each other's locks. A busy lock leaves the
    /// refusal standing.
    async fn renew_earlier_identity(
        &self,
        registration: &Registration,
        entry: &mut (Registration, Secret),
        check: &ReplyCheck<'_>,
    ) -> Result<bool, OutboundError> {
        let (other, stale) = entry.clone();
        if other.gate.is_none() {
            return Ok(false);
        }
        let Ok(_other_lock) = self.core.gate_locks.get(&other.name).try_lock_owned() else {
            return Ok(false);
        };
        check.caller.recheck(
            self,
            check.request,
            check.idempotency_key,
            check.session,
            registration,
        )?;
        if self.core.renew_gate_locked(&other.name, Some(&stale)).await
            != crate::relay::agents::Renewal::Renewed
        {
            return Ok(false);
        }
        let Some(current) = self
            .core
            .store
            .read(|s| s.credential_named(&other.name))
            .filter(|(current, _)| {
                current.agent_id == other.agent_id
                    && current.target == other.target
                    && current.base_url == other.base_url
                    && current.workspace_key == other.workspace_key
            })
        else {
            return Ok(false);
        };
        *entry = current;
        Ok(true)
    }
}
