//! Reply identities for managed and ordinary OpenCode processes.
use super::*;
use crate::relay::opencode::is_session_id;
use crate::relay::process::ProcessInfo;

impl LocalSessions {
    /// Resolve a shell under its nearest OpenCode process. Both processes
    /// must still be the same after checking the held session.
    pub(super) fn opencode_caller(
        &self,
        caller: ProcessInfo,
        holder: ProcessInfo,
    ) -> Option<Target> {
        let table = &*self.table;
        let unchanged = || {
            table.process(caller.pid) == Some(caller) && table.process(holder.pid) == Some(holder)
        };
        // OpenCode 2.6.7 sets OPENCODE_SESSION_ID on the shell tool after
        // create.before, when the plugin may have had no session ID. The
        // existing Relay tag still takes precedence when present. A native
        // ID inherited unchanged from the host does not identify the shell.
        let claim = table
            .environment_var(caller.pid, "AGENT_RELAY_OPENCODE_SESSION")
            .map(|id| id.trim().to_owned())
            .filter(|id| is_session_id(id))
            .or_else(|| {
                table
                    .environment_var(caller.pid, "OPENCODE_SESSION_ID")
                    .filter(|id| is_session_id(id))
                    .filter(|id| {
                        table
                            .environment_var(holder.pid, "OPENCODE_SESSION_ID")
                            .as_ref()
                            != Some(id)
                    })
            });
        if table
            .environment_var(holder.pid, crate::relay::opencode_serve::MARKER)
            .is_some()
        {
            return crate::relay::opencode::managed::caller(
                self.managed.as_deref()?,
                &self.config.opencode,
                table,
                holder.pid,
                claim.as_deref(),
            )
            .filter(|_| unchanged());
        }
        if !self.config.opencode_open {
            return None;
        }
        let held: Vec<String> =
            crate::relay::opencode::open_processes(&self.config.opencode, table, holder.uid)
                .into_iter()
                .filter(|process| process.pid == holder.pid)
                .flat_map(|process| process.sessions)
                .map(|session| session.session_id)
                .collect();
        // The tag is set in the shell's environment, which any process
        // under the same OpenCode can set to another session that process
        // holds. So it is believed only when it names the one session held:
        // with several, nothing proves which started the caller, and the
        // caller is nobody until the others close.
        let session_id = match held.as_slice() {
            [only] if claim.as_deref().is_none_or(|claim| claim == only) => only.clone(),
            _ => return None,
        };
        unchanged().then(|| Target::new(SessionKind::OpenCodeOpen, session_id))
    }
}
