//! Projects the hook state into Settings and serializes changes with refresh.

use super::*;
use serde_json::Map;

impl crate::relay::agents::SettingsExtension for CodexStopHookSettings {
    fn get(&self) -> Map<String, Value> {
        let mut values = Map::new();
        // A pending probe must not make a physical/logical On look already Off
        // to policy planning, even if the first trust attempt failed.
        let pending_choice = self
            .discovery_pending()
            .then(|| self.desired().load())
            .flatten();
        let pending_on = self.discovery_pending() && pending_choice != Some(false);
        if self.applies() {
            // Preserve the saved/enabled choice during discovery. Runtime
            // readiness remains the inbox's own state, not this preference.
            let working =
                self.inbox.is_ready() || !self.checked.load(Ordering::SeqCst) || pending_on;
            let enabled = pending_choice.unwrap_or_else(|| self.hook_enabled());
            values.insert(SETTING.into(), Value::Bool(enabled && working));
        } else if self.other_homes_apply() {
            // No default home, but another shared one: the choice, while
            // the hook works in one of them.
            let working =
                self.other_homes_ready() || !self.checked.load(Ordering::SeqCst) || pending_on;
            // Reading settings must not persist a legacy choice while a
            // refresh or an explicit setting change is writing it.
            let wanted = self.desired().load().unwrap_or_else(|| self.hook_enabled());
            values.insert(SETTING.into(), Value::Bool(wanted && working));
        }
        values
    }

    fn set(&self, key: &str, value: &Value) -> Option<Result<(), String>> {
        if key != SETTING {
            return None;
        }
        let Some(enabled) = value.as_bool() else {
            return Some(Err(format!("{SETTING} must be true or false.")));
        };
        let _mutation = self.mutation.lock().unwrap_or_else(|err| err.into_inner());
        // With no default home, only the other shared homes take the hook.
        let here = self.applies() || !self.other_homes_apply();
        let outcome = if !here {
            Ok(())
        } else if enabled {
            self.install()
        } else {
            self.remove()
        };
        // Off is kept even when taking the entries out failed; On only once
        // the hook is in, so a failed install is not retried every tick.
        if !enabled || outcome.is_ok() {
            self.desired().save(enabled);
        }
        self.inbox.set_ready(here && enabled && outcome.is_ok());
        self.checked.store(true, Ordering::SeqCst);
        // Every other shared home follows the choice now in force.
        self.reconcile_other_homes(true);
        Some(outcome)
    }

    /// A hook this build has on that is no longer current for every event
    /// (another build rewrote or took out one copy, or another process
    /// took out every entry) is installed again; one turned off stays off.
    /// Writes and trusts nothing while it is current or off, so it is cheap
    /// enough for every rediscovery tick.
    fn reclaim(&self) {
        if self.discovery_pending() {
            return;
        }
        let Some(_mutation) = self.try_mutation() else {
            return;
        };
        if self.applies() && self.wanted() && !self.current() {
            self.refresh_here();
        }
        // A home shared since gets the hook; one unshared loses it.
        self.reconcile_other_homes(false);
    }

    fn default_on(&self) -> Vec<&'static str> {
        if self.discovery_pending() {
            return Vec::new();
        }
        // A choice already made is not a default to apply. With no default
        // home, a shared other home is where it would go.
        let offered = if self.applies() {
            !self.hook_enabled()
        } else {
            self.other_homes_apply()
        };
        if offered && self.desired().load().is_none() {
            vec![SETTING]
        } else {
            Vec::new()
        }
    }
}
