//! Store-backed and extension settings validation and persistence.

use super::*;

/// Whether the store keeps the setting `key` (spawning's among them); the
/// rest belong to settings extensions.
fn store_setting(key: &str) -> bool {
    crate::relay::store_settings::STORE_SETTINGS.contains(&key)
        || crate::relay::spawn::settings::KEYS.contains(&key)
        || crate::relay::question::settings::KEYS.contains(&key)
}

/// The settings that are lists or values, not true or false: their owners
/// check them.
fn checked_by_owner(key: &str) -> bool {
    is_list_setting(key)
        || crate::relay::spawn::CONFIGURED_KEYS.contains(&key)
        || crate::relay::question::settings::KEYS.contains(&key)
        || key == crate::relay::repositories::SETTING
        || key == crate::relay::delegation::SETTING
}

/// Settings whose value is a list (or, for session history, a number of
/// days) its owner checks and saves as given, never an on/off choice a
/// default pass could reverse.
fn is_list_setting(key: &str) -> bool {
    claude_dirs::is_folder_setting(key)
        || crate::relay::codex_dirs::is_home_setting(key)
        || trusted::is_list_key(key)
        || key == retention::SETTING
}

/// The `auto_join_repositories` list a change gives, as it is saved.
fn repositories_change(value: &Value) -> Result<Vec<String>, RpcError> {
    let entries: Vec<String> = serde_json::from_value(value.clone()).map_err(|_| {
        RpcError::invalid_params(format!(
            "{} must be a list of owner/name or owner/* entries.",
            crate::relay::repositories::SETTING
        ))
    })?;
    crate::relay::repositories::list(&entries).map_err(RpcError::invalid_params)
}

impl Core {
    /// Whether sessions may put themselves on the relay through the
    /// relay-send socket.
    pub fn allows_self_registration(&self) -> bool {
        self.store.read(Store::allows_self_registration)
    }

    /// Every setting: the store's and the extensions'.
    pub fn settings(&self) -> Map<String, Value> {
        let mut settings = self.store_settings();
        settings.extend(self.spawn_setting_values());
        // Not available on a gate-only install (`leaders::GATE_ONLY`):
        // absent, so `GET /settings` lists it unavailable and says why.
        if self.leader_approvals_unavailable().is_some() {
            settings.remove(crate::relay::leaders::SETTING);
        }
        // Likewise approvals from owners' delegates (`delegation::GATE_ONLY`).
        if self.delegation_unavailable().is_some() {
            settings.remove(crate::relay::delegation::SETTING);
            settings.remove(crate::relay::delegation::SPAWN_SETTING);
        }
        // Likewise naming the spawn node (`spawn::settings::NODE_NAME_GATE_ONLY`).
        if self.node_name_unavailable().is_some() {
            settings.remove(crate::relay::spawn::settings::NODE_NAME);
        }
        settings.extend(self.store.read(crate::relay::question::settings::values));
        for extension in &self.plugins.settings {
            settings.extend(extension.get());
        }
        settings.insert("detected_tools".into(), json!(self.detected_tools()));
        settings.insert(
            crate::relay::repositories::SETTING.into(),
            json!(self.auto_join_repositories()),
        );
        if let Some(policy) = self.settings_policy_state(&settings) {
            settings.insert(crate::relay::settings_policy::SETTING.into(), policy);
        }
        // Read only, once the list has been read (`relay::leaders`).
        if let Some(leaders) = self.workspace_leaders_status() {
            settings.insert("workspace_leaders".into(), json!(leaders));
        }
        settings
    }

    /// Applies each given setting; an unknown key, a wrong type or a
    /// setting the organization locked (`settings_policy`) changes nothing.
    pub fn set_settings(
        &self,
        changes: &Map<String, Value>,
    ) -> Result<Map<String, Value>, RpcError> {
        if let Some(refused) = self.settings_policy_refusal(&self.settings(), changes) {
            return Err(refused);
        }
        self.write_settings(changes)
    }

    fn is_write_only_setting(&self, key: &str) -> bool {
        self.plugins
            .settings
            .iter()
            .any(|extension| extension.write_only().contains(&key))
    }

    fn check_gate_only_setting_refusal(&self, key: &str, value: &Value) -> Result<bool, RpcError> {
        // Approvals from workspace leaders cannot work on a gate-only
        // install: turning them on is refused, saying why; turning
        // them off is still taken.
        let leader_approvals = key == crate::relay::leaders::SETTING;
        if let Some(reason) = self
            .leader_approvals_unavailable()
            .filter(|_| leader_approvals)
        {
            if value.as_bool() == Some(true) {
                return Err(RpcError::setting_refused(reason.to_string()));
            }
        }
        // Approvals from owners' delegates likewise: only `off` is taken.
        let delegated = key == crate::relay::delegation::SETTING
            || key == crate::relay::delegation::SPAWN_SETTING;
        if let Some(reason) = self.delegation_unavailable().filter(|_| delegated) {
            let off = value.as_str() == Some(crate::relay::delegation::Accept::Off.name())
                || value.as_bool() == Some(false);
            if !off {
                return Err(RpcError::setting_refused(reason.to_string()));
            }
        }
        // Naming the spawn node likewise: only clearing it is taken.
        let node_name = key == crate::relay::spawn::settings::NODE_NAME;
        if let Some(reason) = self.node_name_unavailable().filter(|_| node_name) {
            // A name is refused; clearing it, or a value of the wrong
            // type, takes the usual path.
            if value.as_str().is_some_and(|name| !name.trim().is_empty()) {
                return Err(RpcError::setting_refused(reason.to_string()));
            }
        }
        Ok(leader_approvals || delegated || node_name)
    }

    fn validate_setting_change(
        &self,
        known: &Map<String, Value>,
        key: &str,
        value: &Value,
    ) -> Result<(), RpcError> {
        let gate_only_key = self.check_gate_only_setting_refusal(key, value)?;
        if !known.contains_key(key) && !self.is_write_only_setting(key) && !gate_only_key {
            return Err(RpcError::invalid_params(format!(
                "There is no setting named {key}."
            )));
        }
        // The lists and values among the settings are checked by
        // their owners.
        if !value.is_boolean() && !checked_by_owner(key) {
            return Err(RpcError::invalid_params(format!(
                "{key} must be true or false."
            )));
        }
        if key == crate::relay::repositories::SETTING {
            repositories_change(value)?;
        }
        // A refusal known now refuses the whole batch before anything
        // is saved.
        if let Some(refused) = self
            .plugins
            .settings
            .iter()
            .find_map(|extension| extension.refuse(key, value))
        {
            return Err(RpcError::setting_refused(refused));
        }
        Ok(())
    }

    fn set_extensions_value(&self, key: &str, value: &Value) -> Result<(), RpcError> {
        for extension in &self.plugins.settings {
            if let Some(result) = extension.set(key, value) {
                result.map_err(RpcError::setting_refused)?;
            }
        }
        Ok(())
    }

    fn apply_settings_batch(&self, changes: &Map<String, Value>) -> Result<(), RpcError> {
        for (key, value) in changes {
            if store_setting(key) {
                continue;
            }
            if self.is_write_only_setting(key) || is_list_setting(key) {
                // A one-time default, not a choice to record: once it has
                // written, the tool's own settings name the value, which the
                // default pass already leaves alone. The Claude folders and
                // Codex homes are lists no default pass touches.
                self.set_extensions_value(key, value)?;
                continue;
            }
            // The person's own choice, recorded once the tool has changed, so
            // no default reverses it and a failed change is never kept.
            self.with_integration_choice(
                key,
                || self.set_extensions_value(key, value),
                |e| RpcError::store(&e),
            )?;
        }
        if let Some(value) = changes.get(crate::relay::repositories::SETTING) {
            let list = repositories_change(value)?;
            self.store
                .update(|store| {
                    store.auto_join_repositories = (!list.is_empty()).then_some(list);
                })
                .map_err(|e| RpcError::store(&e))?;
        }
        Ok(())
    }

    /// [`Self::set_settings`] without the organization's locks: how the
    /// organization's own values are written.
    pub(crate) fn write_settings(
        &self,
        changes: &Map<String, Value>,
    ) -> Result<Map<String, Value>, RpcError> {
        let known = self.settings();
        for (key, value) in changes {
            self.validate_setting_change(&known, key, value)?;
        }
        // An extension can still fail after the store settings are saved
        // (its own write, or a check `refuse` cannot make): the store's part
        // of the batch is then put back, so a refused batch changes none of
        // the store's settings. Held from the store's save on:
        // `connect_detected_tools` is saved under the lock the default pass
        // reads it under, so a pass either finishes before an opt-out is
        // answered or sees it.
        let _changing = self
            .integration_settings
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let write = self.save_store_settings(changes)?;
        let applied = self.apply_settings_batch(changes);
        if let (Err(_), Some(write)) = (&applied, &write) {
            if let Err(restore) = self.restore_store_settings(changes, write) {
                crate::relay::diagnostics::write(format_args!(
                    "relay: settings.set could not put back the store settings: {}",
                    restore.message
                ));
            }
        }
        applied?;
        // Whether a shared Codex home can host an agent decides whether the
        // spawn node offers Codex (`Spawner::offered`): it is checked again.
        if changes
            .keys()
            .any(|key| crate::relay::codex_dirs::is_home_setting(key))
        {
            self.sync_spawn_node_soon();
        }
        Ok(self.settings())
    }
}
