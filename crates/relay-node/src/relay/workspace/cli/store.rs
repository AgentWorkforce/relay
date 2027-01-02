//! Reading the CLI's project pin (`workspace-key.json`), route credential
//! store (`relaycast-credentials.json`), and machine store (`workspaces.json`).

use super::{
    origin_binding, NODE_KEY_PREFIX, PROJECT_WORKSPACE_KEY_FILE, RELAYCAST_CREDENTIALS_FILE,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[cfg(test)]
pub(super) const PROJECT_DATA_DIR: &str = ".agentworkforce/relay";
#[cfg(not(test))]
const PROJECT_DATA_DIR: &str = ".agentworkforce/relay";

/// The project pin, as the CLI reads it (`readProjectWorkspaceSession`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ProjectSession {
    pub(super) workspace_key: String,
    pub(super) route: Option<Route>,
    pub(super) relaycast_base_url: Option<String>,
    pub(super) relaycast_cloud_api_url: Option<String>,
    /// The route credential: the one the pin's `relaycastApiKeyRef` names in
    /// `relaycast-credentials.json` when it matches the pin, else a legacy
    /// inline `relaycastApiKey`.
    pub(super) relaycast_api_key: Option<String>,
    /// `controlUrl`: the Control origin that brokers a node-scoped key's
    /// workspace calls. Read for every key, used only for `sh_wk_…`.
    pub(super) control_url: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Canonical,
    Agent37Isolated,
}

impl Route {
    fn parse(value: &str) -> Option<Route> {
        match value {
            "canonical" => Some(Route::Canonical),
            "agent37-isolated" => Some(Route::Agent37Isolated),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Route::Canonical => "canonical",
            Route::Agent37Isolated => "agent37-isolated",
        }
    }
}

/// The active `workspaces.json` entry: its name and key and, beside a
/// node-scoped key, the origins it records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StoreEntry {
    pub(super) name: String,
    pub(super) key: String,
    /// `base_url`: the Relaycast origin. Read only beside a node-scoped key;
    /// a workspace key's origin follows the CLI's origin rule as before.
    pub(super) base_url: Option<String>,
    /// `control_url`: the Control origin brokering a node-scoped key.
    pub(super) control_url: Option<String>,
}

/// `<root>/.agentworkforce/relay`, the root made absolute against the
/// daemon's working directory as the CLI's `path.resolve` would.
pub(super) fn project_data_dir(root: &Path) -> PathBuf {
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    root.join(PROJECT_DATA_DIR)
}

/// The project pin, or `None` when absent or malformed (the CLI falls
/// through to the machine store then).
pub(super) fn read_project_session(data_dir: &Path, relay_home: &Path) -> Option<ProjectSession> {
    let raw = std::fs::read_to_string(data_dir.join(PROJECT_WORKSPACE_KEY_FILE)).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let text = |field: &str| {
        parsed
            .get(field)
            .and_then(|v| v.as_str())
            .and_then(trimmed_str)
    };
    let workspace_key = text("workspaceKey")?;
    let workspace_id = text("workspaceId");
    let route = parsed
        .get("relaycastRoute")
        .and_then(|v| v.as_str())
        .and_then(Route::parse);
    let relaycast_base_url = text("relaycastBaseUrl");
    let api_key_ref = text("relaycastApiKeyRef");
    let relaycast_api_key = match api_key_ref {
        Some(reference) => {
            let expected = match (&workspace_id, route, &relaycast_base_url) {
                (Some(id), Some(route), Some(base_url)) => {
                    Some(credential_ref(data_dir, id, route.as_str(), base_url))
                }
                _ => None,
            };
            if expected.as_deref() == Some(reference.as_str()) {
                read_route_credential(
                    relay_home,
                    &reference,
                    workspace_id.as_deref()?,
                    route?,
                    relaycast_base_url.as_deref()?,
                )
            } else {
                None
            }
        }
        None => text("relaycastApiKey"),
    };
    Some(ProjectSession {
        workspace_key,
        route,
        relaycast_base_url,
        relaycast_cloud_api_url: text("relaycastCloudApiUrl"),
        relaycast_api_key,
        control_url: text("controlUrl"),
    })
}

/// A route credential from `relaycast-credentials.json`, only when it
/// records the same workspace, route and server as the pin.
fn read_route_credential(
    relay_home: &Path,
    reference: &str,
    workspace_id: &str,
    route: Route,
    base_url: &str,
) -> Option<String> {
    let raw = std::fs::read_to_string(relay_home.join(RELAYCAST_CREDENTIALS_FILE)).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let entry = parsed.get("credentials")?.get(reference)?;
    let field = |name: &str| entry.get(name).and_then(|v| v.as_str());
    (field("workspaceId") == Some(workspace_id)
        && field("route") == Some(route.as_str())
        && field("baseUrl") == Some(base_url))
    .then(|| field("apiKey").map(str::to_string))
    .flatten()
}

/// `relaycastCredentialRef`: SHA-256 hex of the canonical project data
/// directory, the workspace id, the route and the server's origin, joined
/// by NULs.
pub(super) fn credential_ref(
    data_dir: &Path,
    workspace_id: &str,
    route: &str,
    base_url: &str,
) -> String {
    let trimmed = base_url.trim();
    let endpoint = origin_binding::origin_of(trimmed).unwrap_or_else(|| trimmed.to_string());
    let mut hasher = Sha256::new();
    hasher.update(canonical_data_dir(data_dir).as_bytes());
    hasher.update([0]);
    hasher.update(workspace_id.as_bytes());
    hasher.update([0]);
    hasher.update(route.as_bytes());
    hasher.update([0]);
    hasher.update(endpoint.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The data directory resolved through symlinks (its missing tail kept),
/// case-folded on Windows, as the CLI's `canonicalProjectDataDir`.
pub(super) fn canonical_data_dir(data_dir: &Path) -> String {
    let resolved = std::path::absolute(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let mut current = resolved.clone();
    let mut missing = Vec::new();
    let canonical = loop {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                break missing
                    .iter()
                    .rev()
                    .fold(real, |path, part| path.join(part))
            }
            Err(_) => match (current.parent(), current.file_name()) {
                (Some(parent), Some(name)) => {
                    missing.push(name.to_os_string());
                    current = parent.to_path_buf();
                }
                _ => break resolved,
            },
        }
    };
    let text = canonical.to_string_lossy().into_owned();
    if cfg!(windows) {
        without_verbatim_prefix(&text).to_lowercase()
    } else {
        text
    }
}

/// A Windows path as Node's `fs.realpathSync.native` prints it: libuv strips
/// the `\\?\` verbatim prefix `GetFinalPathNameByHandle` (and so
/// `std::fs::canonicalize`) returns, and turns `\\?\UNC\server\share` back
/// into `\\server\share`. Any other verbatim form (a volume GUID) is kept.
pub(super) fn without_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    match path.strip_prefix(r"\\?\") {
        Some(rest) if is_drive_path(rest) => rest.to_string(),
        _ => path.to_string(),
    }
}

/// `C:` or `C:\…`.
pub(super) fn is_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\')
}

/// The active store entry's name and key. A missing file selects nothing;
/// one that cannot be read or parsed is an error, as in the CLI.
///
/// The CLI (`readWorkspaceStore` then `resolveActiveWorkspaceSelection`)
/// throws on a top-level `null` and on an `active` or entry `key` that is
/// present but not a string, so those fail closed here too. A `null` or
/// missing `workspaces` is `{}` there (`parsed.workspaces ?? {}`), so it
/// selects nothing, as does an entry that is not an object.
pub(super) fn read_active_store_key(file: &Path) -> Result<Option<StoreEntry>, String> {
    let raw = match std::fs::read_to_string(file) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(format!(
                "Could not read {}; fix or remove it.",
                file.display()
            ))
        }
    };
    let parsed: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|_| format!("{} is not valid JSON; fix or remove it.", file.display()))?;
    let malformed = |what: &str| {
        format!(
            "{} is not a valid workspace store ({what}); fix or remove it.",
            file.display()
        )
    };
    if parsed.is_null() {
        return Err(malformed("it is null"));
    }
    let Some(active) = optional_string(parsed.get("active"))
        .map_err(|_| malformed("\"active\" is not a string"))?
        .and_then(trimmed_str)
    else {
        return Ok(None);
    };
    let entry = match parsed.get("workspaces") {
        Some(serde_json::Value::Object(workspaces)) => workspaces.get(&active),
        // `workspaces[active]` on an array reads an index, as in JavaScript.
        Some(serde_json::Value::Array(workspaces)) => active
            .parse::<usize>()
            .ok()
            .filter(|index| index.to_string() == active)
            .and_then(|index| workspaces.get(index)),
        _ => None,
    };
    let Some(serde_json::Value::Object(entry)) = entry else {
        return Ok(None);
    };
    let Some(key) = optional_string(entry.get("key"))
        .map_err(|_| malformed("the active entry's \"key\" is not a string"))?
        .and_then(trimmed_str)
    else {
        return Ok(None);
    };
    let (base_url, control_url) = if key.starts_with(NODE_KEY_PREFIX) {
        let field = |name: &str| {
            optional_string(entry.get(name))
                .map_err(|_| malformed(&format!("the active entry's \"{name}\" is not a string")))
                .map(|value| value.and_then(trimmed_str))
        };
        (field("base_url")?, field("control_url")?)
    } else {
        (None, None)
    };
    Ok(Some(StoreEntry {
        name: active,
        key,
        base_url,
        control_url,
    }))
}

/// A field JavaScript would `?.trim()`: absent or `null` is unset, a string
/// is itself, anything else throws.
fn optional_string(value: Option<&serde_json::Value>) -> Result<Option<&str>, ()> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(()),
    }
}

pub(super) fn trimmed(value: String) -> Option<String> {
    trimmed_str(&value)
}

fn trimmed_str(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}
