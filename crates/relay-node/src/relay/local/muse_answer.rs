//! An open Muse session's answer to a relay message.
use super::*;

impl LocalInjector {
    /// Muse answers the courier that delivered the message; its reply,
    /// or its final text, is read from its session log. A Paseo serve
    /// keeps that log in its own store. Remember the store while the
    /// process is open. After it exits, a remembered log is the only
    /// one read, including when its turn has not ended yet.
    pub(super) fn muse_answer(&self, target: &Target, message_ref: &str) -> Option<String> {
        let open = crate::relay::muse::open_session(
            &self.config.muse,
            &*self.table,
            self.config.uid,
            &target.id,
        );
        if let (Some(journal), Some(open)) = (&self.config.existing_muse_journal, &open) {
            crate::relay::muse::remember_store(journal, &target.id, &open.store);
        }
        let store = match open {
            Some(open) => open.store,
            None => self
                .config
                .existing_muse_journal
                .as_deref()
                .and_then(|journal| crate::relay::muse::remembered_store(journal, &target.id))
                .filter(|store| crate::relay::muse::session_log(store, &target.id).is_some())
                .unwrap_or_else(|| self.config.muse.clone()),
        };
        crate::relay::muse::final_answer(&store, &target.id, message_ref)
    }
}
