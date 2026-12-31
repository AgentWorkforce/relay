//! Renaming: an agent keeps the name it was registered with, and a rename
//! registers the new name as an alias (`store::AgentAlias`).

use super::*;
use crate::relay::contract::agents::Renamed;
use crate::relay::store::RetiredAlias;
use std::sync::PoisonError;

mod markers;

enum RenamePlan {
    Unchanged(Renamed),
    Proceed(Registration, String),
}

/// A bounded native title is presentation metadata, never the agent's objective.
pub(super) fn published_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

/// Persist the latest native title and retry its publication for every alias.
pub(crate) fn update_registered_title(
    store: &mut Store,
    source: &str,
    id: &str,
    title: &str,
) -> bool {
    // A partial discovery has no new title evidence; keep the last known one.
    if title.trim().is_empty() {
        return false;
    }
    let mut names = Vec::new();
    for registration in &mut store.registrations {
        if registration.target.kind.source() == source
            && registration.target.id == id
            && registration.title != title
        {
            registration.title = title.to_owned();
            names.extend(registration.names());
        }
    }
    let changed = !names.is_empty();
    if changed {
        let pending = store.pending_name_markers.get_or_insert_with(Vec::new);
        for name in names {
            if !pending.contains(&name) {
                pending.push(name);
            }
        }
    }
    changed
}

/// An agent's push state across its name and its alias: the alias's when
/// the name's is live but the alias's is not, so a failing alias channel is
/// not shown as receiving.
pub(crate) fn agent_push(
    push: &BTreeMap<String, PushState>,
    registration: &Registration,
) -> Option<PushState> {
    let own = push.get(&registration.name);
    let alias = registration.alias_name().and_then(|alias| push.get(alias));
    match (own, alias) {
        (Some(PushState::Live), Some(alias)) => Some(alias.clone()),
        (Some(own), _) => Some(own.clone()),
        (None, alias) => alias.cloned(),
    }
}

/// The answer for a session already on the relay: the registration as it
/// stands, under its current name. A description does not change it; a
/// new name does (`answer_registered`).
pub(super) fn already_registered(registration: &Registration, machine_prefix: &str) -> Registered {
    Registered {
        address: registration.current_address(machine_prefix),
        name: registration.display_name().to_owned(),
        already_registered: true,
    }
}

/// Whether a roster lists an agent: a renamed session's earlier name only
/// forwards what was sent to it, and its new one is listed instead.
pub(crate) fn is_listed(metadata: &Value) -> bool {
    metadata["renamed_to"].as_str().is_none_or(str::is_empty)
}

impl Core {
    /// Compute after acquiring the name's roster lock and reloading its row.
    pub(crate) fn roster_status(&self, registration: &Registration, name: &str) -> &'static str {
        let present = registration.archived_at.is_none()
            && registration.missing_since.is_none()
            && registration.display_name() == name
            && (registration.spawn.is_none() || self.spawned_live().contains(&registration.target));
        if present {
            "active"
        } else {
            "idle"
        }
    }

    /// Gives the session a new name, its only shown name and sender, as an
    /// alias: a second Relaycast agent delivering into the same session. The
    /// registered name keeps forwarding until the agent leaves the relay; an
    /// alias a rename replaces keeps forwarding for `RETIRED_FORWARDING`, so
    /// a message sent mid-rename or a late reply still arrives. Renaming back
    /// to a name still forwarding takes it up again.
    pub async fn rename(&self, name: &str, raw_new_name: &str) -> Result<Renamed, RpcError> {
        self.rename_checked(name, raw_new_name, None).await
    }

    pub async fn rename_if_current(
        &self,
        expected: &crate::relay::automatic_edit::AutomaticEdit,
        new_name: &str,
    ) -> Result<Renamed, RpcError> {
        self.rename_checked(&expected.registration.name, new_name, Some(expected))
            .await
    }

    fn validate_rename_target(
        &self,
        name: &str,
        raw_new_name: &str,
        expected: Option<&crate::relay::automatic_edit::AutomaticEdit>,
    ) -> Result<RenamePlan, RpcError> {
        let registration = self
            .store
            .read(|store| store.registration_answering(name).cloned())
            .ok_or_else(|| not_registered(name))?;
        if expected.is_some_and(|expected| !expected.current(self)) {
            return Err(busy());
        }
        if registration.spawn.is_some() {
            return Err(RpcError::new(
                ErrorKind::Refused,
                "An agent Agent Relay spawned keeps the name it was spawned with.",
            ));
        }
        let new_name = normalize_name(raw_new_name).ok_or_else(name_rules)?;
        if new_name == registration.display_name() {
            // The address of the name asked for: the alias's own when it is one.
            let address = registration.current_address(&self.machine_prefix);
            return Ok(RenamePlan::Unchanged(Renamed {
                address,
                name: new_name,
                released: None,
            }));
        }
        if self
            .store
            .read(|s| s.name_holder(&new_name, &registration.target).is_some())
        {
            return Err(RpcError::new(
                ErrorKind::Conflict,
                format!("@{new_name} is already used by another session here. Turn that one off first, or choose another name."),
            ));
        }
        Ok(RenamePlan::Proceed(registration, new_name))
    }

    async fn acquire_rename_alias(
        &self,
        registration: &Registration,
        new_name: &str,
        gate: bool,
        key: &Secret,
    ) -> Result<(Option<AgentAlias>, bool), RpcError> {
        let retired = registration.retired().find(|a| a.name == new_name).cloned();
        let fresh = retired.is_none() && new_name != registration.name;
        if !fresh {
            return Ok((retired, false));
        }
        self.claim_name(new_name)?;
        let result = if gate {
            self.enrol_gate_alias(registration, new_name).await
        } else {
            self.register_alias(registration, new_name, key).await
        };
        self.release_name(new_name);
        Ok((Some(result?), true))
    }

    async fn undo_rename_alias(
        &self,
        base_url: &str,
        key: &Secret,
        gate: bool,
        alias: &AgentAlias,
    ) {
        if gate {
            self.undo_gate_enrolment(base_url, &alias.token, &alias.name, &alias.agent_id)
                .await;
        } else {
            self.delete_or_retry(base_url, key, &alias.name).await;
        }
    }

    async fn rename_checked(
        &self,
        name: &str,
        raw_new_name: &str,
        expected: Option<&crate::relay::automatic_edit::AutomaticEdit>,
    ) -> Result<Renamed, RpcError> {
        let (snapshot, new_name) =
            match self.validate_rename_target(name, raw_new_name, expected)? {
                RenamePlan::Unchanged(renamed) => return Ok(renamed),
                RenamePlan::Proceed(registration, new_name) => (registration, new_name),
            };
        let lock = self.target_locks.get(&snapshot.target.key());
        let Ok(_changing) = lock.try_lock() else {
            return Err(busy());
        };
        // Another change may have finished between the read and the lock.
        let registration = self.registration_named(&snapshot.name)?;
        if registration != snapshot {
            return Err(busy());
        }
        // A gate agent has no workspace key: its alias enrols at relaygate
        // as an agent of its own, and is undone with its own token.
        let gate = registration.gate.is_some();
        let key = if gate {
            Secret::default()
        } else {
            self.key_for(&registration)
                .ok_or_else(|| key_gone(&registration.name))?
        };
        let (alias, fresh) = self
            .acquire_rename_alias(&registration, &new_name, gate, &key)
            .await?;
        if expected.is_some_and(|expected| !expected.current(self)) {
            if let Some(alias) = alias.as_ref().filter(|_| fresh) {
                self.undo_rename_alias(&registration.base_url, &key, gate, alias)
                    .await;
            }
            return Err(busy());
        }
        if let Err(error) = self.save_alias(&registration, alias.as_ref()) {
            if let Some(alias) = alias.as_ref().filter(|_| fresh) {
                self.undo_rename_alias(&registration.base_url, &key, gate, alias)
                    .await;
            }
            return Err(error);
        }
        if let Some(alias) = alias.as_ref().filter(|_| gate) {
            // Renewed from now on like any gate agent.
            self.forget_gate_renewal(&alias.name);
        }
        let current = self.registration_named(&registration.name)?;
        self.publish_names(&current, &key).await;
        let released = registration.alias_name().map(str::to_owned);
        self.sync_agents().await;
        self.hub.invalidated(Listing::Agents);
        let message = format!(
            "@{} is now @{}. Messages already sent to @{} still arrive.",
            registration.display_name(),
            current.display_name(),
            registration.display_name()
        );
        self.hub.activity(Level::Info, message);
        let address = current.current_address(&self.machine_prefix);
        Ok(Renamed {
            address,
            name: new_name,
            released,
        })
    }

    /// Forgets what delivery holds for an agent that left the relay, under
    /// its name and its alias alike.
    pub(super) fn forget_agent_and_alias(&self, registration: &Registration) {
        for name in registration.names() {
            self.forget_agent(&name);
        }
    }

    /// Drops an alias Relaycast has removed from the agent `name`, so a later
    /// failure removing the agent itself never leaves a stale alias.
    pub(super) fn forget_removed_alias(&self, name: &str, alias: &str) {
        let _ = self.store.update_latest(|store| {
            let Some(mut current) = store.registration_named(name).cloned() else {
                return;
            };
            let removed: Vec<_> = current
                .alias
                .iter()
                .chain(current.retired())
                .filter(|record| record.name == alias)
                .map(|record| record.agent_id.clone())
                .collect();
            store.retire_native_read_recipients(&current, &removed);
            for id in &removed {
                store.retire_owner_input_recipient(&current.base_url, id);
            }
            if current.alias_name() == Some(alias) {
                current.alias = None;
            }
            if let Some(retired) = current.retired_aliases.as_mut() {
                retired.retain(|r| r.alias.name != alias);
            }
            if current.retired_aliases.as_ref().is_some_and(Vec::is_empty) {
                current.retired_aliases = None;
            }
            store.update(current);
        });
    }

    /// Registers `alias` on Relaycast as an agent of its own for the
    /// session `registration` stands for.
    async fn register_alias(
        &self,
        registration: &Registration,
        alias: &str,
        key: &Secret,
    ) -> Result<AgentAlias, RpcError> {
        let base = &registration.base_url;
        let workspace = self.relaycast_scope(base, key);
        // An alias sends for this registration. A later sign-in does not
        // establish ownership of the session or any new name it uses.
        let owner = self.registered_owner(registration);
        let mut metadata = self.metadata(
            &registration.target,
            &registration.title,
            None,
            owner.as_ref(),
        );
        metadata.insert("alias_of".into(), json!(registration.name));
        let prefix = registration
            .machine_prefix
            .clone()
            .unwrap_or_else(|| self.machine_prefix.clone());
        let result = client::register_agent(base, key, alias, &prefix, metadata).await;
        self.observe_relaycast_write_result(&workspace, &result);
        let agent = result.map_err(|error| {
            if is_name_taken(&error) {
                RpcError::new(
                    ErrorKind::Conflict,
                    format!("@{alias} is already taken in this workspace. Choose another name."),
                )
            } else {
                relaycast_error(
                    &error,
                    format!("Could not register @{alias} on Agent Relay."),
                )
            }
        })?;
        Ok(AgentAlias {
            owner_input_generation: None,
            name: agent.name,
            agent_id: agent.id,
            token: agent.token,
            registered_at: iso8601_now(),
            gate: None,
        })
    }

    /// Releases an alias the store no longer holds. It retires first, so
    /// its push channel stays open while what it was sent is delivered,
    /// then leaves Relaycast (retried until it is gone).
    /// The answer for a session already on the relay. A name it asks for
    /// that is not its current one replaces it, as a rename does: one name
    /// per session. The session's lock is released for the rename.
    pub(super) async fn answer_registered(
        &self,
        existing: Registration,
        raw_name: Option<&str>,
        changing: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<Registered, RpcError> {
        let asked = raw_name
            .and_then(normalize_name)
            .filter(|name| name != existing.display_name());
        let Some(asked) = asked else {
            return Ok(already_registered(&existing, &self.machine_prefix));
        };
        drop(changing);
        let renamed = self.rename(&existing.name, &asked).await?;
        Ok(Registered {
            name: renamed.name,
            address: renamed.address,
            already_registered: true,
        })
    }

    /// Saves `alias` as the session's name. The alias it replaces is kept,
    /// forwarding for `RETIRED_FORWARDING`, in the same save; one taken up
    /// again leaves that list.
    fn save_alias(
        &self,
        registration: &Registration,
        alias: Option<&AgentAlias>,
    ) -> Result<(), RpcError> {
        let saved = self.store.update(|store| {
            let Some(mut current) = store.registration_named(&registration.name).cloned() else {
                return false;
            };
            if current.agent_id != registration.agent_id {
                return false;
            }
            let taken_up = alias.map(|a| a.name.as_str());
            let mut retired = current.retired_aliases.take().unwrap_or_default();
            retired.retain(|r| Some(r.alias.name.as_str()) != taken_up);
            if let Some(replaced) = current.alias.take() {
                retired.push(RetiredAlias {
                    alias: replaced,
                    retired_at: iso8601_now(),
                });
            }
            current.retired_aliases = (!retired.is_empty()).then_some(retired);
            current.alias = alias.cloned();
            store.update(current);
            true
        });
        match saved {
            Ok(true) => Ok(()),
            Ok(false) => Err(not_registered(&registration.name)),
            Err(error) => Err(RpcError::store(&error)),
        }
    }

    fn retiring(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, (Registration, Secret)>> {
        self.retiring.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds `name` for a pending removal, as `claim_name` does, unless it is
    /// an alias still draining: that one is removed once it is done.
    pub(super) fn claim_cleanup_name(&self, name: &str) -> bool {
        !self.retiring().contains_key(name) && self.claim_name(name).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aliased() -> Registration {
        let mut registration: Registration = serde_json::from_value(json!({
            "name": "original", "agentID": "a1",
            "target": {"kind": "codex", "id": "01a0c221-6806-7210-af25-97e104b15049"},
            "baseURL": "https://cast.example", "registeredAt": "2026-10-14T00:00:00Z",
        }))
        .unwrap();
        registration.alias = Some(AgentAlias {
            owner_input_generation: None,
            name: "nickname".into(),
            agent_id: "a2".into(),
            token: Secret::new("at_alias"),
            registered_at: "2026-10-14T00:00:00Z".into(),
            gate: None,
        });
        registration
    }

    #[test]
    fn an_alias_follows_its_session_presence_and_shows_its_channel() {
        let mut store = Store::default();
        store.registrations.push(aliased());
        assert_eq!(present_registration_names(&store), ["nickname"]);
        let waiting = PushState::Waiting { retry_in_ms: 1_000 };
        let push = BTreeMap::from([
            ("original".to_string(), PushState::Live),
            ("nickname".to_string(), waiting.clone()),
        ]);
        assert_eq!(agent_push(&push, &aliased()), Some(waiting));
        let push = BTreeMap::from([("original".to_string(), PushState::Live)]);
        assert_eq!(agent_push(&push, &aliased()), Some(PushState::Live));
    }
}

#[cfg(test)]
mod title_tests {
    use super::*;

    fn registration(name: &str, kind: &str, id: &str) -> Registration {
        serde_json::from_value(json!({
            "name": name, "agentID": name, "target": {"kind": kind, "id": id},
            "title": "Old title", "baseURL": "https://cast.example", "registeredAt": "2026-10-24T00:00:00Z"
        })).unwrap()
    }

    #[test]
    fn native_title_changes_queue_only_the_matching_provider_and_session() {
        let mut store = Store::default();
        store.registrations = vec![
            registration("current", "codex", "same"),
            registration("other", "claude-terminal", "same"),
        ];
        update_registered_title(&mut store, "codex", "same", "Fix delivery");
        assert_eq!(store.registrations[0].title, "Fix delivery");
        assert_eq!(store.registrations[1].title, "Old title");
        assert_eq!(
            store.pending_name_markers.as_deref(),
            Some(["current".to_owned()].as_slice())
        );
        update_registered_title(&mut store, "codex", "same", "Fix delivery");
        assert_eq!(store.pending_name_markers.as_ref().unwrap().len(), 1);
        update_registered_title(&mut store, "codex", "same", "  ");
        assert_eq!(store.registrations[0].title, "Fix delivery");
        assert!(store
            .registrations
            .iter()
            .all(|r| r.missing_since.is_none()));
    }

    #[test]
    fn published_titles_are_bounded_single_line_metadata() {
        assert_eq!(published_title("  Fix\n  delivery \t"), "Fix delivery");
        assert_eq!(published_title(&"é".repeat(210)).chars().count(), 200);
    }
}
