//! Agent listing, push synchronization, archival, and session discovery reconciliation.

use super::*;

pub(super) fn parse_time(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.with_timezone(&chrono::Utc))
}

/// Marks each registration whose session is gone with when it went, and
/// names those gone for the grace period that `leaves_after_grace`. An
/// automatic agent is present while its session is eligible; any other
/// while it is `live` (idle is live). A marked registration is neither
/// heartbeated nor listed; a hand-added one keeps its name and queue, back
/// the moment it runs again. An archived one is named due at once.
pub(super) fn reconcile_lifecycle(
    store: &mut Store,
    eligible: &HashSet<Target>,
    live: &HashSet<Target>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    let now_text = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut due = Vec::new();
    for registration in store.registrations.iter_mut() {
        // An archived session leaves at once, however it was added.
        if registration.archived_at.is_some() {
            due.push(registration.name.clone());
            continue;
        }
        let automatic = registration.auto_activated == Some(true);
        let present = if automatic {
            eligible.contains(&registration.target)
        } else {
            live.contains(&registration.target)
        };
        if present {
            registration.missing_since = None;
        } else if roster_publication::leaves_after_grace(registration)
            && registration
                .missing_since
                .as_deref()
                .and_then(parse_time)
                .is_some_and(|missing| {
                    now.signed_duration_since(missing).num_seconds() >= AUTO_ACTIVATE_GRACE_SECONDS
                })
        {
            due.push(registration.name.clone());
        } else if registration
            .missing_since
            .as_deref()
            .and_then(parse_time)
            .is_none()
        {
            registration.missing_since = Some(now_text.clone());
        }
    }
    due
}

impl Core {
    /// This computer's agents on the relay.
    pub fn agents_list(&self) -> Agents {
        let store = self.store.snapshot();
        let status = self.status();
        let errors = self
            .delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue_errors
            .clone();
        let stalls = self.inbox_stalls();
        // An archived agent is listed as archived while its removal is
        // pending, never as still on the relay.
        let agents = store
            .registrations
            .iter()
            .filter(|r| r.archived_at.is_none())
            .map(|r| LocalAgent {
                name: r.name.clone(),
                alias: r.alias_name().map(str::to_owned),
                address: r.current_address(&self.machine_prefix),
                target: r.target.clone(),
                title: r.title.clone(),
                repository: store.agent_repositories.get(&r.agent_id).cloned(),
                registered_at: r.registered_at.clone(),
                added_by_session: r.added_by_session == Some(true),
                reply_with_final_answer: r.reply_with_final_answer,
                webhook: r.webhook.as_ref().map(AgentWebhook::from),
                integrations: r
                    .integrations
                    .iter()
                    .flatten()
                    .map(AgentIntegration::from)
                    .collect(),
                push: agent_push(&status.push, r),
                // Under any name still delivering, retired ones included.
                delivery_error: self
                    .gate_error(&r.name)
                    .or_else(|| r.names().iter().find_map(|n| errors.get(n)).cloned()),
                spawn: self.spawned_agent_state(r),
                inbox_stall: stalls.get(&r.name).cloned(),
            })
            .collect();
        let archived = store
            .archived_sessions
            .iter()
            .flatten()
            .map(|a| ArchivedAgent {
                name: a.name.clone(),
                address: a.address.clone(),
                target: a.target.clone(),
                title: a.title.clone(),
                archived_at: a.archived_at.clone(),
            })
            .collect();
        Agents { agents, archived }
    }

    /// Exactly one push channel per agent this computer delivers to (and
    /// one for the signed-in person while messaging is open).
    pub async fn sync_agents(&self) {
        let store = self.store.snapshot();
        // Only a registration whose session runs is present on the relay;
        // an ended session's keeps its name and queue but no channel.
        // An alias has a channel of its own into the same session.
        let mut targets: Vec<PushTarget> = store
            .credentials()
            .into_iter()
            .filter(|(r, _)| roster_publication::heartbeats(r))
            .map(|(r, token)| PushTarget {
                agent: r.name.clone(),
                base_url: r.base_url.clone(),
                workspace: self.relaycast_registration_scope(&r, &token),
                token,
                machine_address: Some(r.machine_address(&self.machine_prefix)),
            })
            .collect();
        for (name, (registration, token)) in self
            .retiring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            if !targets.iter().any(|t| &t.agent == name) {
                targets.push(PushTarget {
                    agent: name.clone(),
                    base_url: registration.base_url.clone(),
                    token: token.clone(),
                    workspace: self.relaycast_registration_scope(registration, token),
                    machine_address: Some(registration.machine_address(&self.machine_prefix)),
                });
            }
        }
        targets.extend(self.person_push_target());
        self.sync_push(self.forget_stale_push(targets)).await;
        let error = self.store.error();
        self.hub.update(|status| status.agents.store_error = error);
        self.agents_changed();
        self.sync_spawn_node().await;
    }

    /// Records that the sessions of the agents `names` were archived: each
    /// is listed in the store's archived sessions and leaves the relay on
    /// the next pass, releasing its name, however it was added.
    pub(crate) fn mark_sessions_archived(&self, names: &[String]) {
        if names.is_empty() {
            return;
        }
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let prefix = self.machine_prefix.clone();
        let marked = self.store.update(|store| {
            names
                .iter()
                .filter(|name| store.mark_archived(name, &prefix, &now))
                .cloned()
                .collect::<Vec<_>>()
        });
        match marked {
            Ok(marked) if !marked.is_empty() => {
                self.hub.activity(
                    Level::Info,
                    format!(
                        "Session archived: @{} is leaving the relay and its name is released.",
                        marked.join(", @")
                    ),
                );
                self.hub.invalidated(Listing::Agents);
            }
            Ok(_) => {}
            Err(error) => self.hub.activity(
                Level::Warning,
                format!("Could not record that a session was archived: {error}"),
            ),
        }
    }

    async fn discover_lifecycle_snapshot(
        &self,
        registered: Vec<(String, Target)>,
        manual: Vec<Target>,
        pi_auto_join: bool,
    ) -> (
        Vec<AutomaticCandidate>,
        Vec<DiscoveredSession>,
        HashSet<Target>,
        Vec<String>,
        Vec<(Target, Target, i64)>,
    ) {
        let sessions = self.plugins.sessions.clone();
        let discovered = tokio::task::spawn_blocking(move || {
            sessions.pi_auto_join(pi_auto_join);
            let all = sessions.sessions();
            let mut live = sessions.present_targets(&all);
            live.extend(sessions.registered_present(&manual));
            let targets: Vec<Target> = registered.iter().map(|(_, t)| t.clone()).collect();
            let archived = sessions.archived(&targets);
            let archived: Vec<String> = registered
                .into_iter()
                .filter(|(_, target)| archived.contains(target))
                .map(|(name, _)| name)
                .collect();
            let found = sessions.automatic_candidates();
            (found, all, live, archived, sessions.cleared(&targets))
        })
        .await;
        if let Ok((_, _, live, _, _)) = &discovered {
            *self
                .runtime_presence
                .lock()
                .unwrap_or_else(|e| e.into_inner()) =
                Some((std::time::Instant::now(), live.clone()));
            // Relay Connect credentials follow the same running sessions.
            self.connect
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe_live_targets(live);
        } else {
            *self
                .runtime_presence
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
        discovered.unwrap_or_default()
    }

    async fn announce_presence_changes(&self, marked_before: &[String], marked_after: &[String]) {
        if marked_after == marked_before {
            return;
        }
        // Presence changed: the push channels follow the live sessions.
        let gone: Vec<&str> = marked_before
            .iter()
            .filter(|name| !marked_after.contains(name))
            .map(String::as_str)
            .collect();
        let back: Vec<&str> = marked_after
            .iter()
            .filter(|name| !marked_before.contains(name))
            .map(String::as_str)
            .collect();
        if !gone.is_empty() {
            self.hub.activity(
                Level::Info,
                format!(
                    "Session ended: @{} left the active relay; its name and queue are kept.",
                    gone.join(", @")
                ),
            );
        }
        if !back.is_empty() {
            self.hub.activity(
                Level::Info,
                format!(
                    "Session running again: @{} is back on the relay.",
                    back.join(", @")
                ),
            );
        }
        // Relaycast lists an agent as active until it is told otherwise,
        // so every device sees the change at once. Each change stays
        // pending until Relaycast confirms it, retried every pass.
        {
            let mut pending = self
                .presence_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for name in &gone {
                pending.insert(name.to_string(), "idle");
            }
            for name in &back {
                pending.insert(name.to_string(), "active");
            }
        }
        self.sync_agents().await;
    }

    async fn remove_due_archived_sessions(&self, due: Vec<String>, failures: &mut Vec<String>) {
        for name in due {
            // An archived refusal must reach its sender before removing the
            // registration/token that can settle it. No queue read or injection.
            if self.store.read(|s| {
                s.registration_named(&name)
                    .is_some_and(|r| s.has_pending_refusal_for(r))
            }) {
                continue;
            }
            if let Err(error) = self.unregister_archived(&name).await {
                failures.push(format!("{name}: {}", error.message));
            }
        }
    }

    /// Reconciles registrations with the sessions on this computer. Ended
    /// or no longer eligible automatic identities leave after a grace period
    /// even when admission has since been turned off; a manual or self-added
    /// registration whose session ended is kept but marked, so it stops
    /// heartbeating as present until its session runs again. New admissions
    /// are capped and their attempts durably rate-limited.
    pub(crate) async fn activate_new_sessions(&self) -> Vec<String> {
        let mut reconciling = self.auto_activation.lock().await;
        let (registered, manual): (Vec<(String, Target)>, Vec<Target>) = self.store.read(|s| {
            let active = s.registrations.iter().filter(|r| r.archived_at.is_none());
            (
                active
                    .clone()
                    .map(|r| (r.name.clone(), r.target.clone()))
                    .collect(),
                active
                    .filter(|r| r.auto_activated != Some(true) && r.spawn.is_none())
                    .map(|r| r.target.clone())
                    .collect(),
            )
        });
        let title_revision = self
            .roster_revision
            .load(std::sync::atomic::Ordering::SeqCst);
        let pi_auto_join = self.workspace().is_some()
            && auto_activation::activation_applies(
                &self.store.read(auto_activation::ActivationSettings::of),
                SessionKind::Pi,
            );
        let (found, all, mut live, archived, cleared) = self
            .discover_lifecycle_snapshot(registered, manual, pi_auto_join)
            .await;
        self.mark_sessions_archived(&archived);
        // A spawned agent is present while its spawner says it runs, and
        // its session is never activated a second time.
        let spawned = self.spawned_targets();
        let spawned_live = self.spawned_live();
        live.retain(|target| !spawned.contains(target));
        live.extend(spawned_live);
        let mut found: HashMap<Target, AutomaticCandidate> = found
            .into_iter()
            .filter(|candidate| !spawned.contains(&candidate.session.target))
            .map(|candidate| (candidate.session.target.clone(), candidate))
            .collect();
        let moved = self.follow_cleared(&cleared);
        // A Codex thread taken off the relay stays off until it shows new
        // activity; replayed or stopped-turn writes keep it held.
        let now_ms = crate::relay::state::now_ms();
        self.store.read(|store| {
            found.retain(|target, candidate| {
                !store.codex_thread_held(target, candidate.session.updated_at_ms, now_ms)
            })
        });
        let now = chrono::Utc::now();
        let now_text = now.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let mut failures = Vec::new();

        // An agent joins and stays by itself only while its session uploads.
        let mut eligible =
            crate::relay::admission::admit(self, &mut found, &moved, &mut failures).await;
        found.retain(|target, _| !moved.contains(target));
        // One build on this computer keeps each session on the relay.
        self.yield_held_sessions(&mut eligible, &live).await;
        let marked_before = self.store.read(present_registration_names);
        let due = match self.reconcile_discovered_registrations(
            &all,
            title_revision,
            &eligible,
            &live,
            now,
        ) {
            Ok(due) => due,
            Err(error) => {
                return vec![format!(
                    "Could not save auto-activation lifecycle state: {error}"
                )]
            }
        };
        let marked_after = self.store.read(present_registration_names);
        // On the first pass after start, agents marked absent by an earlier
        // run are announced too, so a restart never leaves one shown active.
        let first_pass = !self
            .presence_announced
            .swap(true, std::sync::atomic::Ordering::SeqCst);
        let marked_before = if first_pass {
            self.backfill_name_markers();
            // An archived one is announced as archived, not as ended.
            self.store.read(|s| {
                s.registrations
                    .iter()
                    .filter(|r| r.archived_at.is_none())
                    .map(|r| r.display_name().to_owned())
                    .collect()
            })
        } else {
            marked_before
        };
        self.announce_presence_changes(&marked_before, &marked_after)
            .await;
        self.refresh_activity(&all).await;
        self.announce_pending_presence().await;
        self.remove_due_archived_sessions(due, &mut failures).await;

        if self.workspace().is_none() {
            return failures;
        }
        // Devin, open Muse, OpenClaw and Hermes sessions join by default:
        // a live lock-holding `devin` process (or this machine's sign-in,
        // for Devin Cloud), a live message-capable Muse registry record, an
        // OpenClaw Gateway that answers this user's loopback handshake, and
        // a Hermes API that answers its own key are already caller proof,
        // re-proved on every send — though an explicit Auto-activate off is
        // still honored. Every other provider needs the setting on, and an
        // open Pi or OpenCode session its own opt-in too.
        // A session in a repository the organization makes join (a locked
        // `auto_join_repositories`) joins whatever automatic activation says.
        let settings = self.store.read(auto_activation::ActivationSettings::of);
        let setting = settings.auto_activate;
        let forced = self.forced_repositories();
        if setting == Some(false) && forced.is_empty() {
            return failures;
        }
        found.retain(|target, candidate| {
            auto_activation::activation_applies(&settings, target.kind)
                || crate::relay::repositories::matched(
                    &forced,
                    candidate.session.directory.as_deref(),
                )
                .is_some()
        });
        if setting.is_none() && found.is_empty() {
            return failures;
        }

        let (allowance, wait_reason) = match self
            .store
            .update(|store| auto_activation_allowance(store, now))
        {
            Ok(allowance) => allowance,
            Err(error) => {
                failures.push(format!(
                    "Could not save auto-activation rate state: {error}"
                ));
                return failures;
            }
        };

        let (cleared, blocked) = self
            .activate_sessions(
                found.into_values(),
                allowance,
                &wait_reason,
                &now_text,
                &mut failures,
            )
            .await;
        self.record_activation_outcomes(
            &cleared,
            &blocked,
            &now_text,
            &mut failures,
            &mut *reconciling,
        )
        .await;
        // `found` iterates a HashMap, so the caller's change detection sees
        // the same outcome set in the same order every pass.
        failures.sort_unstable();
        failures
    }
}
