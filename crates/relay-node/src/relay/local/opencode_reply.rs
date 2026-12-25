//! Reply identities for managed and ordinary OpenCode processes.
use super::*;
use crate::relay::opencode::is_session_id;

const RELAY_SESSION_TAG: &str = "AGENT_RELAY_OPENCODE_SESSION";
const NATIVE_SESSION_TAG: &str = "OPENCODE_SESSION_ID";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CallerUse {
    Session,
    PersonGuard,
}

impl LocalSessions {
    /// Resolve a shell under its nearest OpenCode process. Both processes
    /// must still be the same after checking the held session.
    pub(super) fn opencode_caller(
        &self,
        caller: ProcessInfo,
        holder: ProcessInfo,
        caller_use: CallerUse,
    ) -> Option<Target> {
        let table = &*self.table;
        let unchanged = || {
            table.process(caller.pid) == Some(caller) && table.process(holder.pid) == Some(holder)
        };
        let relay_tag = |pid| {
            table
                .environment_var(pid, RELAY_SESSION_TAG)
                .map(|id| id.trim().to_owned())
                .filter(|id| is_session_id(id))
        };
        let relay = relay_tag(caller.pid);
        let native = table
            .environment_var(caller.pid, NATIVE_SESSION_TAG)
            .filter(|id| is_session_id(id));
        // V2 writes its native ID after create.before. The hook can copy
        // the host's inherited native ID, or leave its inherited Relay tag
        // in place. A native ID different from the host's can select the
        // inner session once the host's binding or record vouches for it.
        let host_native = table.environment_var(holder.pid, NATIVE_SESSION_TAG);
        let fresh_native = native
            .as_deref()
            .filter(|id| host_native.as_deref() != Some(*id));
        let claim = match (relay.as_deref(), fresh_native) {
            (Some(relay), Some(native)) if relay == native => Some(relay),
            (Some(relay), fresh_native) => {
                let inherited = host_native.as_deref() == Some(relay)
                    || relay_tag(holder.pid).as_deref() == Some(relay);
                if inherited && caller_use == CallerUse::Session {
                    Some(fresh_native?)
                } else if inherited || fresh_native.is_some() {
                    // A conflict cannot admit an unregistered caller as
                    // the person just because its reply is attributable.
                    return None;
                } else {
                    Some(relay)
                }
            }
            (None, _) if native.is_some() => Some(fresh_native?),
            (None, _) => None,
        };
        if table
            .environment_var(holder.pid, crate::relay::opencode_serve::MARKER)
            .is_some()
        {
            // A managed binding can exist without an agent registration.
            // Keep native-only claims on the session route so the bridge
            // cannot treat an unregistered managed shell as the person.
            if caller_use == CallerUse::PersonGuard && relay.is_none() {
                return None;
            }
            return crate::relay::opencode::managed::caller(
                self.managed.as_deref()?,
                &self.config.opencode,
                table,
                holder.pid,
                claim,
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
            [only] if claim.is_none_or(|claim| claim == only) => only.clone(),
            _ => return None,
        };
        unchanged().then(|| Target::new(SessionKind::OpenCodeOpen, session_id))
    }
}
