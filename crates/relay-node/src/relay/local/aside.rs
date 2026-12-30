//! Aside chats (`relay::aside`) in this computer's sessions: what discovery,
//! caller identification and delivery ask of them.
use super::*;
use crate::relay::aside;

impl LocalSessions {
    /// The person's live Aside chat `id`.
    pub(super) fn aside_session(&self, id: &str) -> Option<DiscoveredSession> {
        aside::session(&self.config.aside, &*self.table, self.config.uid, id)
    }

    /// The ones of `targets` that are Aside chats still there.
    pub(super) fn aside_present<'a>(
        &'a self,
        targets: &'a [Target],
    ) -> impl Iterator<Item = Target> + 'a {
        let (config, table, uid) = (&self.config.aside, &*self.table, self.config.uid);
        targets
            .iter()
            .filter(move |target| {
                target.kind == SessionKind::Aside && aside::present(config, table, uid, &target.id)
            })
            .cloned()
    }

    /// Whether the person archived the chat `id` in Aside.
    pub(super) fn aside_archived(&self, id: &str) -> bool {
        aside::archived(&self.config.aside, id)
    }

    /// The chat the bridge process `pid` claims to act for, when that holds.
    pub(super) fn aside_bridge_session(
        &self,
        pid: i32,
        session_id: &str,
    ) -> Option<DiscoveredSession> {
        // A caller the kernel can name is that session, whatever it claims:
        // an agent Aside's daemon runs, say.
        if !matches!(self.caller(pid), Err(CallerMiss::Unattributed)) {
            return None;
        }
        aside::bridge_session(
            &self.config.aside,
            &*self.table,
            self.config.uid,
            pid,
            session_id,
        )
    }
}

impl LocalInjector {
    /// An Aside chat's answer to one message.
    pub(super) fn aside_answer(&self, target: &Target, message_ref: &str) -> Option<String> {
        aside::final_answer(&self.config.aside, &target.id, message_ref)
    }
}
