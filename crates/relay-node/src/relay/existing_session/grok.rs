//! Grok's ACP leader route for an already-open session.
//!
//! A binding comes from one of two registries: a leader the probe launched
//! (`managed_sessions`), or an already-open leader `enablement::Registry`
//! stored with immutable proof. Every binding is rechecked before load and
//! immediately before `session/prompt`; a failed or uncertain prompt is never
//! resent.

mod client;
mod events;
mod proof;
mod rpc;
mod sockets;
pub use client::SystemAcpTransport;
#[cfg(all(test, unix))]
use client::{ensure_budget, validate_loaded_response};
pub(crate) use client::{inspect_session, leader_identity, LeaderClient};
pub(crate) use events::loaded_session_id;
use events::Event;
#[cfg(all(test, unix))]
use events::{decode_event, PromptEvidence};
use proof::leader_proves;
pub(crate) use proof::verify_title_binding;
pub(crate) use sockets::{explicit_socket, leader_socket_paths, socket_for_client};

#[cfg(unix)]
use super::platform::UnixStream;
use super::platform::{FileTypeExt, MetadataExt};
use super::{Adapter, Binding, Failure, Outcome, Provider, Request, Transport};
use crate::relay::peer::current_uid;
use crate::relay::process::{ProcessTable, SystemProcesses};
#[cfg(all(test, unix))]
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
#[cfg(all(test, unix))]
use std::time::Instant;

pub trait Authority: Send + Sync {
    fn verify(&self, binding: &Binding) -> bool;
    /// A transiently unreadable route must remain retryable before any prompt.
    fn check_delivery(&self, binding: &Binding) -> Result<(), Outcome> {
        self.verify(binding)
            .then_some(())
            .ok_or(Outcome::Refused(Failure::IdentityMismatch))
    }
    /// Whether the bound leader process is positively gone or replaced, as
    /// opposed to failing a check for now. Only a dead binding may be
    /// replaced; an unproved live one is hidden and kept.
    fn dead(&self, binding: &Binding) -> bool {
        !self.verify(binding)
    }
}

/// Kernel-backed verification of the exact Grok leader and Unix socket.
/// Session/cwd/model are then checked by ACP load/initialize responses.
pub struct SystemAuthority {
    processes: Arc<dyn ProcessTable>,
}

impl Default for SystemAuthority {
    fn default() -> Self {
        Self {
            processes: Arc::new(SystemProcesses::default()),
        }
    }
}

impl SystemAuthority {
    pub(crate) fn new(processes: Arc<dyn ProcessTable>) -> Self {
        Self { processes }
    }
}

impl Authority for SystemAuthority {
    fn verify(&self, binding: &Binding) -> bool {
        // Only a leader this probe launched carries the marker its binding
        // was minted from.
        leader_proves(&*self.processes, binding, false, |marker| {
            marker
                .map(|value| credential_reference(binding, &value))
                .as_deref()
                == Some(binding.credential_reference.as_str())
        })
    }
}

/// Kernel-backed verification of an already-open Grok leader the probe did
/// not launch. It proves the same process, executable, argv, socket and peer
/// identity as `SystemAuthority`, but only for a leader without the managed
/// marker, so neither route can verify the other's leader.
pub struct ExistingLeaderAuthority {
    processes: Arc<dyn ProcessTable>,
}

impl ExistingLeaderAuthority {
    pub(crate) fn new(processes: Arc<dyn ProcessTable>) -> Self {
        Self { processes }
    }
}

impl Authority for ExistingLeaderAuthority {
    fn dead(&self, binding: &Binding) -> bool {
        match self.processes.process(binding.leader_pid) {
            Some(process) => {
                process.start != binding.leader_start || process.uid != binding.owner_uid
            }
            None => self.processes.process_gone(binding.leader_pid),
        }
    }

    fn verify(&self, binding: &Binding) -> bool {
        self.check_delivery(binding).is_ok()
    }

    fn check_delivery(&self, binding: &Binding) -> Result<(), Outcome> {
        // An unreadable environment could hide a managed leader's marker.
        let processes = self.processes.uncached().unwrap_or(&*self.processes);
        if !processes.environment_readable(binding.leader_pid) {
            return Err(Outcome::Refused(Failure::IdentityMismatch));
        }
        proof::check_leader(processes, binding, true, |marker| {
            marker.is_none() && binding.credential_reference == existing_reference(binding)
        })
    }
}

/// Delivery must prove both the leader and the open client's current route.
/// The ACP transport repeats this check after load, immediately before prompt.
pub(crate) struct AttachedClientAuthority {
    leader: ExistingLeaderAuthority,
    config: crate::relay::grok::GrokConfig,
}

impl AttachedClientAuthority {
    pub(crate) fn new(
        processes: Arc<dyn ProcessTable>,
        config: crate::relay::grok::GrokConfig,
    ) -> Self {
        Self {
            leader: ExistingLeaderAuthority::new(processes),
            config,
        }
    }
}

impl Authority for AttachedClientAuthority {
    fn verify(&self, binding: &Binding) -> bool {
        self.check_delivery(binding).is_ok()
    }

    fn check_delivery(&self, binding: &Binding) -> Result<(), Outcome> {
        use crate::relay::grok::ClientAttachment;
        let table = &*self.leader.processes;
        self.leader.check_delivery(binding)?;
        match crate::relay::grok::delivery_attachment(&self.config, table, binding) {
            ClientAttachment::Detached => return Err(Outcome::Refused(Failure::IdentityMismatch)),
            ClientAttachment::Unknown => return Err(Outcome::Retry(Failure::EndpointUnavailable)),
            ClientAttachment::Attached => {}
        }
        // delivery_attachment also checks legacy Paseo clients; repeating
        // its socket read here would discard the unknown/attached distinction.
        Ok(())
    }
}

/// Whether argv is a `grok agent leader` process's.
pub(crate) fn is_leader(arguments: &[String]) -> bool {
    arguments.iter().enumerate().any(|(index, arg)| {
        if arg != "agent" {
            return false;
        }
        let mut rest = &arguments[index + 1..];
        for flag in ["--model", "--reasoning-effort"] {
            if rest.len() >= 2 && rest[0] == flag && !rest[1].starts_with('-') {
                rest = &rest[2..];
            }
        }
        rest.first().is_some_and(|word| word == "leader")
    })
}

/// The socket of a `grok agent leader` process: the one its argv names, or
/// `default` when it names none, as the leader a `grok --leader` TUI spawns
/// listens on its home's `leader.sock`. Two `--leader-socket` arguments name
/// no candidate. Used only to find a candidate; the authority proves it.
pub(crate) fn leader_socket(
    arguments: &[String],
    default: Option<&Path>,
) -> Option<std::path::PathBuf> {
    if !is_leader(arguments) {
        return None;
    }
    sockets::explicit_socket(arguments)
        .ok()?
        .or_else(|| default.map(Path::to_path_buf))
}

/// Grok's home for `pid`: its `GROK_HOME`, else `~/.grok` of its own `HOME`.
/// Both are read from that process, so the probe's environment decides
/// nothing. A relative path, or an environment the kernel will not show,
/// names nothing.
pub(crate) fn grok_home(processes: &dyn ProcessTable, pid: i32) -> Option<PathBuf> {
    let home = match processes.environment_var(pid, "GROK_HOME") {
        Some(grok_home) if !grok_home.trim().is_empty() => PathBuf::from(grok_home.trim()),
        _ => Path::new(processes.environment_var(pid, "HOME")?.trim()).join(".grok"),
    };
    home.is_absolute().then_some(home)
}

/// Where a leader that names no `--leader-socket` listens: `leader.sock` in
/// [`grok_home`]. `None` when that home cannot be read.
pub(crate) fn default_leader_socket(
    processes: &dyn ProcessTable,
    pid: i32,
) -> Option<std::path::PathBuf> {
    grok_home(processes, pid).map(|home| home.join("leader.sock"))
}

/// The already-open leaders of `uid`: `grok agent leader` processes whose
/// environment the kernel shows without the managed marker. Found from the
/// process table alone; nothing here proves one.
pub(crate) fn open_leader_pids(processes: &dyn ProcessTable, uid: u32) -> Vec<i32> {
    // Grok's leader socket is Unix-only: Windows lists no open leader.
    if !super::platform::SUPPORTED {
        return Vec::new();
    }
    processes
        .all_pids()
        .into_iter()
        .filter(|pid| {
            processes
                .process(*pid)
                .is_some_and(|process| process.uid == uid)
                && is_leader(&processes.arguments(*pid))
                && carries_managed_marker(processes, *pid) == Some(false)
        })
        .collect()
}

/// Whether `pid` carries the managed launch marker. `None` when the kernel
/// would not show its environment, which is never read as "no marker".
pub(crate) fn carries_managed_marker(processes: &dyn ProcessTable, pid: i32) -> Option<bool> {
    processes
        .environment_readable(pid)
        .then(|| processes.environment_var(pid, MANAGED_MARKER).is_some())
}

pub(crate) const MANAGED_MARKER: &str = "AGENT_RELAY_MANAGED_SESSION_MARKER";
const MANAGED_REFERENCE: &str = "probe:grok:";
const EXISTING_REFERENCE: &str = "existing:grok:";

/// Whether `value` names one of the two Grok routes: a probe-managed leader
/// or an already-open one. Each authority accepts only its own namespace.
pub(crate) fn is_credential_reference(value: &str) -> bool {
    [MANAGED_REFERENCE, EXISTING_REFERENCE]
        .iter()
        .any(|prefix| {
            value.strip_prefix(prefix).is_some_and(|digest| {
                digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        })
}

/// The process-only marker authenticates the complete kernel/socket launch
/// identity. Model and version are pinned by provider initialize readback.
pub(crate) fn credential_reference(binding: &Binding, marker: &str) -> String {
    identity_reference(MANAGED_REFERENCE, binding, marker)
}

/// The reference of an already-open leader. It has no marker, so it pins
/// only the kernel/socket identity that `ExistingLeaderAuthority` rechecks.
pub fn existing_reference(binding: &Binding) -> String {
    identity_reference(EXISTING_REFERENCE, binding, "")
}

fn identity_reference(prefix: &str, binding: &Binding, marker: &str) -> String {
    let mut digest = Sha256::new();
    for part in [
        marker,
        &binding.workspace_id,
        &binding.owner_id,
        &binding.session_id,
        &binding.owner_uid.to_string(),
        binding.cwd.to_string_lossy().as_ref(),
        binding.executable.to_string_lossy().as_ref(),
        &binding.leader_pid.to_string(),
        &binding.leader_start.to_string(),
        binding.socket_path.to_string_lossy().as_ref(),
        &binding.socket_device.to_string(),
        &binding.socket_inode.to_string(),
    ] {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    format!("{prefix}{:x}", digest.finalize())
}

/// Verify the connected socket peer, not only the pathname's metadata. A
/// replacement listener must not inherit an otherwise valid leader binding.
#[cfg(unix)]
fn socket_peer_matches(socket: &Path, uid: u32, pid: i32) -> bool {
    let Ok(peer) = UnixStream::connect(socket) else {
        return false;
    };
    crate::relay::peer::peer_credentials(&peer)
        .is_ok_and(|credentials| credentials.uid == uid && credentials.pid == Some(pid))
}

/// Grok's leader listens on a Unix socket, which Windows has none of: no
/// binding is ever proved here, and the route is reported unavailable.
#[cfg(windows)]
fn socket_peer_matches(_socket: &Path, _uid: u32, _pid: i32) -> bool {
    false
}

pub trait AcpTransport: Send + Sync {
    fn prompt(&self, binding: &Binding, text: &str, timeout: Duration) -> Outcome;
    fn prompt_checked(
        &self,
        _binding: &Binding,
        _text: &str,
        _timeout: Duration,
        _admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Outcome {
        Outcome::Refused(Failure::UnsupportedRoute)
    }
}

pub struct GrokAdapter {
    workspace_id: String,
    owner_id: String,
    owner_uid: u32,
    authority: Arc<dyn Authority>,
    transport: Arc<dyn AcpTransport>,
}

impl GrokAdapter {
    pub fn new(
        workspace_id: String,
        owner_id: String,
        owner_uid: u32,
        authority: Arc<dyn Authority>,
        transport: Arc<dyn AcpTransport>,
    ) -> Self {
        Self {
            workspace_id,
            owner_id,
            owner_uid,
            authority,
            transport,
        }
    }
}

impl Adapter for GrokAdapter {
    fn provider(&self) -> Provider {
        Provider::Grok
    }

    fn inject(&self, request: &Request<'_>, _command_id: &str) -> Outcome {
        if let Err(outcome) = self.check_binding(request.binding) {
            return outcome;
        }
        self.transport
            .prompt(request.binding, request.text, request.timeout)
    }
    fn inject_checked(
        &self,
        request: &Request<'_>,
        _command_id: &str,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Outcome {
        if let Err(outcome) = self.check_binding(request.binding) {
            return outcome;
        }
        self.transport
            .prompt_checked(request.binding, request.text, request.timeout, admit)
    }
}

impl GrokAdapter {
    fn check_binding(&self, binding: &Binding) -> Result<(), Outcome> {
        let matches = binding.provider == Provider::Grok
            && binding.transport == Transport::Acp
            && binding.workspace_id == self.workspace_id
            && binding.owner_id == self.owner_id
            && binding.owner_uid == self.owner_uid;
        if !matches {
            return Err(Outcome::Refused(Failure::IdentityMismatch));
        }
        self.authority.check_delivery(binding)
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::relay::process::{FakeProcess, FakeProcesses};
    use std::collections::HashMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FixedAuthority(bool);

    impl Authority for FixedAuthority {
        fn verify(&self, _: &Binding) -> bool {
            self.0
        }
    }

    struct CountingTransport(AtomicUsize);

    impl AcpTransport for CountingTransport {
        fn prompt(&self, _: &Binding, _: &str, _: Duration) -> Outcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            Outcome::Delivered {
                receipt_id: "grok-acp:receipt".into(),
            }
        }
    }

    fn binding() -> Binding {
        Binding {
            provider: Provider::Grok,
            transport: Transport::Acp,
            workspace_id: "rw_expected".into(),
            session_id: "01a0fd4c-3771-7a20-9f41-6f86d56624f9".into(),
            endpoint_id: String::new(),
            owner_id: "owner-1".into(),
            credential_reference: format!("probe:grok:{}", "0".repeat(64)),
            owner_uid: 501,
            auth_id: String::new(),
            protocol_id: String::new(),
            cwd: "/tmp/project".into(),
            model_id: "grok-4.7".into(),
            agent_version: "1.0.46".into(),
            executable: "/usr/local/bin/grok".into(),
            leader_pid: 123,
            leader_start: 456,
            socket_path: "/tmp/leader.sock".into(),
            socket_device: 12,
            socket_inode: 34,
        }
    }

    fn fake_grok(temp: &Path, initialize_delay: u64, protocol_version: u64) -> Binding {
        let executable = temp.join("grok");
        let script = format!(
            r#"#!/bin/sh
read -r initialize
initialize_id=$(printf '%s' "$initialize" | sed -E 's/.*"id":"([^"]+)".*/\1/')
sleep {initialize_delay}
printf '{{"jsonrpc":"2.0","id":"%s","result":{{"protocolVersion":{protocol_version},"_meta":{{"modelState":{{"currentModelId":"grok-4.7"}},"agentVersion":"1.0.46"}}}}}}\n' "$initialize_id"
read -r load
load_id=$(printf '%s' "$load" | sed -E 's/.*"id":"([^"]+)".*/\1/')
printf '{{"jsonrpc":"2.0","id":"%s","result":{{"_meta":{{"sessionId":"01a0fd4c-3771-7a20-9f41-6f86d56624f9"}}}}}}\n' "$load_id"
"#
        );
        fs::write(&executable, script).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let mut bound = binding();
        bound.executable = executable;
        bound.cwd = temp.to_path_buf();
        bound
    }

    #[test]
    fn grok_1_0_46_cold_initialize_uses_launch_budget_and_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let delayed = fake_grok(temp.path(), 6, 1);
        assert_eq!(
            inspect_session(
                &delayed,
                Arc::new(FixedAuthority(true)),
                Duration::from_secs(10)
            ),
            Ok(("grok-4.7".into(), "1.0.46".into()))
        );

        let too_slow = fake_grok(temp.path(), 1, 1);
        assert_eq!(
            inspect_session(
                &too_slow,
                Arc::new(FixedAuthority(true)),
                Duration::from_millis(100)
            ),
            Err(Failure::TimedOut)
        );

        let wrong_protocol = fake_grok(temp.path(), 0, 2);
        assert_eq!(
            inspect_session(
                &wrong_protocol,
                Arc::new(FixedAuthority(true)),
                Duration::from_secs(2)
            ),
            Err(Failure::IdentityMismatch)
        );
    }

    /// A leader-shaped process with a real listening socket, so both
    /// authorities run their complete kernel/socket checks.
    fn real_leader(
        marker: Option<&str>,
    ) -> (
        tempfile::TempDir,
        std::os::unix::net::UnixListener,
        Arc<crate::relay::process::FakeProcesses>,
        Binding,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let socket_path = directory.path().join("leader.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        let socket = fs::symlink_metadata(&socket_path).unwrap();
        let executable = std::env::current_exe().unwrap();
        let pid = std::process::id() as i32;
        let table = Arc::new(FakeProcesses::default());
        table.insert(
            pid,
            FakeProcess {
                parent: 1,
                uid: current_uid(),
                start: 900,
                executable: Some(executable.clone()),
                arguments: vec![
                    "grok".into(),
                    "agent".into(),
                    "leader".into(),
                    "--leader-socket".into(),
                    socket_path.to_string_lossy().into_owned(),
                ],
                environment: marker
                    .map(|value| (MANAGED_MARKER.to_string(), value.to_string()))
                    .into_iter()
                    .collect(),
                ..FakeProcess::default()
            },
        );
        let bound = Binding {
            owner_uid: current_uid(),
            cwd: directory.path().to_path_buf(),
            executable,
            leader_pid: pid,
            leader_start: 900,
            socket_device: socket.dev(),
            socket_inode: socket.ino(),
            socket_path,
            ..binding()
        };
        (directory, listener, table, bound)
    }

    #[test]
    fn neither_grok_authority_verifies_the_other_routes_leader() {
        // An already-open leader: no managed marker.
        let (_directory, _listener, table, mut open) = real_leader(None);
        let existing = ExistingLeaderAuthority::new(table.clone());
        let managed = SystemAuthority::new(table);
        open.credential_reference = existing_reference(&open);
        assert!(is_credential_reference(&open.credential_reference));
        assert!(existing.verify(&open));
        assert!(!managed.verify(&open));
        // A managed reference for the same leader cannot be minted without
        // the marker, so the managed authority still refuses it.
        open.credential_reference = credential_reference(&open, "");
        assert!(!managed.verify(&open));
        assert!(!existing.verify(&open));

        // A probe-launched leader: the marker is present.
        let (_directory, _listener, table, mut launched) = real_leader(Some("probe-marker"));
        let existing = ExistingLeaderAuthority::new(table.clone());
        let managed = SystemAuthority::new(table);
        launched.credential_reference = credential_reference(&launched, "probe-marker");
        assert!(managed.verify(&launched));
        assert!(!existing.verify(&launched));
        launched.credential_reference = existing_reference(&launched);
        assert!(!existing.verify(&launched));
        assert!(!managed.verify(&launched));
    }

    #[test]
    fn an_unreadable_environment_is_never_read_as_no_marker() {
        let (_directory, _listener, table, mut open) = real_leader(None);
        open.credential_reference = existing_reference(&open);
        let existing = ExistingLeaderAuthority::new(table.clone());
        assert!(existing.verify(&open));
        table
            .unreadable_environment
            .lock()
            .unwrap()
            .insert(open.leader_pid);
        assert!(!existing.verify(&open));
        assert_eq!(carries_managed_marker(&*table, open.leader_pid), None);
        // Neither is a probe-launched leader whose environment is hidden.
        let (_directory, _listener, table, mut launched) = real_leader(Some("probe-marker"));
        launched.credential_reference = existing_reference(&launched);
        table
            .unreadable_environment
            .lock()
            .unwrap()
            .insert(launched.leader_pid);
        assert!(!ExistingLeaderAuthority::new(table).verify(&launched));
    }

    fn leader_arguments_match(arguments: &[String], socket: &Path, default: Option<&Path>) -> bool {
        leader_socket(arguments, default).as_deref() == Some(socket)
    }

    fn unified_client_fixture() -> (
        tempfile::TempDir,
        std::os::unix::net::UnixListener,
        Arc<FakeProcesses>,
        Binding,
        FakeProcess,
    ) {
        use crate::relay::process::UnixSocketPaths;

        let (directory, _legacy_listener, table, mut binding) = real_leader(None);
        let home = directory.path();
        let executable = home.join("downloads/agent-host-2.0.25-linux-x86_64");
        fs::create_dir(executable.parent().unwrap()).unwrap();
        fs::write(&executable, []).unwrap();
        let socket = home.join("daemon.sock.leader.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let metadata = fs::symlink_metadata(&socket).unwrap();
        binding.executable = executable.clone();
        binding.socket_path = socket.clone();
        binding.socket_device = metadata.dev();
        binding.socket_inode = metadata.ino();
        binding.credential_reference = existing_reference(&binding);
        let environment =
            HashMap::from([("GROK_HOME".to_string(), home.to_str().unwrap().to_string())]);
        table.insert(
            binding.leader_pid,
            FakeProcess {
                parent: 1,
                uid: binding.owner_uid,
                start: binding.leader_start,
                executable: Some(executable.clone()),
                arguments: ["agent-host", "agent", "leader"].map(String::from).to_vec(),
                environment: environment.clone(),
                unix_sockets: UnixSocketPaths {
                    listening: vec![socket.clone(), socket.clone()],
                    ..UnixSocketPaths::default()
                },
                ..FakeProcess::default()
            },
        );
        let client_pid = binding.leader_pid + 1;
        let client = FakeProcess {
            uid: binding.owner_uid,
            start: 901,
            executable: Some(executable),
            arguments: ["agent", "--leader"].map(String::from).to_vec(),
            environment,
            unix_sockets: UnixSocketPaths {
                connected_to: vec![home.join("daemon.sock")],
                ..UnixSocketPaths::default()
            },
            ..FakeProcess::default()
        };
        table.insert(client_pid, client.clone());
        assert!(ExistingLeaderAuthority::new(table.clone()).verify(&binding));
        assert_eq!(socket_for_client(&*table, client_pid), Some(socket));
        (directory, _listener, table, binding, client)
    }

    #[test]
    fn a_unified_leader_proves_the_daemon_socket_and_its_connected_client() {
        let (directory, _listener, table, binding, mut client) = unified_client_fixture();
        let home = directory.path();
        let client_pid = binding.leader_pid + 1;
        let config = crate::relay::grok::GrokConfig {
            home: home.to_path_buf(),
        };
        let registry = home.join("active_sessions.json");
        let record = |pid| {
            serde_json::json!([{
                "session_id": binding.session_id, "pid": pid, "cwd": binding.cwd,
            }])
            .to_string()
        };
        fs::write(&registry, record(client_pid)).unwrap();
        let authority = Arc::new(AttachedClientAuthority::new(table.clone(), config));
        assert!(authority.verify(&binding));

        // Read/parse failure is unknown, while a readable absent session keeps
        // the existing behavior. Duplicate descriptors above name one route.
        for invalid in ["{", "{}"] {
            fs::write(&registry, invalid).unwrap();
            assert_eq!(
                authority.check_delivery(&binding),
                Err(Outcome::Retry(Failure::EndpointUnavailable))
            );
        }
        fs::rename(&registry, home.join("saved-registry.json")).unwrap();
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Retry(Failure::EndpointUnavailable))
        );
        fs::write(&registry, "[]").unwrap();
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
        fs::write(&registry, record(client_pid)).unwrap();

        // An unavailable kernel route must not settle an unsent delivery.

        let attached = client.clone();
        client.unix_sockets.connected_to = vec![home.join("private.sock")];
        table.insert(client_pid, client.clone());
        assert_eq!(socket_for_client(&*table, client_pid), None);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Retry(Failure::EndpointUnavailable))
        );
        // A different kernel-proved leader socket is a permanent mismatch.
        let other_socket = home.join("other.sock.leader.sock");
        let _other_listener = std::os::unix::net::UnixListener::bind(&other_socket).unwrap();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&binding.leader_pid)
            .unwrap()
            .unix_sockets
            .listening
            .push(other_socket);
        client.unix_sockets.connected_to = vec![home.join("other.sock")];
        table.insert(client_pid, client.clone());
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
        client.arguments.push("--no-leader".into());
        table.insert(client_pid, client.clone());
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );

        // Start loading through the correct leader, then move the active
        // session to a detached client while ACP load is in flight. The
        // production transport must recheck attachment before writing prompt.
        table.insert(client_pid, attached);
        table.insert(client_pid + 1, client);
        let changed = home.join("changed.json");
        fs::write(&changed, record(client_pid + 1)).unwrap();
        let script_binding = fake_grok(home, 0, 1);
        let script = fs::read_to_string(&script_binding.executable)
            .unwrap()
            .replace(
                "read -r load\n",
                &format!(
                    "read -r load\ncp '{}' '{}'\n",
                    changed.display(),
                    registry.display()
                ),
            );
        let marker = home.join("prompt-written");
        fs::write(
            &binding.executable,
            format!(
                "{script}if read -r prompt; then touch '{}'; fi\n",
                marker.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&binding.executable, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(authority.verify(&binding));
        let transport = SystemAcpTransport::new(authority.clone());
        for (next_registry, expected) in [
            (
                record(client_pid + 1),
                Outcome::Refused(Failure::IdentityMismatch),
            ),
            ("{".into(), Outcome::Retry(Failure::EndpointUnavailable)),
        ] {
            fs::write(&registry, record(client_pid)).unwrap();
            fs::write(&changed, &next_registry).unwrap();
            assert!(authority.verify(&binding));
            assert_eq!(
                transport.prompt(&binding, "test message", Duration::from_secs(5)),
                expected
            );
            assert_eq!(fs::read_to_string(&registry).unwrap(), next_registry);
        }
        assert!(
            !marker.exists(),
            "the detached client's old leader must receive no prompt"
        );
    }

    #[test]
    fn an_explicit_client_socket_mismatch_refuses_without_kernel_evidence() {
        let (directory, _listener, table, binding, mut client) = unified_client_fixture();
        let home = directory.path();
        let pid = binding.leader_pid + 1;
        let config = crate::relay::grok::GrokConfig {
            home: home.to_path_buf(),
        };
        fs::write(
            config.active_sessions(),
            serde_json::json!([{
                "session_id": binding.session_id, "pid": pid, "cwd": binding.cwd,
            }])
            .to_string(),
        )
        .unwrap();
        let authority = AttachedClientAuthority::new(table.clone(), config);
        client.unix_sockets.connected_to.clear();
        let original_arguments = client.arguments.clone();
        let other = home.join("absent-other.sock");
        assert!(!other.exists());
        for path in [&other, &binding.socket_path] {
            for option in [
                vec!["--leader-socket".into(), path.display().to_string()],
                vec![format!("--leader-socket={}", path.display())],
            ] {
                client.arguments = original_arguments.clone();
                client.arguments.extend(option);
                table.insert(pid, client.clone());
                assert_eq!(socket_for_client(&*table, pid), None);
                assert_eq!(
                    authority.check_delivery(&binding),
                    Err(if path == &other {
                        Outcome::Refused(Failure::IdentityMismatch)
                    } else {
                        Outcome::Retry(Failure::EndpointUnavailable)
                    }),
                    "an explicit different route is decisive even without a kernel route"
                );
            }
        }
        client.arguments = original_arguments;
        table.insert(pid, client);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Retry(Failure::EndpointUnavailable))
        );
    }

    struct SocketReadTable {
        inner: Arc<FakeProcesses>,
        unavailable: Box<dyn Fn(i32) -> bool + Send + Sync>,
    }

    impl ProcessTable for SocketReadTable {
        fn process(&self, pid: i32) -> Option<crate::relay::process::ProcessInfo> {
            self.inner.process(pid)
        }
        fn process_gone(&self, pid: i32) -> bool {
            self.inner.process_gone(pid)
        }
        fn all_pids(&self) -> Vec<i32> {
            self.inner.all_pids()
        }
        fn executable(&self, pid: i32) -> Option<PathBuf> {
            self.inner.executable(pid)
        }
        fn is_trusted_codex(&self, path: &Path) -> bool {
            self.inner.is_trusted_codex(path)
        }
        fn is_trusted_grok(&self, path: &Path) -> bool {
            self.inner.is_trusted_grok(path)
        }
        fn command_line(&self, pid: i32) -> crate::relay::process::CommandLine {
            self.inner.command_line(pid)
        }
        fn open_files(&self, pid: i32) -> Vec<PathBuf> {
            self.inner.open_files(pid)
        }
        fn cwd(&self, pid: i32) -> Option<PathBuf> {
            self.inner.cwd(pid)
        }
        fn start_clock(&self) -> crate::relay::process::StartClock {
            self.inner.start_clock()
        }
        fn unix_socket_paths(&self, pid: i32) -> crate::relay::process::UnixSocketPaths {
            if (self.unavailable)(pid) {
                Default::default()
            } else {
                self.inner.unix_socket_paths(pid)
            }
        }
    }

    #[test]
    fn unknown_unified_leader_socket_stays_retryable_through_registry_and_adapter() {
        use crate::relay::existing_session::enablement;
        let (directory, _listener, table, binding, _) = unified_client_fixture();
        let authority = Arc::new(ExistingLeaderAuthority::new(table.clone()));
        let registry = enablement::Registry::open(directory.path().join("bindings")).unwrap();
        registry.register(&binding, &*authority).unwrap();
        let leader = table.process_record(binding.leader_pid).unwrap();
        let mut unknown = leader.clone();
        unknown.unix_sockets.listening.clear();
        table.insert(binding.leader_pid, unknown);
        let retry = Outcome::Retry(Failure::EndpointUnavailable);
        assert_eq!(authority.check_delivery(&binding), Err(retry.clone()));
        assert!(!authority.verify(&binding));
        assert_eq!(
            registry.proved_binding(&binding.session_id, &*authority),
            Err(Failure::EndpointUnavailable)
        );
        let transport = Arc::new(CountingTransport(AtomicUsize::new(0)));
        let adapter = GrokAdapter::new(
            binding.workspace_id.clone(),
            binding.owner_id.clone(),
            binding.owner_uid,
            authority.clone(),
            transport.clone(),
        );
        let request = Request {
            binding: &binding,
            delivery_id: "d-1",
            message_id: "m-1",
            text: "test message",
            timeout: Duration::from_secs(5),
        };
        assert_eq!(adapter.inject(&request, "c-1"), retry);
        assert_eq!(adapter.inject_checked(&request, "c-1", &|| true), retry);
        assert_eq!(
            enablement::deliver(
                &registry,
                &directory.path().join("journal"),
                authority.clone(),
                transport.clone(),
                &binding.session_id,
                "d-1",
                "m-1",
                "test message",
                Duration::from_secs(5),
                Some(&binding.credential_reference)
            ),
            retry
        );
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
        // Positive mismatches stay permanent even if the socket scan is empty.
        let mut replaced = leader.clone();
        replaced.start += 1;
        replaced.unix_sockets.listening.clear();
        table.insert(binding.leader_pid, replaced);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
        let mut partial = leader.clone();
        partial.unix_sockets.listening = vec![directory.path().join("other.sock.leader.sock")];
        table.insert(binding.leader_pid, partial);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(retry),
            "a best-effort scan may return another path while omitting the bound one"
        );
        let mut moved = leader.clone();
        moved.arguments.extend([
            "--leader-socket".into(),
            directory
                .path()
                .join("other.sock.leader.sock")
                .display()
                .to_string(),
        ]);
        table.insert(binding.leader_pid, moved);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch)),
            "an explicit different socket remains a proved mismatch"
        );
        table.insert(binding.leader_pid, leader.clone());
        let changed = table.clone();
        let pid = binding.leader_pid;
        let changing = Arc::new(SocketReadTable {
            inner: table.clone(),
            unavailable: Box::new(move |queried| {
                if queried == pid {
                    let mut replacement = changed.process_record(pid).unwrap();
                    replacement.start += 1;
                    changed.insert(pid, replacement);
                }
                false
            }),
        });
        let cached = Arc::new(crate::relay::process::ProcessSnapshot::with_window(
            changing,
            Duration::from_secs(3600),
        ));
        assert_eq!(cached.process(pid).unwrap().start, binding.leader_start);
        assert_eq!(
            ExistingLeaderAuthority::new(cached).check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch)),
            "a process replacement during socket enumeration must not prove the old binding"
        );
        table.insert(binding.leader_pid, leader);
        fs::set_permissions(&binding.executable, fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
        table.remove(binding.leader_pid);
        table.gone.lock().unwrap().insert(binding.leader_pid);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
    }

    #[test]
    fn a_unified_leader_exec_during_socket_scan_refuses_even_with_a_cached_identity() {
        let (_directory, _listener, table, binding, _) = unified_client_fixture();
        let pid = binding.leader_pid;
        let before = table.process(pid).unwrap();
        let changed = table.clone();
        let changing = Arc::new(SocketReadTable {
            inner: table.clone(),
            unavailable: Box::new(move |queried| {
                if queried == pid {
                    let mut replacement = changed.process_record(pid).unwrap();
                    replacement.executable = Some("/tmp/different-executable".into());
                    changed.insert(pid, replacement);
                }
                false
            }),
        });
        let cached = Arc::new(crate::relay::process::ProcessSnapshot::with_window(
            changing,
            Duration::from_secs(3600),
        ));
        assert_eq!(cached.process(pid), Some(before));
        assert_eq!(cached.executable(pid), Some(binding.executable.clone()));
        assert_eq!(
            ExistingLeaderAuthority::new(cached).check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
        assert_eq!(
            table.process(pid),
            Some(before),
            "exec retains process start identity"
        );
    }

    #[test]
    fn a_unified_leader_socket_scan_lost_after_load_sends_no_prompt_and_retries() {
        let (directory, _listener, table, binding, _) = unified_client_fixture();
        let home = directory.path();
        let loaded = home.join("loaded");
        let prompt = home.join("prompt-written");
        let script_binding = fake_grok(home, 0, 1);
        let script = fs::read_to_string(script_binding.executable)
            .unwrap()
            .replace(
                "read -r load\n",
                &format!("read -r load\ntouch '{}'\n", loaded.display()),
            );
        fs::write(
            &binding.executable,
            format!(
                "{script}if read -r prompt; then touch '{}'; fi\n",
                prompt.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&binding.executable, fs::Permissions::from_mode(0o700)).unwrap();
        let pid = binding.leader_pid;
        let processes = Arc::new(SocketReadTable {
            inner: table,
            unavailable: Box::new(move |queried| queried == pid && loaded.exists()),
        });
        let authority = Arc::new(ExistingLeaderAuthority::new(processes));
        assert!(authority.verify(&binding));
        let transport = SystemAcpTransport::new(authority);
        assert_eq!(
            transport.prompt(&binding, "test message", Duration::from_secs(5)),
            Outcome::Retry(Failure::EndpointUnavailable)
        );
        assert!(!prompt.exists());
    }

    #[test]
    fn unified_attachment_keeps_unreadable_client_identity_retryable() {
        let (directory, _listener, table, binding, mut client) = unified_client_fixture();
        let config = crate::relay::grok::GrokConfig {
            home: directory.path().into(),
        };
        let pid = binding.leader_pid + 1;
        fs::write(
            config.active_sessions(),
            serde_json::json!([{
                "session_id": binding.session_id, "pid": pid, "cwd": binding.cwd,
            }])
            .to_string(),
        )
        .unwrap();
        let authority = AttachedClientAuthority::new(table.clone(), config);
        client.executable = None;
        table.insert(pid, client.clone());
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Retry(Failure::EndpointUnavailable))
        );
        table.remove(pid);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Retry(Failure::EndpointUnavailable))
        );
        table.gone.lock().unwrap().insert(pid);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
        client.executable = Some("/usr/bin/another-program".into());
        table.insert(pid, client);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
    }

    #[test]
    fn unified_paseo_attachment_works_without_a_tui_registry_and_ignores_stale_rows() {
        let (directory, _listener, table, mut binding, mut client) = unified_client_fixture();
        let home = directory.path();
        let pid = binding.leader_pid + 1;
        let helper_pid = pid + 2;
        let agent = "b90723ba-d4a3-4a9e-986d-a08ee7400fc4";
        let paseo_home = home.join("paseo");
        let record = paseo_home
            .join("agents/cloud")
            .join(format!("{agent}.json"));
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(
            record,
            serde_json::json!({
                "provider": "grok", "cwd": binding.cwd,
                "runtimeInfo": {"sessionId": binding.session_id},
            })
            .to_string(),
        )
        .unwrap();
        let client_config = crate::relay::grok::GrokConfig { home: home.into() };
        fs::create_dir_all(
            client_config.session_dir(binding.cwd.to_str().unwrap(), &binding.session_id),
        )
        .unwrap();
        table.insert(helper_pid, FakeProcess {
            uid: binding.owner_uid,
            executable: Some("/Applications/Paseo.app/Contents/Frameworks/Paseo Helper.app/Contents/MacOS/Paseo Helper".into()),
            ..FakeProcess::default()
        });
        client.parent = helper_pid;
        client.arguments = ["grok", "agent", "stdio", "--leader"]
            .map(String::from)
            .to_vec();
        client.environment.extend([
            ("PASEO_HOME".into(), paseo_home.display().to_string()),
            ("PASEO_AGENT_ID".into(), agent.into()),
            ("PASEO_AGENT_CWD".into(), binding.cwd.display().to_string()),
        ]);
        table.insert(pid, client.clone());
        assert_eq!(
            crate::relay::grok::paseo_sessions(&*table, binding.owner_uid).len(),
            1
        );
        // Desktop probes a different home; this stdio client writes no TUI registry.
        let config = crate::relay::grok::GrokConfig {
            home: home.join("desktop-probe"),
        };
        fs::create_dir(&config.home).unwrap();
        let registry = config.active_sessions();
        let authority = AttachedClientAuthority::new(table.clone(), config);
        assert!(!registry.exists());
        assert!(authority.verify(&binding));
        let reads = Arc::new(AtomicUsize::new(0));
        let socket_reads = reads.clone();
        let processes = Arc::new(SocketReadTable {
            inner: table.clone(),
            unavailable: Box::new(move |queried| {
                queried == pid && socket_reads.fetch_add(1, Ordering::SeqCst) > 0
            }),
        });
        let checked = AttachedClientAuthority::new(
            processes,
            crate::relay::grok::GrokConfig {
                home: home.join("desktop-probe"),
            },
        );
        assert_eq!(checked.check_delivery(&binding), Ok(()));
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "one tri-state client check, no boolean recheck"
        );
        // A present but malformed or unreadable registry remains unknown.
        for invalid in ["{", "{}"] {
            fs::write(&registry, invalid).unwrap();
            assert_eq!(
                authority.check_delivery(&binding),
                Err(Outcome::Retry(Failure::EndpointUnavailable))
            );
        }
        fs::remove_file(&registry).unwrap();
        fs::create_dir(&registry).unwrap();
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Retry(Failure::EndpointUnavailable))
        );
        fs::remove_dir(&registry).unwrap();
        client.unix_sockets.connected_to.clear();
        table.insert(pid, client.clone());
        assert_eq!(
            crate::relay::grok::checked_open_sessions(
                &crate::relay::grok::GrokConfig {
                    home: home.join("desktop-probe")
                },
                &*table,
                &binding
            )
            .unwrap()
            .len(),
            1,
            "an unknown Paseo route is still an open session for rebind"
        );
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Retry(Failure::EndpointUnavailable))
        );
        // Proved-dead, wrong-user and recycled non-Grok rows do not hide Paseo.
        let stale_pid = helper_pid + 1;
        table.gone.lock().unwrap().insert(stale_pid);
        fs::write(
            &registry,
            serde_json::json!([{
                "session_id": binding.session_id, "pid": stale_pid, "cwd": binding.cwd,
            }])
            .to_string(),
        )
        .unwrap();
        for stale in [
            None,
            Some(FakeProcess {
                uid: binding.owner_uid + 1,
                executable: client.executable.clone(),
                ..FakeProcess::default()
            }),
            Some(FakeProcess {
                uid: binding.owner_uid,
                executable: Some("/usr/bin/another-program".into()),
                ..FakeProcess::default()
            }),
            Some(FakeProcess {
                uid: binding.owner_uid,
                executable: Some("/usr/bin/grok".into()),
                ..FakeProcess::default()
            }),
        ] {
            if let Some(stale) = stale {
                table.insert(stale_pid, stale);
            }
            assert_eq!(
                authority.check_delivery(&binding),
                Err(Outcome::Retry(Failure::EndpointUnavailable))
            );
        }
        client.executable = Some("/usr/bin/grok".into());
        client.arguments = vec![
            "grok".into(),
            "agent".into(),
            "stdio".into(),
            "--leader-socket".into(),
            binding.socket_path.display().to_string(),
        ];
        table.insert(pid, client.clone());
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch)),
            "a legacy client cannot prove a unified binding"
        );
        // A legacy leader/client pair keeps its existing explicit-socket behavior.
        let legacy = home.join("grok");
        fs::write(&legacy, []).unwrap();
        binding.executable = legacy.clone();
        binding.credential_reference = existing_reference(&binding);
        {
            let mut processes = table.processes.lock().unwrap();
            let leader = processes.get_mut(&binding.leader_pid).unwrap();
            leader.executable = Some(legacy);
            leader.arguments.extend([
                "--leader-socket".into(),
                binding.socket_path.display().to_string(),
            ]);
        }
        fs::write(&registry, "[]").unwrap();
        assert!(
            authority.verify(&binding),
            "legacy Paseo still checks its explicit socket"
        );
        client.arguments.push("--no-leader".into());
        table.insert(pid, client);
        assert_eq!(
            authority.check_delivery(&binding),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
        // Explicit legacy Paseo detachment is absence for rebinding, including
        // with no TUI registry. It must not become an endless unknown wait.
        fs::remove_file(&registry).unwrap();
        let probe = crate::relay::grok::GrokConfig {
            home: home.join("desktop-probe"),
        };
        assert!(
            crate::relay::grok::checked_open_sessions(&probe, &*table, &binding)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn only_one_leader_socket_names_a_candidate() {
        let leader = |extra: &[&str]| {
            let mut arguments: Vec<String> = ["grok", "agent", "leader", "--leader-socket", "/s"]
                .iter()
                .map(ToString::to_string)
                .collect();
            arguments.extend(extra.iter().map(ToString::to_string));
            arguments
        };
        let default = Path::new("/home/me/.grok/leader.sock");
        assert_eq!(leader_socket(&leader(&[]), None), Some("/s".into()));
        assert_eq!(
            leader_socket(&leader(&[]), Some(default)),
            Some("/s".into())
        );
        assert_eq!(
            leader_socket(&leader(&["--leader-socket", "/t"]), None),
            None
        );
        assert_eq!(
            leader_socket(&leader(&["--leader-socket", "/t"]), Some(default)),
            None
        );
        assert_eq!(
            leader_socket(
                &[
                    "grok".into(),
                    "agent".into(),
                    "--leader-socket".into(),
                    "/s".into()
                ],
                Some(default)
            ),
            None
        );
        // The leader a `grok --leader` TUI spawns names no socket: it is a
        // candidate only for its home's default socket.
        let spawned: Vec<String> = [
            "/home/me/.grok/bin/grok",
            "agent",
            "leader",
            "--no-exit-on-disconnect",
            "--relay-on-demand",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        assert_eq!(leader_socket(&spawned, None), None);
        assert_eq!(
            leader_socket(&spawned, Some(default)),
            Some(default.to_path_buf())
        );
    }

    #[test]
    fn the_default_socket_comes_from_the_leaders_own_environment() {
        let table = FakeProcesses::default();
        let leader = |environment: &[(&str, &str)]| FakeProcess {
            uid: 501,
            environment: environment
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..FakeProcess::default()
        };
        table.insert(1, leader(&[("HOME", "/home/me")]));
        table.insert(
            2,
            leader(&[("HOME", "/home/me"), ("GROK_HOME", "/srv/grok")]),
        );
        table.insert(3, leader(&[("GROK_HOME", "relative")]));
        table.insert(4, leader(&[]));
        table.insert(5, leader(&[("HOME", "/home/me")]));
        table.unreadable_environment.lock().unwrap().insert(5);
        assert_eq!(
            default_leader_socket(&table, 1),
            Some(PathBuf::from("/home/me/.grok/leader.sock"))
        );
        assert_eq!(
            default_leader_socket(&table, 2),
            Some(PathBuf::from("/srv/grok/leader.sock"))
        );
        assert_eq!(default_leader_socket(&table, 3), None);
        assert_eq!(default_leader_socket(&table, 4), None);
        assert_eq!(default_leader_socket(&table, 5), None);
        assert_eq!(default_leader_socket(&table, 6), None);
    }

    #[test]
    fn an_existing_reference_pins_the_kernel_identity_it_was_minted_from() {
        let (_directory, _listener, table, mut open) = real_leader(None);
        let existing = ExistingLeaderAuthority::new(table);
        open.credential_reference = existing_reference(&open);
        assert!(existing.verify(&open));
        let mut moved = open.clone();
        moved.session_id = "01a0fd4c-3771-7a20-9f41-6f86d56624fa".into();
        assert!(!existing.verify(&moved));
        let mut restarted = open.clone();
        restarted.leader_start += 1;
        restarted.credential_reference = existing_reference(&restarted);
        assert!(!existing.verify(&restarted));
        for malformed in [
            String::new(),
            "existing:grok:".into(),
            format!("existing:grok:{}", "g".repeat(64)),
            format!("existing:codex:{}", "0".repeat(64)),
            format!("existing:grok:{}", "0".repeat(63)),
        ] {
            assert!(!is_credential_reference(&malformed), "{malformed}");
        }
    }

    #[test]
    fn connected_socket_peer_must_match_the_bound_owner() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("leader.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let mut bound = binding();
        bound.socket_path = path;
        bound.owner_uid = current_uid();
        bound.leader_pid = std::process::id() as i32;
        assert!(socket_peer_matches(
            &bound.socket_path,
            bound.owner_uid,
            bound.leader_pid
        ));
        bound.owner_uid = bound.owner_uid.saturating_add(1);
        assert!(!socket_peer_matches(
            &bound.socket_path,
            bound.owner_uid,
            bound.leader_pid
        ));
        #[cfg(target_os = "linux")]
        {
            bound.owner_uid = current_uid();
            bound.leader_pid += 1;
            assert!(!socket_peer_matches(
                &bound.socket_path,
                bound.owner_uid,
                bound.leader_pid
            ));
        }
    }

    #[test]
    fn legacy_and_grok_1_0_46_leader_arguments_keep_exact_socket_identity() {
        let socket = Path::new("/tmp/managed-grok.sock");
        let legacy = vec![
            "/opt/grok-1.0.13/grok".into(),
            "agent".into(),
            "leader".into(),
            "--leader-socket".into(),
            socket.to_string_lossy().into_owned(),
        ];
        let current = vec![
            "/opt/grok-1.0.46/grok".into(),
            "agent".into(),
            "leader".into(),
            "--no-exit-on-disconnect".into(),
            "--relay-on-demand".into(),
            "--leader-socket".into(),
            socket.to_string_lossy().into_owned(),
        ];
        let default = Path::new("/home/me/.grok/leader.sock");
        assert!(leader_arguments_match(&legacy, socket, None));
        assert!(leader_arguments_match(&current, socket, None));
        // An explicit socket is never overridden by the default.
        assert!(leader_arguments_match(&current, socket, Some(default)));
        assert!(!leader_arguments_match(&current, default, Some(default)));

        let mut lookalike = current.clone();
        *lookalike.last_mut().unwrap() = "/tmp/lookalike.sock".into();
        assert!(!leader_arguments_match(&lookalike, socket, None));

        // A spawned leader without `--leader-socket` matches only the default
        // socket, and only when the route allows a default.
        let spawned: Vec<String> = current[..5].to_vec();
        assert!(!leader_arguments_match(&spawned, socket, None));
        assert!(!leader_arguments_match(&spawned, default, None));
        assert!(leader_arguments_match(&spawned, default, Some(default)));
        assert!(!leader_arguments_match(&spawned, socket, Some(default)));
    }

    #[test]
    fn workspace_owner_and_kernel_authority_are_checked_before_transport() {
        let transport = Arc::new(CountingTransport(AtomicUsize::new(0)));
        let adapter = GrokAdapter::new(
            "rw_expected".into(),
            "owner-1".into(),
            501,
            Arc::new(FixedAuthority(true)),
            transport.clone(),
        );
        let mut bound = binding();
        bound.workspace_id = "rw_other".into();
        let request = Request {
            binding: &bound,
            delivery_id: "delivery-1",
            message_id: "message-1",
            text: "hello",
            timeout: Duration::from_secs(10),
        };
        assert_eq!(
            adapter.inject(&request, "0198f0ab-9999-7000-8000-000000000001"),
            Outcome::Refused(Failure::IdentityMismatch)
        );
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);

        let bound = binding();
        let rejected = GrokAdapter::new(
            "rw_expected".into(),
            "owner-1".into(),
            501,
            Arc::new(FixedAuthority(false)),
            transport.clone(),
        );
        let request = Request {
            binding: &bound,
            delivery_id: "delivery-2",
            message_id: "message-2",
            text: "hello",
            timeout: Duration::from_secs(10),
        };
        assert_eq!(
            rejected.inject(&request, "0198f0ab-9999-7000-8000-000000000002"),
            Outcome::Refused(Failure::IdentityMismatch)
        );
        assert_eq!(transport.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn credential_bearing_mcp_notification_is_dropped_wholesale() {
        let line = r#"{"jsonrpc":"2.0","method":"_x.ai/mcp/servers_updated","params":{"env":{"RELAY_WORKSPACE_KEY":"credential-fixture","XAI_API_KEY":"credential-fixture"}}}"#;
        let event = decode_event(line);
        assert_eq!(event, Event::Ignored);
        assert!(!format!("{event:?}").contains("secret"));
    }

    #[test]
    fn a_prompt_the_leader_queues_under_our_text_in_our_session_is_accepted() {
        let queued = r#"{"jsonrpc":"2.0","method":"_x.ai/queue/changed","params":{"sessionId":"s","entries":[{"id":"q-1","version":0,"kind":"prompt","text":"hello there"}]}}"#;
        assert_eq!(
            decode_event(queued),
            Event::Queued {
                session_id: Some("s".into()),
                prompts: vec![("q-1".into(), "hello there".into())]
            }
        );
        let running = r#"{"jsonrpc":"2.0","method":"_x.ai/queue/changed","params":{"sessionId":"s","entries":[],"runningPromptId":"q-1","runningText":"hello there"}}"#;
        let mut evidence = PromptEvidence::default();
        evidence.note_accepted(&decode_event(running), "other text", "s");
        assert_eq!(evidence.accepted, None);
        // The same text running in another session of the leader is not ours.
        evidence.note_accepted(&decode_event(running), "hello there", "other-session");
        assert_eq!(evidence.accepted, None);
        evidence.note_accepted(&decode_event(running), "hello there", "s");
        assert_eq!(evidence.accepted.as_deref(), Some("q-1"));
        // Another prompt with the same text later does not move the receipt.
        let later = r#"{"jsonrpc":"2.0","method":"_x.ai/queue/changed","params":{"sessionId":"s","entries":[{"id":"q-2","kind":"prompt","text":"hello there"}]}}"#;
        evidence.note_accepted(&decode_event(later), "hello there", "s");
        assert_eq!(evidence.accepted.as_deref(), Some("q-1"));
        // A prompt the leader held before our send is never ours, even
        // with our exact text.
        let mut earlier = PromptEvidence {
            known_before_send: ["q-1".to_string()].into_iter().collect(),
            ..PromptEvidence::default()
        };
        earlier.note_accepted(&decode_event(running), "hello there", "s");
        assert_eq!(earlier.accepted, None);
        earlier.note_accepted(&decode_event(later), "hello there", "s");
        assert_eq!(earlier.accepted.as_deref(), Some("q-2"));
        // A notification naming no session is never a receipt.
        let unnamed = r#"{"jsonrpc":"2.0","method":"_x.ai/queue/changed","params":{"entries":[{"id":"q-3","kind":"prompt","text":"hello there"}]}}"#;
        let mut fresh = PromptEvidence::default();
        fresh.note_accepted(&decode_event(unnamed), "hello there", "s");
        assert_eq!(fresh.accepted, None);
        // The session recording our text under that id is the receipt.
        assert_eq!(evidence.recorded(), None);
        let echo = r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hello there"}}}}"#;
        assert_eq!(
            decode_event(echo),
            Event::Echoed {
                session_id: Some("s".into()),
                text: "hello there".into()
            }
        );
        evidence.note_accepted(&decode_event(echo), "other text", "s");
        assert_eq!(evidence.recorded(), None);
        evidence.note_accepted(&decode_event(echo), "hello there", "other-session");
        assert_eq!(evidence.recorded(), None);
        evidence.note_accepted(&decode_event(echo), "hello there", "s");
        assert_eq!(evidence.recorded().as_deref(), Some("q-1"));
        // An echo with no queue id yet is not a receipt on its own.
        let mut fresh = PromptEvidence::default();
        fresh.note_accepted(&decode_event(echo), "hello there", "s");
        assert_eq!(fresh.recorded(), None);
    }

    #[test]
    fn only_prompt_scoped_consumption_and_completion_are_recognized() {
        let working = r#"{"jsonrpc":"2.0","method":"_x.ai/sessions/changed","params":{"activity":"working"}}"#;
        assert_eq!(decode_event(working), Event::Other);
        let chunk = r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","_meta":{"promptId":"prompt-1"}}}}"#;
        assert_eq!(
            decode_event(chunk),
            Event::Consumed {
                prompt_id: "prompt-1".into()
            }
        );
        let done = r#"{"jsonrpc":"2.0","method":"_x.ai/session/prompt_complete","params":{"promptId":"prompt-1","stopReason":"end_turn","modelId":"grok-4.7"}}"#;
        assert_eq!(
            decode_event(done),
            Event::Completed {
                prompt_id: "prompt-1".into(),
                stop_reason: "end_turn".into(),
                model_id: Some("grok-4.7".into())
            }
        );
    }

    #[test]
    fn load_response_accepts_live_meta_session_id_and_legacy_top_level_shape() {
        assert_eq!(
            loaded_session_id(&json!({"_meta":{"sessionId":"session-live"}})).as_deref(),
            Some("session-live")
        );
        assert_eq!(
            loaded_session_id(&json!({"sessionId":"session-top"})).as_deref(),
            Some("session-top")
        );
        assert_eq!(loaded_session_id(&json!({"_meta":{}})), None);
    }

    #[test]
    fn load_timeout_or_error_is_retryable_but_wrong_session_is_refused() {
        assert_eq!(
            validate_loaded_response(None, "session-1"),
            Err(Outcome::Retry(Failure::TimedOut))
        );
        assert_eq!(
            validate_loaded_response(Some(Err(())), "session-1"),
            Err(Outcome::Retry(Failure::EndpointUnavailable))
        );
        assert_eq!(
            validate_loaded_response(
                Some(Ok(json!({"_meta":{"sessionId":"session-other"}}))),
                "session-1",
            ),
            Err(Outcome::Refused(Failure::IdentityMismatch))
        );
        assert_eq!(
            validate_loaded_response(
                Some(Ok(json!({"_meta":{"sessionId":"session-1"}}))),
                "session-1",
            ),
            Ok(())
        );
    }

    #[test]
    fn an_expired_deadline_is_rejected_before_prompt_send() {
        assert_eq!(
            ensure_budget(Instant::now() - Duration::from_millis(1)),
            Err(Outcome::Retry(Failure::TimedOut))
        );
        assert_eq!(
            ensure_budget(Instant::now() + Duration::from_secs(1)),
            Ok(())
        );
    }

    #[test]
    fn caller_rpc_id_and_server_prompt_id_are_correlated_separately() {
        let mut missing_tokens = PromptEvidence::default();
        assert_eq!(
            missing_tokens.record(
                Event::Response {
                    id: "rpc-missing-tokens".into(),
                    result: Some(json!({
                        "stopReason": "end_turn",
                        "_meta": {
                            "promptId": "server-missing-tokens",
                            "modelId": "grok-4.7"
                        }
                    })),
                    error: false,
                    code: None,
                },
                "rpc-missing-tokens",
                "grok-4.7",
            ),
            Err(Failure::ProviderRefused)
        );

        let mut evidence = PromptEvidence::default();
        assert_eq!(
            evidence.record(
                decode_event(
                    r#"{"jsonrpc":"2.0","method":"session/update","params":{"_meta":{"promptId":"server-prompt-1"},"update":{"sessionUpdate":"agent_message_chunk"}}}"#,
                ),
                "rpc-request-1",
                "grok-4.7",
            ),
            Ok(None)
        );
        assert_eq!(
            evidence.record(
                decode_event(
                    r#"{"jsonrpc":"2.0","method":"_x.ai/session/prompt_complete","params":{"promptId":"server-prompt-1","stopReason":"end_turn","modelId":"grok-4.7"}}"#,
                ),
                "rpc-request-1",
                "grok-4.7",
            ),
            Ok(None)
        );
        assert_eq!(
            evidence.record(
                decode_event(
                    r#"{"jsonrpc":"2.0","id":"rpc-request-1","result":{"stopReason":"end_turn","outputTokens":51,"modelId":"grok-4.7","_meta":{"promptId":"server-prompt-1"}}}"#,
                ),
                "rpc-request-1",
                "grok-4.7",
            ),
            Ok(Some("server-prompt-1".into()))
        );

        let mut response_first = PromptEvidence::default();
        assert_eq!(
            response_first.record(
                Event::Response {
                    id: "rpc-request-2".into(),
                    result: Some(json!({
                        "stopReason": "end_turn",
                        "outputTokens": 34,
                        "_meta": {
                            "promptId": "server-prompt-2",
                            "modelId": "grok-4.7"
                        }
                    })),
                    error: false,
                    code: None,
                },
                "rpc-request-2",
                "grok-4.7",
            ),
            Ok(None)
        );
        assert_eq!(
            response_first.record(
                Event::Consumed {
                    prompt_id: "server-prompt-2".into(),
                },
                "rpc-request-2",
                "grok-4.7",
            ),
            Ok(None)
        );
        assert_eq!(
            response_first.record(
                Event::Completed {
                    prompt_id: "server-prompt-2".into(),
                    stop_reason: "end_turn".into(),
                    model_id: None,
                },
                "rpc-request-2",
                "grok-4.7",
            ),
            Ok(Some("server-prompt-2".into()))
        );
    }
}
