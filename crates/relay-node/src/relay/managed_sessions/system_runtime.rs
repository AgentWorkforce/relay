//! Production `ManagedRuntime` implementation for launching and verifying
//! managed Grok leaders and OpenCode servers.

use super::discovery;
use super::registry::{ManagedBinding, ManagedLaunch};
use super::runtime_dir::{grok_leader_arguments, grok_socket_path, spawn_detached, terminate_pid};
use super::{GROK_LAUNCH_INSPECT_TIMEOUT, GROK_VERIFY_INSPECT_TIMEOUT, LAUNCH_TIMEOUT};
use crate::relay::claude::AgentEnvironment;
use crate::relay::existing_session::platform::{FileTypeExt, MetadataExt};
use crate::relay::existing_session::{self, grok, Provider, Transport};
use crate::relay::peer::current_uid;
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::store::{random_hex, SessionKind};
use crate::relay::{opencode_existing, opencode_serve};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Launch and liveness seam. Production is kernel/provider backed; tests do
/// not need to start real CLIs.
pub trait ManagedRuntime: Send + Sync {
    fn launch(&self, request: &ManagedLaunch, runtime_dir: &Path) -> Result<ManagedBinding, ()>;
    fn verify(&self, binding: &ManagedBinding) -> bool;
    /// Verify the binding and return native title metadata when available.
    /// Providers can reuse their verification read rather than make a second
    /// request per discovery. This metadata is never persisted as a Relay alias.
    fn verified_title(&self, binding: &ManagedBinding) -> Result<Option<String>, ()> {
        self.verify(binding).then_some(None).ok_or(())
    }
    /// Whether the exact recorded provider process is gone. A temporarily
    /// unavailable endpoint is not dead and must keep its immutable binding.
    fn dead(&self, binding: &ManagedBinding) -> bool {
        !self.verify(binding)
    }
    fn terminate(&self, _binding: &ManagedBinding) {}
}

pub(super) struct SystemManagedRuntime {
    pub(super) table: Arc<dyn ProcessTable>,
    pub(super) agent_environment: Option<AgentEnvironment>,
    pub(super) http: opencode_existing::SystemHttp,
    pub(super) grok_inspector: Arc<dyn GrokInspector>,
    pub(super) grok_launch_inspect_timeout: Duration,
    pub(super) grok_verify_inspect_timeout: Duration,
}

pub(super) trait GrokInspector: Send + Sync {
    fn inspect(
        &self,
        binding: &existing_session::Binding,
        authority: Arc<dyn grok::Authority>,
        timeout: Duration,
    ) -> Result<(String, String), existing_session::Failure>;
}

struct SystemGrokInspector;

impl GrokInspector for SystemGrokInspector {
    fn inspect(
        &self,
        binding: &existing_session::Binding,
        authority: Arc<dyn grok::Authority>,
        timeout: Duration,
    ) -> Result<(String, String), existing_session::Failure> {
        grok::inspect_session(binding, authority, timeout)
    }
}

impl SystemManagedRuntime {
    pub(super) fn new(
        table: Arc<dyn ProcessTable>,
        agent_environment: Option<AgentEnvironment>,
    ) -> Self {
        Self {
            table,
            agent_environment,
            http: opencode_existing::SystemHttp,
            grok_inspector: Arc::new(SystemGrokInspector),
            grok_launch_inspect_timeout: GROK_LAUNCH_INSPECT_TIMEOUT,
            grok_verify_inspect_timeout: GROK_VERIFY_INSPECT_TIMEOUT,
        }
    }

    pub(super) fn checked_paths(&self, request: &ManagedLaunch) -> Result<(PathBuf, PathBuf), ()> {
        let executable = fs::canonicalize(&request.executable).map_err(|_| ())?;
        let directory = fs::canonicalize(&request.directory).map_err(|_| ())?;
        let executable_metadata = fs::metadata(&executable).map_err(|_| ())?;
        let directory_metadata = fs::metadata(&directory).map_err(|_| ())?;
        let expected_executable = match request.kind {
            SessionKind::Grok => "grok",
            SessionKind::OpenCode => "opencode",
            _ => return Err(()),
        };
        if request
            .executable
            .file_name()
            .and_then(|name| name.to_str())
            != Some(expected_executable)
            || !executable_metadata.is_file()
            || executable_metadata.mode() & 0o111 == 0
            || executable_metadata.mode() & 0o022 != 0
            || (executable_metadata.uid() != 0 && executable_metadata.uid() != current_uid())
            || !directory_metadata.is_dir()
            || directory_metadata.uid() != current_uid()
        {
            return Err(());
        }
        Ok((executable, directory))
    }

    pub(super) fn environment(&self, executable: &Path) -> BTreeMap<String, String> {
        let base: BTreeMap<String, String> = std::env::vars().collect();
        crate::relay::workspace::without_workspace_key_env(match &self.agent_environment {
            Some(environment) => environment(
                &executable
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                base,
            ),
            None => base,
        })
    }

    pub(super) fn process(&self, pid: i32, expected_uid: u32) -> Option<ProcessInfo> {
        self.table.process(pid).filter(|process| {
            process.uid == expected_uid && self.table.process(pid) == Some(*process)
        })
    }

    fn terminate_process(&self, process: ProcessInfo) {
        if self.table.process(process.pid) == Some(process) {
            // The kernel identity was read twice at launch and again
            // immediately before signalling, including uid and start time.
            terminate_pid(process.pid);
        }
    }

    fn launch_opencode(
        &self,
        request: &ManagedLaunch,
        executable: &Path,
        directory: &Path,
    ) -> Result<ManagedBinding, ()> {
        let start = |arguments: &[OsString], environment: &BTreeMap<String, String>| {
            spawn_detached(executable, arguments, directory, environment)
        };
        let terminate = |process| self.terminate_process(process);
        let serve = opencode_serve::Serve {
            table: &*self.table,
            owner_uid: request.authority.owner_uid,
            environment: self.environment(executable),
            timeout: LAUNCH_TIMEOUT,
            start: &start,
            terminate: &terminate,
        };
        let authority = (
            request.authority.workspace_id.as_str(),
            request.authority.owner_id.as_str(),
        );
        opencode_serve::serve(&serve, &mut |served| {
            let candidate = served.binding(authority, &request.session_id, executable, directory);
            let (project_id, opencode_workspace_id) = opencode_existing::inspect_session(
                &*self.table,
                &self.http,
                &candidate,
                Duration::from_secs(3),
            )
            .ok()?;
            Some(ManagedBinding::OpenCode(opencode_existing::Binding {
                project_id,
                opencode_workspace_id,
                ..candidate
            }))
        })
        .map_err(|_| ())
    }

    fn try_inspect_grok_socket(
        &self,
        request: &ManagedLaunch,
        executable: &Path,
        directory: &Path,
        process: ProcessInfo,
        socket_path: &Path,
        marker: &str,
        deadline: Instant,
    ) -> Option<ManagedBinding> {
        let socket = fs::symlink_metadata(socket_path).ok()?;
        if !FileTypeExt::is_socket(&socket.file_type())
            || socket.uid() != request.authority.owner_uid
        {
            return None;
        }
        let mut candidate = existing_session::Binding {
            provider: Provider::Grok,
            transport: Transport::Acp,
            workspace_id: request.authority.workspace_id.clone(),
            session_id: request.session_id.clone(),
            endpoint_id: String::new(),
            owner_id: request.authority.owner_id.clone(),
            credential_reference: String::new(),
            owner_uid: process.uid,
            auth_id: String::new(),
            protocol_id: String::new(),
            cwd: directory.to_path_buf(),
            model_id: "pending-readback".into(),
            agent_version: "pending-readback".into(),
            executable: executable.to_path_buf(),
            leader_pid: process.pid,
            leader_start: process.start,
            socket_path: socket_path.to_path_buf(),
            socket_device: socket.dev(),
            socket_inode: socket.ino(),
        };
        candidate.credential_reference = grok::credential_reference(&candidate, marker);
        let authority: Arc<dyn grok::Authority> =
            Arc::new(grok::SystemAuthority::new(self.table.clone()));
        let inspect_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(self.grok_launch_inspect_timeout);
        if inspect_timeout.is_zero() {
            return None;
        }
        let (model_id, agent_version) = self
            .grok_inspector
            .inspect(&candidate, authority, inspect_timeout)
            .ok()?;
        Some(ManagedBinding::Grok(existing_session::Binding {
            model_id,
            agent_version,
            ..candidate
        }))
    }

    fn launch_grok(
        &self,
        request: &ManagedLaunch,
        executable: &Path,
        directory: &Path,
        runtime_dir: &Path,
    ) -> Result<ManagedBinding, ()> {
        let socket_path = grok_socket_path(runtime_dir)?;
        let marker = random_hex(64);
        let mut environment = self.environment(executable);
        environment.insert("AGENT_RELAY_MANAGED_SESSION_MARKER".into(), marker.clone());
        let arguments = grok_leader_arguments(&socket_path);
        let pid = spawn_detached(executable, &arguments, directory, &environment)?;
        let deadline = Instant::now() + LAUNCH_TIMEOUT;
        let mut launched_process = None;
        while Instant::now() < deadline {
            if let Some(process) = self.process(pid, request.authority.owner_uid) {
                launched_process.get_or_insert(process);
                if let Some(binding) = self.try_inspect_grok_socket(
                    request,
                    executable,
                    directory,
                    process,
                    &socket_path,
                    &marker,
                    deadline,
                ) {
                    return Ok(binding);
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if let Some(process) = launched_process {
            self.terminate_process(process);
        }
        let _ = fs::remove_file(socket_path);
        Err(())
    }
}

impl ManagedRuntime for SystemManagedRuntime {
    fn launch(&self, request: &ManagedLaunch, runtime_dir: &Path) -> Result<ManagedBinding, ()> {
        let (executable, directory) = self.checked_paths(request)?;
        match request.kind {
            SessionKind::Grok => self.launch_grok(request, &executable, &directory, runtime_dir),
            SessionKind::OpenCode => self.launch_opencode(request, &executable, &directory),
            _ => Err(()),
        }
    }

    fn verify(&self, binding: &ManagedBinding) -> bool {
        match binding {
            ManagedBinding::Grok(binding) => {
                let authority: Arc<dyn grok::Authority> =
                    Arc::new(grok::SystemAuthority::new(self.table.clone()));
                self.grok_inspector
                    .inspect(binding, authority, self.grok_verify_inspect_timeout)
                    .is_ok_and(|identity| {
                        identity == (binding.model_id.clone(), binding.agent_version.clone())
                    })
            }
            ManagedBinding::OpenCode(binding) => opencode_existing::inspect_session(
                &*self.table,
                &self.http,
                binding,
                Duration::from_secs(5),
            )
            .is_ok_and(|identity| {
                identity
                    == (
                        binding.project_id.clone(),
                        binding.opencode_workspace_id.clone(),
                    )
            }),
        }
    }

    fn verified_title(&self, binding: &ManagedBinding) -> Result<Option<String>, ()> {
        discovery::verified_title(self, binding)
    }

    fn dead(&self, binding: &ManagedBinding) -> bool {
        let (pid, start, uid) = match binding {
            ManagedBinding::Grok(binding) => {
                (binding.leader_pid, binding.leader_start, binding.owner_uid)
            }
            ManagedBinding::OpenCode(binding) => {
                (binding.server_pid, binding.server_start, binding.server_uid)
            }
        };
        match self.table.process(pid) {
            Some(process) => process.start != start || process.uid != uid,
            None => self.table.process_gone(pid),
        }
    }

    fn terminate(&self, binding: &ManagedBinding) {
        let (pid, start) = match binding {
            ManagedBinding::Grok(binding) => (binding.leader_pid, binding.leader_start),
            ManagedBinding::OpenCode(binding) => (binding.server_pid, binding.server_start),
        };
        if self
            .table
            .process(pid)
            .is_some_and(|process| process.start == start && process.uid == current_uid())
        {
            terminate_pid(pid);
        }
    }
}
