//! The store's three-way merge: `ours` applied on top of `theirs`, both
//! descended from `base` — each entry takes the side that changed it, and
//! `ours` when both did.

mod agents;
mod helpers;

use super::*;
use agents::merge_agents;
use helpers::{
    apply_fast_path, merge_archived_sessions, merge_desktop_identity_clears,
    merge_desktop_sync_source_id, merge_journals, merge_keyed, merge_maps,
    merge_pending_native_settlements, merge_pending_refusal_settlements,
    merge_refused_delivery_ids, merge_test_senders, non_empty, pick, preserve_spawn_origins,
    preserves_journals, union,
};
use std::collections::{BTreeMap, HashMap, HashSet};

impl Store {
    /// `ours` applied on top of `theirs`, both descended from `base`: each
    /// entry (a registration, a token, a remembered delivery, …) takes the
    /// side that changed it, and `ours` when both did.
    pub fn merged(base: &Store, ours: &Store, theirs: &Store) -> Store {
        let journals = merge_journals(base, ours, theirs);
        if ours == base && preserves_journals(base, theirs) {
            return apply_fast_path(theirs, ours, base, ours, theirs, journals);
        }
        if theirs == base && preserves_journals(base, ours) {
            return apply_fast_path(ours, theirs, base, ours, theirs, journals);
        }
        let (registrations, tokens) =
            merge_agents(base, ours, theirs, journals.retired_owner_inputs.as_ref());
        let mut result = Store {
            registrations,
            tokens,
            ingress_records: journals.ingress_records,
            owner_input_intents: journals.owner_input_intents,
            retired_owner_inputs: journals.retired_owner_inputs,
            native_reads: journals.native_reads,
            retired_native_reads: journals.retired_native_reads,
            retired_codex_threads: journals.retired_codex_threads,
            agent_owners: merge_maps(&base.agent_owners, &ours.agent_owners, &theirs.agent_owners),
            agent_repositories: merge_maps(
                &base.agent_repositories,
                &ours.agent_repositories,
                &theirs.agent_repositories,
            ),
            auto_join_repositories: pick(
                &base.auto_join_repositories,
                &ours.auto_join_repositories,
                &theirs.auto_join_repositories,
            ),
            organization_policy: pick(
                &base.organization_policy,
                &ours.organization_policy,
                &theirs.organization_policy,
            ),
            allow_self_registration: pick(
                &base.allow_self_registration,
                &ours.allow_self_registration,
                &theirs.allow_self_registration,
            ),
            auto_activate: pick(
                &base.auto_activate,
                &ours.auto_activate,
                &theirs.auto_activate,
            ),
            mobile_claude_handoff: pick(
                &base.mobile_claude_handoff,
                &ours.mobile_claude_handoff,
                &theirs.mobile_claude_handoff,
            ),
            mobile_native_continuation: pick(
                &base.mobile_native_continuation,
                &ours.mobile_native_continuation,
                &theirs.mobile_native_continuation,
            ),
            show_relay_messages: pick(
                &base.show_relay_messages,
                &ours.show_relay_messages,
                &theirs.show_relay_messages,
            ),
            accept_spawns: pick(
                &base.accept_spawns,
                &ours.accept_spawns,
                &theirs.accept_spawns,
            ),
            spawn_full_access_codex: pick(
                &base.spawn_full_access_codex,
                &ours.spawn_full_access_codex,
                &theirs.spawn_full_access_codex,
            ),
            spawn_full_access_claude: pick(
                &base.spawn_full_access_claude,
                &ours.spawn_full_access_claude,
                &theirs.spawn_full_access_claude,
            ),
            spawn_allow_teammates: pick(
                &base.spawn_allow_teammates,
                &ours.spawn_allow_teammates,
                &theirs.spawn_allow_teammates,
            ),
            spawn_node_name: pick(
                &base.spawn_node_name,
                &ours.spawn_node_name,
                &theirs.spawn_node_name,
            ),
            spawn_max_agents: pick(
                &base.spawn_max_agents,
                &ours.spawn_max_agents,
                &theirs.spawn_max_agents,
            ),
            spawn_billing_codex: pick(
                &base.spawn_billing_codex,
                &ours.spawn_billing_codex,
                &theirs.spawn_billing_codex,
            ),
            spawn_billing_claude: pick(
                &base.spawn_billing_claude,
                &ours.spawn_billing_claude,
                &theirs.spawn_billing_claude,
            ),
            spawn_repositories: pick(
                &base.spawn_repositories,
                &ours.spawn_repositories,
                &theirs.spawn_repositories,
            ),
            spawn_recent_folders: spawn::merge_recent_folders(base, ours, theirs),
            spawn_harnesses: merge_maps(
                &base.spawn_harnesses,
                &ours.spawn_harnesses,
                &theirs.spawn_harnesses,
            ),
            auto_activation_events: pick(
                &base.auto_activation_events,
                &ours.auto_activation_events,
                &theirs.auto_activation_events,
            ),
            auto_activation_failures: activation_failures::merge_activation_failures(
                base, ours, theirs,
            ),
            agent_led_defaults_applied: pick(
                &base.agent_led_defaults_applied,
                &ours.agent_led_defaults_applied,
                &theirs.agent_led_defaults_applied,
            ),
            integration_defaults_applied: union(
                &ours.integration_defaults_applied,
                &theirs.integration_defaults_applied,
            ),
            extras: SettingsExtras::merged(&base.extras, &ours.extras, &theirs.extras),
            cloud: pick(&base.cloud, &ours.cloud, &theirs.cloud),
            cloud_session: pick(
                &base.cloud_session,
                &ours.cloud_session,
                &theirs.cloud_session,
            ),
            desktop_sync_source_id: merge_desktop_sync_source_id(
                &base.desktop_sync_source_id,
                &ours.desktop_sync_source_id,
                &theirs.desktop_sync_source_id,
            ),
            desktop_identity_clears_pending: merge_desktop_identity_clears(
                base.desktop_identity_clears_pending.as_ref(),
                ours.desktop_identity_clears_pending.as_ref(),
                theirs.desktop_identity_clears_pending.as_ref(),
            ),
            pending_cleanups: non_empty(merge_keyed(
                base.pending_cleanups.as_deref().unwrap_or_default(),
                ours.pending_cleanups.as_deref().unwrap_or_default(),
                theirs.pending_cleanups.as_deref().unwrap_or_default(),
                |c| c.clone(),
            )),
            gate_recoveries: non_empty(merge_keyed(
                base.gate_recoveries.as_deref().unwrap_or_default(),
                ours.gate_recoveries.as_deref().unwrap_or_default(),
                theirs.gate_recoveries.as_deref().unwrap_or_default(),
                |kept| (kept.gate_url.clone(), kept.name.clone()),
            )),
            pending_key_migrations: non_empty(merge_keyed(
                base.pending_key_migrations.as_deref().unwrap_or_default(),
                ours.pending_key_migrations.as_deref().unwrap_or_default(),
                theirs.pending_key_migrations.as_deref().unwrap_or_default(),
                |owed| (owed.base_url.clone(), owed.old_key.clone()),
            )),
            pending_key_migration_legacy: None,
            pending_name_markers: non_empty(merge_keyed(
                base.pending_name_markers.as_deref().unwrap_or_default(),
                ours.pending_name_markers.as_deref().unwrap_or_default(),
                theirs.pending_name_markers.as_deref().unwrap_or_default(),
                |n| n.clone(),
            )),
            archived_session_keys: Store::merged_archive_keys(ours, theirs),
            archived_sessions: merge_archived_sessions(base, ours, theirs),
            test_senders: merge_test_senders(
                base.test_senders.as_ref(),
                ours.test_senders.as_ref(),
                theirs.test_senders.as_ref(),
            ),
            replies: non_empty(merge_keyed(
                base.replies.as_deref().unwrap_or_default(),
                ours.replies.as_deref().unwrap_or_default(),
                theirs.replies.as_deref().unwrap_or_default(),
                |r| (r.agent_id.clone(), r.message_id.clone()),
            )),
            reply_routes: non_empty(merge_keyed(
                base.reply_routes.as_deref().unwrap_or_default(),
                ours.reply_routes.as_deref().unwrap_or_default(),
                theirs.reply_routes.as_deref().unwrap_or_default(),
                |r| (r.agent_id.clone(), r.message_id.clone()),
            )),
            injected_delivery_ids: merge_keyed(
                &base.injected_delivery_ids,
                &ours.injected_delivery_ids,
                &theirs.injected_delivery_ids,
                |id| id.clone(),
            ),
            refused_delivery_ids: merge_refused_delivery_ids(base, ours, theirs),
            pending_refusal_settlements: merge_pending_refusal_settlements(base, ours, theirs),
            pending_native_settlements: merge_pending_native_settlements(base, ours, theirs),
            in_doubt_delivery_ids: merge_keyed(
                &base.in_doubt_delivery_ids,
                &ours.in_doubt_delivery_ids,
                &theirs.in_doubt_delivery_ids,
                |id| id.clone(),
            ),
            // Never saved: the holder keeps its own (`HandleState::saved`).
            launch_gates: Default::default(),
            held_socket_claims: Default::default(),
        };
        result.finish_merged(base, ours, theirs);
        result
    }

    fn finish_merged(&mut self, base: &Store, ours: &Store, theirs: &Store) {
        for list in [
            &mut self.in_doubt_delivery_ids,
            &mut self.refused_delivery_ids,
        ] {
            if list.len() > REMEMBERED_DELIVERIES {
                list.drain(..list.len() - REMEMBERED_DELIVERIES);
            }
        }
        self.keep_one_registration_per_target(ours);
        self.release_dropped_aliases(base, &[ours, theirs]);
        let live_ids: HashSet<&str> = self
            .registrations
            .iter()
            .map(|r| r.agent_id.as_str())
            .collect();
        self.agent_owners
            .retain(|id, _| live_ids.contains(id.as_str()));
        self.agent_repositories
            .retain(|id, _| live_ids.contains(id.as_str()));
        self.retire_unregistered_refusals(&[base, ours, theirs]);
        self.drop_cleanups_of_kept_agents();
        // A session registered on either side is not blocked; merge bounds
        // the journal to the newest blockers.
        self.tidy_activation_failures();
        preserve_spawn_origins(self, &[ours, theirs, base]);
        super::integration::preserve_filters(self, &[ours, theirs, base]);
        // A save made before the organization's lock arrived must not leave
        // a locked setting at another value beside the lock.
        crate::relay::settings_policy::relock(self);
        self.retire_displaced_native_reads(ours, &[base, ours, theirs]);
        self.preserve_owner_input_generations(&[base, ours, theirs]);
        self.retire_displaced_owner_inputs(&[base, ours, theirs]);
        self.enforce_retired_threads();
    }

    /// Two processes that each registered the same session leave two agents
    /// on it. The one in `ours` is kept, as `add` would; the other is queued
    /// for removal from Relaycast so it is not orphaned.
    fn keep_one_registration_per_target(&mut self, ours: &Store) {
        let ours_names: HashSet<&str> =
            ours.registrations.iter().map(|r| r.name.as_str()).collect();
        let mut kept: HashMap<Target, usize> = HashMap::new();
        let mut dropped: Vec<usize> = Vec::new();
        for (index, registration) in self.registrations.iter().enumerate() {
            match kept.get(&registration.target).copied() {
                None => {
                    kept.insert(registration.target.clone(), index);
                }
                Some(existing) => {
                    let existing_ours =
                        ours_names.contains(self.registrations[existing].name.as_str());
                    if !existing_ours && ours_names.contains(registration.name.as_str()) {
                        kept.insert(registration.target.clone(), index);
                        dropped.push(existing);
                    } else {
                        dropped.push(index);
                    }
                }
            }
        }
        if dropped.is_empty() {
            return;
        }
        let dropped: Vec<Registration> = dropped
            .into_iter()
            .map(|index| self.registrations[index].clone())
            .collect();
        let names: HashSet<String> = dropped.iter().map(|r| r.name.clone()).collect();
        self.registrations.retain(|r| !names.contains(&r.name));
        for registration in dropped {
            self.tokens.remove(&registration.name);
            for cleanup in registration.alias_cleanups() {
                self.add_pending_cleanup(cleanup);
            }
            if let Some(key) = registration.workspace_key {
                self.add_pending_cleanup(PendingCleanup {
                    agent_id: None,
                    kind: CleanupKind::Agent,
                    name: registration.name,
                    base_url: registration.base_url,
                    workspace_key: key,
                });
            }
        }
    }

    /// An agent queued for removal that the merged store still holds would
    /// be deleted out from under it on the next cleanup pass.
    fn drop_cleanups_of_kept_agents(&mut self) {
        if let Some(mut list) = self.pending_cleanups.take() {
            // Matched by name and origin, not key: one workspace can have
            // several keys, and deleting a kept agent through another of them
            // would take it offline.
            let credentials = self.credentials();
            let live: HashSet<_> = credentials
                .iter()
                .map(|(r, _)| (&r.name, &r.base_url))
                .collect();
            let live_ids: HashSet<_> = credentials
                .iter()
                .map(|(r, _)| (&r.agent_id, &r.base_url))
                .collect();
            list.retain(|c| {
                c.kind != CleanupKind::Agent
                    || match c.agent_id.as_ref() {
                        // A stale same-name row does not hold the new agent's token.
                        Some(id) => !live_ids.contains(&(id, &c.base_url)),
                        None => !live.contains(&(&c.name, &c.base_url)),
                    }
            });
            self.pending_cleanups = (!list.is_empty()).then_some(list);
        }
    }
}
