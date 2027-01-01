use super::{
    is_uuid, random_uuid, DesktopIdentityClear, GateRecovery, PendingCleanup, PendingKeyMigration,
    Registration, Store,
};
use crate::relay::workspace::Secret;

impl Store {
    /// Creates and persists this installation's reconciliation id once.
    pub fn ensure_desktop_sync_source_id(&mut self) {
        if !self.desktop_sync_source_id.as_deref().is_some_and(is_uuid) {
            self.desktop_sync_source_id = Some(random_uuid());
        }
    }

    /// Queues an empty reconciliation for the currently stored account.
    /// Each account transition gets its own generation so a later sign-in
    /// cannot replace the credential that must clear (and perhaps revoke)
    /// an earlier session.
    pub fn queue_desktop_identity_clear(&mut self, revoke_after: bool) -> bool {
        let (Some(workspace_id), Some(source_id), Some(session)) = (
            self.cloud
                .as_ref()
                .and_then(|cloud| cloud.account_workspace_id.clone()),
            self.desktop_sync_source_id.clone(),
            self.cloud_session.clone(),
        ) else {
            return false;
        };
        let list = self
            .desktop_identity_clears_pending
            .get_or_insert_with(Vec::new);
        list.push(DesktopIdentityClear::new(
            workspace_id,
            source_id,
            session,
            revoke_after,
        ));
        true
    }

    /// Adds `registration`, replacing only the same session's earlier one.
    /// Refused (false) when another session holds the name.
    pub fn add(&mut self, registration: Registration, token: Secret) -> bool {
        self.add_registration(registration, token, true)
    }

    /// The old aliases belong to a displaced relay. Let their presence expire
    /// without sending any cleanup to that relay.
    pub(crate) fn add_relinked(&mut self, registration: Registration, token: Secret) -> bool {
        self.add_registration(registration, token, false)
    }

    fn add_registration(
        &mut self,
        mut registration: Registration,
        token: Secret,
        clean_aliases: bool,
    ) -> bool {
        if self
            .name_holder(&registration.name, &registration.target)
            .is_some()
        {
            return false;
        }
        // Registered again: the thread is no longer retired.
        self.clear_retired_thread(&registration.target);
        registration.reconcile_owner_input_generations(
            self.registrations.iter().find(|r| {
                r.agent_id == registration.agent_id && r.base_url == registration.base_url
            }),
            self.retired_owner_inputs.as_ref(),
        );
        let replaced: Vec<String> = self
            .registrations
            .iter()
            .filter(|r| r.target == registration.target)
            .map(|r| r.name.clone())
            .collect();
        let replaced_registrations: Vec<_> = self
            .registrations
            .iter()
            .filter(|r| r.target == registration.target)
            .cloned()
            .collect();
        for old in &replaced_registrations {
            self.retire_replaced_native_reads(&old, std::slice::from_ref(&registration));
        }
        let retired: Vec<String> = self
            .registrations
            .iter()
            .filter(|r| r.target == registration.target && r.agent_id != registration.agent_id)
            .map(|r| r.agent_id.clone())
            .collect();
        for id in retired {
            self.agent_owners.remove(&id);
            self.agent_repositories.remove(&id);
            self.retire_refusals(&id);
        }
        for name in &replaced {
            self.tokens.remove(name);
        }
        if clean_aliases {
            self.queue_replaced_aliases(&registration);
        }
        self.registrations
            .retain(|r| r.target != registration.target);
        self.forget_activation_blocker(&registration.target.key());
        if let Some(folder) = registration
            .spawn
            .as_ref()
            .and_then(|spawn| spawn.worker_cwd.as_deref())
        {
            self.remember_spawn_folder(folder);
        }
        self.tokens.insert(registration.name.clone(), token);
        self.registrations.push(registration);
        self.retire_displaced_owner_input_registrations(&replaced_registrations);
        true
    }

    /// Replaces a registration in place, by name.
    pub fn update(&mut self, mut registration: Registration) {
        let prior = self
            .registrations
            .iter()
            .filter(|r| r.name == registration.name)
            .cloned()
            .collect::<Vec<_>>();
        if let Some(existing) = self
            .registrations
            .iter_mut()
            .find(|r| r.name == registration.name)
        {
            registration.reconcile_owner_input_generations(
                Some(existing),
                self.retired_owner_inputs.as_ref(),
            );
            *existing = registration;
        }
        self.retire_displaced_owner_input_registrations(&prior);
    }

    pub fn remove(&mut self, name: &str) {
        let removed: Vec<_> = self
            .registrations
            .iter()
            .filter(|r| r.name == name)
            .cloned()
            .collect();
        for registration in removed {
            self.retire_native_read_recipients(&registration, &registration.agent_ids());
            for id in registration.agent_ids() {
                self.retire_owner_input_recipient(&registration.base_url, &id);
            }
        }
        let retired: Vec<String> = self
            .registrations
            .iter()
            .filter(|r| r.name == name)
            .flat_map(Registration::agent_ids)
            .collect();
        for id in retired {
            self.agent_owners.remove(&id);
            self.agent_repositories.remove(&id);
            self.retire_refusals(&id);
        }
        // A gate agent's name stays reserved at relaygate for its recovery
        // proof, which outlives the registration.
        let kept: Vec<(String, Secret)> = self
            .registrations
            .iter()
            .filter(|r| r.name == name)
            .filter_map(|r| Some((r.base_url.clone(), r.gate.as_ref()?.recovery.clone()?)))
            .collect();
        for (gate_url, recovery) in kept {
            self.keep_gate_recovery(&gate_url, name, recovery);
        }
        self.registrations.retain(|r| r.name != name);
        self.tokens.remove(name);
    }

    /// The recovery proof kept for `name` at the gate `gate_url`.
    pub fn gate_recovery(&self, gate_url: &str, name: &str) -> Option<Secret> {
        self.gate_recoveries
            .iter()
            .flatten()
            .find(|kept| kept.gate_url == gate_url && kept.name == name)
            .map(|kept| kept.recovery.clone())
    }

    /// Keeps `recovery` for `name` at `gate_url` unless one is kept already,
    /// and returns the one kept: a proof relaygate may hold is never
    /// replaced.
    pub fn keep_gate_recovery(&mut self, gate_url: &str, name: &str, recovery: Secret) -> Secret {
        if let Some(kept) = self.gate_recovery(gate_url, name) {
            return kept;
        }
        self.gate_recoveries
            .get_or_insert_with(Vec::new)
            .push(GateRecovery {
                gate_url: gate_url.to_owned(),
                name: name.to_owned(),
                recovery: recovery.clone(),
            });
        recovery
    }

    /// Records a cleanup to retry, once.
    pub fn add_pending_cleanup(&mut self, cleanup: PendingCleanup) {
        let list = self.pending_cleanups.get_or_insert_with(Vec::new);
        if !list.contains(&cleanup) {
            list.push(cleanup);
        }
    }

    /// Remembers a displaced workspace key until a verified replacement's
    /// saved copies are rewritten. Records accumulate: A→B followed by B→C
    /// owes A's saved copies the rewrite as well as B's, so a record upserts
    /// into the list by its (origin, displaced key) identity rather than
    /// replacing it.
    pub fn record_pending_key_migration(&mut self, migration: PendingKeyMigration) {
        let list = self.pending_key_migrations.get_or_insert_with(Vec::new);
        if !list
            .iter()
            .any(|owed| owed.base_url == migration.base_url && owed.old_key == migration.old_key)
        {
            list.push(migration);
        }
    }

    /// The recorded rotations in `settled` are done — applied, or no longer
    /// owed — so their records drop. Anything not listed stays owed.
    pub fn clear_pending_key_migrations(&mut self, settled: &[PendingKeyMigration]) {
        let Some(list) = self.pending_key_migrations.as_mut() else {
            return;
        };
        list.retain(|owed| {
            !settled
                .iter()
                .any(|done| done.base_url == owed.base_url && done.old_key == owed.old_key)
        });
        if list.is_empty() {
            self.pending_key_migrations = None;
        }
    }

    /// Rewrites every saved copy of `old` at `base_url` to `new`: the keys
    /// registrations registered with, and the keys pending cleanups still
    /// owe Relaycast. Run when discovery produced a replacement key that
    /// verified to the SAME workspace — a rotation. The superseded key stops
    /// authenticating once its grace lapses, so copies left behind would
    /// strand the agents and the pending removals. Keys that differ from
    /// `old` belong to another workspace sharing the origin and are left
    /// alone.
    /// `control_url` is the new key's Control origin: set for a node-scoped
    /// key (a workspace key rotated to an `sh_wk_` one on the same
    /// workspace, or back), so each registration's brokered calls follow
    /// the key. A rotation, not a new workspace: nothing is enrolled again.
    pub fn rotate_workspace_key(
        &mut self,
        base_url: &str,
        old: &Secret,
        new: &Secret,
        control_url: Option<&str>,
    ) -> usize {
        let mut migrated = 0;
        for registration in self.registrations.iter_mut() {
            if registration.base_url == base_url && registration.workspace_key.as_ref() == Some(old)
            {
                registration.workspace_key = Some(new.clone());
                registration.control_url = control_url.map(str::to_owned);
                migrated += 1;
            }
        }
        if let Some(cleanups) = self.pending_cleanups.as_mut() {
            for cleanup in cleanups.iter_mut() {
                if cleanup.base_url == base_url && &cleanup.workspace_key == old {
                    cleanup.workspace_key = new.clone();
                    migrated += 1;
                }
            }
        }
        migrated
    }
}
