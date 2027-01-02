//! Kernel and socket proof shared by native delivery and title metadata.
use super::*;

/// Reuse delivery's full kernel/peer proof before a native metadata mutation.
pub(crate) fn verify_title_binding(processes: &dyn ProcessTable, binding: &Binding) -> bool {
    let processes = processes.uncached().unwrap_or(processes);
    if binding.credential_reference == existing_reference(binding) {
        processes.environment_readable(binding.leader_pid)
            && leader_proves(processes, binding, true, |marker| marker.is_none())
    } else {
        leader_proves(processes, binding, false, |marker| {
            marker
                .map(|value| credential_reference(binding, &value))
                .as_deref()
                == Some(binding.credential_reference.as_str())
        })
    }
}

/// `default_socket` lets a leader whose argv names no `--leader-socket`
/// prove the binding of its default socket, including a unified daemon's
/// companion leader socket. The managed route never allows it, since every
/// leader it launches names its private socket.
pub(super) fn leader_proves(
    processes: &dyn ProcessTable,
    binding: &Binding,
    default_socket: bool,
    marker_matches: impl FnOnce(Option<String>) -> bool,
) -> bool {
    check_leader(processes, binding, default_socket, marker_matches).is_ok()
}

pub(super) fn check_leader(
    processes: &dyn ProcessTable,
    binding: &Binding,
    default_socket: bool,
    marker_matches: impl FnOnce(Option<String>) -> bool,
) -> Result<(), Outcome> {
    let processes = processes.uncached().unwrap_or(processes);
    if binding.owner_uid != current_uid() {
        return Err(Outcome::Refused(Failure::IdentityMismatch));
    }
    let Some(process) = processes.process(binding.leader_pid) else {
        return Err(Outcome::Refused(Failure::IdentityMismatch));
    };
    if process.uid != binding.owner_uid || process.start != binding.leader_start {
        return Err(Outcome::Refused(Failure::IdentityMismatch));
    }
    let marker = processes.environment_var(binding.leader_pid, MANAGED_MARKER);
    if !marker_matches(marker.clone()) {
        return Err(Outcome::Refused(Failure::IdentityMismatch));
    }
    let executable = processes.executable(binding.leader_pid);
    let trusted_executable = executable
        .as_deref()
        .and_then(|path| fs::canonicalize(path).ok())
        == fs::canonicalize(&binding.executable).ok()
        && fs::metadata(&binding.executable).is_ok_and(|metadata| {
            (metadata.uid() == 0 || metadata.uid() == binding.owner_uid)
                && metadata.mode() & 0o022 == 0
        });
    if !trusted_executable {
        return Err(Outcome::Refused(Failure::IdentityMismatch));
    }
    let socket = fs::symlink_metadata(&binding.socket_path);
    let cwd = fs::symlink_metadata(&binding.cwd);
    let identity_matches = socket.is_ok_and(|metadata| {
        metadata.file_type().is_socket()
            && metadata.uid() == binding.owner_uid
            && metadata.dev() == binding.socket_device
            && metadata.ino() == binding.socket_inode
    }) && cwd
        .is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == binding.owner_uid)
        && socket_peer_matches(&binding.socket_path, binding.owner_uid, binding.leader_pid);
    if !identity_matches {
        return Err(Outcome::Refused(Failure::IdentityMismatch));
    }
    let socket_proof = check_socket_path(processes, binding, default_socket);
    // Enumeration may outlive the process or an exec that keeps its pid/start.
    if processes.process(binding.leader_pid) != Some(process)
        || processes.executable(binding.leader_pid) != executable
        || !processes.environment_readable(binding.leader_pid)
        || processes.environment_var(binding.leader_pid, MANAGED_MARKER) != marker
    {
        return Err(Outcome::Refused(Failure::IdentityMismatch));
    }
    socket_proof
}

fn check_socket_path(
    processes: &dyn ProcessTable,
    binding: &Binding,
    default_socket: bool,
) -> Result<(), Outcome> {
    let paths = leader_socket_paths(processes, binding.leader_pid, default_socket);
    if paths.contains(&binding.socket_path) {
        return Ok(());
    }
    let args = processes.arguments(binding.leader_pid);
    // These bounded scans are best effort: a nonempty result can still omit
    // the bound socket. With inode and peer identity intact, omission alone
    // proves no mismatch. Registration still requires a positive path proof.
    if default_socket
        && crate::relay::process::unified_grok_version(&binding.executable).is_some()
        && is_leader(&args)
        && explicit_socket(&args) == Ok(None)
    {
        Err(Outcome::Retry(Failure::EndpointUnavailable))
    } else {
        Err(Outcome::Refused(Failure::IdentityMismatch))
    }
}
