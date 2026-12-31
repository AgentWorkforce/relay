//! Where Claude keeps its state on this computer and how its CLI is found.

use crate::relay::claude_dirs::ClaudeDirs;
use crate::relay::workspace::relay_home;
use std::path::{Path, PathBuf};

/// Where `claude` installs itself, beyond the user's home. An app launched
/// from Finder does not inherit the shell's `PATH`, so these are checked
/// directly.
const SYSTEM_CLAUDE: [&str; 2] = ["/opt/homebrew/bin/claude", "/usr/local/bin/claude"];

/// Where Claude keeps its state on this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeConfig {
    /// `CLAUDE_CONFIG_DIR`, else `~/.claude`: the session registry, the
    /// transcripts under `projects/`, and the user's `settings.json`.
    pub home: PathBuf,
    /// The `claude` command line that sends into Claude app sessions.
    pub executable: Option<PathBuf>,
    /// The Claude desktop app's per-account session state
    /// (`~/Library/Application Support/Claude/local-agent-mode-sessions`);
    /// `None` where the desktop app does not run.
    pub app_sessions: Option<PathBuf>,
    /// The person's other Claude config folders (`claude_dirs`).
    pub dirs: ClaudeDirs,
}

impl ClaudeConfig {
    /// Reads `CLAUDE_CONFIG_DIR` and `RELAY_DESKTOP_CLAUDE` from `env`;
    /// `home` is the user's home directory.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> ClaudeConfig {
        let system: Vec<PathBuf> = SYSTEM_CLAUDE.iter().map(PathBuf::from).collect();
        ClaudeConfig::resolve(env, home, &system)
    }

    /// `from_env` with the system install locations given, so a test never
    /// finds a real `claude`.
    pub fn resolve(
        env: &dyn Fn(&str) -> Option<String>,
        home: &Path,
        system_claude: &[PathBuf],
    ) -> ClaudeConfig {
        let set = |key: &str| {
            env(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let claude_home = set("CLAUDE_CONFIG_DIR")
            .map(|dir| expand_tilde(&dir, home))
            .unwrap_or_else(|| home.join(".claude"));
        let executable = match set("RELAY_DESKTOP_CLAUDE") {
            // An explicit choice that is not executable finds nothing, rather
            // than quietly running some other `claude`.
            Some(path) => runnable(&expand_tilde(&path, home)),
            None => [
                home.join(".local/bin/claude"),
                home.join(".claude/local/claude"),
            ]
            .into_iter()
            .chain(system_claude.iter().cloned())
            .chain(windows_claude_locations(env))
            .find_map(|p| runnable(&p))
            .or_else(|| {
                env("PATH")
                    .or_else(|| if cfg!(windows) { env("Path") } else { None })
                    .and_then(|path| {
                        // Discovery and launch use different working folders.
                        // Relative PATH entries cannot identify a stable CLI.
                        crate::platform::exe::find_in(
                            std::env::split_paths(&path).filter(|dir| dir.is_absolute()),
                            "claude",
                        )
                    })
            }),
        };
        let app_sessions = cfg!(target_os = "macos")
            .then(|| home.join("Library/Application Support/Claude/local-agent-mode-sessions"));
        let dirs = ClaudeDirs::from_env(env, home, &relay_home(env, home));
        ClaudeConfig {
            home: claude_home,
            executable,
            app_sessions,
            dirs,
        }
    }

    /// Claude Code's session registry.
    pub fn registry(&self) -> PathBuf {
        self.home.join("sessions")
    }

    /// Every session registry of this person's Claude logins: the configured
    /// one, then the `sessions/` of every other watched config folder
    /// (`ClaudeDirs::watched`): sibling `.claude-<name>` logins, folders
    /// named in `AGENT_RELAY_CLAUDE_CONFIG_DIRS` or added in Settings, and
    /// the `CLAUDE_CONFIG_DIR` of running sessions. Each folder once, by its
    /// real path: a login whose `sessions/` links to the default's is read
    /// once.
    /// A folder the person stopped sharing (`ClaudeDirs::set_shared`),
    /// the configured one included, is not read: its sessions stay off the
    /// relay.
    pub fn registries(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        if self.dirs.default_shared(&self.home) {
            found.push(self.registry());
        }
        found.extend(
            self.dirs
                .extra_homes(&self.home)
                .into_iter()
                .map(|home| home.join("sessions"))
                .filter(|registry| registry.is_dir()),
        );
        let mut seen = std::collections::HashSet::new();
        found.retain(|registry| {
            seen.insert(std::fs::canonicalize(registry).unwrap_or_else(|_| registry.clone()))
        });
        found
    }

    /// Claude Code's transcripts, one folder per working directory.
    pub fn projects(&self) -> PathBuf {
        self.home.join("projects")
    }
}

fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(rest) if rest.starts_with('/') => home.join(&rest[1..]),
        _ => PathBuf::from(path),
    }
}

fn is_executable(path: &Path) -> bool {
    crate::platform::exe::is_executable(path)
}

/// `path` as a runnable `claude`: itself on Unix; on Windows also the
/// `claude.exe` or npm's `claude.cmd` beside the bare name.
fn runnable(path: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        crate::platform::exe::runnable(path)
    } else {
        is_executable(path).then(|| path.to_path_buf())
    }
}

/// Where `claude` installs itself on Windows beyond the user's home: npm's
/// global folder (`%APPDATA%\npm`), which an app started from the Start
/// menu may not have on its `PATH`, and WinGet's per-user installs.
fn windows_claude_locations(env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut locations: Vec<PathBuf> = env("APPDATA")
        .filter(|value| !value.is_empty())
        .map(|appdata| vec![Path::new(&appdata).join("npm").join("claude")])
        .unwrap_or_default();
    if let Some(local) = env("LOCALAPPDATA").filter(|value| !value.trim().is_empty()) {
        let winget = Path::new(&local).join("Microsoft/WinGet");
        locations.push(winget.join("Links/claude"));
        // WinGet may put the package directory directly on PATH rather
        // than create a link. A logon task may retain an older PATH.
        if let Ok(packages) = std::fs::read_dir(winget.join("Packages")) {
            let mut packages: Vec<PathBuf> = packages
                .flatten()
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("Anthropic.ClaudeCode_")
                })
                .map(|entry| entry.path().join("claude"))
                .collect();
            packages.sort();
            locations.extend(packages);
        }
    }
    locations
}

/// The command name an agent environment is chosen by: the file name, and
/// on Windows without its `.exe`/`.cmd` extension.
pub(super) fn cli_name(program: &Path) -> String {
    let name = if cfg!(windows) {
        program.file_stem()
    } else {
        program.file_name()
    };
    name.map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}
