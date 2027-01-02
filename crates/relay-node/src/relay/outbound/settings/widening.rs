//! Validating requested settings changes and rejecting ones only the person may make.

use super::super::OutboundError;
use crate::relay::contract::agents::SettingsChange;
use crate::relay::daemon::Core;
use crate::relay::settings_registry::{
    person_only, PERSON_ADDS, PERSON_SETS, PERSON_TURNS_ON, PERSON_WIDENS, RECORDS,
};
use serde_json::{Map, Value};

/// The Codex homes, as `settings.get` lists them, and one home's change.
pub(super) const CODEX_HOMES: &str = crate::relay::codex_dirs::SETTING;
pub(super) const CODEX_HOME: &str = crate::relay::codex_dirs::CHOICE_SETTING;

/// Whether a Claude Code folder (`claude_config_dirs`) or a Codex home
/// (`codex_homes`) is added in Settings already, as saved: the list read
/// does not show every one (a deleted folder, one also found another way),
/// and `settings.set` keeps those.
pub(super) fn saved_folder(core: &Core) -> impl Fn(&str, &str) -> bool + '_ {
    let env = |key: &str| core.config.env.get(key).cloned();
    let relay_home = crate::relay::workspace::relay_home(&env, &core.config.home);
    let dirs =
        crate::relay::claude_dirs::ClaudeDirs::from_env(&env, &core.config.home, &relay_home);
    let homes =
        crate::relay::codex_dirs::CodexHomes::from_env(&env, &core.config.home, &relay_home);
    move |key, folder| match key {
        CODEX_HOMES => homes.is_added(folder, &core.config.home),
        _ => dirs.is_added(folder, &core.config.home),
    }
}

/// The list a one-folder change names its folder in.
fn folder_list(key: &str) -> Option<&'static str> {
    match key {
        "claude_config_dir" => Some("claude_config_dirs"),
        CODEX_HOME => Some(CODEX_HOMES),
        _ => None,
    }
}

/// The refusal of the first change in `changes` only the person makes,
/// given the settings now and the folders saved as added: one that widens
/// who can reach or act as them. A value a setting already has widens
/// nothing.
pub(super) fn widening(
    values: &Map<String, Value>,
    saved_folder: &dyn Fn(&str, &str) -> bool,
    changes: &Map<String, Value>,
) -> Option<OutboundError> {
    let (key, _) = changes
        .iter()
        .find(|(key, asked)| widens(values, saved_folder, key, asked))?;
    let rule = person_only(key).unwrap_or_default();
    Some(OutboundError::new(403, "person_only_setting", rule))
}

/// Whether changing `key` to `asked` turns on what only the person turns
/// on, or adds an entry only the person adds.
fn widens(
    values: &Map<String, Value>,
    saved_folder: &dyn Fn(&str, &str) -> bool,
    key: &str,
    asked: &Value,
) -> bool {
    // `true`, or `"on"` for a setting read and written as `"on"`/`"off"`.
    let on = |value: Option<&Value>| {
        matches!(value, Some(Value::Bool(true))) || value.and_then(Value::as_str) == Some("on")
    };
    let now = observed(values, key, asked);
    if PERSON_TURNS_ON.contains(&key) {
        return on(Some(asked)) && !on(now.as_ref());
    }
    if PERSON_SETS.contains(&key) {
        // A value other than the one set now; clearing it widens nothing.
        fn text(value: Option<&Value>) -> &str {
            value
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
        }
        let wanted = text(Some(asked));
        return !wanted.is_empty() && !wanted.eq_ignore_ascii_case(text(now.as_ref()));
    }
    if PERSON_ADDS.contains(&key) {
        return added(values, saved_folder, key, asked);
    }
    if PERSON_WIDENS.contains(&key) {
        return asked
            .as_str()
            .is_some_and(|asked| crate::relay::delegation::Accept::widens(asked, now.as_ref()));
    }
    match key {
        // One folder or Codex home, shared when it was not (or is not
        // watched yet).
        "claude_config_dir" | CODEX_HOME => {
            on(asked.get("shared"))
                && !on(watched(values, key, asked).and_then(|f| f.get("shared")))
        }
        // A harness given full access it did not have.
        "spawn_harnesses" => asked
            .as_object()
            .into_iter()
            .flatten()
            .any(|(id, harness)| {
                let had = values
                    .get(key)
                    .and_then(|harnesses| harnesses.get(id))
                    .and_then(|harness| harness.get("full_access"));
                on(harness.get("full_access")) && !on(had)
            }),
        _ => false,
    }
}

/// The watched folder a one-folder change (`key`) names, as `set_shared`
/// finds it: by its path trimmed, or the folder that path really is.
fn watched<'a>(values: &'a Map<String, Value>, key: &str, asked: &Value) -> Option<&'a Value> {
    let path = std::path::Path::new(asked.get("path")?.as_str()?.trim());
    let real = |path: &std::path::Path| std::fs::canonicalize(path).ok();
    values
        .get(folder_list(key)?)?
        .as_array()?
        .iter()
        .find(|folder| {
            let Some(known) = folder.get("path").and_then(Value::as_str) else {
                return false;
            };
            let known = std::path::Path::new(known);
            known == path || real(known).is_some_and(|known| Some(known) == real(path))
        })
}

/// Whether the list `asked` names an entry `key` does not have now: the
/// folder list by the folders saved as added; a list of names or
/// repositories trimmed and without case, as the trusted senders are saved.
fn added(
    values: &Map<String, Value>,
    saved_folder: &dyn Fn(&str, &str) -> bool,
    key: &str,
    asked: &Value,
) -> bool {
    let now: Vec<&Value> = values
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let has = |entry: &str| match key {
        "claude_config_dirs" | CODEX_HOMES => saved_folder(key, entry),
        _ => now
            .iter()
            .filter_map(|known| known.as_str())
            .any(|known| known.trim().eq_ignore_ascii_case(entry)),
    };
    asked
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .any(|entry| !entry.is_empty() && !has(entry))
}

/// The change as `settings.set` takes it: known settings only, at least one.
pub(super) fn checked(fields: Map<String, Value>) -> Result<Map<String, Value>, OutboundError> {
    if fields.is_empty() {
        return Err(OutboundError::new(
            400,
            "invalid_settings",
            "Name at least one setting to change; GET /settings lists them.",
        ));
    }
    if let Some(record) = fields.keys().find(|key| RECORDS.contains(&key.as_str())) {
        return Err(OutboundError::new(
            400,
            "invalid_settings",
            format!("{record} is a record, not a setting; it cannot be changed."),
        ));
    }
    let change: SettingsChange = serde_json::from_value(Value::Object(fields)).map_err(|e| {
        OutboundError::new(
            400,
            "invalid_settings",
            format!("{e}. GET /settings lists each setting and its type."),
        )
    })?;
    match serde_json::to_value(change) {
        Ok(Value::Object(changes)) => Ok(changes),
        _ => Ok(Map::new()),
    }
}

/// What a requested key changes, as `settings.get` shows it: a command that
/// changes part of another setting reads that part. `None` when nothing
/// observable stands for it.
pub(super) fn observed(values: &Map<String, Value>, key: &str, asked: &Value) -> Option<Value> {
    match key {
        // One folder of `claude_config_dirs` or `codex_homes`, by path.
        // Matched as `set_shared` finds it: trimmed, or by its real path.
        "claude_config_dir" | CODEX_HOME => watched(values, key, asked).cloned(),
        // The first-run default changes direct delivery itself.
        "direct_delivery_default" => values.get("direct_delivery").cloned(),
        _ => values.get(key).cloned(),
    }
}
