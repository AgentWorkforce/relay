//! Folder origin, choice records, and sharing-default helpers for `config_dirs`.

use super::{real, Spec};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Why a folder is watched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The tool's own default folder.
    Default,
    /// A `<prefix>` or `<prefix>-<name>` folder beside the default.
    Sibling,
    /// Named in the spec's environment list.
    Environment,
    /// Added in Settings.
    Added,
    /// Named by a running process of the tool.
    Running,
}

/// One watched folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedDir {
    pub path: PathBuf,
    pub origin: Origin,
    /// Its sessions may be put on the relay and uploaded.
    pub shared: bool,
}

/// The person's choices for one folder. Missing means the defaults; a later
/// field (the workspace the folder's sessions go to) fits beside `shared`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderChoice {
    #[serde(default = "yes")]
    pub shared: bool,
}

impl Default for FolderChoice {
    fn default() -> FolderChoice {
        FolderChoice { shared: true }
    }
}

fn yes() -> bool {
    true
}

/// What a recorded file keeps that this module reads and changes. A tool
/// may keep more beside it (Claude's cloud-session opt-in).
pub trait Record: Default + Serialize + DeserializeOwned {
    /// Added in Settings, in the order added.
    fn added(&self) -> &Vec<PathBuf>;
    fn added_mut(&mut self) -> &mut Vec<PathBuf>;
    /// Seen on a running process.
    fn running(&self) -> &Vec<PathBuf>;
    fn running_mut(&mut self) -> &mut Vec<PathBuf>;
    /// The person's choices, by folder; a folder not here has the defaults.
    fn folders(&self) -> &BTreeMap<PathBuf, FolderChoice>;
    fn folders_mut(&mut self) -> &mut BTreeMap<PathBuf, FolderChoice>;
}

/// The choices for `path` in `folders`, matched by its real path too.
pub fn choice(folders: &BTreeMap<PathBuf, FolderChoice>, path: &Path) -> FolderChoice {
    folders
        .get(path)
        .or_else(|| {
            let path = real(path);
            folders
                .iter()
                .find(|(folder, _)| real(folder) == path)
                .map(|(_, choice)| choice)
        })
        .cloned()
        .unwrap_or_default()
}

/// Whether a folder of `origin` is shared before the person chooses.
pub fn origin_shared(spec: &Spec, origin: Origin) -> bool {
    origin != Origin::Running || spec.running_shared
}

/// Whether `path`, watched for `origin`, is shared: the person's choice,
/// else the origin's default ([`origin_shared`]).
pub fn shared_as_chosen(
    spec: &Spec,
    folders: &BTreeMap<PathBuf, FolderChoice>,
    path: &Path,
    origin: Origin,
) -> bool {
    let real_path = real(path);
    folders
        .get(path)
        .or_else(|| {
            folders
                .iter()
                .find(|(folder, _)| real(folder) == real_path)
                .map(|(_, choice)| choice)
        })
        .map_or_else(|| origin_shared(spec, origin), |choice| choice.shared)
}

/// Whether the person's choices name `path`, by its own path or its real
/// one.
pub fn has_choice(folders: &BTreeMap<PathBuf, FolderChoice>, path: &Path) -> bool {
    let real_path = real(path);
    folders.contains_key(path) || folders.keys().any(|folder| real(folder) == real_path)
}

/// A recorded file with nothing beyond the folders.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recorded {
    /// Added in Settings, in the order added.
    #[serde(default)]
    pub added: Vec<PathBuf>,
    /// Seen on a running process.
    #[serde(default)]
    pub running: Vec<PathBuf>,
    /// The person's choices, by folder; a folder not here has the defaults.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub folders: BTreeMap<PathBuf, FolderChoice>,
}

impl Recorded {
    /// The choices for `path`, matched by its real path too.
    pub fn choice(&self, path: &Path) -> FolderChoice {
        choice(&self.folders, path)
    }
}

impl Record for Recorded {
    fn added(&self) -> &Vec<PathBuf> {
        &self.added
    }
    fn added_mut(&mut self) -> &mut Vec<PathBuf> {
        &mut self.added
    }
    fn running(&self) -> &Vec<PathBuf> {
        &self.running
    }
    fn running_mut(&mut self) -> &mut Vec<PathBuf> {
        &mut self.running
    }
    fn folders(&self) -> &BTreeMap<PathBuf, FolderChoice> {
        &self.folders
    }
    fn folders_mut(&mut self) -> &mut BTreeMap<PathBuf, FolderChoice> {
        &mut self.folders
    }
}
