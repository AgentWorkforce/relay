//! Which session socket a session command asks when it is not given one.
//!
//! Commands can name their socket explicitly. Dev's managed provider hooks
//! take their scope from the probe's install record. A person, or an agent
//! the desktop did not start, can run `agent-relay-probe whoami` bare; that
//! asks, in order:
//!
//! 1. `--socket`, as given.
//! 2. `--dev` or `--profile <id>`: that build's pointer, and only it
//!    (`cli::pointed_socket`).
//! 3. `$AGENT_RELAY_SOCKET`, an absolute path.
//! 4. The build that installed this probe, from where it is:
//!    - a sidecar beside it, `<name>.install.json`, holding
//!      `{"app_data_dir": "<that build's data directory>"}` (the
//!      `~/.local/bin` copy, which several builds share, says nothing of its
//!      own build without one);
//!    - else the app bundle it resolves into (`<App>.app/Contents/…`),
//!      whose `Info.plist` `CFBundleIdentifier` names the data directory;
//!    - else the name it was run as: the alias `agent-relay-probe-dev` or
//!      `agent-relay-probe-<profile id>` (`probe_alias`).
//!
//!    That build's pointer, else its default socket when it exists. A build
//!    found here is never swapped for another: when it is not running, the
//!    error names it and where its socket was looked for.
//! 5. Agent Relay's own: its pointer, else its default socket when it
//!    exists.
//!
//! When none answers, the error names every path looked at.

use crate::relay::app_store;
use crate::relay::cli::{other_builds_hint, pointed_socket};
use crate::relay::daemon::SafeError;
use crate::relay::outbound::{default_socket, pointer_directory, Build};
use anyhow::Result;
use std::path::{Path, PathBuf};

mod provider_hook;
pub(crate) use provider_hook::{provider_hook_target, ProviderHookTarget};

/// The environment variable that names the session socket outright.
pub const SOCKET_ENV: &str = "AGENT_RELAY_SOCKET";

/// The sidecar beside an installed probe naming the build that installed
/// it: `agent-relay-probe.install.json` beside `agent-relay-probe` (and
/// beside `agent-relay-probe.exe`).
pub const INSTALL_SUFFIX: &str = ".install.json";

/// The private probe installed for development provider hooks.
pub const DEVELOPMENT_PROBE_STEM: &str = "agent-relay-probe-dev";

/// The probe alias's name before a build's suffix (`probe_alias`).
const ALIAS_PREFIX: &str = "agent-relay-probe-";

fn install_record(probe: &Path) -> Option<PathBuf> {
    let stem = probe.file_stem()?.to_str()?;
    Some(probe.with_file_name(format!("{stem}{INSTALL_SUFFIX}")))
}

/// The socket to ask: `explicit` when given, else `named`'s pointer when a
/// build was named, else the first of the defaults this module describes.
pub fn resolve(explicit: Option<&Path>, named: Option<&Build>) -> Result<PathBuf> {
    if let Some(socket) = explicit {
        return Ok(socket.to_path_buf());
    }
    let home = crate::relay::paths::home()?;
    if let Some(build) = named {
        return pointed_socket(&home, build);
    }
    let env = |key: &str| std::env::var(key).ok();
    Lookup {
        home: &home,
        env: &env,
        executable: run_as(),
        uid: crate::relay::peer::current_uid(),
    }
    .socket()
}

/// This probe as it was run, links not followed: `argv[0]` (against the
/// working directory, or found on `PATH` when it is a bare name) when it
/// resolves to the running executable, else `current_exe`. Linux's
/// `current_exe` is `/proc/self/exe`, already resolved, which would lose an
/// alias link's name and the sidecar beside it.
fn run_as() -> Option<PathBuf> {
    let current = std::env::current_exe().ok();
    let invoked = std::env::args_os()
        .next()
        .and_then(|zeroth| invoked_path(Path::new(&zeroth), std::env::var_os("PATH")));
    match (invoked, &current) {
        (Some(invoked), Some(current))
            if std::fs::canonicalize(&invoked).ok() == std::fs::canonicalize(current).ok() =>
        {
            Some(invoked)
        }
        _ => current,
    }
}

/// Where `zeroth` (a program's `argv[0]`) names: a path with a separator,
/// against the working directory, or a bare name, the first match on
/// `path`.
fn invoked_path(zeroth: &Path, path: Option<std::ffi::OsString>) -> Option<PathBuf> {
    if zeroth.as_os_str().is_empty() {
        return None;
    }
    if zeroth.components().count() > 1 || zeroth.is_absolute() {
        return Some(std::env::current_dir().ok()?.join(zeroth));
    }
    std::env::split_paths(&path?)
        .map(|directory| directory.join(zeroth))
        .find(|candidate| candidate.is_file())
}

/// Where a default is looked for. Tests give their own.
pub struct Lookup<'a> {
    pub home: &'a Path,
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// This probe as it was run (`current_exe`), links not followed.
    pub executable: Option<PathBuf>,
    pub uid: u32,
}

/// The build that installed this probe, and how that was told.
#[derive(Debug, PartialEq, Eq)]
pub struct Installed {
    pub build: Build,
    /// Its data directory, when known: its default socket is under it.
    pub app_data_dir: Option<PathBuf>,
    /// What named it, for the error.
    pub source: String,
}

/// A bundled helper whose build cannot be identified is not a loose probe.
struct UnidentifiedBundle;

impl Lookup<'_> {
    /// Steps 3 to 5.
    pub fn socket(&self) -> Result<PathBuf> {
        if let Some(value) = (self.env)(SOCKET_ENV).filter(|value| !value.trim().is_empty()) {
            let path = PathBuf::from(value.trim());
            if !path.is_absolute() {
                return Err(SafeError(format!(
                    "{SOCKET_ENV} must be an absolute path to a session socket, got {}.",
                    path.display()
                ))
                .into());
            }
            return Ok(path);
        }
        if let Some(installed) = self.installed() {
            return self
                .socket_of(&installed.build, installed.app_data_dir.as_deref())
                .map_err(|looked| {
                    let mut message = format!(
                        "{} is not running: this probe belongs to it ({}), and it has no session socket at {}.",
                        installed.build.describe(),
                        installed.source,
                        or_list(&looked)
                    );
                    self.finish(&mut message, &installed.build);
                    SafeError(message).into()
                });
        }
        let stock = Build::Production;
        let data = app_store::default_data_dir(self.env, self.home);
        self.socket_of(&stock, Some(&data)).map_err(|looked| {
            let mut message = format!(
                "No Agent Relay session socket was found at {}.",
                or_list(&looked)
            );
            self.finish(&mut message, &stock);
            SafeError(message).into()
        })
    }

    /// The other running builds, then what to do.
    fn finish(&self, message: &mut String, build: &Build) {
        if let Some(others) = other_builds_hint(&pointer_directory(self.home), build) {
            message.push(' ');
            message.push_str(&others);
        }
        message.push_str(&format!(
            " Start the app, or pass --socket <path> or set {SOCKET_ENV}."
        ));
    }

    /// `build`'s pointer, else its default socket under `app_data_dir` when
    /// that exists; else every path looked at.
    fn socket_of(
        &self,
        build: &Build,
        app_data_dir: Option<&Path>,
    ) -> Result<PathBuf, Vec<PathBuf>> {
        let pointer = pointer_directory(self.home).join(build.pointer_name());
        if let Some(socket) = std::fs::read_to_string(&pointer)
            .ok()
            .map(|text| PathBuf::from(text.trim()))
            .filter(|path| path.is_absolute())
        {
            return Ok(socket);
        }
        let mut looked = vec![pointer];
        if let Some(directory) = app_data_dir {
            let socket = default_socket(self.env, directory, self.uid);
            // A Windows session socket is a named pipe, not a file.
            let live = if cfg!(windows) {
                crate::relay::transport::is_served(&socket)
            } else {
                socket.exists()
            };
            if live {
                return Ok(socket);
            }
            looked.push(socket);
        }
        Err(looked)
    }

    /// Where `build` keeps its data when nothing says: Agent Relay's own
    /// default directory, or a profile build's beside it
    /// (`com.agentrelay.desktop.<id>`). A hashed profile id does not give
    /// its directory's name back, and Agent Relay Dev is told its own.
    fn data_dir_of(&self, build: &Build) -> Option<PathBuf> {
        let stock = app_store::default_data_dir(self.env, self.home);
        let directory = match build {
            Build::Production => stock,
            Build::Profile(id) => stock.parent()?.join(format!("{}.{id}", app_store::APP_ID)),
            Build::Development => return None,
        };
        (Build::of(&directory) == *build).then_some(directory)
    }

    /// Step 4: the build that installed this probe, if its place tells.
    pub fn installed(&self) -> Option<Installed> {
        // Bare session commands retain their alias fallback.
        self.discover_installation()
            .unwrap_or_else(|_| alias(self.executable.as_deref()?))
    }

    fn discover_installation(&self) -> Result<Option<Installed>, UnidentifiedBundle> {
        let Some(run_as) = self.executable.as_deref() else {
            return Ok(None);
        };
        let resolved = std::fs::canonicalize(run_as).ok();
        let places: Vec<&Path> = std::iter::once(run_as)
            .chain(resolved.as_deref().filter(|path| *path != run_as))
            .collect();
        if let Some(found) = places.iter().find_map(|place| self.sidecar(place)) {
            return Ok(Some(found));
        }
        let mut bundles = places.into_iter().filter_map(app_bundle).peekable();
        if bundles.peek().is_none() {
            return Ok(alias(run_as));
        }
        bundles
            .find_map(|app| self.bundle(app))
            .map(Some)
            .ok_or(UnidentifiedBundle)
    }

    /// `<name>.install.json` beside `probe`.
    fn sidecar(&self, probe: &Path) -> Option<Installed> {
        let path = install_record(probe)?;
        let text = std::fs::read_to_string(&path).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        let directory = PathBuf::from(value["app_data_dir"].as_str()?);
        if !directory.is_absolute() || directory.file_name().is_none() {
            return None;
        }
        Some(Installed {
            build: Build::of(&directory),
            app_data_dir: Some(directory),
            source: format!("named by {}", path.display()),
        })
    }

    /// The build named by an app's `CFBundleIdentifier`.
    fn bundle(&self, app: &Path) -> Option<Installed> {
        let plist = std::fs::read_to_string(app.join("Contents/Info.plist")).ok()?;
        let identifier = bundle_identifier(&plist)?;
        let data = app_store::default_data_dir(self.env, self.home);
        let directory = data.parent()?.join(&identifier);
        Some(Installed {
            build: Build::of(&directory),
            app_data_dir: Some(directory),
            source: format!("installed from {} ({identifier})", app.display()),
        })
    }
}

fn app_bundle(probe: &Path) -> Option<&Path> {
    probe.ancestors().skip(1).find(|ancestor| {
        ancestor
            .extension()
            .is_some_and(|extension| extension == "app")
            && probe.starts_with(ancestor.join("Contents"))
    })
}

/// The build a probe alias's name names: `agent-relay-probe-dev` or
/// `agent-relay-probe-<profile id>`. Agent Relay's own alias,
/// `agent-relay-probe`, is also the shared `~/.local/bin` copy's name, so it
/// names no build.
fn alias(run_as: &Path) -> Option<Installed> {
    let name = run_as.file_stem()?.to_str()?;
    let suffix = name.strip_prefix(ALIAS_PREFIX)?;
    let build = match suffix {
        "dev" => Build::Development,
        id => Build::named(false, Some(id)).ok()?,
    };
    Some(Installed {
        build,
        app_data_dir: None,
        source: format!("run as {name}"),
    })
}

/// The top-level `CFBundleIdentifier` of an XML property list, when it is
/// a reverse-DNS name (`com.example.desktop`). A binary list is not read.
pub fn bundle_identifier(plist: &str) -> Option<String> {
    let (_, after) = plist.split_once("<key>CFBundleIdentifier</key>")?;
    let value = after.trim_start().strip_prefix("<string>")?;
    let (value, _) = value.split_once("</string>")?;
    let value = value.trim();
    let reverse_dns = value.split('.').count() >= 2
        && value.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        });
    reverse_dns.then(|| value.to_string())
}

fn or_list(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(" or ")
}

#[cfg(all(test, unix))]
mod tests;
