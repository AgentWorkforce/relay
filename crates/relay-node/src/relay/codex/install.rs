//! Where this computer's `codex` command line and state directories live.

use super::CodexConfig;
use std::path::{Path, PathBuf};

fn expand(value: &str, home: &Path) -> PathBuf {
    match value.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if value == "~" => home.to_path_buf(),
        None => PathBuf::from(value),
    }
}

/// A file this user can run: an execute bit on Unix, an explicit native exe
/// or a `PATHEXT` extension (npm's `codex.cmd`) on Windows.
pub(super) fn is_executable_file(path: &Path) -> bool {
    // An explicit native executable does not need extensionless PATH lookup.
    #[cfg(windows)]
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return path.is_file();
    }
    crate::platform::exe::is_executable(path)
}

/// A version manager's shim re-resolves `codex` per directory and can run
/// another build; only a real install is used.
pub(super) fn is_shim(path: &Path) -> bool {
    let shim = |p: &Path| {
        let text = p.to_string_lossy();
        text.contains("/mise/shims/") || (cfg!(windows) && text.contains(r"\mise\shims\"))
    };
    shim(path) || std::fs::canonicalize(path).is_ok_and(|real| shim(&real))
}

/// Version directories newest first: `0.154.0` before `0.99.0`, and a
/// release before its prereleases.
#[cfg_attr(windows, allow(dead_code))]
pub(super) fn newest_first(
    mut paths: Vec<PathBuf>,
    version_of: impl Fn(&Path) -> Option<String>,
) -> Vec<PathBuf> {
    // The release numbers, then a release above its prereleases
    // (`0.154.1` above `0.154.1-alpha`), then the prerelease label.
    let key = |path: &PathBuf| -> (Vec<u64>, bool, String) {
        let version = version_of(path).unwrap_or_default();
        let version = version.trim_start_matches('v');
        let (release, prerelease) = version.split_once('-').unwrap_or((version, ""));
        let numbers = release
            .split('.')
            .map(|part| part.parse().unwrap_or(0))
            .collect();
        (numbers, prerelease.is_empty(), prerelease.to_string())
    };
    paths.sort_by_key(|path| std::cmp::Reverse(key(path)));
    paths
}

/// `<root>/<version>/bin/codex` for every version directory under `root`.
#[cfg(not(windows))]
fn versions(root: &Path) -> Vec<PathBuf> {
    versions_with(root, &["bin/codex"])
}

/// Each of `files` in every version directory under `root`: newest version
/// first, and within a version in the order given.
#[cfg(not(windows))]
fn versions_with(root: &Path, files: &[&str]) -> Vec<PathBuf> {
    let found = std::fs::read_dir(root)
        .map(|entries| entries.flatten().map(|e| e.path()).collect::<Vec<_>>())
        .unwrap_or_default();
    newest_first(found, |dir| {
        Some(dir.file_name()?.to_string_lossy().into_owned())
    })
    .into_iter()
    .flat_map(|dir| files.iter().map(move |file| dir.join(file)))
    .collect()
}

/// Resolve npm's launcher to its bundled native executable so desktop apps
/// and systemd services do not need Node on their PATH. Follow symlinks first
/// (Homebrew, npm and pnpm expose the launcher through them).
#[cfg(unix)]
pub(super) fn npm_native_executable(launcher: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(launcher).ok()?;
    if real.file_name()? != "codex.js" || real.parent()?.file_name()? != "bin" {
        return None;
    }
    let root = real.parent()?.parent()?;
    let (triple, package) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => ("aarch64-apple-darwin", "codex-darwin-arm64"),
        ("macos", "x86_64") => ("x86_64-apple-darwin", "codex-darwin-x64"),
        ("linux", "aarch64") => ("aarch64-unknown-linux-musl", "codex-linux-arm64"),
        ("linux", "x86_64") => ("x86_64-unknown-linux-musl", "codex-linux-x64"),
        _ => return None,
    };
    // Node resolves optional dependencies from the package's node_modules,
    // then ancestor node_modules directories (including hoisted installs).
    root.ancestors()
        .map(|dir| {
            dir.join("node_modules/@openai")
                .join(package)
                .join("vendor")
        })
        .chain(std::iter::once(root.join("vendor")))
        .map(|vendor| vendor.join(triple).join("bin/codex"))
        .find(|path| is_executable_file(path))
}

/// Where a `codex` command line may be installed, in order of preference:
/// the binary inside the Codex desktop app (the very build that reads the
/// queue for app threads), version-managed installs (mise's `codex` and
/// npm-backend installs, then npm global installs under nvm's node
/// versions, each newest first), the usual command-line locations, npm
/// global installs under mise's node versions, then `PATH`. A mise shim is
/// never a candidate. An app launched from the desktop has no shell `PATH`,
/// so the fixed locations come first.
pub fn executable_candidates(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        windows_executable_candidates(env, home)
    }
    #[cfg(not(windows))]
    {
        unix_executable_candidates(env, home)
    }
}

/// `executable_candidates` on Windows: npm's global folder (where
/// `npm install -g @openai/codex` puts `codex.cmd`; an app started from the
/// Start menu still has it on `PATH`, but a logon task may not), the
/// person's `.local\bin`, then `PATH`, then the native executable bundled
/// with the Codex desktop app. Keep an existing CLI ahead of the app fallback:
/// an older app bundle may not support the CLI's terminal-delivery commands.
/// Each command folder is tried with every
/// `PATHEXT` name (`codex.exe` before `codex.cmd`), never the bare `codex`,
/// which is npm's POSIX-shell script.
#[cfg(windows)]
fn windows_executable_candidates(
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
) -> Vec<PathBuf> {
    let names = crate::platform::exe::command_names("codex");
    let set = |key: &str| env(key).filter(|value| !value.trim().is_empty());
    let mut folders = Vec::new();
    folders.push(
        set("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(r"AppData\Roaming"))
            .join("npm"),
    );
    folders.push(home.join(r".local\bin"));
    if let Some(path) = set("PATH") {
        folders.extend(std::env::split_paths(&path).filter(|dir| dir.is_absolute()));
    }
    let mut candidates: Vec<_> = folders
        .iter()
        .flat_map(|folder| names.iter().map(move |name| folder.join(name)))
        .collect();
    candidates.extend(windows_desktop_executables(env, home));
    candidates.retain(|path| !is_shim(path));
    candidates
}

#[cfg(windows)]
pub(super) fn windows_desktop_executables(
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
) -> Vec<PathBuf> {
    let local = env("LOCALAPPDATA")
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(r"AppData\Local"));
    let mut found: Vec<_> = windows_desktop_bin_roots(&local)
        .into_iter()
        .flat_map(|root| std::fs::read_dir(root).into_iter().flatten().flatten())
        .map(|entry| entry.path().join("codex.exe"))
        .filter(|path| is_executable_file(path))
        .collect();
    // Build folder names are opaque hashes. Rank complete installations by
    // directory creation time, not a copied binary's preserved last-write time.
    // If the filesystem cannot distinguish install times, order deterministically.
    found.sort_by_cached_key(|path| {
        (
            std::cmp::Reverse(
                path.parent()
                    .and_then(|dir| std::fs::metadata(dir).ok())
                    .and_then(|m| m.created().ok()),
            ),
            std::cmp::Reverse(path.clone()),
        )
    });
    found
}

/// The folders the Codex desktop app unpacks its builds into: the plain
/// `LOCALAPPDATA\OpenAI\Codex\bin`, and the same folder as Windows
/// redirects it for a Microsoft Store (MSIX) install, which writes new
/// AppData files to its package's private
/// `LOCALAPPDATA\Packages\<OpenAI package>\LocalCache\Local`.
#[cfg(windows)]
fn windows_desktop_bin_roots(local: &Path) -> Vec<PathBuf> {
    const BIN: &str = r"OpenAI\Codex\bin";
    let mut roots = vec![local.join(BIN)];
    let mut packaged: Vec<PathBuf> = std::fs::read_dir(local.join("Packages"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.to_ascii_lowercase().starts_with("openai."))
        })
        .map(|entry| entry.path().join(r"LocalCache\Local").join(BIN))
        .collect();
    packaged.sort();
    roots.extend(packaged);
    roots
}

/// The folders mise's npm backend installs `@openai/codex` into, under
/// `<mise data>/installs`.
#[cfg(not(windows))]
const MISE_NPM_CODEX: [&str; 2] = ["npm-openai-codex", "npm-@openai-codex"];

/// mise's data folder: `MISE_DATA_DIR`, else `$XDG_DATA_HOME/mise`, else
/// `~/.local/share/mise`. Only absolute settings count.
#[cfg(not(windows))]
pub(crate) fn mise_data_dir(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    let set = |key: &str| {
        env(key)
            .map(|value| PathBuf::from(value.trim()))
            .filter(|path| path.is_absolute())
    };
    set("MISE_DATA_DIR")
        .or_else(|| set("XDG_DATA_HOME").map(|data| data.join("mise")))
        .unwrap_or_else(|| home.join(".local/share/mise"))
}

#[cfg(not(windows))]
fn unix_executable_candidates(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if cfg!(target_os = "macos") {
        candidates.push(PathBuf::from(
            "/Applications/ChatGPT.app/Contents/Resources/codex",
        ));
        candidates.push(PathBuf::from(
            "/Applications/Codex.app/Contents/Resources/codex",
        ));
    }
    if cfg!(target_os = "macos") {
        for app in ["ChatGPT", "Codex"] {
            candidates.push(PathBuf::from(format!(
                "/Applications/{app}.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex"
            )));
        }
    }
    let installs = mise_data_dir(env, home).join("installs");
    let mise = installs.join("codex");
    candidates.push(mise.join("latest/bin/codex"));
    candidates.push(home.join(".local/bin/codex"));
    candidates.extend(versions(&mise));
    // mise's npm backend (`mise use -g npm:@openai/codex`): npm's
    // `--prefix` layout puts the launcher in `bin`, a pnpm-style installer
    // in `node_modules/.bin` (possibly as a wrapper script that needs Node),
    // so the package's own launcher is tried before it and
    // `npm_native_executable` finds the bundled binary from there. Older mise kept the `@` in the folder name.
    for folder in MISE_NPM_CODEX {
        candidates.extend(versions_with(
            &installs.join(folder),
            &[
                "bin/codex",
                "node_modules/@openai/codex/bin/codex.js",
                "node_modules/.bin/codex",
            ],
        ));
    }
    candidates.extend(versions(&home.join(".nvm/versions/node")));
    candidates.push(PathBuf::from("/opt/homebrew/bin/codex"));
    candidates.push(PathBuf::from("/usr/local/bin/codex"));
    // `npm install -g @openai/codex` under a node mise provides: the global
    // bin of each mise node version, newest first. After the system
    // locations, so a Codex left behind in an old node never displaces a
    // Homebrew install that was reachable before.
    candidates.extend(versions(&installs.join("node")));
    if let Some(path) = env("PATH") {
        candidates.extend(
            path.split(':')
                .filter(|dir| dir.starts_with('/'))
                .map(|dir| Path::new(dir).join("codex")),
        );
    }
    candidates.retain(|path| !is_shim(path));
    candidates
        .into_iter()
        .flat_map(|path| {
            npm_native_executable(&path)
                .into_iter()
                .chain(std::iter::once(path))
        })
        .collect()
}

impl CodexConfig {
    /// `CODEX_HOME` else `~/.codex`; `RELAY_DESKTOP_CODEX` (exactly that
    /// file, or none) else the first installed candidate of
    /// `executable_candidates`; never a version-manager shim.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> CodexConfig {
        let set = |key: &str| {
            env(key)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let codex_home = default_home(env, home);
        let sqlite_home = set("CODEX_SQLITE_HOME")
            .map(|value| expand(&value, home))
            .unwrap_or_else(|| codex_home.clone());
        let executable = match set("RELAY_DESKTOP_CODEX") {
            Some(value) => {
                Some(expand(&value, home)).filter(|path| is_executable_file(path) && !is_shim(path))
            }
            None => executable_candidates(env, home)
                .into_iter()
                .find(|path| is_executable_file(path)),
        };
        CodexConfig {
            ipc_socket: codex_home.join("ipc/ipc.sock"),
            home: codex_home,
            sqlite_home,
            executable,
        }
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
