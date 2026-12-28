//! Managed Antigravity App sidecar, alongside the lifecycle hooks. The
//! sidecar calls `agentapi` only to begin an idle turn; hooks deliver text.
use super::AntigravityConfig;
use serde_json::{json, Map, Value};
use std::io;
use std::path::{Path, PathBuf};

const ID: &str = "agent-relay-wake";
const DESCRIPTION: &str = "Wake idle Agent Relay conversations";

fn directory(config: &AntigravityConfig) -> PathBuf {
    config.config_dir.join("sidecars").join(ID)
}

fn definition(config: &AntigravityConfig) -> PathBuf {
    directory(config).join("sidecar.json")
}

fn global(config: &AntigravityConfig) -> PathBuf {
    config.config_dir.join("config.json")
}

fn managed(helper: &Path) -> Value {
    json!({
        "display_name": "Agent Relay",
        "description": DESCRIPTION,
        "command": helper.to_string_lossy(),
        "args": ["antigravity-sidecar"],
        "restart_policy": "always"
    })
}

fn managed_for(config: &AntigravityConfig) -> Value {
    let mut value = managed(&config.helper());
    let args = match config.build() {
        crate::relay::outbound::Build::Production => json!(["antigravity-sidecar"]),
        crate::relay::outbound::Build::Development => json!(["antigravity-sidecar", "--dev"]),
        crate::relay::outbound::Build::Profile(id) => {
            json!(["antigravity-sidecar", format!("--profile={id}")])
        }
    };
    value["args"] = args;
    value
}

fn ours(value: &Value) -> bool {
    value["description"] == DESCRIPTION
        && value["args"][0] == "antigravity-sidecar"
        && value["command"]
            .as_str()
            .is_some_and(|path| Path::new(path).is_absolute())
}

fn object(path: &Path) -> Result<Map<String, Value>, String> {
    snapshot(path).map(|(root, _)| root)
}

fn snapshot(path: &Path) -> Result<(Map<String, Value>, Vec<u8>), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((Map::new(), Vec::new()))
        }
        Err(_) => return Err("Could not read Antigravity sidecar configuration.".into()),
    };
    if !metadata.file_type().is_file() {
        return Err("Antigravity sidecar configuration is not a file.".into());
    }
    let bytes =
        std::fs::read(path).map_err(|_| "Could not read Antigravity sidecar configuration.")?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok((Map::new(), bytes));
    }
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .map(|root| (root, bytes))
        .ok_or_else(|| "Antigravity sidecar configuration is not a JSON object.".into())
}

fn write(path: &Path, value: &Value) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("Missing Antigravity sidecar configuration directory.")?;
    crate::platform::fs::create_private_dir_all(parent)
        .map_err(|_| "Could not open Antigravity sidecar configuration directory.")?;
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|_| "Could not encode Antigravity sidecar configuration.")?;
    crate::platform::fs::write_atomic(path, &bytes)
        .map_err(|_| "Could not save Antigravity sidecar configuration.".into())
}

fn configured(config: &AntigravityConfig) -> Result<bool, String> {
    let path = definition(config);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("Could not read Antigravity sidecar configuration.".into()),
    };
    if !metadata.file_type().is_file() {
        return Err("Antigravity sidecar configuration is not a file.".into());
    }
    let definition: Value = serde_json::from_slice(
        &std::fs::read(&path).map_err(|_| "Could not read Antigravity sidecar configuration.")?,
    )
    .map_err(|_| "Antigravity sidecar configuration is malformed.")?;
    if !ours(&definition) {
        return Err("Another sidecar uses Agent Relay's Antigravity sidecar name.".into());
    }
    Ok(true)
}

/// Install or update our managed sidecar, preserving other sidecars and
/// settings. A conflicting sidecar or malformed global config is left alone.
pub(super) fn enable(config: &AntigravityConfig, force: bool) -> Result<(), String> {
    configured(config)?;
    let path = global(config);
    for _ in 0..3 {
        let (mut root, before) = snapshot(&path)?;
        let sidecars = root
            .entry("sidecars")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or("Antigravity's sidecars setting is not a JSON object.")?;
        if !force
            && sidecars
                .get(ID)
                .and_then(|value| value["enabled"].as_bool())
                == Some(false)
        {
            return Ok(());
        }
        let update_global = sidecars.get(ID) != Some(&json!({"enabled": true}));
        sidecars.insert(ID.into(), json!({"enabled": true}));
        if update_global && snapshot(&path)?.1 != before {
            continue;
        }
        write(&definition(config), &managed_for(config))?;
        if update_global {
            return write(&path, &Value::Object(root));
        }
        return Ok(());
    }
    Err("Antigravity changed its settings while Agent Relay was saving; retry setup.".into())
}

pub(super) fn opted_out(config: &AntigravityConfig) -> Result<bool, String> {
    Ok(object(&global(config))?
        .get("sidecars")
        .and_then(|value| value.get(ID))
        .and_then(|value| value["enabled"].as_bool())
        == Some(false))
}

pub(super) fn active(config: &AntigravityConfig) -> bool {
    let Ok(true) = configured(config) else {
        return false;
    };
    let Ok(bytes) = std::fs::read(definition(config)) else {
        return false;
    };
    if serde_json::from_slice::<Value>(&bytes).ok() != Some(managed_for(config)) {
        return false;
    }
    let Ok(root) = object(&global(config)) else {
        return false;
    };
    root.get("sidecars")
        .and_then(|sidecars| sidecars.get(ID))
        .and_then(|value| value["enabled"].as_bool())
        == Some(true)
}

/// Remove only the Agent Relay sidecar. Other Antigravity configuration is
/// left intact, including sidecars installed by other providers.
pub(super) fn disable(config: &AntigravityConfig) -> Result<(), String> {
    let managed = configured(config)?;
    let path = global(config);
    let mut updated = false;
    for _ in 0..3 {
        let (mut root, before) = snapshot(&path)?;
        let removed = root
            .get_mut("sidecars")
            .and_then(Value::as_object_mut)
            .is_some_and(|sidecars| sidecars.remove(ID).is_some());
        if !removed {
            updated = true;
            break;
        }
        if snapshot(&path)?.1 != before {
            continue;
        }
        write(&path, &Value::Object(root))?;
        updated = true;
        break;
    }
    if !updated {
        return Err(
            "Antigravity changed its settings while Agent Relay was saving; retry setup.".into(),
        );
    }
    if managed {
        std::fs::remove_file(definition(config))
            .map_err(|_| "Could not remove Agent Relay's Antigravity sidecar.")?;
        let _ = std::fs::remove_dir(directory(config));
    }
    Ok(())
}
