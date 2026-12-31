//! Muse MSP delivery for sessions owned by a long-lived desktop host.
//!
//! This module deliberately does not attach to an arbitrary Muse TUI. The
//! desktop owns one `muse serve` process and exposes only a private Unix
//! control socket. The adapter binds that socket and host generation to the
//! Relay workspace, local uid, session, workspace root, model, schema and a
//! non-secret credential-principal reference.

mod frames;
mod host;
mod msp;
mod wire;

pub use host::HostManager;
pub use msp::SystemMspHost;
pub use wire::{ControlTransport, SystemControlTransport};

#[cfg(test)]
use frames::{msp_frame_channel, read_msp_frames, read_msp_frames_with_limit};
#[cfg(test)]
use host::{socket_identity, BoundSocketGuard};
#[cfg(test)]
use msp::{classify_msp_error, ChildGuard, TurnProof};
#[cfg(test)]
use wire::{ControlRequest, WireBinding};

use super::platform;
use super::platform::{FileTypeExt, MetadataExt, UnixStream};
use super::{Adapter, Binding, Failure, Journal, Outcome, Provider, Request, Transport};
use crate::relay::peer::current_uid;
use crate::relay::process::{ProcessTable, SystemProcesses};
use std::fs;
use std::sync::Arc;
use std::time::Duration;

const CONTROL_VERSION: u32 = 1;
const MAX_CONTROL_FRAME: u64 = 131_072;
const MAX_MSP_FRAME: usize = 8 * 1024 * 1024;
const MAX_BUFFERED_MSP_FRAMES: usize = 256;
const MAX_RECEIPT_ID: usize = 256;
const MUSE_RECEIPT_PREFIX: &str = "muse-msp:";

/// The kernel-reported uid and pid at the other end of a control socket.
struct Peer {
    uid: u32,
    pid: Option<i32>,
}

#[cfg(unix)]
fn peer_of(socket: &UnixStream) -> std::io::Result<Peer> {
    crate::relay::peer::peer_credentials(socket).map(|peer| Peer {
        uid: peer.uid,
        pid: peer.pid,
    })
}

/// No Unix socket ever connects on Windows (`platform::UnixStream` has no
/// value), where Muse is reported unavailable.
#[cfg(windows)]
fn peer_of(socket: &UnixStream) -> std::io::Result<Peer> {
    match *socket {}
}

pub trait Authority: Send + Sync {
    fn verify(&self, binding: &Binding) -> bool;
}

/// Kernel-backed verification of the exact app-owned host and control socket.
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

impl Authority for SystemAuthority {
    fn verify(&self, binding: &Binding) -> bool {
        if binding.provider != Provider::Muse
            || binding.transport != Transport::Msp
            || binding.owner_uid != current_uid()
        {
            return false;
        }
        let Some(process) = self.processes.process(binding.leader_pid) else {
            return false;
        };
        if process.uid != binding.owner_uid || process.start != binding.leader_start {
            return false;
        }
        // `leader_pid` is the app-owned control host; `executable` is the
        // exact Muse binary that host is allowed to supervise. The socket peer
        // check below binds the former, and immutable path metadata binds the
        // latter without pretending the two processes are one.
        if !fs::metadata(&binding.executable).is_ok_and(|metadata| {
            metadata.is_file()
                && (metadata.uid() == 0 || metadata.uid() == binding.owner_uid)
                && metadata.mode() & 0o022 == 0
        }) {
            return false;
        }
        let socket = fs::symlink_metadata(&binding.socket_path);
        let workspace = fs::symlink_metadata(&binding.cwd);
        socket.is_ok_and(|metadata| {
            metadata.file_type().is_socket()
                && metadata.uid() == binding.owner_uid
                && metadata.mode() & 0o077 == 0
                && metadata.dev() == binding.socket_device
                && metadata.ino() == binding.socket_inode
        }) && workspace
            .is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == binding.owner_uid)
            && self.processes.process(binding.leader_pid) == Some(process)
    }
}

/// Client-side adapter. It never starts a Muse process and therefore cannot
/// accidentally contend for a foreign TUI's writer lease.
pub struct MuseMspAdapter {
    workspace_id: String,
    owner_id: String,
    owner_uid: u32,
    endpoint_id: String,
    auth_id: String,
    authority: Arc<dyn Authority>,
    transport: Arc<dyn ControlTransport>,
}

/// Identity and dependencies needed to construct a [`MuseMspAdapter`].
pub struct MuseMspConfig {
    pub workspace_id: String,
    pub owner_id: String,
    pub owner_uid: u32,
    pub endpoint_id: String,
    pub auth_id: String,
    pub authority: Arc<dyn Authority>,
    pub transport: Arc<dyn ControlTransport>,
}

impl MuseMspAdapter {
    pub fn new(config: MuseMspConfig) -> Self {
        Self {
            workspace_id: config.workspace_id,
            owner_id: config.owner_id,
            owner_uid: config.owner_uid,
            endpoint_id: config.endpoint_id,
            auth_id: config.auth_id,
            authority: config.authority,
            transport: config.transport,
        }
    }

    fn send(&self, request: &Request<'_>, command_id: &str, replay: bool) -> Outcome {
        let binding = request.binding;
        if binding.provider != Provider::Muse
            || binding.transport != Transport::Msp
            || binding.workspace_id != self.workspace_id
            || binding.owner_id != self.owner_id
            || binding.owner_uid != self.owner_uid
            || binding.endpoint_id != self.endpoint_id
            || binding.auth_id != self.auth_id
            || !self.authority.verify(binding)
        {
            return Outcome::Refused(Failure::IdentityMismatch);
        }
        self.transport
            .turn(request, command_id, &Journal::request_hash(request), replay)
    }
}

impl Adapter for MuseMspAdapter {
    fn provider(&self) -> Provider {
        Provider::Muse
    }

    fn inject(&self, request: &Request<'_>, command_id: &str) -> Outcome {
        self.send(request, command_id, false)
    }

    fn replay(&self, request: &Request<'_>, command_id: &str) -> Outcome {
        self.send(request, command_id, true)
    }
}

pub trait MspEngine: Send {
    fn submit(
        &mut self,
        session_id: &str,
        command_id: &str,
        request_hash: &str,
        text: &str,
        replay: bool,
        timeout: Duration,
    ) -> Outcome;
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::super::platform::{CommandExt, PermissionsExt, UnixListener};
    use super::*;
    use crate::relay::process::ProcessInfo;
    use serde_json::{json, Value};
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Instant;

    struct FixedAuthority(bool);
    impl Authority for FixedAuthority {
        fn verify(&self, _: &Binding) -> bool {
            self.0
        }
    }

    struct RecordingTransport {
        calls: Mutex<Vec<(String, String, bool)>>,
    }

    impl ControlTransport for RecordingTransport {
        fn turn(
            &self,
            _: &Request<'_>,
            command_id: &str,
            request_hash: &str,
            replay: bool,
        ) -> Outcome {
            self.calls
                .lock()
                .unwrap()
                .push((command_id.into(), request_hash.into(), replay));
            Outcome::Delivered {
                receipt_id: format!("muse-msp:{command_id}:turn"),
            }
        }
    }

    fn binding(socket: &Path) -> Binding {
        let executable = std::env::current_exe().unwrap();
        let process = SystemProcesses::default()
            .process(std::process::id() as i32)
            .unwrap_or(ProcessInfo {
                pid: std::process::id() as i32,
                parent: 1,
                uid: current_uid(),
                start: 1,
            });
        Binding {
            provider: Provider::Muse,
            transport: Transport::Msp,
            workspace_id: "rw_expected".into(),
            session_id: "0198f0aa-1111-7000-8000-0000000000aa".into(),
            owner_id: "owner-1".into(),
            credential_reference: String::new(),
            owner_uid: current_uid(),
            endpoint_id: "muse-host-generation-1".into(),
            auth_id: "account:principal-1".into(),
            protocol_id: "sha256:c8d1a2a1866814e220fd396d382a9a75861412feee884b5021b2ee359bd3dc59"
                .into(),
            cwd: socket.parent().unwrap().into(),
            model_id: "muse-large-2".into(),
            agent_version: "1.4.0".into(),
            executable,
            leader_pid: process.pid,
            leader_start: process.start,
            socket_path: socket.into(),
            socket_device: 0,
            socket_inode: 0,
        }
    }

    fn request<'a>(binding: &'a Binding, text: &'a str) -> Request<'a> {
        Request {
            binding,
            delivery_id: "delivery-1",
            message_id: "message-1",
            text,
            timeout: Duration::from_secs(5),
        }
    }

    #[test]
    fn adapter_refuses_wrong_host_workspace_or_auth_before_transport() {
        let transport = Arc::new(RecordingTransport {
            calls: Mutex::new(vec![]),
        });
        let adapter = MuseMspAdapter::new(MuseMspConfig {
            workspace_id: "rw_expected".into(),
            owner_id: "owner-1".into(),
            owner_uid: current_uid(),
            endpoint_id: "muse-host-generation-1".into(),
            auth_id: "account:principal-1".into(),
            authority: Arc::new(FixedAuthority(true)),
            transport: transport.clone(),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut bound = binding(&directory.path().join("control.sock"));
        bound.endpoint_id = "stale-host".into();
        assert_eq!(
            adapter.inject(
                &request(&bound, "hello"),
                "0198f0ab-9999-7000-8000-000000000001"
            ),
            Outcome::Refused(Failure::IdentityMismatch)
        );
        bound.endpoint_id = "muse-host-generation-1".into();
        bound.auth_id = "other-principal".into();
        assert_eq!(
            adapter.inject(
                &request(&bound, "hello"),
                "0198f0ab-9999-7000-8000-000000000002"
            ),
            Outcome::Refused(Failure::IdentityMismatch)
        );
        assert!(transport.calls.lock().unwrap().is_empty());
    }

    type EngineCall = (String, String, String, bool);

    #[derive(Default)]
    struct FakeEngine {
        calls: Arc<Mutex<Vec<EngineCall>>>,
    }

    impl MspEngine for FakeEngine {
        fn submit(
            &mut self,
            session_id: &str,
            command_id: &str,
            request_hash: &str,
            _text: &str,
            replay: bool,
            _: Duration,
        ) -> Outcome {
            self.calls.lock().unwrap().push((
                session_id.into(),
                command_id.into(),
                request_hash.into(),
                replay,
            ));
            Outcome::Delivered {
                receipt_id: format!("muse-msp:{command_id}:turn"),
            }
        }
    }

    #[test]
    fn private_socket_round_trip_binds_session_and_echoes_receipt() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let calls = Arc::new(Mutex::new(vec![]));
        let engine = FakeEngine {
            calls: calls.clone(),
        };
        let manager = Arc::new(
            HostManager::bind(binding(&directory.path().join("control.sock")), engine).unwrap(),
        );
        let bound = manager.binding().clone();
        let abandoned_request = request(&bound, "abandoned");
        let mut abandoned = UnixStream::connect(&bound.socket_path).unwrap();
        serde_json::to_writer(
            &mut abandoned,
            &ControlRequest {
                version: CONTROL_VERSION,
                binding: WireBinding::of(&bound).unwrap(),
                command_id: "0198f0ab-9999-7000-8000-000000000002".into(),
                request_hash: Journal::request_hash(&abandoned_request),
                message_id: abandoned_request.message_id.into(),
                text: abandoned_request.text.into(),
                timeout_ms: 5_000,
                replay: false,
            },
        )
        .unwrap();
        abandoned.write_all(b"\n").unwrap();
        abandoned.flush().unwrap();
        abandoned.shutdown(std::net::Shutdown::Both).unwrap();
        manager
            .serve_one()
            .expect("a disconnected client does not terminate the host");

        let server = manager.clone();
        let thread = std::thread::spawn(move || server.serve_one().unwrap());
        let outcome = SystemControlTransport.turn(
            &request(&bound, "hello"),
            "0198f0ab-9999-7000-8000-000000000003",
            &Journal::request_hash(&request(&bound, "hello")),
            false,
        );
        thread.join().unwrap();
        assert_eq!(
            outcome,
            Outcome::Delivered {
                receipt_id: "muse-msp:0198f0ab-9999-7000-8000-000000000003:turn".into()
            }
        );
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert_eq!(
            fs::metadata(&bound.socket_path).unwrap().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn host_bind_reclaims_only_an_inactive_owned_socket() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("control.sock");

        let stale = UnixListener::bind(&path).unwrap();
        drop(stale);
        assert!(path.exists());
        // Other tests spawn helper children in parallel. On platforms where
        // CLOEXEC is installed just after socket creation, let any transient
        // inherited descriptor close before proving stale-path recovery.
        std::thread::sleep(Duration::from_millis(50));
        let manager = HostManager::bind(binding(&path), FakeEngine::default()).unwrap();
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_socket());
        drop(manager);
        assert!(!path.exists());

        let live = UnixListener::bind(&path).unwrap();
        let error = HostManager::bind(binding(&path), FakeEngine::default())
            .err()
            .unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        assert!(UnixStream::connect(&path).is_ok());
        drop(live);
        fs::remove_file(&path).unwrap();

        fs::write(&path, b"do not replace").unwrap();
        let error = HostManager::bind(binding(&path), FakeEngine::default())
            .err()
            .unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"do not replace");
    }

    #[test]
    fn a_failed_post_bind_construction_removes_the_exact_socket() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        let guard = BoundSocketGuard {
            path: path.clone(),
            identity: socket_identity(&metadata),
            armed: true,
        };
        drop(guard);
        assert!(!path.exists());
        drop(listener);
    }

    #[test]
    fn control_host_refuses_changed_payload_hash_without_calling_msp() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let calls = Arc::new(Mutex::new(vec![]));
        let manager = Arc::new(
            HostManager::bind(
                binding(&directory.path().join("control.sock")),
                FakeEngine {
                    calls: calls.clone(),
                },
            )
            .unwrap(),
        );
        let bound = manager.binding().clone();
        let server = manager.clone();
        let thread = std::thread::spawn(move || server.serve_one().unwrap());
        let outcome = SystemControlTransport.turn(
            &request(&bound, "changed"),
            "0198f0ab-9999-7000-8000-000000000004",
            &Journal::request_hash(&request(&bound, "original")),
            true,
        );
        thread.join().unwrap();
        assert_eq!(outcome, Outcome::Refused(Failure::RequestConflict));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn client_refuses_a_control_frame_that_json_escaping_pushes_over_the_wire_limit() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let calls = Arc::new(Mutex::new(vec![]));
        let manager = Arc::new(
            HostManager::bind(
                binding(&directory.path().join("control.sock")),
                FakeEngine {
                    calls: calls.clone(),
                },
            )
            .unwrap(),
        );
        let bound = manager.binding().clone();
        let text = "\0".repeat(64 * 1024);
        let request = request(&bound, &text);
        let server = manager.clone();
        let thread = std::thread::spawn(move || server.serve_one().unwrap());
        assert_eq!(
            SystemControlTransport.turn(
                &request,
                "0198f0ab-9999-7000-8000-00000000000a",
                &Journal::request_hash(&request),
                false,
            ),
            Outcome::Refused(Failure::ProviderRefused)
        );
        thread.join().unwrap();
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn control_host_drops_an_oversized_frame_without_calling_msp() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let calls = Arc::new(Mutex::new(vec![]));
        let manager = Arc::new(
            HostManager::bind(
                binding(&directory.path().join("control.sock")),
                FakeEngine {
                    calls: calls.clone(),
                },
            )
            .unwrap(),
        );
        let bound = manager.binding().clone();
        let server = manager.clone();
        let thread = std::thread::spawn(move || server.serve_one().unwrap());
        let mut socket = UnixStream::connect(&bound.socket_path).unwrap();
        socket
            .write_all(&vec![b'x'; MAX_CONTROL_FRAME as usize])
            .unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        thread.join().unwrap();
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn control_client_refuses_a_same_owner_listener_with_the_wrong_peer_pid() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("control.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        let mut bound = binding(&path);
        bound.socket_device = metadata.dev();
        bound.socket_inode = metadata.ino();
        bound.leader_pid = bound.leader_pid.saturating_add(1);
        let request = request(&bound, "hello");
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut bytes = Vec::new();
            socket.read_to_end(&mut bytes).unwrap();
            bytes
        });
        assert_eq!(
            SystemControlTransport.turn(
                &request,
                "0198f0ab-9999-7000-8000-00000000000b",
                &Journal::request_hash(&request),
                false,
            ),
            Outcome::Refused(Failure::IdentityMismatch)
        );
        assert!(server.join().unwrap().is_empty());
    }

    fn frame(raw: &str) -> Value {
        serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn structured_msp_errors_refuse_conflicts_and_wrong_sessions() {
        assert_eq!(
            classify_msp_error(&json!({
                "error": {
                    "code": -32030,
                    "message": "command rejected",
                    "data": {
                        "kind": "commandRejected",
                        "reason": "command_id_conflict"
                    }
                }
            })),
            Failure::RequestConflict
        );
        assert_eq!(
            classify_msp_error(&json!({
                "error": {
                    "code": -32021,
                    "message": "session in use",
                    "data": {"kind": "sessionInUse"}
                }
            })),
            Failure::IdentityMismatch
        );
    }

    #[test]
    fn idle_notifications_are_discarded_and_overflow_keeps_the_reader_live() {
        let input = format!(
            "{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","method":"session/tokenUsage","params":{"tokens":1}}),
            json!({"jsonrpc":"2.0","id":1,"result":{}}),
            json!({"jsonrpc":"2.0","id":2,"result":{}})
        );
        let (sender, events) = msp_frame_channel(1);
        read_msp_frames(std::io::Cursor::new(input), sender);
        assert_eq!(events.try_recv().unwrap()["id"], 2);
        assert!(events.try_recv().is_none());
    }

    #[test]
    fn an_unterminated_oversized_msp_frame_is_bounded_and_not_resynchronized() {
        let valid = serde_json::to_vec(&json!({"id":7,"result":{}})).unwrap();
        let mut input = vec![b'x'; 33];
        input.push(b'\n');
        input.extend(valid);
        input.push(b'\n');
        let (sender, events) = msp_frame_channel(2);
        read_msp_frames_with_limit(std::io::Cursor::new(input), sender, 32);
        assert!(events.try_recv().is_none());
    }

    #[test]
    fn notification_overflow_never_evicts_an_rpc_response() {
        let (sender, events) = msp_frame_channel(2);
        sender.send(json!({"id":7,"result":{}}));
        sender.send(json!({"method":"turn/started"}));
        sender.send(json!({"method":"turn/completed"}));
        assert_eq!(events.try_recv().unwrap()["id"], 7);
        assert_eq!(events.try_recv().unwrap()["method"], "turn/completed");
    }

    #[test]
    fn child_guard_terminates_the_managed_process_group() {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("sleep 30 & echo $!; wait")
            .stdout(Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let descendant: i32 = line.trim().parse().unwrap();
        drop(ChildGuard::new(child));

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let alive = unsafe { libc::kill(descendant, 0) } == 0;
            if !alive && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "managed descendant {descendant} survived process-group teardown"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn msp_write_failure_after_dispatch_begins_is_in_doubt() {
        let directory = tempfile::tempdir().unwrap();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exec 0<&-; echo ready; sleep 30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        let (_sender, events) = msp_frame_channel(MAX_BUFFERED_MSP_FRAMES);
        let mut host = SystemMspHost {
            binding: binding(&directory.path().join("control.sock")),
            child: ChildGuard::new(child),
            stdin,
            events,
            next_rpc_id: 1,
        };
        assert_eq!(
            host.submit(
                "0198f0aa-1111-7000-8000-0000000000aa",
                "0198f0ab-9999-7000-8000-000000000005",
                "request-hash",
                "hello",
                false,
                Duration::from_secs(1),
            ),
            Outcome::InDoubt(Failure::PriorAttemptUncertain)
        );
    }

    #[test]
    fn replay_accepts_a_durable_user_event_before_a_later_model_failure() {
        let directory = tempfile::tempdir().unwrap();
        let command = "0198f0ab-9999-7000-8000-000000000006";
        let session = "0198f0aa-1111-7000-8000-0000000000aa";
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let (sender, events) = msp_frame_channel(MAX_BUFFERED_MSP_FRAMES);
        sender.send(json!({"id":1,"result":{
            "commandId":command,"status":"accepted","turnId":command
        }}));
        // Muse's ViewPageResult contains unframed notifications: each event
        // is the nested {method, params} pair used by live delivery, with its
        // durable sourceRange retained in params.
        sender.send(json!({"id":2,"result":{
            "events":[{"method":"item/completed","params":{
                "sessionId":session,
                "viewCursor":"v:fixture:4",
                "item":{"itemId":"user","kind":"userMessage","turnId":command,
                    "revision":1,"status":"completed","commandId":command,"text":"hello"},
                "sourceRange":{
                    "stream":{"kind":"run","id":command},
                    "first":{"eventId":"0198f0ab-9999-7000-8000-000000000007","sequence":4},
                    "last":{"eventId":"0198f0ab-9999-7000-8000-000000000007","sequence":4}
                }
            }},{"method":"turn/completed","params":{
                "sessionId":session,
                "viewCursor":"v:fixture:5",
                "turnId":command,
                "terminal":"failed",
                "sourceRange":{
                    "stream":{"kind":"run","id":command},
                    "first":{"eventId":"0198f0ab-9999-7000-8000-000000000008","sequence":5},
                    "last":{"eventId":"0198f0ab-9999-7000-8000-000000000008","sequence":5}
                }
            }}],
            "nextCursor":null,
            "resolvedAnchor":null
        }}));
        drop(sender);
        let mut host = SystemMspHost {
            binding: binding(&directory.path().join("control.sock")),
            child: ChildGuard::new(child),
            stdin,
            events,
            next_rpc_id: 1,
        };
        assert_eq!(
            host.submit(
                session,
                command,
                "request-hash",
                "hello",
                true,
                Duration::from_secs(1),
            ),
            Outcome::Delivered {
                receipt_id: format!("muse-msp:{command}:{command}")
            }
        );
    }

    #[test]
    fn receipt_requires_matching_acceptance_and_completed_user_item_only() {
        let session = "0198f0aa-1111-7000-8000-0000000000aa";
        let command = "018f6a1e-9b3c-7c21-a54a-2f30bd3c9f10";
        let mut proof = TurnProof::new(command, "hello");
        assert!(proof.ack(&json!({
            "commandId":command,"status":"accepted","turnId":command,
            "startedNewTurn":true,"disposition":"started"
        })));
        assert_eq!(proof.receipt(), None, "the ack alone is insufficient");
        proof.record(&frame(&format!(r#"{{"method":"item/completed","params":{{"sessionId":"{session}","item":{{"itemId":"u","kind":"userMessage","turnId":"{command}","revision":1,"status":"completed","commandId":"{command}","text":"hello"}}}}}}"#)), session);
        assert_eq!(
            proof.receipt(),
            Some(format!("muse-msp:{command}:{command}"))
        );
    }

    #[test]
    fn a_durable_unqueue_takes_precedence_over_surviving_user_item_evidence() {
        let session = "0198f0aa-1111-7000-8000-0000000000aa";
        let command = "018f6a1e-9b3c-7c21-a54a-2f30bd3c9f10";
        let mut proof = TurnProof::new(command, "hello");
        assert!(proof.ack(&json!({
            "commandId":command,"status":"accepted","turnId":command
        })));
        proof.record(&frame(&format!(r#"{{"method":"item/completed","params":{{"sessionId":"{session}","item":{{"itemId":"u","kind":"userMessage","turnId":"{command}","revision":1,"status":"completed","commandId":"{command}","text":"hello"}}}}}}"#)), session);
        proof.record(&frame(&format!(r#"{{"method":"turn/unqueued","params":{{"sessionId":"{session}","turnId":"{command}","commandId":"{command}"}}}}"#)), session);
        assert_eq!(
            proof.outcome(),
            Some(Outcome::InDoubt(Failure::ProviderRefused))
        );
    }

    #[test]
    fn a_later_model_failure_does_not_retract_a_recorded_user_message() {
        let session = "0198f0aa-1111-7000-8000-0000000000aa";
        let command = "018f6a1e-9b3c-7c21-a54a-2f30bd3c9f10";
        let mut proof = TurnProof::new(command, "hello");
        assert!(proof.ack(&json!({
            "commandId":command,"status":"accepted","turnId":command
        })));
        proof.record(&frame(&format!(r#"{{"method":"item/completed","params":{{"sessionId":"{session}","item":{{"itemId":"u","kind":"userMessage","turnId":"{command}","revision":1,"status":"completed","commandId":"{command}","text":"hello"}}}}}}"#)), session);
        proof.record(&frame(&format!(r#"{{"method":"turn/completed","params":{{"sessionId":"{session}","turnId":"{command}","terminal":"failed"}}}}"#)), session);
        assert_eq!(
            proof.outcome(),
            Some(Outcome::Delivered {
                receipt_id: format!("muse-msp:{command}:{command}")
            })
        );
    }

    #[test]
    fn receipt_rejects_a_turn_id_that_would_exceed_the_journal_limit() {
        let command = "018f6a1e-9b3c-7c21-a54a-2f30bd3c9f10";
        let max_turn_id = MAX_RECEIPT_ID - MUSE_RECEIPT_PREFIX.len() - command.len() - 1;
        let mut accepted = TurnProof::new(command, "hello");
        assert!(accepted.ack(&json!({
            "commandId":command,
            "status":"accepted",
            "turnId":"t".repeat(max_turn_id)
        })));
        assert_eq!(
            format!("{MUSE_RECEIPT_PREFIX}{command}:{}", "t".repeat(max_turn_id)).len(),
            MAX_RECEIPT_ID
        );

        let mut rejected = TurnProof::new(command, "hello");
        assert!(!rejected.ack(&json!({
            "commandId":command,
            "status":"accepted",
            "turnId":"t".repeat(max_turn_id + 1)
        })));
    }

    struct ReplayEngine {
        outcomes: VecDeque<Outcome>,
        commands: Arc<Mutex<Vec<String>>>,
        calls: Arc<AtomicUsize>,
    }

    impl MspEngine for ReplayEngine {
        fn submit(
            &mut self,
            _: &str,
            command_id: &str,
            _: &str,
            _: &str,
            _: bool,
            _: Duration,
        ) -> Outcome {
            self.commands.lock().unwrap().push(command_id.into());
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.outcomes.pop_front().unwrap()
        }
    }

    #[test]
    fn coordinator_replays_same_uuidv7_only_within_immutable_host_generation() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let commands = Arc::new(Mutex::new(vec![]));
        let calls = Arc::new(AtomicUsize::new(0));
        let manager = Arc::new(
            HostManager::bind(
                binding(&directory.path().join("control.sock")),
                ReplayEngine {
                    outcomes: vec![
                        Outcome::InDoubt(Failure::TimedOut),
                        Outcome::Retry(Failure::EndpointUnavailable),
                        Outcome::Delivered {
                            receipt_id: "muse-msp:receipt".into(),
                        },
                    ]
                    .into(),
                    commands: commands.clone(),
                    calls: calls.clone(),
                },
            )
            .unwrap(),
        );
        let bound = manager.binding().clone();
        let adapter = Arc::new(MuseMspAdapter::new(MuseMspConfig {
            workspace_id: bound.workspace_id.clone(),
            owner_id: bound.owner_id.clone(),
            owner_uid: bound.owner_uid,
            endpoint_id: bound.endpoint_id.clone(),
            auth_id: bound.auth_id.clone(),
            authority: Arc::new(FixedAuthority(true)),
            transport: Arc::new(SystemControlTransport),
        }));
        let coordinator = super::super::Coordinator::new(
            super::super::Gate::enabled([Provider::Muse]),
            Journal::new(directory.path().join("journal")).unwrap(),
            vec![adapter],
        )
        .unwrap();
        for attempt in 0..3 {
            let server = manager.clone();
            std::thread::scope(|scope| {
                scope.spawn(move || server.serve_one().unwrap());
                let outcome = coordinator.inject(&request(&bound, "hello"));
                if attempt == 0 {
                    assert_eq!(outcome, Outcome::InDoubt(Failure::TimedOut));
                } else if attempt == 1 {
                    assert_eq!(outcome, Outcome::Retry(Failure::EndpointUnavailable));
                } else {
                    assert_eq!(
                        outcome,
                        Outcome::Delivered {
                            receipt_id: "muse-msp:receipt".into()
                        }
                    );
                }
            });
            if attempt == 0 {
                let mut replacement = bound.clone();
                replacement.endpoint_id = "muse-host-generation-2".into();
                assert_eq!(
                    coordinator.inject(&request(&replacement, "hello")),
                    Outcome::Refused(Failure::RequestConflict),
                    "a replacement host generation cannot inherit an in-doubt command"
                );
                assert_eq!(calls.load(Ordering::SeqCst), 1);
            }
        }
        let commands = commands.lock().unwrap().clone();
        assert_eq!(commands.len(), 3);
        assert!(commands.iter().all(|command| command == &commands[0]));
        assert!(super::super::is_uuid_v7(&commands[0]));
    }
}
