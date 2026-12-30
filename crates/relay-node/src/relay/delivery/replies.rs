//! Automatic final-answer loop and reply sending.

use super::{DeliveryActivity, DeliveryOutcome};
use crate::relay::client;
use crate::relay::daemon::Core;
use crate::relay::links::Endpoint;
use crate::relay::state::{now_ms, Level};
use crate::relay::store::{Destination, Registration, Reply};
use crate::relay::workspace::Secret;
use std::sync::Arc;

impl Core {
    /// Sends automatic final answers until shutdown. A pass in progress
    /// finishes first: an answer claimed on disk is always sent.
    pub async fn reply_loop(self: Arc<Core>) {
        let mut stopping = self.shutdown_requested();
        while !*stopping.borrow() {
            self.check_replies().await;
            self.check_inboxes().await;
            tokio::select! {
                _ = tokio::time::sleep(self.config.delivery_timing.replies) => {}
                _ = stopping.changed() => {}
            }
        }
    }

    /// One pass over unsent automatic answers.
    pub async fn check_replies(self: &Arc<Core>) {
        let pending: Vec<Reply> = self.store.read(|s| {
            s.replies
                .iter()
                .flatten()
                .filter(|r| r.claimed != Some(true))
                .cloned()
                .collect()
        });
        for reply in pending {
            self.check_reply(&reply).await;
        }
        let _ = self.store.update(|store| store.prune_replies());
    }

    async fn check_reply(self: &Arc<Core>, reply: &Reply) {
        let Some((registration, token)) = self.reply_owner_credential(reply) else {
            return;
        };
        if reply.targets_integration(&registration) {
            self.drop_integration_reply(reply);
            return;
        }
        if !registration.final_answers_on() || self.target_changing(&registration) {
            return;
        }
        let Some(answer) = self.read_final_answer(&registration, reply).await else {
            return;
        };
        if self.target_changing(&registration)
            || !self.requester_still_named(reply, &registration).await
        {
            return;
        }
        // A gate agent's token is read again under its renewal lock, held
        // through the send: a renewal revokes the token it replaces, and
        // a send with that one would be recorded as in doubt and never
        // retried. A workspace-key agent's token never changes this way.
        // A renamed one sends as its alias, which renews under its own name.
        let sender = registration.display_name();
        let _renewals = match &registration.gate {
            Some(_) => Some(self.gate_locks.get(sender).lock_owned().await),
            None => None,
        };
        let token = match &registration.gate {
            // Read again after the lock wait, and only while `sender` is
            // still the session's current name: a rename meanwhile leaves
            // the answer unclaimed, for a later pass to send under the new
            // name.
            Some(_) => {
                let Some(current) = self.current_gate_reply_token(reply, sender) else {
                    return;
                };
                current
            }
            None => token,
        };
        if !self.claim_reply(&registration, reply) {
            return;
        }
        let sent = self
            .send_reply_message(&registration, reply, &token, &answer)
            .await;
        // The gate refused a gate agent's token (it expired, and its renewal
        // has not landed): the answer was not accepted, so its claim is
        // released and a later pass sends it with the renewed token.
        if registration.gate.is_some()
            && sent
                .as_ref()
                .err()
                .is_some_and(crate::relay::sdk_gaps::is_gate_unauthenticated)
        {
            self.release_unauthenticated_gate_claim(reply);
            return;
        }
        self.record_reply_outcome(&registration, reply, &answer, sent.is_ok());
    }

    fn reply_owner_credential(&self, reply: &Reply) -> Option<(Registration, Secret)> {
        self.store.read(|s| {
            let name = &s
                .registrations
                .iter()
                .find(|r| r.agent_id == reply.agent_id)?
                .name;
            // A launched agent's view carries its relaygate registration.
            let (registration, token) = s.credential_named(name)?;
            // One name per session: the answer goes out under its current name.
            let token = registration.sender_token(token);
            Some((registration, token))
        })
    }

    fn drop_integration_reply(&self, reply: &Reply) {
        // Would be written back to the provider as a comment nobody
        // asked for.
        let _ = self.store.update(|store| {
            if let Some(list) = store.replies.as_mut() {
                list.retain(|r| {
                    !(r.agent_id == reply.agent_id && r.message_id == reply.message_id)
                });
            }
        });
    }

    fn target_changing(&self, registration: &Registration) -> bool {
        self.target_locks
            .get(&registration.target.key())
            .try_lock()
            .is_err()
    }

    async fn read_final_answer(
        &self,
        registration: &Registration,
        reply: &Reply,
    ) -> Option<String> {
        let injector = self.plugins.injector.clone();
        let registered = registration.clone();
        let reference = reply.message_ref();
        tokio::task::spawn_blocking(move || {
            injector.final_answer_registered(&registered, &reference)
        })
        .await
        .ok()
        .flatten()
    }

    fn current_gate_reply_token(&self, reply: &Reply, sender: &str) -> Option<Secret> {
        self.store.read(|s| {
            let owner = s
                .registrations
                .iter()
                .find(|r| r.agent_id == reply.agent_id)?;
            if owner.display_name() != sender {
                return None;
            }
            let (holder, token) = s.credential_named(sender)?;
            (holder.target == owner.target).then_some(token)
        })
    }

    /// Claimed on disk before anything is sent: a socket send racing this
    /// read, or an uncertain network result, must never produce a second
    /// answer.
    fn claim_reply(&self, registration: &Registration, reply: &Reply) -> bool {
        let claimed = self.store.update(|store| {
            let replying = store
                .registrations
                .iter()
                .any(|r| r.agent_id == reply.agent_id && r.final_answers_on());
            let entry = store
                .replies
                .iter_mut()
                .flatten()
                .find(|r| r.agent_id == reply.agent_id && r.message_id == reply.message_id);
            match entry {
                Some(entry) if replying && entry.claimed != Some(true) => {
                    entry.claimed = Some(true);
                    true
                }
                _ => false,
            }
        });
        match claimed {
            Ok(true) => true,
            Ok(false) => false,
            Err(_) => {
                self.hub.activity(
                    Level::Error,
                    format!(
                        "Could not save a reply claim for @{}; no reply sent.",
                        registration.name
                    ),
                );
                false
            }
        }
    }

    async fn send_reply_message(
        &self,
        registration: &Registration,
        reply: &Reply,
        token: &Secret,
        answer: &str,
    ) -> relaycast::Result<client::Sent> {
        let key = format!("desktop-reply-{}-{}", reply.agent_id, reply.message_id);
        let base = &registration.base_url;
        match &reply.destination {
            Destination::Thread(parent) => {
                client::reply(base, token, &parent.value, answer, Some(key)).await
            }
            Destination::Dm(name) => {
                client::send_dm(
                    base,
                    token,
                    &Endpoint::Name(name.value.clone()),
                    answer,
                    Some(key),
                )
                .await
            }
            Destination::Address(address) => {
                client::send_dm(
                    base,
                    token,
                    &Endpoint::Address(address.value.clone()),
                    answer,
                    Some(key),
                )
                .await
            }
        }
    }

    fn release_unauthenticated_gate_claim(&self, reply: &Reply) {
        // Kept in memory if the save fails, so a later pass
        // still sends it; a later save makes it durable.
        let _ = self.store.remember(|store| {
            if let Some(entry) = store
                .replies
                .iter_mut()
                .flatten()
                .find(|r| r.agent_id == reply.agent_id && r.message_id == reply.message_id)
            {
                entry.claimed = None;
            }
        });
    }

    fn record_reply_outcome(
        &self,
        registration: &Registration,
        reply: &Reply,
        answer: &str,
        sent: bool,
    ) {
        let (outcome, detail, preview) = if sent {
            (
                DeliveryOutcome::Answered,
                Some("Final answer sent".to_string()),
                answer.chars().take(140).collect(),
            )
        } else {
            (
                DeliveryOutcome::InDoubt,
                Some("Reply may have arrived; not resent.".to_string()),
                format!("Reply ref {}", reply.message_ref()),
            )
        };
        self.record_activity(DeliveryActivity {
            at_ms: now_ms(),
            agent: registration.name.clone(),
            sender: None,
            preview,
            outcome,
            detail,
            settlement: None,
        });
    }
}
