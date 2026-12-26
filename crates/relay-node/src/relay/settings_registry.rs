//! Every setting the app's Settings shows, described for agents: the one
//! registry behind the session socket's `GET /settings` and
//! `PATCH /settings` (`outbound::settings`).
//!
//! It is derived from the bridge contract the apps already use to read and
//! change settings (`SettingsValues` for `settings.get`, `SettingsChange`
//! for `settings.set`), so a setting added for the apps is an agent's to
//! read and change too, with its doc comment as its description. Nothing
//! here lists settings by hand except the allowed values a type cannot say.

use crate::relay::contract::agents::{SettingsChange, SettingsValues};
use crate::relay::spawn::wire::Billing;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

/// Held while settings change, by the app (`settings.set`) and by agents
/// (`PATCH /settings`), so an agent's change is recorded with the values
/// just before and after it, and no other writer's.
static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Waits for, then holds, the settings write lock.
pub fn writing() -> std::sync::MutexGuard<'static, ()> {
    WRITING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Keys of `settings.get` that are records, not settings.
pub const RECORDS: [&str; 3] = [
    "agent_changes",
    "detected_tools",
    crate::relay::settings_policy::SETTING,
];

/// Settings only the person turns on, in Settings: each widens who can
/// reach the person's agents or act as the person on this computer (a
/// session put on the relay, a route into a tool's sessions, an agent
/// spawned here or let out of its sandbox), or asks the person for
/// something (Claude Code cloud sessions raise macOS's prompt to read
/// Claude Code's Keychain login; mobile handoff changes where sessions
/// run; mobile continuation permits native owner input; approvals from the
/// spawning agent let it answer its session's permission prompts, and
/// approvals from workspace leaders let them answer those of any session
/// spawned here, as approvals from the owner's delegates let theirs; `connect_detected_tools` turns on the routes into the tools found here).
/// An agent may turn them off. A setting whose
/// value is `"on"`/`"off"` rather than a boolean counts `"on"` as on.
pub const PERSON_TURNS_ON: [&str; 34] = [
    "accept_spawns",
    "allow_self_registration",
    crate::relay::antigravity::DIRECT_DELIVERY_SETTING,
    "auto_activate",
    crate::relay::claude_dirs::CLOUD_SETTING,
    "codex_stop_hook",
    crate::relay::command_code::SETTING,
    "connect_detected_tools",
    "contractor_access",
    "cursor_direct_delivery",
    crate::relay::deepseek::SETTING,
    "devin_direct_delivery",
    "direct_delivery",
    "direct_delivery_default",
    "grok_leader",
    "hermes_agent",
    "mobile_claude_handoff",
    "mobile_native_continuation",
    "openclaw_gateway",
    "opencode_auto_activate",
    "opencode_plugin",
    "pi_auto_activate",
    "pi_extension",
    crate::relay::store_settings::SESSION_SEND_TOKENS,
    "spawn_allow_teammates",
    crate::relay::delegation::SPAWN_SETTING,
    "spawn_full_access_claude",
    "spawn_full_access_codex",
    "spawn_leader_approvals",
    "spawn_native_input",
    "spawn_requester_approvals",
    "spawn_share_usage",
    "teammate_native_input",
    crate::relay::trusted::MEMBERS_SETTING,
];

/// Lists only the person adds to, in Settings, for the same reason: the
/// senders trusted like the person, the repositories spawned agents work
/// in, the Claude Code folders and Codex homes whose sessions are put on
/// the relay. An agent may remove entries.
pub const PERSON_ADDS: [&str; 4] = [
    "claude_config_dirs",
    crate::relay::codex_dirs::SETTING,
    "spawn_repositories",
    crate::relay::trusted::SETTING,
];

/// Settings only the person sets to a value, in Settings: the inbox whose
/// replies are typed into the person's sessions as answers. An agent may
/// clear it. (An agent may turn `question_escalation` itself on and off:
/// with the inbox unset, questions go to the person.)
pub const PERSON_SETS: [&str; 1] = ["question_escalation_inbox"];

/// Settings whose choices run from narrow to wide, of which only the person
/// picks a wider one, in Settings: whose delegates' approvals this computer
/// accepts (`off` < `own_owner` < `code_owners`, `relay::delegation`). An
/// agent may narrow it.
pub const PERSON_WIDENS: [&str; 1] = [crate::relay::delegation::SETTING];

/// Settings with a part only the person turns on: a watched folder's or
/// Codex home's sharing, a spawned harness's full access.
pub const PERSON_TURNS_ON_PART: [(&str, &str); 3] = [
    ("claude_config_dir", "shared"),
    (crate::relay::codex_dirs::CHOICE_SETTING, "shared"),
    ("spawn_harnesses", "full_access"),
];

thread_local! {
    static BY_AGENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `change` as an agent's settings change (`PATCH /settings`), so an
/// extension that saves under a lock of its own can refuse, against what
/// it reads under that lock, a widening only the person may make
/// ([`by_agent`]). The session socket checks first too; this closes the gap
/// where another process sharing the file narrowed it since.
pub fn as_agent<T>(change: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            BY_AGENT.with(|flag| flag.set(self.0));
        }
    }
    let _reset = Reset(BY_AGENT.with(|flag| flag.replace(true)));
    change()
}

/// Whether the settings change running on this thread is an agent's
/// ([`as_agent`]).
pub fn by_agent() -> bool {
    BY_AGENT.with(|flag| flag.get())
}

/// [`person_only`]'s refusal of `key` when an agent is changing it now
/// ([`by_agent`]), else `None`.
pub fn agent_refusal(key: &str) -> Option<String> {
    by_agent().then(|| person_only(key)).flatten()
}

/// What only the person may do to `key`, as `GET /settings` says it and
/// `PATCH /settings` refuses it; `None` when an agent may change it freely.
pub fn person_only(key: &str) -> Option<String> {
    if PERSON_TURNS_ON.contains(&key) {
        return Some(format!(
            "Only the person can turn {key} on, in Agent Relay's Settings. An agent may turn it off."
        ));
    }
    if PERSON_ADDS.contains(&key) {
        return Some(format!(
            "Only the person can add to {key}, in Agent Relay's Settings. An agent may remove entries."
        ));
    }
    if PERSON_SETS.contains(&key) {
        return Some(format!(
            "Only the person can set {key}, in Agent Relay's Settings. An agent may clear it."
        ));
    }
    if PERSON_WIDENS.contains(&key) {
        return Some(format!(
            "Only the person can widen {key}, in Agent Relay's Settings. An agent may narrow it."
        ));
    }
    PERSON_TURNS_ON_PART
        .iter()
        .find(|(setting, _)| *setting == key)
        .map(|(_, part)| {
            format!(
                "Only the person can turn {part} on in {key}, in Agent Relay's Settings. An agent may turn it off."
            )
        })
}

/// Each setting with its key, type, current value, whether an agent may
/// change it now, what it does, what a change takes (`accepts`, the write
/// schema with its definitions inlined, which can differ from the value's
/// shape), what only the person may do to it (`person_only`) and, where a
/// type cannot say, its allowed values. A setting a tool owns is absent
/// until that tool has run here: it is listed with `available: false` and
/// cannot be changed. A setting the organization locked is not writable and
/// says so in `organization`, as does one it defaulted. Keys in alphabetical
/// order.
pub fn describe(values: &Map<String, Value>) -> Vec<Value> {
    let change = schemars::schema_for!(SettingsChange);
    let definitions = change
        .as_object()
        .and_then(|object| object.get("$defs"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let writable = properties(change);
    let readable = properties(schemars::schema_for!(SettingsValues));
    let keys: BTreeSet<&String> = writable.keys().chain(readable.keys()).collect();
    let policy = values.get(crate::relay::settings_policy::SETTING);
    let named = |tier: &str| -> BTreeSet<&str> {
        policy
            .and_then(|policy| policy.get(tier))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    let (locked, defaulted) = (named("locked"), named("defaults"));
    keys.into_iter()
        .filter(|key| !RECORDS.contains(&key.as_str()))
        .map(|key| {
            let written = writable.get(key);
            let schema = written.or(readable.get(key)).cloned().unwrap_or_default();
            let available = values.contains_key(stands_for(key));
            let mut entry = json!({
                "key": key,
                "type": type_name(&schema),
                "value": values.get(key).cloned().unwrap_or(Value::Null),
                "available": available,
                "writable": written.is_some() && available,
                "description": description(written, readable.get(key)),
            });
            if let Some(written) = written {
                entry["accepts"] = inlined(written.clone(), &definitions);
                if let Some(rule) = person_only(key) {
                    entry["person_only"] = json!(rule);
                }
            }
            if !available {
                entry["unavailable"] = json!(unavailable(key));
            }
            if locked.contains(key.as_str()) {
                entry["writable"] = json!(false);
                entry["organization"] = json!(crate::relay::settings_policy::LOCKED);
            } else if defaulted.contains(key.as_str()) {
                entry["organization"] = json!(crate::relay::settings_policy::DEFAULTED);
            }
            if let Some(allowed) = allowed(key) {
                entry["allowed"] = allowed;
            }
            entry
        })
        .collect()
}

/// Why a setting is absent from `settings.get`: on Windows, a setting of a
/// harness whose local tools are Unix-only says so, as its adapter does
/// (`existing_session::platform::unavailable`), since it never appears there;
/// approvals from workspace leaders say they cannot work on a gate-only
/// install (`leaders::GATE_ONLY`), the one place they are absent.
fn unavailable(key: &str) -> String {
    // Absent only where it cannot work: a gate-only install.
    if key == crate::relay::leaders::SETTING {
        return crate::relay::leaders::GATE_ONLY.to_string();
    }
    if key == crate::relay::delegation::SETTING || key == crate::relay::delegation::SPAWN_SETTING {
        return crate::relay::delegation::GATE_ONLY.to_string();
    }
    if key == crate::relay::spawn::settings::NODE_NAME {
        return crate::relay::spawn::settings::NODE_NAME_GATE_ONLY.to_string();
    }
    if key == crate::relay::antigravity::DIRECT_DELIVERY_SETTING
        && !crate::relay::antigravity::proof::SUPPORTED
    {
        return crate::relay::antigravity::proof::UNSUPPORTED.to_string();
    }
    let harness = match key {
        "grok_leader" => Some("Grok"),
        "opencode_plugin" => Some("OpenCode"),
        "pi_extension" => Some("Pi"),
        "openclaw_gateway" | "openclaw_unlimited_version" => Some("OpenClaw"),
        "hermes_agent" => Some("Hermes"),
        "devin_direct_delivery" => Some("Devin"),
        crate::relay::command_code::SETTING => Some(crate::relay::command_code::LABEL),
        crate::relay::deepseek::SETTING => Some(crate::relay::deepseek::LABEL),
        "cursor_direct_delivery" => Some("Cursor CLI"),
        "trusted_relay_senders" => Some("OpenClaw and Hermes"),
        _ => None,
    };
    match harness {
        Some("OpenClaw and Hermes") if cfg!(windows) => {
            "OpenClaw and Hermes are not available on Windows.".to_string()
        }
        Some(label) if cfg!(windows) => {
            crate::relay::existing_session::platform::unavailable(label)
        }
        _ => "Not on this computer now: the tool it configures has not run here.".to_string(),
    }
}

/// The `settings.get` key whose presence says a setting can be changed: a
/// command stands for the setting it changes.
fn stands_for(key: &str) -> &str {
    match key {
        "claude_config_dir" => "claude_config_dirs",
        "codex_home" => "codex_homes",
        "direct_delivery_default" => "direct_delivery",
        _ => key,
    }
}

/// `schema` with each `$ref` to a definition replaced by the definition.
fn inlined(schema: Value, definitions: &Map<String, Value>) -> Value {
    match schema {
        Value::Object(object) => {
            let target = object
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|reference| reference.strip_prefix("#/$defs/"))
                .and_then(|name| definitions.get(name));
            if let Some(definition) = target {
                return inlined(definition.clone(), definitions);
            }
            Value::Object(
                object
                    .into_iter()
                    .map(|(key, value)| (key, inlined(value, definitions)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| inlined(item, definitions))
                .collect(),
        ),
        other => other,
    }
}

/// A schema's properties, by name.
pub(crate) fn properties(schema: schemars::Schema) -> Map<String, Value> {
    schema
        .as_object()
        .and_then(|object| object.get("properties"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// The JSON type a value takes, without `null` (no setting is set to null).
fn type_name(schema: &Value) -> String {
    match schema.get("type") {
        Some(Value::String(name)) => name.clone(),
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .find(|name| *name != "null")
            .unwrap_or("object")
            .to_string(),
        _ => "object".to_string(),
    }
}

/// The change's doc comment, else the value's.
fn description(written: Option<&Value>, read: Option<&Value>) -> String {
    [written, read]
        .into_iter()
        .flatten()
        .find_map(|schema| schema.get("description").and_then(Value::as_str))
        .unwrap_or_default()
        .replace('\n', " ")
}

/// The values a setting allows when its type does not say.
fn allowed(key: &str) -> Option<Value> {
    match key {
        "spawn_billing_codex" | "spawn_billing_claude" => Some(json!(Billing::ALL
            .iter()
            .map(|billing| billing.name())
            .collect::<Vec<_>>())),
        "spawn_max_agents" => Some(json!({
            "minimum": 0,
            "maximum": crate::relay::spawn::lifecycle::MAX_AGENTS_LIMIT,
        })),
        crate::relay::spawn::settings::NODE_NAME => Some(json!({
            "pattern": "^([a-z0-9]+(-[a-z0-9]+)*)?$",
            "maxLength": crate::relay::spawn::settings::MAX_NODE_NAME,
        })),
        "history_retention_days" => Some(json!(
            crate::relay::contract::agents::history_retention::CHOICES
        )),
        crate::relay::question::settings::ESCALATION => Some(json!(["off", "on"])),
        crate::relay::delegation::SETTING => Some(json!(crate::relay::delegation::Accept::ALL
            .iter()
            .map(|accept| accept.name())
            .collect::<Vec<_>>())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn by_key(list: &[Value]) -> Map<String, Value> {
        list.iter()
            .map(|entry| (entry["key"].as_str().unwrap().to_string(), entry.clone()))
            .collect()
    }

    /// Every setting the apps can change or show is in the registry, with
    /// a description: a new setting without a doc comment fails here.
    #[test]
    fn every_app_setting_is_described_for_agents() {
        let readable = properties(schemars::schema_for!(SettingsValues));
        let every: Map<String, Value> = readable.keys().map(|k| (k.clone(), json!(null))).collect();
        let listed = by_key(&describe(&every));
        let change = serde_json::to_value(SettingsChange::default()).unwrap();
        assert!(change.as_object().unwrap().is_empty());
        let mut undescribed = Vec::new();
        for key in properties(schemars::schema_for!(SettingsChange)).keys() {
            let entry = listed.get(key).unwrap_or_else(|| panic!("{key} missing"));
            assert_eq!(entry["writable"], true, "{key}");
            assert!(entry["accepts"].is_object(), "{key}");
            if entry["description"].as_str().unwrap().is_empty() {
                undescribed.push(key.clone());
            }
        }
        assert!(undescribed.is_empty(), "no description: {undescribed:?}");
        for key in properties(schemars::schema_for!(SettingsValues)).keys() {
            assert!(
                listed.contains_key(key) || RECORDS.contains(&key.as_str()),
                "{key} missing"
            );
        }
        assert!(
            !listed.contains_key("agent_changes"),
            "a record, not a setting"
        );
    }

    /// Every setting a change takes is either one whose widening only the
    /// person makes, or one of these, which widen no one's reach: a new
    /// setting fails here until it is put on one side.
    #[test]
    fn every_setting_is_person_only_or_reviewed_for_agents() {
        let agents_may = [
            "analytics_enabled",
            "auto_join_general",
            "auto_join_repositories",
            "claude_session_hook",
            "history_retention_days",
            "question_escalation",
            "show_relay_messages",
            "spawn_billing_claude",
            "spawn_billing_codex",
            "spawn_max_agents",
            "spawn_node_name",
        ];
        let listed = by_key(&describe(&Map::new()));
        for key in properties(schemars::schema_for!(SettingsChange)).keys() {
            let person = listed[key].get("person_only").and_then(Value::as_str);
            assert!(
                person.is_some() != agents_may.contains(&key.as_str()),
                "{key}: person-only, or reviewed as an agent's to widen"
            );
        }
        assert_eq!(
            listed["trusted_relay_senders"]["person_only"],
            "Only the person can add to trusted_relay_senders, in Agent Relay's Settings. An agent may remove entries."
        );
        assert_eq!(
            listed["direct_delivery"]["person_only"],
            "Only the person can turn direct_delivery on, in Agent Relay's Settings. An agent may turn it off."
        );
        assert_eq!(
            listed["spawn_harnesses"]["person_only"],
            "Only the person can turn full_access on in spawn_harnesses, in Agent Relay's Settings. An agent may turn it off."
        );
        // A read-only value is no one's to change.
        assert!(listed["direct_delivery_managed"]
            .get("person_only")
            .is_none());
    }

    #[test]
    fn entries_carry_type_value_and_allowed_values() {
        let mut values = Map::new();
        values.insert("auto_join_general".into(), json!(true));
        values.insert("spawn_max_agents".into(), json!(8));
        let listed = by_key(&describe(&values));
        let general = &listed["auto_join_general"];
        assert_eq!(general["type"], "boolean");
        assert_eq!(general["value"], true);
        assert_eq!(listed["spawn_max_agents"]["type"], "integer");
        assert_eq!(listed["spawn_max_agents"]["allowed"]["maximum"], 32);
        assert_eq!(
            listed["history_retention_days"]["allowed"],
            json!([7, 30, 90, 0])
        );
        assert_eq!(
            listed["spawn_billing_codex"]["allowed"],
            json!(["unspecified", "subscription", "api"])
        );
        assert_eq!(listed["direct_delivery_managed"]["writable"], false);
    }

    /// A tool's setting is absent until the tool has run here: listed, but
    /// not offered as changeable, with the reason.
    #[test]
    fn a_setting_whose_tool_has_not_run_is_listed_unavailable() {
        let listed = by_key(&describe(&Map::new()));
        let grok = &listed["grok_leader"];
        assert_eq!(
            (grok["available"].clone(), grok["writable"].clone()),
            (json!(false), json!(false))
        );
        #[cfg(unix)]
        assert!(grok["unavailable"]
            .as_str()
            .unwrap()
            .contains("has not run"));
        // Grok's tools are Unix-only: on Windows its setting says so.
        #[cfg(windows)]
        assert_eq!(grok["unavailable"], "Grok is not available on Windows.");
        let mut values = Map::new();
        values.insert("grok_leader".into(), json!(false));
        values.insert("claude_config_dirs".into(), json!([]));
        let listed = by_key(&describe(&values));
        assert_eq!(listed["grok_leader"]["writable"], true);
        assert!(listed["grok_leader"].get("unavailable").is_none());
        // A command is available with the setting it changes.
        assert_eq!(listed["claude_config_dir"]["writable"], true);
    }

    /// On Windows each Unix-only harness's setting gives that reason, and a
    /// setting of a tool that runs there keeps the usual one.
    #[cfg(windows)]
    #[test]
    fn a_unix_only_harness_setting_says_it_is_not_available_on_windows() {
        let listed = by_key(&describe(&Map::new()));
        for (key, sentence) in [
            ("opencode_plugin", "OpenCode is not available on Windows."),
            ("openclaw_gateway", "OpenClaw is not available on Windows."),
            ("hermes_agent", "Hermes is not available on Windows."),
            (
                "devin_direct_delivery",
                "Devin is not available on Windows.",
            ),
            (
                "cursor_direct_delivery",
                "Cursor CLI is not available on Windows.",
            ),
            (
                "trusted_relay_senders",
                "OpenClaw and Hermes are not available on Windows.",
            ),
        ] {
            assert_eq!(listed[key]["unavailable"], sentence, "{key}");
        }
        assert!(listed["codex_stop_hook"]["unavailable"]
            .as_str()
            .unwrap()
            .contains("has not run"));
    }

    /// What a change takes is shown where it differs from the value read:
    /// the folder list reads as folders but is changed with paths, and the
    /// one-folder command names its fields.
    #[test]
    fn the_write_shape_is_shown_with_its_fields() {
        let mut values = Map::new();
        values.insert(
            "claude_config_dirs".into(),
            json!([{"path": "/h/.claude", "origin": "default", "shared": true}]),
        );
        let listed = by_key(&describe(&values));
        let folders = &listed["claude_config_dirs"];
        assert!(folders["value"][0].is_object());
        assert_eq!(folders["accepts"]["items"]["type"], "string");
        let folder = &listed["claude_config_dir"]["accepts"];
        assert!(folder.get("$ref").is_none(), "{folder}");
        assert_eq!(folder["properties"]["path"]["type"], "string");
        assert!(folder["properties"].get("shared").is_some(), "{folder}");
        // A boolean's value round-trips into a change unchanged.
        let general = &listed["auto_join_general"];
        assert_eq!(general["accepts"]["type"], "boolean");
    }
}
