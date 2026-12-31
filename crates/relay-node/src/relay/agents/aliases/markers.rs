//! Roster name-marker publication and expired alias release.

use super::*;

impl Core {
    /// One name per session: every earlier name only forwards what was sent
    /// to it, so it names the current one (`renamed_to`, which rosters hide
    /// it by) and is marked idle; the current name's marker is cleared.
    pub(super) async fn publish_names(&self, registration: &Registration, key: &Secret) {
        for name in registration.names() {
            self.publish_marker(&name, key).await;
        }
    }

    /// Publishes `name`'s marker, or queues it to be tried again.
    async fn publish_marker(&self, name: &str, key: &Secret) {
        let lock = self.roster_locks.get(name);
        let _publishing = lock.lock().await;
        // A lifecycle pass may have completed while this write waited.
        let Some(registration) = self.store.read(|s| s.registration_answering(name).cloned())
        else {
            return self.forget_name_marker(name);
        };
        let current = registration.display_name();
        let renamed_to = if name == current { "" } else { current };
        let mut metadata = Map::new();
        metadata.insert("renamed_to".into(), json!(renamed_to));
        metadata.insert(
            "session_title".into(),
            json!(published_title(&registration.title)),
        );
        let handoff_revision = self
            .roster_revision
            .load(std::sync::atomic::Ordering::SeqCst);
        metadata.extend(self.mobile_handoff_metadata(&registration));
        metadata.extend(self.native_continuation_metadata(&registration).await);
        if matches!(
            registration.target.kind,
            SessionKind::OpenClaw | SessionKind::Hermes
        ) {
            metadata.insert("session_scope".into(), json!("agent"));
        }
        // What the agent is doing goes on its shown name, only when due.
        let activity = (name == current)
            .then(|| self.activity_metadata(name))
            .flatten();
        if let Some((_, value)) = &activity {
            metadata.insert("activity".into(), value.clone());
        }
        let status = self.roster_status(&registration, name);
        let base = &registration.base_url;
        // Relaycast activates PATCHes with no status. Always send the current
        // state, serialized with presence updates so older writes finish first.
        // A key rotated since registration is replaced; a workspace out of
        // reach is not tried again, as no write there can land.
        let (result, unreachable) = if registration.gate.is_some() {
            // A gate agent patches itself with its own token; `key` is
            // unused (it has none).
            let published = self
                .publish_at_gate(&registration, name, None, Some(metadata), status)
                .await;
            (published, false)
        } else {
            self.write_with_saved_key(&registration, key, |key| {
                let metadata = metadata.clone();
                async move {
                    client::update_agent_metadata(base, &key, name, metadata, Some(status)).await
                }
            })
            .await
        };
        if let (Some((activity, _)), Ok(())) = (activity, &result) {
            self.activity_published(name, activity);
        }
        let name = name.to_owned();
        let _ = self.store.remember(|s| {
            // A native title setter can publish while this PATCH is in flight.
            // Only acknowledge the snapshot the server actually received.
            let unchanged = s.registration_answering(&name) == Some(&registration)
                && self
                    .roster_revision
                    .load(std::sync::atomic::Ordering::SeqCst)
                    == handoff_revision;
            let list = s.pending_name_markers.get_or_insert_with(Vec::new);
            list.retain(|pending| pending != &name);
            if (result.is_err() && !unreachable) || !unchanged {
                list.push(name);
            }
            if list.is_empty() {
                s.pending_name_markers = None;
            }
        });
    }

    /// Refresh titles and forwarding markers once after start, including
    /// registrations created before titles were published to the roster.
    pub(in crate::relay::agents) fn backfill_name_markers(&self) {
        let _ = self.store.remember(|s| {
            let renamed: Vec<String> = s
                .registrations
                .iter()
                .filter(|r| r.spawn.is_none() && r.archived_at.is_none())
                .flat_map(Registration::names)
                .collect();
            let list = s.pending_name_markers.get_or_insert_with(Vec::new);
            for name in renamed {
                if !list.contains(&name) {
                    list.push(name);
                }
            }
            if list.is_empty() {
                s.pending_name_markers = None;
            }
        });
    }

    /// The periodic pass over names: markers Relaycast has not confirmed are
    /// published as they stand now, and replaced aliases that have forwarded
    /// for `RETIRED_FORWARDING` are released.
    pub(in crate::relay::agents) async fn retry_name_markers(&self) {
        let pending = self
            .store
            .read(|s| s.pending_name_markers.clone().unwrap_or_default());
        for name in pending {
            self.retry_name_marker(&name).await;
        }
        self.release_expired_aliases().await;
    }

    /// Under the session's lock, as a rename publishes: a rename in progress
    /// is waited out (and tried next pass), and the marker sent is the one
    /// the registration has now, never one read before the rename.
    async fn retry_name_marker(&self, name: &str) {
        let target = self
            .store
            .read(|s| s.registration_answering(name).map(|r| r.target.key()));
        let Some(target) = target else {
            return self.forget_name_marker(name);
        };
        let lock = self.target_locks.get(&target);
        let Ok(_changing) = lock.try_lock() else {
            return;
        };
        let current = self.store.read(|s| s.registration_answering(name).cloned());
        let Some(registration) = current else {
            return self.forget_name_marker(name);
        };
        if registration.gate.is_some() {
            return self.publish_marker(name, &Secret::default()).await;
        }
        let Some(key) = self.key_for(&registration) else {
            return;
        };
        if self.relaycast_write_allowed(&self.relaycast_scope(&registration.base_url, &key)) {
            self.publish_marker(name, &key).await;
        }
    }

    fn forget_name_marker(&self, name: &str) {
        let _ = self.store.remember(|s| {
            s.pending_name_markers
                .iter_mut()
                .for_each(|l| l.retain(|n| n != name))
        });
    }

    /// Releases each replaced alias that has forwarded for
    /// `RETIRED_FORWARDING` and has no refusal left to settle. It leaves the
    /// store and is queued for removal from Relaycast in the same save, so
    /// the cleanup pass removes it (and retries until it is gone).
    async fn release_expired_aliases(&self) {
        let now = chrono::Utc::now();
        let due: Vec<(String, String)> = self.store.read(|s| {
            s.registrations
                .iter()
                .flat_map(|r| {
                    r.retired_aliases
                        .iter()
                        .flatten()
                        .filter(|retired| retired.expired(now))
                        .filter(|retired| !s.has_pending_refusal(&retired.alias.agent_id))
                        .map(|retired| (r.name.clone(), retired.alias.name.clone()))
                })
                .collect()
        });
        let mut released = false;
        for (name, alias) in due {
            released |= self.release_expired_alias(&name, &alias).await;
        }
        if released {
            self.sync_agents().await;
            self.hub.invalidated(Listing::Agents);
        }
    }

    /// Under the session's lock and the alias's own delivery lock, so a
    /// delivery to it in flight finishes (and journals any refusal) first;
    /// expiry and refusals are checked again under both. Kept, forwarding,
    /// while no key can remove it from Relaycast.
    /// A gate agent's alias needs no key: it is deleted at relaygate with
    /// its own token once it has left the store.
    async fn release_expired_alias(&self, name: &str, alias: &str) -> bool {
        let Some(registration) = self.store.read(|s| s.registration_named(name).cloned()) else {
            return false;
        };
        let gate = registration.gate.is_some();
        let key = match self.key_for(&registration) {
            Some(key) => Some(key),
            None if gate => None,
            None => return false,
        };
        let lock = self.target_locks.get(&registration.target.key());
        let Ok(_changing) = lock.try_lock() else {
            return false;
        };
        let _delivering = self.agent_locks.get(alias).lock_owned().await;
        let now = chrono::Utc::now();
        let Ok(Some(expired)) = self.store.update_latest(|s| {
            let mut current = s.registration_named(name)?.clone();
            let retired = current.retired_aliases.as_mut()?;
            let at = retired.iter().position(|r| r.alias.name == alias)?;
            let still_due =
                retired[at].expired(now) && !s.has_pending_refusal(&retired[at].alias.agent_id);
            if !still_due {
                return None;
            }
            let expired = retired.remove(at);
            if retired.is_empty() {
                current.retired_aliases = None;
            }
            s.retire_native_read_recipients(&current, &[expired.alias.agent_id.clone()]);
            s.retire_owner_input_recipient(&current.base_url, &expired.alias.agent_id);
            if let Some(key) = key.clone() {
                s.add_pending_cleanup(PendingCleanup {
                    agent_id: None,
                    kind: CleanupKind::Agent,
                    name: alias.to_owned(),
                    base_url: current.base_url.clone(),
                    workspace_key: key,
                });
            }
            s.update(current);
            Some(expired.alias)
        }) else {
            return false;
        };
        let _ = self
            .store
            .remember(|s| s.retire_refusals(&expired.agent_id));
        if gate {
            self.delete_gate_alias(&registration.base_url, &expired)
                .await;
        }
        self.forget_agent(alias);
        self.forget_name_marker(alias);
        true
    }
}
