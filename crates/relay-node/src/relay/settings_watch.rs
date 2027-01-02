//! Settings another part of the core owns, and the ones whose values change
//! on their own, not through `settings.set` (what the connected OpenClaw
//! Gateway can do): their extension is given a way to publish a Settings
//! invalidation, so the apps read `settings.get` again.
use crate::relay::daemon::Core;
use crate::relay::store::{SessionKind, Target};
use serde_json::{Map, Value};
use std::sync::Arc;

/// Settings another part of the core owns (Claude's direct delivery,
/// telemetry), served through `settings.get` and `settings.set`.
pub trait SettingsExtension: Send + Sync + 'static {
    /// This extension's settings and their current values.
    fn get(&self) -> Map<String, Value>;
    /// Sets `key` when it is this extension's: `None` when it is not,
    /// otherwise the outcome, with a message safe to show on failure.
    fn set(&self, key: &str, value: &Value) -> Option<Result<(), String>>;
    /// A refusal of `key` set to `value` that is known before anything is
    /// written: `settings.set` asks every extension first, so a batch it
    /// refuses saves none of its other settings. The message is the one
    /// [`SettingsExtension::set`] would give.
    fn refuse(&self, _key: &str, _value: &Value) -> Option<String> {
        None
    }
    /// The keys of this extension that connect a tool installed on this
    /// computer to the relay and so are on unless the person turns them off.
    /// Each is turned on once (`Core::apply_integration_defaults`).
    fn default_on(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// Keys this extension accepts in `settings.set` but does not report
    /// in `get`, such as a one-time default.
    fn write_only(&self) -> &'static [&'static str] {
        &[]
    }

    /// The saved state behind this extension's list settings, by the
    /// setting keys it stands for, as kept on disk rather than as `get`
    /// shows it, so a refused batch can tell what it changed
    /// ([`SettingsExtension::restore_saved`]). Empty when it keeps none.
    fn saved(&self) -> Map<String, Value> {
        Map::new()
    }

    /// Undoes a refused batch's own changes to the state
    /// [`SettingsExtension::saved`] returned (`saved`), under the
    /// extension's own lock and against what it keeps now, so another
    /// writer's change since is kept; never so that it shares more than it
    /// does now.
    fn restore_saved(&self, _saved: &Map<String, Value>) -> Result<(), String> {
        Ok(())
    }

    /// Gives the extension a way to tell the apps its values changed on
    /// their own (not through `settings.set`): `changed` publishes a
    /// Settings invalidation.
    fn attach(&self, _changed: SettingsChanged) {}

    /// Puts back this build's own hook when another process displaced it,
    /// on setup and on every rediscovery tick. Writes nothing when the
    /// hook is current, the person turned it off, or it belongs to another
    /// build: a build never touches another build's hook.
    fn reclaim(&self) {}

    /// A setup failure that must remain visible to clients connecting after startup.
    fn startup_error(&self) -> Option<String> {
        None
    }

    /// Agent Relay's tools for the person's OpenClaw agents, from the
    /// OpenClaw setting that serves them (`openclaw::relay_tools`).
    fn openclaw_tools(&self) -> Option<Arc<crate::relay::openclaw::relay_tools::RelayTools>> {
        None
    }
}

/// Publishes a Settings invalidation.
pub type SettingsChanged = Arc<dyn Fn() + Send + Sync>;

/// Attaches the plugins that report back to `core`: the account, and every
/// settings extension, given its [`SettingsChanged`].
pub(crate) fn attach_plugins(core: &Arc<Core>) {
    watch_store_errors(core);
    core.plugins.spawner.attach(core);
    // The session directory reads the organization's forced repositories
    // from the core on every check.
    let reader = Arc::downgrade(core);
    core.plugins
        .sessions
        .forced_repositories_from(Arc::new(move || {
            reader
                .upgrade()
                .map(|core| core.forced_repositories())
                .unwrap_or_default()
        }));
    // A waiting message may open Aside only for a chat on the relay, and only
    // while the person allows it on this computer.
    let reader = Arc::downgrade(core);
    core.plugins.sessions.aside_opens_for(Arc::new(move |id| {
        let target = Target::new(SessionKind::Aside, id);
        reader.upgrade().is_some_and(|core| {
            core.store.read(|store| {
                store.opens_aside_to_deliver() && store.registration_for(&target).is_some()
            })
        })
    }));
    let reader = Arc::downgrade(core);
    core.plugins
        .sessions
        .registered_targets_from(Arc::new(move || {
            reader
                .upgrade()
                .map(|core| {
                    core.store.read(|store| {
                        store
                            .registrations
                            .iter()
                            .filter(|registration| registration.archived_at.is_none())
                            .map(|registration| registration.target.clone())
                            .collect()
                    })
                })
                .unwrap_or_default()
        }));
    core.sync_organization_hold();
    core.refresh_mobile_claude_plugin();
    if let Some(account) = &core.plugins.account {
        account.attach(core);
    }
    let watcher = Arc::downgrade(core);
    let changed: SettingsChanged = Arc::new(move || {
        if let Some(core) = watcher.upgrade() {
            core.hub()
                .invalidated(crate::relay::state::Listing::Settings);
        }
    });
    let errors: Vec<_> = core
        .plugins
        .settings
        .iter()
        .filter_map(|s| s.startup_error())
        .collect();
    core.hub().update(|status| {
        status.agents.integration_error = (!errors.is_empty()).then(|| errors.join("\n"));
    });
    for error in errors {
        core.hub()
            .activity(crate::relay::state::Level::Warning, error);
    }
    for extension in &core.plugins.settings {
        extension.attach(changed.clone());
    }
}

/// Keep persistent store errors visible before any settings plugin starts.
fn watch_store_errors(core: &Arc<Core>) {
    core.hub
        .update(|status| status.agents.store_error = core.store.error());
    let watcher = Arc::downgrade(core);
    core.store.watch_errors(move |error| {
        if let Some(core) = watcher.upgrade() {
            core.hub.update(|status| status.agents.store_error = error);
        }
    });
}
