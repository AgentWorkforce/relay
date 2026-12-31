//! Aside chats (`relay::aside`) in this computer's sessions: what discovery,
//! caller identification and delivery ask of them.
use super::*;
use crate::relay::aside;

/// The ids of the Aside chats among `targets`.
fn chats(targets: &[Target]) -> Vec<&str> {
    targets
        .iter()
        .filter(|target| target.kind == SessionKind::Aside)
        .map(|target| target.id.as_str())
        .collect()
}

impl LocalSessions {
    /// The person's live Aside chat `id`.
    pub(super) fn aside_session(&self, id: &str) -> Option<DiscoveredSession> {
        aside::session(&self.config.aside, &*self.table, self.config.uid, id)
    }

    /// The ones of `targets` that are Aside chats still there.
    pub(super) fn aside_present(&self, targets: &[Target]) -> Vec<Target> {
        let (config, table, uid) = (&self.config.aside, &*self.table, self.config.uid);
        aside::present(config, table, uid, &chats(targets))
            .into_iter()
            .map(|id| Target::new(SessionKind::Aside, id))
            .collect()
    }

    /// The ones of `targets` that are Aside chats the person archived there.
    pub(super) fn aside_archived<'a>(&self, targets: &'a [Target]) -> HashSet<&'a str> {
        aside::archived(&self.config.aside, &chats(targets))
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
