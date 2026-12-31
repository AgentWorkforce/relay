//! Rolling back tool settings when part of a batch is refused.

use super::widening::{CODEX_HOME, CODEX_HOMES};
use super::{differences, store_key};
use crate::relay::contract::agents::AgentSettingsChange;
use crate::relay::daemon::Core;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// Whether turning a tool setting on (or adding to it) widens something a
/// refused batch's put-back must not widen again: data leaving this
/// computer, consent, sharing, or who can reach or act in the person's
/// sessions. Every setting a change takes that is not the store's (store
/// settings are written last and never put back) is listed here; a test
/// fails for one that is not, and an unlisted one counts as widening.
pub(super) const PUT_BACK: [(&str, Widens); 25] = [
    // Sharing and data leaving this computer.
    ("analytics_enabled", Widens::Yes),
    (crate::relay::claude_dirs::CLOUD_SETTING, Widens::Yes),
    ("claude_config_dirs", Widens::Yes),
    ("claude_config_dir", Widens::Yes),
    (CODEX_HOMES, Widens::Yes),
    (CODEX_HOME, Widens::Yes),
    // Routes into the person's sessions and tools (reach).
    ("direct_delivery", Widens::Yes),
    ("direct_delivery_default", Widens::Yes),
    ("antigravity_direct_delivery", Widens::Yes),
    ("cursor_direct_delivery", Widens::Yes),
    ("devin_direct_delivery", Widens::Yes),
    ("claude_session_hook", Widens::Yes),
    ("codex_stop_hook", Widens::Yes),
    ("hermes_agent", Widens::Yes),
    ("openclaw_gateway", Widens::Yes),
    ("opencode_plugin", Widens::Yes),
    ("pi_extension", Widens::Yes),
    (crate::relay::repositories::SETTING, Widens::Yes),
    // Who may act as or like the person (access).
    ("contractor_access", Widens::Yes),
    ("grok_leader", Widens::Yes),
    (crate::relay::trusted::SETTING, Widens::Yes),
    (crate::relay::trusted::MEMBERS_SETTING, Widens::Yes),
    // Which shared login a spawn naming none starts on; it leaves nothing.
    ("spawn_account_most_usage_claude", Widens::No),
    ("spawn_account_most_usage_codex", Widens::No),
    // How long session history is kept here; it leaves nothing.
    (
        crate::relay::contract::agents::history_retention::SETTING,
        Widens::No,
    ),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Widens {
    Yes,
    No,
}

pub(super) fn widens_on_put_back(key: &str) -> bool {
    PUT_BACK
        .iter()
        .find(|(known, _)| *known == key)
        .is_none_or(|(_, widens)| *widens == Widens::Yes)
}

/// Whether `value`, as a put-back would write it, turns nothing on: off,
/// `"off"`, or a folder's choice unshared. A list or anything else may add
/// entries back, so it is not.
fn narrow_value(value: &Value) -> bool {
    matches!(value, Value::Bool(false))
        || value.as_str() == Some("off")
        || value.get("shared") == Some(&Value::Bool(false))
}

/// Undoes the writes a refused batch made before failing, without ever
/// re-widening a setting or overwriting another writer's newer value.
pub(super) fn restore_failed_batch(
    core: &Core,
    before: &Map<String, Value>,
    tools: &Map<String, Value>,
    changes: &Map<String, Value>,
    saved_before: &[(
        Arc<dyn crate::relay::agents::SettingsExtension>,
        Map<String, Value>,
    )],
    by: &str,
    at: &str,
) -> Option<String> {
    // Saved state is put back from the record as it is now, undoing
    // only this batch's own writes and never sharing or re-adding a
    // folder, not rebuilt from what `settings.get` showed.
    let mut failures = Vec::new();
    for (extension, saved) in saved_before {
        if extension.saved() != *saved {
            if let Err(error) = extension.restore_saved(saved) {
                failures.push(error);
            }
        }
    }
    let covered = |key: &str| {
        saved_before
            .iter()
            .any(|(_, saved)| saved.contains_key(key))
    };
    let applied: Vec<AgentSettingsChange> = differences(before, &core.settings(), tools, by, at)
        .into_iter()
        .filter(|change| !covered(&change.key))
        .collect();
    // Only what still holds what this batch wrote is put back: another
    // writer's value since is theirs, and stays.
    let restore = still_written(restoring(before, &applied), &core.settings(), changes);
    if !restore.is_empty() {
        if let Err(error) = core.set_settings(&restore) {
            failures.push(error.message);
        }
    }
    (!failures.is_empty()).then(|| failures.join(" "))
}

/// The part of `restore` whose setting still holds, in `now`, the value
/// `changes` (this batch) wrote: a setting another writer changed since
/// keeps that writer's value. Read under the batch's `writing()` lock,
/// right before the put-back is written. A setting whose written value
/// cannot be told is left as it is.
fn still_written(
    restore: Map<String, Value>,
    now: &Map<String, Value>,
    changes: &Map<String, Value>,
) -> Map<String, Value> {
    restore
        .into_iter()
        .filter(|(key, _)| {
            let (asked_key, now_key) = match key.as_str() {
                "direct_delivery" if !changes.contains_key("direct_delivery") => {
                    ("direct_delivery_default", "direct_delivery")
                }
                key => (key, key),
            };
            let Some(asked) = changes.get(asked_key) else {
                return false;
            };
            match key.as_str() {
                "claude_config_dir" | CODEX_HOME => {
                    let list = match key.as_str() {
                        CODEX_HOME => CODEX_HOMES,
                        _ => "claude_config_dirs",
                    };
                    let path = asked["path"].as_str().map(str::trim);
                    now.get(list)
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .find(|folder| folder["path"].as_str() == path)
                        .is_some_and(|folder| folder["shared"] == asked["shared"])
                }
                _ => now.get(now_key) == Some(asked),
            }
        })
        .collect()
}

/// The change that puts back each applied setting, in the shape a change
/// takes: the folder list as the added folders' paths, one folder by its
/// path and sharing, the first-run default as direct delivery itself. A
/// setting that widens ([`PUT_BACK`]) is put back only when that turns
/// nothing on, so the batch's own narrowing, and another process's since,
/// stays and is named as staying changed; every other setting is put back
/// as it was.
pub(super) fn restoring(
    before: &Map<String, Value>,
    applied: &[AgentSettingsChange],
) -> Map<String, Value> {
    let mut restore = Map::new();
    for change in applied {
        let key = change.key.as_str();
        let entry = match key {
            "claude_config_dirs" | CODEX_HOMES => before.get(key).map(|folders| {
                let added: Vec<Value> = folders
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|folder| folder["origin"] == "added")
                    .filter_map(|folder| folder.get("path").cloned())
                    .collect();
                (key, Value::Array(added))
            }),
            "claude_config_dir" | CODEX_HOME => change
                .from
                .as_deref()
                .and_then(|from| serde_json::from_str::<Value>(from).ok())
                .map(|folder| {
                    let back = json!({"path": folder["path"], "shared": folder["shared"]});
                    (key, back)
                }),
            "direct_delivery_default" => before
                .get("direct_delivery")
                .map(|value| ("direct_delivery", value.clone())),
            _ => before.get(key).map(|value| (key, value.clone())),
        };
        if let Some((key, value)) = entry {
            if widens_on_put_back(key) && !narrow_value(&value) {
                continue;
            }
            restore.insert(key.to_string(), value);
        }
    }
    restore
}

/// The person's recorded choices (`integration_defaults_applied`) after a
/// refused batch: as they were before it, the put-back's own writes
/// included, since a change that did not stand is no choice and the default
/// pass may still turn the tool on; plus each tool setting that stays
/// changed because it could not be put back, so the default pass never
/// undoes it. A command stands for the setting it changes.
pub(super) fn keep_choices(
    core: &Core,
    chosen: Option<Vec<String>>,
    changed: &[AgentSettingsChange],
) {
    let mut kept = chosen;
    for change in changed.iter().filter(|change| !store_key(&change.key)) {
        let key = match change.key.as_str() {
            "direct_delivery_default" => "direct_delivery",
            key => key,
        };
        let list = kept.get_or_insert_with(Vec::new);
        if !list.iter().any(|known| known == key) {
            list.push(key.to_string());
        }
    }
    let saved = core
        .store
        .update(|store| store.integration_defaults_applied = kept);
    if let Err(error) = saved {
        core.hub.activity(
            crate::relay::state::Level::Warning,
            format!("Could not put back a refused settings change's choices: {error}"),
        );
    }
}
