//! Starting a private Grok leader process and opening the initial spawned
//! session over ACP.

use super::leader::{self, ForkFrom, LeaderStart, OpenError, Opened, SessionOpen};
use super::{diagnostics, fork, record, GrokAdapter, SpawnedGrok, SPAWN_ROUTE};
use crate::relay::existing_session::grok::credential_reference;
use crate::relay::existing_session::{self, Binding, Outcome, Provider, Transport};
use crate::relay::managed_sessions::{grok_socket_path, private_short_runtime_dir};
use crate::relay::spawn::launch::{
    scope_unit, start_scoped_or_plain, stop_process, Launch, LaunchError, Launched, SpawnedProcess,
    Started, TaskHandoff,
};
use crate::relay::spawn::wire::ModelOptions;
use crate::relay::store::{random_hex, SessionKind, Target};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long each ACP phase gets; Grok 1.0.46 can take most of twenty
/// seconds to initialize, leaving the first task its own receipt budget.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

fn failed(what: &str, error: &dyn std::fmt::Display) -> LaunchError {
    LaunchError::Failed(format!("{what}: {error}"))
}

fn grok_home_from_env(adapter: &GrokAdapter, environment: &BTreeMap<String, String>) -> PathBuf {
    environment
        .get("GROK_HOME")
        .map(|home| PathBuf::from(home.trim()))
        .filter(|home| home.is_absolute())
        .unwrap_or_else(|| adapter.grok.home.clone())
}

fn leader_arg_strings(socket: &Path, options: &ModelOptions) -> Vec<String> {
    leader::leader_arguments(socket, options)
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

struct LaunchContext<'a> {
    adapter: &'a GrokAdapter,
    diagnostic_home: PathBuf,
    pid: i32,
    launch_ms: i64,
    executable: &'a Path,
    socket: &'a Path,
    options: &'a ModelOptions,
    log: &'a Path,
}

impl LaunchContext<'_> {
    fn reason(&self, fallback: String) -> String {
        let reason = diagnostics::startup_error(&self.diagnostic_home, self.pid, self.launch_ms)
            .unwrap_or(fallback);
        let args = leader_arg_strings(self.socket, self.options);
        super::super::diagnostics::launch_failure(&reason, self.executable, &args, self.log)
    }

    fn refuse(&self, leader: SpawnedProcess, failure: String) -> LaunchError {
        // Capture evidence before cleanup can replace the original exit.
        let diagnostic = self.reason(failure);
        stop_process(self.adapter.table.as_ref(), leader.pid, Some(leader.start));
        LaunchError::Unavailable(diagnostic)
    }
}

fn start_leader_process(
    adapter: &GrokAdapter,
    launch: &Launch,
    executable: &Path,
    socket: &Path,
    directory: &Path,
    environment: &BTreeMap<String, String>,
    log: &Path,
) -> Result<i32, LaunchError> {
    let request = LeaderStart {
        options: &launch.model_options,
        executable,
        socket,
        directory,
        environment,
        log,
    };
    let start = |scope: Option<(&Path, &str)>| adapter.leaders.start(&request, scope);
    match &adapter.systemd_run {
        Some(systemd_run) => {
            start_scoped_or_plain(systemd_run, &scope_unit(&launch.session_id), start)
        }
        None => start(None),
    }
    .map_err(|error| {
        let args = leader_arg_strings(socket, request.options);
        LaunchError::Failed(super::super::diagnostics::launch_failure(
            &format!("Grok could not start its leader: {error}"),
            executable,
            &args,
            log,
        ))
    })
}

struct AcceptParams<'a> {
    adapter: &'a GrokAdapter,
    directory: &'a Path,
    executable: &'a Path,
    socket: &'a Path,
    socket_device: u64,
    socket_inode: u64,
    leader: SpawnedProcess,
    marker: &'a str,
    grok_home: &'a Path,
    started: Started<'a>,
}

impl AcceptParams<'_> {
    fn accept(&self, opened: &Opened) -> bool {
        let binding = Binding {
            provider: Provider::Grok,
            transport: Transport::Acp,
            workspace_id: SPAWN_ROUTE.into(),
            session_id: opened.session_id.clone(),
            endpoint_id: String::new(),
            owner_id: SPAWN_ROUTE.into(),
            credential_reference: String::new(),
            owner_uid: self.adapter.uid,
            auth_id: String::new(),
            protocol_id: String::new(),
            cwd: self.directory.to_path_buf(),
            model_id: opened.model_id.clone(),
            agent_version: opened.agent_version.clone(),
            executable: self.executable.to_path_buf(),
            leader_pid: self.leader.pid,
            leader_start: self.leader.start,
            socket_path: self.socket.to_path_buf(),
            socket_device: self.socket_device,
            socket_inode: self.socket_inode,
        };
        let binding = Binding {
            credential_reference: credential_reference(&binding, self.marker),
            ..binding
        };
        let saved = SpawnedGrok {
            binding,
            grok_home: self.grok_home.to_path_buf(),
        };
        let accepted = self.adapter.authority.verify(&saved.binding)
            && existing_session::printable(&saved.binding.session_id, 256)
            && record::write(&self.adapter.folder, &saved).is_ok();
        if accepted {
            (self.started)(
                &Target::new(SessionKind::Grok, opened.session_id.clone()),
                Some(self.leader),
            );
        }
        accepted
    }
}

fn open_and_settle(
    adapter: &GrokAdapter,
    ctx: &LaunchContext<'_>,
    launch: &Launch,
    directory: &Path,
    leader: SpawnedProcess,
    fork: Option<ForkFrom<'_>>,
    accept: &AcceptParams<'_>,
) -> Result<Launched, LaunchError> {
    let open = SessionOpen {
        options: &launch.model_options,
        executable: ctx.executable,
        socket: ctx.socket,
        directory,
        text: &launch.text,
        timeout: OPEN_TIMEOUT,
        fork,
    };
    let (opened, outcome) = adapter
        .leaders
        .open(&open, &|opened| accept.accept(opened))
        .map_err(|error| match error {
            OpenError::Failed(error) => {
                ctx.refuse(leader, format!("Grok did not open a session: {error}"))
            }
            OpenError::Fork(code) => {
                stop_process(adapter.table.as_ref(), leader.pid, Some(leader.start));
                LaunchError::Fork(code)
            }
        })?;
    let task = match outcome {
        Outcome::Delivered { .. } => TaskHandoff::Confirmed,
        Outcome::InDoubt(_) => TaskHandoff::Unconfirmed("in_doubt"),
        Outcome::Retry(_) | Outcome::Waiting(_) | Outcome::Refused(_) => {
            record::remove(&adapter.folder, &opened.session_id);
            return Err(ctx.refuse(leader, "Grok refused the first task".into()));
        }
    };
    Ok(Launched {
        target: Target::new(SessionKind::Grok, opened.session_id),
        process: Some(leader),
        task,
    })
}

pub(super) fn run(
    adapter: &GrokAdapter,
    launch: &Launch,
    started: Started,
) -> Result<Launched, LaunchError> {
    let executable = adapter.usable()?;
    let fork = fork::source(launch)?;
    let directory = std::fs::canonicalize(&launch.directory).map_err(|error| match fork {
        Some(_) => LaunchError::Fork(fork::FOLDER_GONE.into()),
        None => failed("could not read the folder", &error),
    })?;
    record::private_folder(&adapter.folder)
        .map_err(|error| failed("could not make the spawn folder", &error))?;
    // Under `/tmp`, which Grok's workspace sandbox still lets the leader
    // write, in this user's private folder there.
    let socket = private_short_runtime_dir()
        .and_then(|folder| grok_socket_path(&folder))
        .map_err(|()| failed("could not place Grok's leader socket", &"no private folder"))?;
    let marker = random_hex(64);
    let environment = adapter.leader_environment(launch.full_access, &marker);
    let log = adapter.folder.join(format!("{}.log", launch.session_id));
    let launch_ms = chrono::Utc::now().timestamp_millis();
    let pid = start_leader_process(
        adapter,
        launch,
        &executable,
        &socket,
        &directory,
        &environment,
        &log,
    )?;
    let diagnostic_home = environment
        .get("GROK_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| adapter.grok.home.clone());
    let ctx = LaunchContext {
        adapter,
        diagnostic_home,
        pid,
        launch_ms,
        executable: &executable,
        socket: &socket,
        options: &launch.model_options,
        log: &log,
    };
    // Until the session exists, the leader is known under the spawn's
    // own session id, so a restart in between ends it (`find`). `sh`
    // printed its pid after forking it, so a leader not seen now has
    // already exited or is someone else's: recorded without it, a
    // restart could neither reclaim nor end it.
    let Some(seen) = adapter
        .table
        .process(pid)
        .filter(|process| process.uid == adapter.uid)
    else {
        return Err(LaunchError::Unavailable(ctx.reason(format!(
            "Grok's leader did not start; see {}",
            log.display()
        ))));
    };
    let pending = Target::new(SessionKind::Grok, launch.session_id.clone());
    started(&pending, Some(SpawnedProcess::of(seen)));
    let (leader, socket_device, socket_inode) = adapter
        .wait_leader(pid, &socket, &log)
        .map_err(|error| LaunchError::Unavailable(ctx.reason(error)))?;
    let grok_home = grok_home_from_env(adapter, &environment);
    let accept = AcceptParams {
        adapter,
        directory: &directory,
        executable: &executable,
        socket: &socket,
        socket_device,
        socket_inode,
        leader,
        marker: &marker,
        grok_home: &grok_home,
        started,
    };
    open_and_settle(adapter, &ctx, launch, &directory, leader, fork, &accept)
}
