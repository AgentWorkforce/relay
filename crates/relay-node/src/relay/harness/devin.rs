//! Persistent Devin ACP workers. A detached probe host owns ACP stdio and a
//! private control socket, so idle workers can take another turn after the
//! desktop restarts. Existing terminal/Cloud Devin sessions are never adopted.

#[cfg(unix)]
pub mod host;
/// The ACP host owns a Unix control socket and is admitted by the kernel's
/// peer credentials. On Windows, where Devin is not available,
/// `devin-spawn-host` refuses with the sentence the adapter gives.
#[cfg(windows)]
pub mod host {
    use std::path::Path;

    pub fn run(
        _options: &crate::relay::spawn::wire::ModelOptions,
        _executable: &Path,
        _directory: &Path,
        _runtime: &Path,
        _launch_id: &str,
        _full_access: bool,
        _build: &crate::relay::outbound::Build,
    ) -> anyhow::Result<()> {
        anyhow::bail!(crate::relay::existing_session::platform::unavailable(
            super::DESCRIPTOR.label
        ))
    }
}
mod launch;
pub mod mcp;
mod record;

pub(crate) use record::deliver_with_legacy_dev;
#[cfg(unix)]
use record::write_record;
pub use record::{deliver, legacy_dev_runtime, runtime, Record};
use record::{deliver_guarded, exchange, observe_receipt, read_record, verified};

use super::{
    Builtin, Descriptor, FullAccess, HarnessAdapter, HarnessContext, HarnessId, Installed,
    SpawnFacet,
};
use crate::relay::devin::{is_session_id, DevinConfig};
use crate::relay::existing_session::platform::{self, MetadataExt};
use crate::relay::inject::InjectOutcome;
use crate::relay::outbound::Build;
use crate::relay::process::ProcessTable;
use crate::relay::spawn::intents::Intent;
use crate::relay::spawn::launch::{
    stop_process, Launch, LaunchError, Launched, SpawnedProcess, Started,
};
use crate::relay::spawn::lifecycle::Observation;
use crate::relay::spawn::observe::Watched;
use crate::relay::state::{ProcessLiveness, WorkState};
use crate::relay::store::{SessionKind, Target};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const ID: HarnessId = HarnessId("devin");
pub const DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    label: "Devin",
    billing: true,
    full_access: Some(FullAccess {
        detail: "Spawned Devin uses dangerous permission mode. Off uses accept-edits and permits only the private Agent Relay send tool; other approval requests are refused.",
        default: false,
    }),
};
pub const BUILTIN: Builtin = Builtin {
    descriptor: &DESCRIPTOR,
    adapter,
};
fn adapter(cx: &HarnessContext) -> Arc<dyn HarnessAdapter> {
    Arc::new(DevinAdapter::new(cx))
}
const MARKER: &str = "AGENT_RELAY_DEVIN_SPAWN";
const TIMEOUT: Duration = Duration::from_secs(30);

type Terminate = Arc<dyn Fn(&dyn ProcessTable, SpawnedProcess) + Send + Sync>;

pub struct DevinAdapter {
    version: super::opencode::VersionCache,
    terminate: Terminate,
    executable: Option<PathBuf>,
    config: DevinConfig,
    table: Arc<dyn ProcessTable>,
    helper: Option<PathBuf>,
    environment: BTreeMap<String, String>,
    systemd_run: Option<PathBuf>,
    ready_timeout: Duration,
    /// Which build spawns: the host's MCP server sends through this build's
    /// own pointer, never another build's.
    build: Build,
}

impl DevinAdapter {
    fn stop_pending(&self, root: SpawnedProcess, marker: &str) {
        let mut owned = Vec::new();
        for pid in self.table.all_pids() {
            let Some(process) = self.table.process(pid) else {
                continue;
            };
            if process.uid != crate::relay::peer::current_uid()
                || self.table.environment_var(pid, MARKER).as_deref() != Some(marker)
            {
                continue;
            }
            let mut current = pid;
            for _ in 0..crate::relay::process::MAX_ANCESTRY {
                if current == root.pid {
                    owned.push(process);
                    break;
                }
                let Some(parent) = self
                    .table
                    .process(current)
                    .map(|p| p.parent)
                    .filter(|p| *p > 1 && *p != current)
                else {
                    break;
                };
                current = parent;
            }
        }
        if root.is(self.table.process(root.pid)) {
            for process in owned {
                (self.terminate)(self.table.as_ref(), SpawnedProcess::of(process));
            }
        }
    }
    pub fn new(cx: &HarnessContext) -> Self {
        let executable = executable(cx);
        let build = Build::of(&cx.app_data_dir);
        Self {
            version: Default::default(),
            terminate: Arc::new(|table, process| {
                stop_process(table, process.pid, Some(process.start))
            }),
            build,
            executable,
            config: DevinConfig::from_env(&|k| cx.var(k), &cx.home),
            table: cx.table.clone(),
            helper: std::env::current_exe().ok(),
            environment: cx
                .environment
                .as_ref()
                .map(|f| f("devin", cx.env.clone()))
                .unwrap_or_else(|| cx.env.clone()),
            systemd_run: cx.systemd_run.clone(),
            ready_timeout: TIMEOUT,
        }
    }
    fn host_arguments(&self, executable: &Path, dir: &Path, launch: &Launch) -> Vec<String> {
        let mut arguments = vec![
            "devin-spawn-host".into(),
            "--executable".into(),
            executable.display().to_string(),
            "--directory".into(),
            launch.directory.display().to_string(),
            "--runtime".into(),
            dir.display().to_string(),
            "--launch-id".into(),
            launch.session_id.clone(),
        ];
        arguments.extend(launch.model_options.flags("--reasoning-effort"));
        if launch.full_access {
            arguments.push("--full-access".into());
        }
        match &self.build {
            Build::Production => {}
            Build::Development => arguments.push("--dev".into()),
            Build::Profile(id) => {
                // One word, so an id starting with `-` is never read
                // as an option.
                arguments.push(format!("--profile={id}"));
            }
        }
        arguments
    }
    fn read_runtime_record(&self, file_name: &str) -> Option<Record> {
        read_record(&runtime(&self.config).join(file_name)).or_else(|| {
            self.build
                .is_development()
                .then(|| read_record(&legacy_dev_runtime(&self.config).join(file_name)))
                .flatten()
        })
    }
    fn record(&self, target: &Target) -> Option<Record> {
        self.owns(target)
            .then(|| self.read_runtime_record(&format!("{}.json", target.id)))
            .flatten()
            .filter(|r| r.session_id == target.id)
    }
    fn process_state(&self, agent: &Watched) -> ProcessLiveness {
        if agent.alive {
            return ProcessLiveness::Running;
        }
        let gone = |process: SpawnedProcess| {
            self.table.process_gone(process.pid)
                || self.table.zombie(process.pid)
                || self
                    .table
                    .process(process.pid)
                    .is_some_and(|p| p.start != process.start)
        };
        if agent.process.is_some_and(gone)
            || self
                .record(&agent.target)
                .is_some_and(|r| agent.process == Some(r.host) && gone(r.child))
        {
            ProcessLiveness::Exited
        } else {
            ProcessLiveness::Unknown
        }
    }
}

fn executable(cx: &HarnessContext) -> Option<PathBuf> {
    let usable =
        |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0);
    if let Some(path) = cx.var("RELAY_DESKTOP_DEVIN") {
        return Some(PathBuf::from(path)).filter(|p| usable(p));
    }
    cx.var("PATH").into_iter().flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).map(|p|p.join("devin"))
        .chain([cx.home.join(".local/bin/devin"), PathBuf::from("/Applications/Devin.app/Contents/Resources/app/extensions/windsurf/devin/bin/devin")]).find(|p|usable(p))
}

impl HarnessAdapter for DevinAdapter {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }
    fn detect(&self) -> Installed {
        // Its ACP host is a Unix-socket process: on Windows, Devin is
        // reported unavailable.
        if let Some(reason) = platform::unsupported(DESCRIPTOR.label) {
            return Installed::Unusable(reason);
        }
        if self.executable.is_some() && self.helper.is_some() {
            Installed::Yes
        } else {
            Installed::No
        }
    }
    fn spawn(&self) -> Option<&dyn SpawnFacet> {
        Some(self)
    }
}

// ACP session configuration controls first shipped in Devin 3000.11.1.
// Cache the normalized version by executable stamp, including a bounded
// backoff for failed probes. Unknown versions retain model-only support.
fn supports_acp_effort(version: &str) -> bool {
    super::opencode::parse_version(version).is_some_and(|value| value >= (3000, 11, 1))
}

impl SpawnFacet for DevinAdapter {
    fn supports_effort(&self) -> bool {
        self.executable
            .as_deref()
            .filter(|path| path.is_absolute())
            .and_then(|path| {
                self.version.get(path, &|path| {
                    let output = super::opencode::system_version(path)?;
                    output
                        .trim()
                        .strip_prefix("devin ")
                        .unwrap_or(output.trim())
                        .split_whitespace()
                        .next()
                        .map(str::to_owned)
                })
            })
            .is_some_and(|v| supports_acp_effort(&v))
    }

    fn owns(&self, target: &Target) -> bool {
        target.kind == SessionKind::Devin && is_session_id(&target.id)
    }

    /// Its ACP host's `session/prompt` is the session's own user input.
    fn native_input(&self, target: &Target) -> bool {
        self.owns(target)
    }

    fn observe_native_receipt(&self, target: &Target, message_id: &str) -> Option<InjectOutcome> {
        if !self.owns(target) {
            return None;
        }
        let record = self.record(target)?;
        observe_receipt(&record, &*self.table, message_id)
    }

    fn deliver_checked(
        &self,
        target: &Target,
        message: &crate::relay::spawn::launch::Message<'_>,
        admit: &(dyn crate::relay::inject::NativeAdmission + Send + Sync),
    ) -> Option<InjectOutcome> {
        if !self.owns(target) || !message.native {
            return None;
        }
        Some(
            deliver_guarded(
                &self.config,
                &*self.table,
                &target.id,
                message.message_id,
                message.text,
                self.build.is_development(),
                Some(admit),
            )
            .unwrap_or_else(|| {
                InjectOutcome::Waiting("The verified Devin ACP host is unavailable.".into())
            }),
        )
    }
    fn deliver(
        &self,
        target: &Target,
        message: &crate::relay::spawn::launch::Message<'_>,
    ) -> Option<InjectOutcome> {
        if !self.owns(target) || !message.native {
            return None;
        }
        Some(
            deliver_with_legacy_dev(
                &self.config,
                &*self.table,
                &target.id,
                message.message_id,
                message.text,
                self.build.is_development(),
            )
            .unwrap_or_else(|| {
                InjectOutcome::Waiting("The verified Devin ACP host is unavailable.".into())
            }),
        )
    }

    fn launch(&self, launch: &Launch, started: Started) -> Result<Launched, LaunchError> {
        // Refused with the sentence alone: there is no launch to diagnose.
        if let Some(reason) = platform::unsupported(DESCRIPTOR.label) {
            return Err(LaunchError::Unavailable(reason));
        }
        self.launch_inner(launch, started)
            .map_err(|error| self.diagnose_launch_error(launch, error))
    }
    fn find(&self, intent: &Intent) -> Option<(Target, Option<SpawnedProcess>)> {
        let ready = format!("{}.ready.json", intent.session_id);
        let deadline = Instant::now() + TIMEOUT;
        // The host may still be completing a launch the core interrupted.
        let record = loop {
            if let Some(record) = self.read_runtime_record(&ready) {
                break record;
            }
            let running = intent.process.is_some_and(|p| {
                p.is(self.table.process(p.pid))
                    && self.table.environment_var(p.pid, MARKER).as_deref()
                        == Some(&intent.session_id)
            });
            if !running || Instant::now() >= deadline {
                if let Some(process) = intent.process.filter(|_| running) {
                    self.stop_pending(process, &intent.session_id);
                }
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        (record.launch_id == intent.session_id && verified(&record, self.table.as_ref())).then(
            || {
                (
                    Target::new(SessionKind::Devin, record.session_id),
                    Some(record.host),
                )
            },
        )
    }
    fn alive(&self, target: &Target, process: Option<&SpawnedProcess>) -> bool {
        self.record(target)
            .is_some_and(|r| process == Some(&r.host) && verified(&r, self.table.as_ref()))
    }
    fn stop(&self, target: &Target, process: Option<&SpawnedProcess>) {
        if let Some(record) = self
            .record(target)
            .filter(|r| process == Some(&r.host) && verified(r, self.table.as_ref()))
        {
            if exchange(&record, self.table.as_ref(), json!({"op":"stop"})).is_some() {
                let deadline = Instant::now() + Duration::from_secs(3);
                while record.host.is(self.table.process(record.host.pid))
                    && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            (self.terminate)(self.table.as_ref(), record.child);
            (self.terminate)(self.table.as_ref(), record.host);
        }
    }
    fn observe(&self, agents: &[Watched]) -> Vec<Observation> {
        agents
            .iter()
            .map(|a| {
                let state = self
                    .record(&a.target)
                    .filter(|r| a.process == Some(r.host))
                    .and_then(|r| exchange(&r, self.table.as_ref(), json!({"op":"status"})))
                    .and_then(|v| v["state"].as_str().map(str::to_string));
                let work = match state.as_deref() {
                    Some("idle") => WorkState::Idle,
                    Some("working") => WorkState::Working,
                    _ => WorkState::Unknown,
                };
                Observation {
                    process: self.process_state(a),
                    work,
                    turn_in_progress: work != WorkState::Idle,
                }
            })
            .collect()
    }
}

// The tests run the ACP host over its Unix control socket.
#[cfg(test)]
#[cfg(unix)]
mod tests;

#[cfg(test)]
#[cfg(windows)]
mod windows_tests {
    use super::*;

    #[test]
    fn devin_is_not_available_on_windows() {
        let home = tempfile::tempdir().unwrap();
        let cx = HarnessContext::local(&BTreeMap::new(), home.path(), &home.path().join("data"));
        let adapter = DevinAdapter::new(&cx);
        assert_eq!(
            adapter.detect(),
            Installed::Unusable("Devin is not available on Windows.".into())
        );
    }
}
