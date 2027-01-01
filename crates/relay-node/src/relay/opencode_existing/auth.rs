//! Process identity, loopback endpoint, plugin socket, and credential
//! verification for OpenCode bindings.

use super::types::{
    authorization, credential_reference, normalized, printable, Binding, Credentials, Failure,
};
use super::v2::Api;
use crate::relay::existing_session::platform::MetadataExt;
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::workspace::Secret;
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

/// Failure from the checks actually performed for a route. Process-specific
/// details are retained only when the identity still matches after the read.
#[derive(Debug)]
pub(crate) enum RouteProofFailure {
    Refused(Failure),
    ExecutableMismatch { running: PathBuf },
    ListenerMissing,
}

impl From<RouteProofFailure> for Failure {
    fn from(failure: RouteProofFailure) -> Self {
        match failure {
            RouteProofFailure::Refused(failure) => failure,
            RouteProofFailure::ExecutableMismatch { .. } | RouteProofFailure::ListenerMissing => {
                Self::StaleServer
            }
        }
    }
}

fn verify_server_process(
    table: &dyn ProcessTable,
    binding: &Binding,
) -> Result<ProcessInfo, RouteProofFailure> {
    let process = table
        .process(binding.server_pid)
        .filter(|process| {
            process.uid == binding.server_uid
                && process.start == binding.server_start
                && process.uid == crate::relay::peer::current_uid()
                && process.pid == binding.server_pid
        })
        .ok_or(RouteProofFailure::Refused(Failure::StaleServer))?;
    let running = table.executable(binding.server_pid);
    let executable = running
        .as_ref()
        .and_then(|path| fs::canonicalize(path).ok());
    let expected = fs::canonicalize(&binding.executable).ok();
    let trusted = expected.as_ref().is_some_and(|path| {
        fs::metadata(path).is_ok_and(|metadata| {
            (metadata.uid() == 0 || metadata.uid() == binding.server_uid)
                && metadata.mode() & 0o022 == 0
        })
    });
    if executable != expected {
        if let Some(running) = running {
            if process.is_current(table) {
                return Err(RouteProofFailure::ExecutableMismatch { running });
            }
        }
        return Err(RouteProofFailure::Refused(Failure::StaleServer));
    }
    if !trusted {
        return Err(RouteProofFailure::Refused(Failure::StaleServer));
    }
    Ok(process)
}

fn parse_loopback_endpoint(endpoint_text: &str) -> Result<(String, u16), Failure> {
    let endpoint = Url::parse(endpoint_text).map_err(|_| Failure::InvalidBinding)?;
    let host = endpoint.host_str().ok_or(Failure::InvalidBinding)?;
    if endpoint.scheme() != "http"
        || endpoint.username() != ""
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || endpoint.path() != "/"
        // A hostname can be rebound through local resolver configuration;
        // require a literal loopback address for this credentialed route.
        || !matches!(host, "127.0.0.1" | "::1")
    {
        return Err(Failure::InvalidBinding);
    }
    let port = endpoint.port().ok_or(Failure::InvalidBinding)?;
    Ok((host.to_string(), port))
}

fn argument_value<'a>(arguments: &'a [String], name: &str) -> Option<&'a str> {
    arguments
        .iter()
        .position(|value| value == name)
        .and_then(|index| arguments.get(index + 1))
        .map(String::as_str)
}

fn read_server_credentials(
    table: &dyn ProcessTable,
    binding: &Binding,
) -> Result<Credentials, Failure> {
    let marker = table
        .environment_var(binding.server_pid, "AGENT_RELAY_MANAGED_SESSION_MARKER")
        .filter(|value| printable(value, 4096))
        .ok_or(Failure::AuthenticationUnavailable)?;
    if binding.credential_reference != credential_reference(binding, &marker) {
        return Err(Failure::AuthenticationUnavailable);
    }
    let password = table
        .environment_var(binding.server_pid, "OPENCODE_SERVER_PASSWORD")
        .filter(|value| printable(value, 4096))
        .ok_or(Failure::AuthenticationUnavailable)?;
    // OpenCode 2 takes Basic auth as `opencode` only, whatever its
    // environment names.
    let username = match binding.api {
        Api::V2 => "opencode".into(),
        Api::V1 => table
            .environment_var(binding.server_pid, "OPENCODE_SERVER_USERNAME")
            .unwrap_or_else(|| "opencode".into()),
    };
    if !printable(&username, 256) || username.contains(':') {
        return Err(Failure::AuthenticationUnavailable);
    }
    Ok(Credentials {
        username,
        password: Secret::new(password),
    })
}

pub(super) fn exact_process_credentials(
    table: &dyn ProcessTable,
    binding: &Binding,
) -> Result<Credentials, RouteProofFailure> {
    let process = verify_server_process(table, binding)?;
    let arguments = table.arguments(binding.server_pid);
    let serves = arguments.iter().any(|value| value == "serve")
        && arguments.iter().any(|value| value.contains("opencode"));
    if !serves {
        return Err(RouteProofFailure::Refused(Failure::StaleServer));
    }
    let (host, port) =
        parse_loopback_endpoint(&binding.endpoint).map_err(RouteProofFailure::Refused)?;
    let port_text = port.to_string();
    if argument_value(&arguments, "--port") != Some(port_text.as_str())
        || argument_value(&arguments, "--hostname") != Some(host.as_str())
    {
        return Err(RouteProofFailure::Refused(Failure::StaleServer));
    }
    let owns_listener = table.owns_tcp_listener(binding.server_pid, &host, port);
    if !process.is_current(table) {
        return Err(RouteProofFailure::Refused(Failure::StaleServer));
    }
    if !owns_listener {
        return Err(RouteProofFailure::ListenerMissing);
    }
    let credentials =
        read_server_credentials(table, binding).map_err(RouteProofFailure::Refused)?;
    if !process.is_current(table) {
        return Err(RouteProofFailure::Refused(Failure::StaleServer));
    }
    Ok(credentials)
}

/// The `Authorization` header for the binding's route, once the route is
/// proven: Basic auth for a probe-launched server, none for the plugin
/// socket, whose private directory and peer check stand in for it.
pub fn route_authorization(table: &dyn ProcessTable, binding: &Binding) -> Result<String, Failure> {
    prove_route_authorization(table, binding).map_err(Failure::from)
}

pub(crate) fn prove_route_authorization(
    table: &dyn ProcessTable,
    binding: &Binding,
) -> Result<String, RouteProofFailure> {
    let table = table.uncached().unwrap_or(table);
    if binding.endpoint.starts_with("unix:") {
        plugin_authority(table, binding).map_err(RouteProofFailure::Refused)?;
        return Ok(String::new());
    }
    exact_process_credentials(table, binding).map(|credentials| authorization(&credentials))
}

/// Proves a plugin route: the same kernel process, this user's, running
/// the bound OpenCode executable, and its socket still the exact pinned
/// inode in a directory only this user can enter.
fn plugin_authority(table: &dyn ProcessTable, binding: &Binding) -> Result<(), Failure> {
    let socket = binding
        .endpoint
        .strip_prefix("unix:")
        .map(Path::new)
        .filter(|path| normalized(path).as_deref() == Some(*path))
        .ok_or(Failure::InvalidBinding)?;
    if socket.file_name().and_then(|name| name.to_str())
        != Some(format!("{}.sock", binding.server_pid).as_str())
    {
        return Err(Failure::InvalidBinding);
    }
    let process = verify_server_process(table, binding)?;
    if !crate::relay::opencode::is_opencode_process(table, binding.server_pid) {
        return Err(Failure::StaleServer);
    }
    let private = socket.parent().is_some_and(|directory| {
        fs::symlink_metadata(directory).is_ok_and(|metadata| {
            metadata.is_dir()
                && metadata.uid() == binding.server_uid
                && metadata.mode() & 0o077 == 0
        })
    });
    let (dev, ino) = crate::relay::opencode::socket_identity(socket, binding.server_uid)
        .filter(|_| private)
        .ok_or(Failure::StaleServer)?;
    let marker = crate::relay::opencode::plugin_marker(dev, ino);
    if binding.credential_reference != credential_reference(binding, &marker) {
        return Err(Failure::StaleServer);
    }
    if !process.is_current(table) {
        return Err(Failure::StaleServer);
    }
    Ok(())
}
