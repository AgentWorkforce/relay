//! Which build a managed provider hook belongs to, and so which home and
//! session socket it uses. Never another build's.

use super::{install_record, run_as, Lookup, DEVELOPMENT_PROBE_STEM};
use crate::relay::cli::pointed_socket;
use crate::relay::outbound::Build;
use std::path::{Path, PathBuf};

/// Whose hook this is: the client home it serves and the socket it asks.
pub(crate) struct ProviderHookTarget {
    pub home: PathBuf,
    pub socket: Option<PathBuf>,
    pub build: Build,
    private: bool,
}

impl ProviderHookTarget {
    pub fn env(&self, key: &str) -> Option<String> {
        if self.private {
            None
        } else {
            std::env::var(key).ok()
        }
    }
}

pub(crate) fn provider_hook_target(legacy_dev: bool) -> Option<ProviderHookTarget> {
    provider_hook_target_at(
        &crate::relay::paths::home().ok()?,
        run_as().as_deref(),
        legacy_dev,
        &|key| std::env::var(key).ok(),
    )
}

/// A managed Dev probe needs its private profile record. If that record
/// disappears or Dev is down, its hooks must never fall back to production.
///
/// Every other hook asks the build that installed its helper: that build's
/// pointer, else its own default socket when it exists (a running core
/// whose pointer was not written, or was removed and not yet put back).
/// Another build's pointer or socket is never tried in its place. `env`
/// only places that default socket; `AGENT_RELAY_SOCKET` is not read.
pub(super) fn provider_hook_target_at(
    home: &Path,
    probe: Option<&Path>,
    legacy_dev: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<ProviderHookTarget> {
    let private = !legacy_dev
        && probe.and_then(Path::file_stem) == Some(std::ffi::OsStr::new(DEVELOPMENT_PROBE_STEM));
    let client_home = if private {
        private_hook_home(probe?)?
    } else {
        home.to_path_buf()
    };
    let (build, socket) = if private || legacy_dev {
        let build = Build::Development;
        let socket = pointed_socket(home, &build).ok();
        (build, socket)
    } else {
        // Managed hooks do not carry a socket argument. Bind the hook to the
        // build that installed its helper, just as session commands do.
        let lookup = Lookup {
            home,
            env,
            executable: probe.map(Path::to_path_buf),
            uid: crate::relay::peer::current_uid(),
        };
        // Only a loose helper may default to production. Release the hook
        // if a bundle is present but its metadata cannot identify a build.
        let (build, known) = match lookup.discover_installation().ok()? {
            Some(installed) => (installed.build, installed.app_data_dir),
            None => (Build::Production, None),
        };
        let data = known.or_else(|| lookup.data_dir_of(&build));
        let socket = lookup.socket_of(&build, data.as_deref()).ok();
        (build, socket)
    };
    Some(ProviderHookTarget {
        home: client_home,
        socket,
        build,
        private,
    })
}

fn private_hook_home(probe: &Path) -> Option<PathBuf> {
    use crate::platform::fs::{owned_by_current_user, private_to_owner};
    let path = install_record(probe)?;
    let metadata = std::fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file()
        || !owned_by_current_user(&metadata)
        || !private_to_owner(&metadata, 0o022)
    {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let data = Path::new(value["app_data_dir"].as_str()?);
    let home = PathBuf::from(value["provider_home"].as_str()?);
    let relative = home.strip_prefix(data).ok()?;
    if !data.is_absolute()
        || Build::of(data) != Build::Development
        || relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        || !home.is_dir()
    {
        return None;
    }
    let resolved_data = std::fs::canonicalize(data).ok()?;
    let resolved_probe_directory = std::fs::canonicalize(probe.parent()?).ok()?;
    if !resolved_probe_directory.starts_with(&resolved_data) {
        return None;
    }
    let resolved_home = std::fs::canonicalize(&home).ok()?;
    (resolved_home != resolved_data && resolved_home.starts_with(resolved_data)).then_some(home)
}
