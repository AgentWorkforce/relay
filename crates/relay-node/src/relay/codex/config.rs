//! The Codex state paths and optional CLI for one home.

use super::install::{is_executable_file, is_shim};
#[cfg(target_os = "macos")]
use super::startup;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Where this computer's Codex keeps its state and command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexConfig {
    /// Codex home: `CODEX_HOME`, else `~/.codex`.
    pub home: PathBuf,
    /// Codex's SQLite home: `CODEX_SQLITE_HOME`, else `CODEX_HOME`.
    pub sqlite_home: PathBuf,
    /// The configured CLI or the result available when this config was built.
    pub executable: Option<PathBuf>,
    /// Shared result when the startup budget expired before discovery finished.
    pub(crate) startup_executable: Option<Arc<OnceLock<Option<PathBuf>>>>,
    /// The Codex desktop app's window router socket.
    pub ipc_socket: PathBuf,
}

fn expand(value: &str, home: &Path) -> PathBuf {
    match value.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if value == "~" => home.to_path_buf(),
        None => PathBuf::from(value),
    }
}

impl CodexConfig {
    /// `CODEX_HOME` else `~/.codex`; `RELAY_DESKTOP_CODEX` (exactly that
    /// file, or none) else the first installed candidate of
    /// `executable_candidates`; never a version-manager shim.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> CodexConfig {
        Self::with_executable(env, home, || {
            resolve_executable(env, home, || {
                #[cfg(windows)]
                let mut candidates = super::install::executable_candidates(env, home).into_iter();
                #[cfg(not(windows))]
                let mut candidates = super::install::unix_executable_candidates(
                    env,
                    home,
                    &super::install::read_version_dirs,
                );
                candidates.find(|path| is_executable_file(path))
            })
        })
    }

    /// The macOS daemon must serve its socket even when a volume blocks a
    /// filesystem probe for the optional CLI.
    pub(crate) fn for_startup(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> Self {
        #[cfg(target_os = "macos")]
        return startup::discover(env, home);
        #[cfg(not(target_os = "macos"))]
        Self::from_env(env, home)
    }

    /// Read the CLI result without waiting for an outstanding startup probe.
    pub fn executable(&self) -> Option<&Path> {
        self.executable
            .as_deref()
            .or_else(|| self.startup_executable.as_ref()?.get()?.as_deref())
    }

    /// Configuration for operations that only use Codex's on-disk state.
    pub(crate) fn for_state(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> Self {
        Self::with_executable(env, home, || None)
    }

    fn with_executable(
        env: &dyn Fn(&str) -> Option<String>,
        home: &Path,
        executable: impl FnOnce() -> Option<PathBuf>,
    ) -> Self {
        let codex_home = default_home(env, home);
        let sqlite_home = nonempty_env(env, "CODEX_SQLITE_HOME")
            .map(|value| expand(&value, home))
            .unwrap_or_else(|| codex_home.clone());
        CodexConfig {
            ipc_socket: codex_home.join("ipc/ipc.sock"),
            home: codex_home,
            sqlite_home,
            executable: executable(),
            startup_executable: None,
        }
    }
}

fn nonempty_env(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub(super) fn resolve_executable(
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
    candidate: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    match nonempty_env(env, "RELAY_DESKTOP_CODEX") {
        Some(value) => {
            Some(expand(&value, home)).filter(|path| is_executable_file(path) && !is_shim(path))
        }
        None => candidate(),
    }
}

/// The desktop's own Codex home: `CODEX_HOME`, else `~/.codex`.
pub fn default_home(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    env("CODEX_HOME")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(|value| expand(&value, home))
        .unwrap_or_else(|| home.join(".codex"))
}
