//! Registry record types, sealing/digest validation, and private file helpers
//! for managed provider bindings.

use crate::relay::existing_session;
use crate::relay::existing_session::platform::{self, MetadataExt, OpenOptionsExt};
use crate::relay::opencode_existing;
use crate::relay::peer::current_uid;
use crate::relay::sessions::DiscoveredSession;
use crate::relay::store::{SessionKind, Target};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(super) const REGISTRY_VERSION: u32 = 2;
// Grok records in this version carry two `provider` keys; see `ManagedBinding`.
pub(super) const LEGACY_REGISTRY_VERSION: u64 = 1;
pub(super) const REGISTRY_FILE: &str = "bindings.json";

/// The local identity authorized to own a managed provider route.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedAuthority {
    pub workspace_id: String,
    pub owner_id: String,
    pub owner_uid: u32,
}

/// The deliberately narrow bridge input. Endpoint, pid, socket, process
/// start, provider workspace, marker and Basic credentials are never inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedLaunch {
    pub kind: SessionKind,
    pub executable: PathBuf,
    pub directory: PathBuf,
    pub session_id: String,
    pub authority: ManagedAuthority,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
// The tag must not collide with `existing_session::Binding::provider`.
// Serde permits that collision while serializing but cannot deserialize the
// resulting duplicate JSON object key, so a Grok binding disappeared on the
// first picker refresh or core restart.
#[serde(tag = "managed_provider", rename_all = "snake_case")]
pub enum ManagedBinding {
    Grok(existing_session::Binding),
    OpenCode(opencode_existing::Binding),
}

impl ManagedBinding {
    pub fn target(&self) -> Target {
        match self {
            Self::Grok(binding) => Target::new(SessionKind::Grok, binding.session_id.clone()),
            Self::OpenCode(binding) => {
                Target::new(SessionKind::OpenCode, binding.session_id.clone())
            }
        }
    }

    pub fn authority(&self) -> ManagedAuthority {
        match self {
            Self::Grok(binding) => ManagedAuthority {
                workspace_id: binding.workspace_id.clone(),
                owner_id: binding.owner_id.clone(),
                owner_uid: binding.owner_uid,
            },
            Self::OpenCode(binding) => ManagedAuthority {
                workspace_id: binding.relay_workspace_id.clone(),
                owner_id: binding.owner_id.clone(),
                owner_uid: binding.server_uid,
            },
        }
    }

    pub(super) fn kind(&self) -> SessionKind {
        self.target().kind
    }

    pub(super) fn directory(&self) -> &Path {
        match self {
            Self::Grok(binding) => &binding.cwd,
            Self::OpenCode(binding) => &binding.directory,
        }
    }

    pub(super) fn title(&self) -> String {
        match self {
            Self::Grok(binding) => format!("Grok {}", binding.model_id),
            Self::OpenCode(binding) => format!("OpenCode {}", binding.session_id),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
    pub(super) binding: ManagedBinding,
    /// Sealed for a spawned agent (`adopt`): routable whatever the managed
    /// launch flags say, never a picker row, removed when the spawn ends it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) spawned: bool,
}

impl Record {
    pub(super) fn session(&self, live: bool) -> DiscoveredSession {
        DiscoveredSession {
            target: self.binding.target(),
            title: self.binding.title(),
            directory: self.binding.directory().to_str().map(ToString::to_string),
            updated_at_ms: None,
            host: None,
            live,
            holder: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SealedRecord {
    // Older cores deserialize only the original fields before verifying
    // digest. Keep that checksum stable and seal the extension separately.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) options_digest: Option<String>,
    pub(super) record: Record,
    pub(super) digest: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Registry {
    pub(super) version: u32,
    pub(super) records: Vec<SealedRecord>,
}

/// The registry's `version`, read without decoding its records. A JSON
/// value keeps the last of duplicate keys, so a v1 Grok record still parses.
pub(super) fn registry_version(bytes: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .get("version")?
        .as_u64()
}

pub(super) fn decode_registry(bytes: &[u8]) -> std::io::Result<Vec<SealedRecord>> {
    let registry: Registry = serde_json::from_slice(bytes)
        .map_err(|error| std::io::Error::new(ErrorKind::InvalidData, error))?;
    if registry.version != REGISTRY_VERSION {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "managed session registry version mismatch",
        ));
    }
    for sealed in &registry.records {
        if !sealed.valid()? {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "managed session binding digest mismatch",
            ));
        }
    }
    Ok(registry.records)
}

/// The provider bindings a v1 registry names, tagged by v1 `provider`. A
/// record that does not decode is skipped.
pub(super) fn legacy_bindings(bytes: &[u8]) -> Vec<ManagedBinding> {
    let Ok(registry) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Vec::new();
    };
    registry
        .get("records")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|sealed| {
            let binding = sealed.get("record")?.get("binding")?;
            match binding.get("provider")?.as_str()? {
                "grok" => serde_json::from_value(binding.clone())
                    .ok()
                    .map(ManagedBinding::Grok),
                "open_code" => serde_json::from_value(binding.clone())
                    .ok()
                    .map(ManagedBinding::OpenCode),
                _ => None,
            }
        })
        .collect()
}

fn checksums(record: &Record) -> std::io::Result<(String, Option<String>)> {
    if let ManagedBinding::OpenCode(binding) = &record.binding {
        if !binding.model_options.omitted() {
            let mut legacy = record.clone();
            if let ManagedBinding::OpenCode(old) = &mut legacy.binding {
                old.model_options = Default::default();
            }
            return Ok((digest(&legacy)?, Some(digest(record)?)));
        }
    }
    Ok((digest(record)?, None))
}

impl SealedRecord {
    pub(super) fn valid(&self) -> std::io::Result<bool> {
        let (base, options) = checksums(&self.record)?;
        Ok(base == self.digest && options == self.options_digest)
    }
}

pub(super) fn seal(record: Record) -> std::io::Result<SealedRecord> {
    let (digest, options_digest) = checksums(&record)?;
    Ok(SealedRecord {
        digest,
        options_digest,
        record,
    })
}

pub(super) fn digest(record: &Record) -> std::io::Result<String> {
    let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(super) fn private_open(path: &Path, read_only: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).custom_flags(platform::O_NOFOLLOW);
    if !read_only {
        options.write(true).create(true).mode(0o600);
    }
    let file = options.open(path)?;
    private_file(&file)?;
    Ok(file)
}

pub(super) fn private_create(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .custom_flags(platform::O_NOFOLLOW)
        .mode(0o600)
        .open(path)?;
    private_file(&file)?;
    Ok(file)
}

fn private_file(file: &File) -> std::io::Result<()> {
    let metadata = file.metadata()?;
    if metadata.is_file() && metadata.uid() == current_uid() && metadata.mode() & 0o077 == 0 {
        Ok(())
    } else {
        Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "managed session registry is not private",
        ))
    }
}

pub(super) fn printable(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len()) && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}
