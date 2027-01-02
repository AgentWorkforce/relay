//! Recovering a spawned session's requester and deciding whether it may answer requests.
use super::{permission_requester, PLAN_KEPT, REQUESTER_LOOKUP_EVERY, REQUESTER_LOOKUP_GRACE};
use crate::relay::daemon::Core;
use crate::relay::spawn::report_back;
use crate::relay::spawn::settings;
use crate::relay::spawn::wire::ApprovalProfile;
use crate::relay::store::{Registration, SpawnOrigin, SpawnRequester};
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Instant;

/// The lookups of one spawned agent's spawning agent.
struct RequesterLookup {
    /// When a prompt last asked; the entry is dropped once idle.
    touched: Instant,
    last: Option<Instant>,
    /// Relaycast answered that it records none: no point asking again.
    none_recorded: bool,
    /// Each prompt held for the lookup, by reference, and when it first was.
    waiting: HashMap<String, Instant>,
}

/// The lookups of each spawned agent's spawning agent, by Relaycast origin
/// and agent id.
fn requester_lookups() -> MutexGuard<'static, HashMap<String, RequesterLookup>> {
    static LOOKUPS: OnceLock<Mutex<HashMap<String, RequesterLookup>>> = OnceLock::new();
    LOOKUPS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

enum LookupGate {
    Done,
    Wait,
    Proceed,
}

fn reserve_requester_lookup(key: &str, reference: &str) -> LookupGate {
    let mut lookups = requester_lookups();
    lookups.retain(|_, lookup| lookup.touched.elapsed() < PLAN_KEPT);
    let now = Instant::now();
    let lookup = lookups.entry(key.to_string()).or_insert(RequesterLookup {
        touched: now,
        last: None,
        none_recorded: false,
        waiting: HashMap::new(),
    });
    lookup.touched = now;
    if lookup.none_recorded {
        return LookupGate::Done;
    }
    lookup
        .waiting
        .retain(|_, first| first.elapsed() < PLAN_KEPT);
    lookup.waiting.entry(reference.to_string()).or_insert(now);
    if lookup
        .last
        .is_some_and(|last| last.elapsed() < REQUESTER_LOOKUP_EVERY)
    {
        return if prompt_grace_spent(lookup, reference) {
            LookupGate::Done
        } else {
            LookupGate::Wait
        };
    }
    lookup.last = Some(now);
    LookupGate::Proceed
}

fn prompt_grace_spent(lookup: &RequesterLookup, reference: &str) -> bool {
    lookup
        .waiting
        .get(reference)
        .is_some_and(|first| first.elapsed() >= REQUESTER_LOOKUP_GRACE)
}

fn lookup_grace_spent(key: &str, reference: &str) -> bool {
    let lookups = requester_lookups();
    lookups
        .get(key)
        .is_some_and(|lookup| prompt_grace_spent(lookup, reference))
}

impl Core {
    /// `registration` as its next approvable prompt should be routed, with
    /// its spawning agent looked up again when the launch's lookup
    /// (`report_back::requester`, which waits at most `REQUESTER_WAIT`)
    /// found none, and saved once found. The saved record is read first, so
    /// a requester another prompt just found is used. `None`: try again
    /// later, leaving the prompt pending, because a lookup is in flight or
    /// failed and may succeed. Without a requester after Relaycast records
    /// none, or after [`REQUESTER_LOOKUP_GRACE`] of failed lookups, the
    /// registration is given as it is and the prompt goes to the machine
    /// owner, the only one left who could answer it. Nothing is looked up
    /// where the spawning agent could not answer anyway (an `interactive`
    /// spawn, one taken over, approvals from it off, or no account).
    pub(crate) async fn with_recovered_requester(
        &self,
        registration: &Registration,
        reference: &str,
    ) -> Option<Registration> {
        // A requester another prompt just found and saved, though the
        // caller's copy predates it.
        let current = self.with_saved_requester(registration);
        let Some(spawn) = current.spawn.as_ref() else {
            return Some(current);
        };
        if !self.should_recover_requester(spawn) {
            return Some(current);
        }
        let key = format!("{}\n{}", current.base_url, current.agent_id);
        match reserve_requester_lookup(&key, reference) {
            LookupGate::Done => return Some(current),
            LookupGate::Wait => return None,
            LookupGate::Proceed => {}
        }
        let found = match self.workspace() {
            Some(workspace)
                if workspace.base_url == current.base_url
                    && current.workspace_key.as_ref() == Some(&workspace.key) =>
            {
                report_back::requester_lookup(
                    &workspace,
                    &self.config.app_data_dir,
                    &spawn.invocation_id,
                )
                .await
            }
            // Another workspace's agent: no one here can ask for it.
            Some(_) => report_back::Lookup::NoneRecorded,
            // No workspace just now: ask again later.
            None => report_back::Lookup::Failed,
        };
        let asked = match found {
            report_back::Lookup::Found(asked) if asked.requester.name != current.name => asked,
            report_back::Lookup::Found(_) | report_back::Lookup::NoneRecorded => {
                if let Some(lookup) = requester_lookups().get_mut(&key) {
                    lookup.none_recorded = true;
                }
                return Some(current);
            }
            // Its entry gone means another prompt's lookup saved the
            // requester meanwhile: the next try takes it.
            report_back::Lookup::Failed => {
                return lookup_grace_spent(&key, reference).then_some(current)
            }
        };
        let invocation_id = spawn.invocation_id.clone();
        let saved = self.store.update(|store| {
            let saved = store
                .registrations
                .iter_mut()
                .find(|saved| saved.agent_id == current.agent_id)?;
            let spawn = saved
                .spawn
                .as_mut()
                .filter(|spawn| spawn.invocation_id == invocation_id)?;
            if spawn.requester.is_none() {
                spawn.requester = Some(asked.requester.clone());
                spawn.launcher = asked.launcher.clone();
            }
            Some(saved.clone())
        });
        match saved {
            Ok(Some(saved)) => {
                requester_lookups().remove(&key);
                Some(saved)
            }
            // Not saved, so its reply could not be matched to it: send it
            // only once the requester is kept, on a later try, or to the
            // owner once this prompt's grace is spent.
            Ok(None) | Err(_) => lookup_grace_spent(&key, reference).then_some(current),
        }
    }

    fn with_saved_requester(&self, registration: &Registration) -> Registration {
        let mut current = registration.clone();
        if let Some(spawn) = current
            .spawn
            .as_mut()
            .filter(|spawn| spawn.requester.is_none())
        {
            let saved = self.store.read(|store| {
                store
                    .registrations
                    .iter()
                    .find(|saved| saved.agent_id == registration.agent_id)
                    .and_then(|saved| saved.spawn.as_ref())
                    .filter(|saved| saved.invocation_id == spawn.invocation_id)
                    .and_then(|saved| Some((saved.requester.clone()?, saved.launcher.clone())))
            });
            if let Some((requester, launcher)) = saved {
                spawn.requester = Some(requester);
                spawn.launcher = launcher;
            }
        }
        current
    }

    fn should_recover_requester(&self, spawn: &SpawnOrigin) -> bool {
        // Only a spawn saved with a non-interactive profile: every spawn
        // this core makes saves one, so none is an older or unknown policy
        // (an `interactive` spawn restored from an older receipt, say), whose
        // prompts stay the owner's as before.
        if spawn.requester.is_some()
            || spawn.taken_over_at.is_some()
            || !matches!(
                spawn.approval_profile,
                Some(ApprovalProfile::Requester | ApprovalProfile::FullAccess)
            )
            || spawn.invocation_id.is_empty()
            || self.plugins.account.is_none()
        {
            return false;
        }
        let development = self.development();
        self.store
            .read(|store| settings::requester_approvals(store, development))
    }

    /// The agent that spawned `registration`, when it may answer the
    /// session's requests: the machine owner's native-input and requester-
    /// approval settings permit it, the explicit profile does not restrict
    /// it to the owner, the session is not taken over, and its requester's
    /// immutable id is known. Teammates and other agents never may. While
    /// the organization holds messages, its answer is taken only when the
    /// delivery policy would deliver that reply (`approver`), and it is
    /// named in and sent approval DMs only when the organization counts its
    /// name among its admins (`requester_to_notify`).
    pub(crate) fn approving_requester(
        &self,
        registration: &Registration,
    ) -> Option<SpawnRequester> {
        // Only a build with an account offers this; a public core never does.
        if self.plugins.account.is_none() {
            return None;
        }
        let development = self.development();
        if !self
            .store
            .read(|store| settings::requester_approvals(store, development))
        {
            return None;
        }
        permission_requester(registration).cloned()
    }

    /// The spawning agent an approval DM about a request of `registration`
    /// names and is sent to: [`Self::approving_requester`], and, while the
    /// organization holds messages from senders who are not its admins,
    /// only when the organization counts its name among them (as
    /// `leader_try` treats a leader). Read again at each try: the text is
    /// fixed by the first (`approval_plan`), the copy follows the hold.
    pub(crate) fn requester_to_notify(
        &self,
        registration: &Registration,
    ) -> Option<SpawnRequester> {
        self.approving_requester(registration)
            .filter(|requester| self.organization_names_admin(&requester.name))
    }

    /// Whether the organization's hold, while there is one, counts `name`
    /// among its admins. Without a hold, always.
    pub(super) fn organization_names_admin(&self, name: &str) -> bool {
        self.claude_delivery.organization_admin_name(name) != Some(false)
    }

    /// Whether an agent that spawned a session here may answer its
    /// permission and approval requests now: a build with an account, and
    /// approvals from the spawning agent (and native input from it) on.
    pub(crate) fn spawner_answers(&self) -> bool {
        let development = self.development();
        self.plugins.account.is_some()
            && self
                .store
                .read(|store| settings::requester_approvals(store, development))
    }
}
