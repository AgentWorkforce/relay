//! The store's three-way merge: `ours` applied on top of `theirs`, both
//! descended from `base` — each entry takes the side that changed it, and
//! `ours` when both did.

use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};

impl Store {
    /// `ours` applied on top of `theirs`, both descended from `base`: each
    /// entry (a registration, a token, a remembered delivery, …) takes the
    /// side that changed it, and `ours` when both did.
    pub fn merged(base: &Store, ours: &Store, theirs: &Store) -> Store {
        // An empty refusal journal can only be a legacy omission: normal
        // bounded eviction leaves a nonempty suffix. Pending settlements use
        // Option so an explicit empty journal can confirm completion.
        // The activation journal follows the same rule.
        let preserves_journals = |side: &Store| {
            (base.refused_delivery_ids.is_empty() || !side.refused_delivery_ids.is_empty())
                && (base.pending_refusal_settlements.is_none()
                    || side.pending_refusal_settlements.is_some())
                && (base.pending_native_settlements.is_none()
                    || side.pending_native_settlements.is_some())
                && (base.auto_activation_failures.is_none()
                    || side.auto_activation_failures.is_some())
        };
        let ingress_records = ingress_records::IngressRecords::merged([
            base.ingress_records.as_ref(),
            ours.ingress_records.as_ref(),
            theirs.ingress_records.as_ref(),
        ]);
        let ordinary_fallback_history = ordinary_fallbacks::History::merged([
            base.ordinary_fallback_history.as_ref(),
            ours.ordinary_fallback_history.as_ref(),
            theirs.ordinary_fallback_history.as_ref(),
        ]);
        if ours == base && preserves_journals(theirs) {
            let mut result = theirs.clone();
            result.ingress_records = ingress_records;
            result.ordinary_fallback_history = ordinary_fallback_history;
            result.archived_session_keys = Store::merged_archive_keys(ours, theirs);
            result.spawn_recent_folders = spawn::merge_recent_folders(base, ours, theirs);
            preserve_spawn_origins(&mut result, &[ours, base]);
            super::integration::preserve_filters(&mut result, &[ours, base]);
            super::integration::reconcile_removal_cleanup(&mut result, base, ours, theirs);
            result.collapse_duplicate_reply_rows();
            result.retire_unregistered_refusals(&[base, ours, theirs]);
            result.retire_duplicate_pre_queue_intents(&[base, ours, theirs]);
            result.preserve_reply_claim_conflicts(&[base, ours, theirs]);
            result.remember_reply_channel_evidence(&[base, ours, theirs]);
            result.preserve_automatic_conflicts(&[base, ours, theirs]);
            result.normalize_reply_ownership();
            return result;
        }
        if theirs == base && preserves_journals(ours) {
            let mut result = ours.clone();
            result.ingress_records = ingress_records;
            result.ordinary_fallback_history = ordinary_fallback_history;
            result.archived_session_keys = Store::merged_archive_keys(ours, theirs);
            result.spawn_recent_folders = spawn::merge_recent_folders(base, ours, theirs);
            preserve_spawn_origins(&mut result, &[theirs, base]);
            super::integration::preserve_filters(&mut result, &[theirs, base]);
            super::integration::reconcile_removal_cleanup(&mut result, base, ours, theirs);
            result.collapse_duplicate_reply_rows();
            result.retire_unregistered_refusals(&[base, ours, theirs]);
            result.retire_duplicate_pre_queue_intents(&[base, ours, theirs]);
            result.preserve_reply_claim_conflicts(&[base, ours, theirs]);
            result.remember_reply_channel_evidence(&[base, ours, theirs]);
            result.preserve_automatic_conflicts(&[base, ours, theirs]);
            result.normalize_reply_ownership();
            return result;
        }
        let (registrations, tokens) = merge_agents(base, ours, theirs);
        let mut result = Store {
            registrations,
            tokens,
            ingress_records,
            ordinary_fallback_history,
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
            desktop_sync_source_id: if base.desktop_sync_source_id.is_none() {
                theirs
                    .desktop_sync_source_id
                    .clone()
                    .or_else(|| ours.desktop_sync_source_id.clone())
            } else {
                pick(
                    &base.desktop_sync_source_id,
                    &ours.desktop_sync_source_id,
                    &theirs.desktop_sync_source_id,
                )
            },
            desktop_identity_clears_pending: {
                let normalized = |list: Option<&Vec<DesktopIdentityClear>>| {
                    list.into_iter()
                        .flatten()
                        .map(DesktopIdentityClear::normalized)
                        .collect::<Vec<_>>()
                };
                non_empty(merge_keyed(
                    &normalized(base.desktop_identity_clears_pending.as_ref()),
                    &normalized(ours.desktop_identity_clears_pending.as_ref()),
                    &normalized(theirs.desktop_identity_clears_pending.as_ref()),
                    |clear| clear.request_id.clone(),
                ))
            },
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
            archived_sessions: {
                let mut merged = merge_keyed(
                    base.archived_sessions.as_deref().unwrap_or_default(),
                    ours.archived_sessions.as_deref().unwrap_or_default(),
                    theirs.archived_sessions.as_deref().unwrap_or_default(),
                    |a| (a.name.clone(), a.archived_at.clone()),
                );
                merged.sort_by(|a, b| b.archived_at.cmp(&a.archived_at));
                merged.truncate(ARCHIVED_SESSIONS_KEPT);
                non_empty(merged)
            },
            test_senders: {
                let empty = BTreeMap::new();
                let merged = merge_maps(
                    base.test_senders.as_ref().unwrap_or(&empty),
                    ours.test_senders.as_ref().unwrap_or(&empty),
                    theirs.test_senders.as_ref().unwrap_or(&empty),
                );
                (!merged.is_empty()).then_some(merged)
            },
            replies: non_empty(merge_keyed(
                base.replies.as_deref().unwrap_or_default(),
                ours.replies.as_deref().unwrap_or_default(),
                theirs.replies.as_deref().unwrap_or_default(),
                |r| (r.agent_id.clone(), r.message_id.clone()),
            )),
            reply_channel_evidence: None, // exact live-parent union below, including legacy omissions
            reply_routes: non_empty(merge_keyed(
                base.reply_routes.as_deref().unwrap_or_default(),
                ours.reply_routes.as_deref().unwrap_or_default(),
                theirs.reply_routes.as_deref().unwrap_or_default(),
                |r| (r.agent_id.clone(), r.message_id.clone()),
            )),
            pre_queue_intents: non_empty(merge_pre_queue_intents(
                base.pre_queue_intents.as_deref().unwrap_or_default(),
                ours.pre_queue_intents.as_deref().unwrap_or_default(),
                theirs.pre_queue_intents.as_deref().unwrap_or_default(),
            )),
            reply_claims: non_empty(merge_keyed(
                base.reply_claims.as_deref().unwrap_or_default(),
                ours.reply_claims.as_deref().unwrap_or_default(),
                theirs.reply_claims.as_deref().unwrap_or_default(),
                // Preserve distinct conflicting ownership evidence. A merge
                // cannot elect a winner merely by collapsing the answer key.
                |c| {
                    (
                        c.agent_id.clone(),
                        c.message_id.clone(),
                        c.owner.clone(),
                        c.journal_actor_id.clone(),
                    )
                },
            )),
            automatic_reply_attempts: non_empty(merge_automatic_reply_attempts(
                base.automatic_reply_attempts.as_deref().unwrap_or_default(),
                ours.automatic_reply_attempts.as_deref().unwrap_or_default(),
                theirs
                    .automatic_reply_attempts
                    .as_deref()
                    .unwrap_or_default(),
            )),
            injected_delivery_ids: merge_keyed(
                &base.injected_delivery_ids,
                &ours.injected_delivery_ids,
                &theirs.injected_delivery_ids,
                |id| id.clone(),
            ),
            refused_delivery_ids: merge_keyed(
                &base.refused_delivery_ids,
                if ours.refused_delivery_ids.is_empty() {
                    &base.refused_delivery_ids
                } else {
                    &ours.refused_delivery_ids
                },
                if theirs.refused_delivery_ids.is_empty() {
                    &base.refused_delivery_ids
                } else {
                    &theirs.refused_delivery_ids
                },
                |id| id.clone(),
            ),
            pending_refusal_settlements: if base.pending_refusal_settlements.is_none()
                && ours.pending_refusal_settlements.is_none()
                && theirs.pending_refusal_settlements.is_none()
            {
                None
            } else {
                Some(merge_keyed(
                    base.pending_refusal_settlements
                        .as_deref()
                        .unwrap_or_default(),
                    ours.pending_refusal_settlements
                        .as_deref()
                        .or(base.pending_refusal_settlements.as_deref())
                        .unwrap_or_default(),
                    theirs
                        .pending_refusal_settlements
                        .as_deref()
                        .or(base.pending_refusal_settlements.as_deref())
                        .unwrap_or_default(),
                    |pending| pending.delivery_id.clone(),
                ))
            },
            pending_native_settlements: if base.pending_native_settlements.is_none()
                && ours.pending_native_settlements.is_none()
                && theirs.pending_native_settlements.is_none()
            {
                None
            } else {
                Some(merge_keyed(
                    base.pending_native_settlements
                        .as_deref()
                        .unwrap_or_default(),
                    ours.pending_native_settlements
                        .as_deref()
                        .or(base.pending_native_settlements.as_deref())
                        .unwrap_or_default(),
                    theirs
                        .pending_native_settlements
                        .as_deref()
                        .or(base.pending_native_settlements.as_deref())
                        .unwrap_or_default(),
                    |pending| {
                        (
                            pending.base_url.clone(),
                            pending.recipient_id.clone(),
                            pending.delivery_id.clone(),
                        )
                    },
                ))
            },
            in_doubt_delivery_ids: merge_keyed(
                &base.in_doubt_delivery_ids,
                &ours.in_doubt_delivery_ids,
                &theirs.in_doubt_delivery_ids,
                |id| id.clone(),
            ),
            // Never saved: the holder keeps its own (`HandleState::saved`).
            launch_gates: Default::default(),
            automatic_reply_releases: Default::default(),
        };
        result.retire_duplicate_pre_queue_intents(&[base, ours, theirs]);
        result.merge_reply_claimed(base, ours, theirs);
        result.preserve_reply_claim_conflicts(&[base, ours, theirs]);
        result.remember_reply_channel_evidence(&[base, ours, theirs]);
        result.preserve_automatic_conflicts(&[base, ours, theirs]);
        result.normalize_reply_ownership();
        for list in [
            &mut result.in_doubt_delivery_ids,
            &mut result.refused_delivery_ids,
        ] {
            if list.len() > REMEMBERED_DELIVERIES {
                list.drain(..list.len() - REMEMBERED_DELIVERIES);
            }
        }
        result.keep_one_registration_per_target(ours);
        result.release_dropped_aliases(base, &[ours, theirs]);
        let live_ids: HashSet<&str> = result
            .registrations
            .iter()
            .map(|r| r.agent_id.as_str())
            .collect();
        result
            .agent_owners
            .retain(|id, _| live_ids.contains(id.as_str()));
        result
            .agent_repositories
            .retain(|id, _| live_ids.contains(id.as_str()));
        result.retire_unregistered_refusals(&[base, ours, theirs]);
        result.drop_cleanups_of_kept_agents();
        // A session registered on either side is not blocked; merge bounds
        // the journal to the newest blockers.
        result.tidy_activation_failures();
        preserve_spawn_origins(&mut result, &[ours, theirs, base]);
        super::integration::preserve_filters(&mut result, &[ours, theirs, base]);
        super::integration::reconcile_removal_cleanup(&mut result, base, ours, theirs);
        // A save made before the organization's lock arrived must not leave
        // a locked setting at another value beside the lock.
        crate::relay::settings_policy::relock(&mut result);
        result
    }

    // Match merge_keyed's first row per owner+parent on both fast paths too.

    // Conflict evidence is not a winner election. A legacy omission may not
    // make a known ambiguous parent unique while its row remains live.
    // Explicit row retirement is the existing authority to end that history.
    fn preserve_automatic_conflicts(&mut self, inputs: &[&Store]) {
        let live: HashSet<_> = self
            .replies
            .iter()
            .flatten()
            .map(|r| (r.agent_id.clone(), r.message_id.clone()))
            .collect();
        // Actual retirement of a known parent ends its automatic reservation
        // on full and fast merges alike. Missing from every input is unknown,
        // not evidence that an orphan attempt has been deliberately retired.
        let retired: HashSet<_> = inputs
            .iter()
            .flat_map(|store| store.replies.iter().flatten())
            .map(|row| (row.agent_id.clone(), row.message_id.clone()))
            .filter(|parent| !live.contains(parent))
            .collect();
        if let Some(mut attempts) = self.automatic_reply_attempts.take() {
            attempts.retain(|attempt| {
                !retired.contains(&(attempt.agent_id.clone(), attempt.message_id.clone()))
            });
            self.automatic_reply_attempts = (!attempts.is_empty()).then_some(attempts);
        }
        // Preserve ordered OCCURRENCES, not just first-seen distinct tuples.
        // A legacy subset of [A,B,A,C] must not reconstruct [A,A,B,C].
        let mut wanted = HashMap::new();
        let mut wanted_order = Vec::new();
        for input in inputs {
            let mut parents = HashMap::new();
            for a in input.automatic_reply_attempts.iter().flatten() {
                *parents
                    .entry((a.agent_id.clone(), a.message_id.clone()))
                    .or_insert(0usize) += 1;
            }
            let mut counts = HashMap::new();
            for a in input.automatic_reply_attempts.iter().flatten() {
                let parent = (a.agent_id.clone(), a.message_id.clone());
                if !live.contains(&parent) || parents[&parent] < 2 {
                    continue;
                }
                let key = automatic_attempt_identity(a);
                let occurrence = counts.entry(key.clone()).or_insert(0usize);
                *occurrence += 1;
                let maximum = wanted.entry(key).or_insert(0usize);
                if *occurrence > *maximum {
                    wanted_order.push(a.clone());
                    *maximum = *occurrence;
                }
            }
        }
        if wanted.is_empty() {
            return;
        }
        // Index once, preserving each parent's occurrence order and the
        // first-seen parent order used for previously omitted witnesses.
        let mut by_parent: HashMap<_, Vec<_>> = HashMap::new();
        let mut parent_order = Vec::new();
        for attempt in wanted_order {
            let parent = (attempt.agent_id.clone(), attempt.message_id.clone());
            by_parent
                .entry(parent.clone())
                .or_insert_with(|| {
                    parent_order.push(parent);
                    Vec::new()
                })
                .push(attempt);
        }
        let list = self.automatic_reply_attempts.get_or_insert_with(Vec::new);
        let old = std::mem::take(list);
        // A complete parent subsequence already preserves every ordered
        // witness. Keep its positions among other parents, avoiding a no-op
        // decision rewriting an otherwise settled Store.
        let mut present_by_parent: HashMap<_, Vec<_>> = HashMap::new();
        for attempt in &old {
            if wanted.contains_key(&automatic_attempt_identity(attempt)) {
                present_by_parent
                    .entry((attempt.agent_id.clone(), attempt.message_id.clone()))
                    .or_default()
                    .push(automatic_attempt_identity(attempt));
            }
        }
        let complete: HashSet<_> = by_parent
            .iter()
            .filter_map(|(parent, witnesses)| {
                let required: Vec<_> = witnesses.iter().map(automatic_attempt_identity).collect();
                present_by_parent
                    .get(parent)
                    .is_some_and(|present| *present == required)
                    .then(|| parent.clone())
            })
            .collect();
        for attempt in old {
            let parent = (attempt.agent_id.clone(), attempt.message_id.clone());
            if complete.contains(&parent) {
                by_parent.remove(&parent);
                list.push(attempt);
            } else if wanted.contains_key(&automatic_attempt_identity(&attempt)) {
                let parent = (attempt.agent_id.clone(), attempt.message_id.clone());
                if let Some(witnesses) = by_parent.remove(&parent) {
                    list.extend(witnesses);
                }
            } else {
                list.push(attempt);
            }
        }
        for parent in parent_order {
            if let Some(witnesses) = by_parent.remove(&parent) {
                list.extend(witnesses);
            }
        }
    }

    // Channel observations are facts, not routing rows and not a permanent
    // classification against whichever integration channel is selected now.
    // Preserve known facts across legacy omissions, only for live parents.
    pub(super) fn remember_reply_channel_evidence(&mut self, inputs: &[&Store]) {
        let live: HashSet<_> = self
            .replies
            .iter()
            .flatten()
            .map(|r| (r.agent_id.as_str(), r.message_id.as_str()))
            .collect();
        let mut facts = BTreeSet::new();
        for source in std::iter::once(&*self).chain(inputs.iter().copied()) {
            for fact in source.reply_channel_evidence.iter().flatten() {
                if live.contains(&(fact.agent_id.as_str(), fact.message_id.as_str())) {
                    facts.insert(fact.clone());
                }
            }
            // Routes can learn a channel after the primary reply was saved
            // without one. Retain that non-routable fact before route eviction.
            for route in source.reply_routes.iter().flatten() {
                if live.contains(&(route.agent_id.as_str(), route.message_id.as_str())) {
                    if let Some(channel) = &route.channel_id {
                        facts.insert(ReplyChannelEvidence {
                            agent_id: route.agent_id.clone(),
                            message_id: route.message_id.clone(),
                            channel_id: channel.clone(),
                        });
                    }
                    if route
                        .channel_id
                        .as_deref()
                        .is_none_or(|id| id.starts_with("dmch_"))
                        && matches!(
                            route.kind.as_deref(),
                            Some("channel" | "mention" | "message")
                        )
                    {
                        // Empty channelID records only the known non-private
                        // classification. It is never a route or channel ID
                        // used for remote work or integration authorization.
                        facts.insert(ReplyChannelEvidence {
                            agent_id: route.agent_id.clone(),
                            message_id: route.message_id.clone(),
                            channel_id: String::new(),
                        });
                    }
                }
            }
            for row in source.replies.iter().flatten() {
                if live.contains(&(row.agent_id.as_str(), row.message_id.as_str())) {
                    if let Some(channel) = &row.channel_id {
                        facts.insert(ReplyChannelEvidence {
                            agent_id: row.agent_id.clone(),
                            message_id: row.message_id.clone(),
                            channel_id: channel.clone(),
                        });
                    }
                }
            }
        }
        self.reply_channel_evidence = (!facts.is_empty()).then(|| facts.into_iter().collect());
    }

    pub(super) fn collapse_duplicate_reply_rows(&mut self) {
        let mut seen = HashSet::new();
        if let Some(rows) = self.replies.as_mut() {
            rows.retain(|row| seen.insert((row.agent_id.clone(), row.message_id.clone())));
        }
    }

    fn merge_reply_claimed(&mut self, base: &Store, ours: &Store, theirs: &Store) {
        // Deletion of a baseline answer dominates stale edits to its metadata
        // or claimed bit. Independent new rows still use the keyed merge, and
        // genuine releases remain changes while both sides retain the row.
        fn index(store: &Store) -> HashMap<(&str, &str), &Reply> {
            let mut rows = HashMap::new();
            for row in store.replies.iter().flatten() {
                rows.entry((row.agent_id.as_str(), row.message_id.as_str()))
                    .or_insert(row);
            }
            rows
        }
        // Keep the original first-match semantics for duplicate keys.
        let before = index(base);
        let ours_live = index(ours);
        let theirs_live = index(theirs);
        if let Some(rows) = self.replies.as_mut() {
            rows.retain(|r| {
                let key = (r.agent_id.as_str(), r.message_id.as_str());
                !before.contains_key(&key)
                    || (ours_live.contains_key(&key) && theirs_live.contains_key(&key))
            });
            if rows.is_empty() {
                self.replies = None;
            }
        }
        // A retained stale routing edit cannot undo a completed automatic
        // claim. A baseline-claimed -> unclaimed release remains a real change.
        for row in self.replies.iter_mut().flatten() {
            let key = (row.agent_id.as_str(), row.message_id.as_str());
            let Some(our_row) = ours_live.get(&key) else {
                continue;
            };
            let Some(their_row) = theirs_live.get(&key) else {
                continue;
            };
            let before = before.get(&key);
            let ours_claimed = our_row.claimed == Some(true);
            let theirs_claimed = their_row.claimed == Some(true);
            let claimed = match before {
                None => ours_claimed || theirs_claimed,
                Some(before) if ours_claimed == (before.claimed == Some(true)) => theirs_claimed,
                Some(_) => ours_claimed,
            };
            row.claimed = claimed.then_some(true);
        }
    }

    fn retire_duplicate_pre_queue_intents(&mut self, inputs: &[&Store]) {
        fn identity(c: &ReplyClaim) -> (&str, Option<&str>, &str) {
            (&c.message_id, c.journal_actor_id.as_deref(), &c.owner)
        }
        let mut duplicate = HashSet::new();
        for input in inputs {
            let mut seen = HashSet::new();
            for intent in input.pre_queue_intents.iter().flatten() {
                let key = identity(intent);
                if !seen.insert(key) {
                    duplicate.insert(key);
                }
            }
        }
        // Duplicate persisted intents are invalid, not two equivalent
        // authorization grants. A merge may retire them, never deduplicate
        // them into a newly authorizing single operation. The immutable
        // operation identity survives a supported canonical-owner rekey.
        if let Some(mut intents) = self.pre_queue_intents.take() {
            intents.retain(|c| !duplicate.contains(&identity(c)));
            self.pre_queue_intents = (!intents.is_empty()).then_some(intents);
        }
    }

    fn preserve_reply_claim_conflicts(&mut self, inputs: &[&Store]) {
        // Keyed claim merging and the fast clones may already have retained
        // ownership rows for a reply that this merge actually retired. Clear
        // only keys with a known input parent and no resulting live parent;
        // a claim orphaned in every input remains unknown, not proof of release.
        let live: HashSet<_> = self
            .replies
            .iter()
            .flatten()
            .map(|r| (r.agent_id.as_str(), r.message_id.as_str()))
            .collect();
        let retired: HashSet<_> = inputs
            .iter()
            .flat_map(|s| s.replies.iter().flatten())
            .map(|r| (r.agent_id.as_str(), r.message_id.as_str()))
            .filter(|key| !live.contains(key))
            .collect();
        if let Some(mut claims) = self.reply_claims.take() {
            claims.retain(|c| !retired.contains(&(c.agent_id.as_str(), c.message_id.as_str())));
            self.reply_claims = (!claims.is_empty()).then_some(claims);
        }
        // Older writers may omit a conflict found on any merge input. That
        // omission is not evidence of resolution while the answer is live.
        // Uncontested omissions retain their normal unknown/deletion meaning.
        let mut grouped: HashMap<_, Vec<&ReplyClaim>> = HashMap::new();
        let mut order = Vec::new();
        for claim in inputs.iter().flat_map(|s| s.reply_claims.iter().flatten()) {
            let parent = (claim.agent_id.as_str(), claim.message_id.as_str());
            grouped
                .entry(parent)
                .or_insert_with(|| {
                    order.push(parent);
                    Vec::new()
                })
                .push(claim);
        }
        let claim_identity = |claim: &ReplyClaim| {
            (
                claim.agent_id.clone(),
                claim.message_id.clone(),
                claim.owner.clone(),
                claim.journal_actor_id.clone(),
            )
        };
        let mut retained: HashSet<_> = self
            .reply_claims
            .iter()
            .flatten()
            .map(claim_identity)
            .collect();
        for (agent, message) in order {
            let conflict = grouped.remove(&(agent, message)).unwrap();
            let distinct: HashSet<_> = conflict
                .iter()
                .map(|c| (c.owner.as_str(), c.journal_actor_id.as_deref()))
                .collect();
            if distinct.len() < 2 || !live.contains(&(agent, message)) {
                continue;
            }
            let claims = self.reply_claims.get_or_insert_with(Vec::new);
            for claim in conflict {
                if retained.insert(claim_identity(claim)) {
                    claims.push(claim.clone());
                }
            }
        }
    }

    fn normalize_reply_ownership(&mut self) {
        // A stale injection can add an unclaimed row concurrently with a
        // claimed placeholder. Preserved ownership is authoritative for an
        // existing row; never fabricate an answer from an orphan claim.
        let owned: std::collections::HashSet<_> = self
            .reply_claims
            .iter()
            .flatten()
            .map(|claim| (claim.agent_id.clone(), claim.message_id.clone()))
            .chain(
                self.automatic_reply_attempts
                    .iter()
                    .flatten()
                    .map(|attempt| (attempt.agent_id.clone(), attempt.message_id.clone())),
            )
            .collect();
        for row in self.replies.iter_mut().flatten() {
            if owned.contains(&(row.agent_id.clone(), row.message_id.clone())) {
                row.claimed = Some(true);
            }
        }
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
            let live: HashSet<(String, String)> = self
                .credentials()
                .into_iter()
                .map(|(r, _)| (r.name, r.base_url))
                .collect();
            list.retain(|c| {
                c.kind != CleanupKind::Agent
                    || !live.contains(&(c.name.clone(), c.base_url.clone()))
            });
            self.pending_cleanups = (!list.is_empty()).then_some(list);
        }
    }
}

/// `ours` if this process changed it (a removal included), else `theirs`.
/// Both sides' entries, once each: a default applied on either side stays
/// applied, so it is never applied twice.
fn union(ours: &Option<Vec<String>>, theirs: &Option<Vec<String>>) -> Option<Vec<String>> {
    if ours.is_none() && theirs.is_none() {
        return None;
    }
    let mut all: Vec<String> = theirs.clone().unwrap_or_default();
    for entry in ours.iter().flatten() {
        if !all.contains(entry) {
            all.push(entry.clone());
        }
    }
    Some(all)
}

/// Retirement of a baseline-known operation also retires a stale rekeyed
/// form. The immutable journal actor/key/parent identifies the operation;
/// its answer owner may move. Two different owner moves are ambiguous and
/// authorize neither. This does not reconstruct unobserved migration history.
fn merge_pre_queue_intents(
    base: &[ReplyClaim],
    ours: &[ReplyClaim],
    theirs: &[ReplyClaim],
) -> Vec<ReplyClaim> {
    let same_operation = |a: &ReplyClaim, b: &ReplyClaim| {
        a.journal_actor_id == b.journal_actor_id
            && a.owner == b.owner
            && a.message_id == b.message_id
    };
    let merged = merge_keyed(base, ours, theirs, |c| {
        (
            c.agent_id.clone(),
            c.message_id.clone(),
            c.journal_actor_id.clone(),
            c.owner.clone(),
        )
    });
    merged
        .iter()
        .filter(|intent| {
            !base.iter().any(|old| {
                same_operation(old, intent)
                    && (!ours.iter().any(|c| same_operation(c, old))
                        || !theirs.iter().any(|c| same_operation(c, old)))
            }) && !merged
                .iter()
                .any(|other| same_operation(other, intent) && other.agent_id != intent.agent_id)
        })
        .cloned()
        .collect()
}

fn pick<T: Clone + PartialEq>(base: &T, ours: &T, theirs: &T) -> T {
    if ours == base {
        theirs.clone()
    } else {
        ours.clone()
    }
}

/// A list merged entry by entry: `theirs`' order, then entries only `ours`
/// has. An entry removed on either side stays removed.

// The complete tuple, including the phase bit. Occurrence tags preserve even
// byte-identical duplicate records: duplicates remain non-authorizing at the
// current-file uniqueness fence. A single legitimate phase/release still uses
// the ordinary three-way deletion/change rules.
fn automatic_attempt_identity(a: &AutomaticReplyAttempt) -> impl std::hash::Hash + Eq + Clone {
    let destination = match &a.destination {
        Destination::Dm(p) => (0u8, p.value.clone()),
        Destination::Address(p) => (1u8, p.value.clone()),
        Destination::Thread(p) => (2u8, p.value.clone()),
    };
    (
        (
            a.agent_id.clone(),
            a.message_id.clone(),
            a.nonce.clone(),
            a.sender_agent_id.clone(),
            a.invocation_id.clone(),
            a.base_url.clone(),
        ),
        (
            a.target.clone(),
            destination,
            a.text.clone(),
            a.request_key.clone(),
            a.may_have_sent,
        ),
    )
}
fn merge_automatic_reply_attempts(
    base: &[AutomaticReplyAttempt],
    ours: &[AutomaticReplyAttempt],
    theirs: &[AutomaticReplyAttempt],
) -> Vec<AutomaticReplyAttempt> {
    let tagged = |list: &[AutomaticReplyAttempt]| {
        let mut counts = HashMap::new();
        list.iter()
            .map(|a| {
                let n = counts
                    .entry(automatic_attempt_identity(a))
                    .or_insert(0usize);
                let result = (a.clone(), *n);
                *n += 1;
                result
            })
            .collect::<Vec<_>>()
    };
    merge_keyed(&tagged(base), &tagged(ours), &tagged(theirs), |(a, n)| {
        (automatic_attempt_identity(a), *n)
    })
    .into_iter()
    .map(|(a, _)| a)
    .collect()
}

fn merge_keyed<T: Clone + PartialEq, K: std::hash::Hash + Eq>(
    base: &[T],
    ours: &[T],
    theirs: &[T],
    key: impl Fn(&T) -> K,
) -> Vec<T> {
    let mut base_by_key: HashMap<K, &T> = HashMap::new();
    for entry in base {
        base_by_key.entry(key(entry)).or_insert(entry);
    }
    let mut ours_by_key: HashMap<K, &T> = HashMap::new();
    for entry in ours {
        ours_by_key.entry(key(entry)).or_insert(entry);
    }
    let mut seen: HashSet<K> = HashSet::new();
    let mut result = Vec::new();
    for entry in theirs {
        let k = key(entry);
        let base = base_by_key.get(&k).copied().cloned();
        let ours = ours_by_key.get(&k).copied().cloned();
        if !seen.insert(k) {
            continue;
        }
        if let Some(value) = pick(&base, &ours, &Some(entry.clone())) {
            result.push(value);
        }
    }
    for entry in ours {
        let k = key(entry);
        let base = base_by_key.get(&k).copied().cloned();
        if !seen.insert(k) {
            continue;
        }
        if let Some(value) = pick(&base, &Some(entry.clone()), &None) {
            result.push(value);
        }
    }
    result
}

fn merge_maps<V: Clone + PartialEq>(
    base: &BTreeMap<String, V>,
    ours: &BTreeMap<String, V>,
    theirs: &BTreeMap<String, V>,
) -> BTreeMap<String, V> {
    let keys: HashSet<&String> = base
        .keys()
        .chain(ours.keys())
        .chain(theirs.keys())
        .collect();
    keys.into_iter()
        .filter_map(|k| {
            pick(
                &base.get(k).cloned(),
                &ours.get(k).cloned(),
                &theirs.get(k).cloned(),
            )
            .map(|v| (k.clone(), v))
        })
        .collect()
}

fn non_empty<T>(list: Vec<T>) -> Option<Vec<T>> {
    (!list.is_empty()).then_some(list)
}

/// Registrations and their tokens, merged per agent name. A removal on
/// either side wins over an edit on the other: the removed agent may already
/// be gone from Relaycast, and its token with it.
fn merge_agents(
    base: &Store,
    ours: &Store,
    theirs: &Store,
) -> (Vec<Registration>, BTreeMap<String, Secret>) {
    type Agent = (Registration, Option<Secret>);
    let agents = |store: &Store| -> Vec<Agent> {
        store
            .registrations
            .iter()
            .map(|r| (r.clone(), store.tokens.get(&r.name).cloned()))
            .collect()
    };
    let names = |store: &Store| -> HashSet<String> {
        store.registrations.iter().map(|r| r.name.clone()).collect()
    };
    let (base_names, ours_names, theirs_names) = (names(base), names(ours), names(theirs));
    let merged: Vec<Agent> = merge_keyed(&agents(base), &agents(ours), &agents(theirs), |a| {
        a.0.name.clone()
    })
    .into_iter()
    .filter(|(registration, _)| {
        let name = &registration.name;
        !base_names.contains(name) || (ours_names.contains(name) && theirs_names.contains(name))
    })
    .collect();
    let mut tokens = BTreeMap::new();
    for (registration, token) in &merged {
        if let Some(token) = token {
            tokens.insert(registration.name.clone(), token.clone());
        }
    }
    (merged.into_iter().map(|(r, _)| r).collect(), tokens)
}

/// An older writer may omit fields it does not understand. Spawn origin
/// cannot be cleared on the same registration: removal deletes the row,
/// and taking over updates the origin. Never transfer it to a replacement.
fn preserve_spawn_origins(result: &mut Store, sources: &[&Store]) {
    for row in result
        .registrations
        .iter_mut()
        .filter(|r| r.spawn.is_none())
    {
        if let Some(old) = sources.iter().flat_map(|s| &s.registrations).find(|old| {
            old.spawn.is_some()
                && old.name == row.name
                && old.agent_id == row.agent_id
                && old.target == row.target
                && old.base_url == row.base_url
                && old.workspace_key == row.workspace_key
        }) {
            row.spawn = old.spawn.clone();
            // A writer that cannot recognize a spawn cannot determine its
            // presence either. Keep the spawn-aware writer's observation,
            // including a genuine missing mark, until lifecycle reconciles it.
            row.missing_since = old.missing_since.clone();
        }
    }
}
