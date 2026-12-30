//! Which messages a session may answer: each is recorded before its prompt
//! is handed over, and forgotten when the prompt certainly never arrived.

use super::policy::Delivery;
use crate::relay::daemon::Core;
use crate::relay::store::{Registration, SessionKind};

impl Core {
    /// Allows the replies to a message about to be injected. `commanded`: the
    /// session is shown a reply command, or may answer without one as its
    /// owner's message.
    pub(super) fn authorize_replies(
        &self,
        registration: &Registration,
        delivery: &Delivery,
        commanded: bool,
    ) {
        if registration.target.kind == SessionKind::Aside {
            self.authorize_bridge_reply(registration, delivery);
        } else if commanded {
            self.authorize_dm_reply(registration, delivery);
        }
    }

    /// Allows `message_id` as a reply parent before the prompt is handed
    /// over. Injection can return only after the session has already read
    /// the command, and `/send` rejects a parent that is not recorded yet.
    /// Allows a DM's reply before its prompt is handed over, and for a DM
    /// from the agent that spawned the session also queues the automatic
    /// answer now: a socket DM the session sends while injection is still
    /// running must find it to claim it, or the requester gets two answers.
    fn authorize_dm_reply(&self, registration: &Registration, delivery: &Delivery) {
        let prefix = self.machine_prefix.clone();
        let _ = self.store.remember(|store| {
            let owner = store.reply_owner(registration).clone();
            if crate::relay::spawn::from_requester(&owner, delivery) {
                store.record_reply_opportunity(delivery, &owner, true, &prefix);
            } else {
                store.record_reply_route_for(&owner.agent_id, delivery);
            }
        });
    }

    /// An Aside chat is shown no reply command, but its bridge may answer
    /// while its turn runs. Its automatic answer is queued now too, so that
    /// a bridge reply claims it and the sender gets one answer.
    fn authorize_bridge_reply(&self, registration: &Registration, delivery: &Delivery) {
        let prefix = self.machine_prefix.clone();
        let _ = self.store.remember(|store| {
            let owner = store.reply_owner(registration).clone();
            store.record_reply_route_for(&owner.agent_id, delivery);
            store.record_reply_opportunity(delivery, &owner, false, &prefix);
        });
    }

    pub(super) fn authorize_reply_parent(&self, registration: &Registration, message_id: &str) {
        let _ = self.store.remember(|store| {
            let owner = store.reply_owner(registration).agent_id.clone();
            store.record_channel_reply_route(&owner, message_id);
        });
    }

    /// A prompt that certainly never arrived must not stay replyable.
    pub(super) fn revoke_reply_parent(&self, registration: &Registration, message_id: &str) {
        let _ = self.store.remember(|store| {
            let owner = store.reply_owner(registration).agent_id.clone();
            store.forget_reply_route(&owner, message_id);
            // Nor may an automatic answer queued for it before injection.
            if let Some(replies) = store.replies.as_mut() {
                replies.retain(|r| {
                    r.agent_id != owner || r.message_id != message_id || r.claimed.is_some()
                });
            }
        });
    }
}
