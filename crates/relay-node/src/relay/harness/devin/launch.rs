//! Launching a detached Devin ACP host and waiting for it to accept its
//! initial task.

use super::{
    exchange, read_record, runtime, verified, DevinAdapter, SpawnFacet, MARKER,
};
use crate::relay::spawn::launch::{
    scope_unit, start_scoped_or_plain, Launch, LaunchError, Launched, SpawnedProcess, Started,
    TaskHandoff,
};
use crate::relay::store::{SessionKind, Target};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

impl DevinAdapter {
    fn launch_prerequisites(&self, launch: &Launch) -> Result<(&Path, &Path, PathBuf), LaunchError> {
        let executable = self
            .executable
            .as_deref()
            .ok_or_else(|| LaunchError::Unavailable("Devin CLI is not installed".into()))?;
        let helper = self
            .helper
            .as_deref()
            .ok_or_else(|| LaunchError::Unavailable("Agent Relay helper is unavailable".into()))?;
        if launch.model_options.reasoning_effort.is_some() && !self.supports_effort() {
            return Err(LaunchError::Unavailable(
                "Devin reasoning effort requires Devin CLI 3000.11.1 or newer.".into(),
            ));
        }
        let dir = runtime(&self.config);
        crate::relay::paths::socket_directory(&dir)
            .map_err(|_| LaunchError::Failed("Devin spawn folder is not private".into()))?;
        Ok((executable, helper, dir))
    }

    fn start_host(
        &self,
        executable: &Path,
        helper: &Path,
        dir: &Path,
        launch: &Launch,
    ) -> Result<i32, LaunchError> {
        let arguments = self.host_arguments(executable, dir, launch);
        let mut environment = self.environment.clone();
        environment.insert(MARKER.into(), launch.session_id.clone());
        let log = dir.join(format!("{}.host.log", launch.session_id));
        let start = |scope: Option<(&Path, &str)>| {
            let args = arguments
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>();
            crate::relay::detach::start(
                scope,
                helper,
                &args,
                &log,
                &launch.directory,
                &environment,
            )
        };
        match &self.systemd_run {
            Some(systemd) => start_scoped_or_plain(systemd, &scope_unit(&launch.session_id), start),
            None => start(None),
        }
        .map_err(LaunchError::Failed)
    }

    fn try_accept_ready(
        &self,
        ready: &Path,
        launch: &Launch,
        started: Started,
    ) -> Option<Result<Launched, LaunchError>> {
        let record = read_record(ready)
            .filter(|r| r.launch_id == launch.session_id && verified(r, self.table.as_ref()))?;
        let target = Target::new(SessionKind::Devin, record.session_id.clone());
        started(&target, Some(record.host));
        let status = exchange(
            &record,
            self.table.as_ref(),
            json!({"op":"prompt","id":launch.message_id,"text":launch.text}),
        )
        .and_then(|v| v["status"].as_str().map(str::to_string));
        match status.as_deref() {
            Some("accepted" | "delivered") => Some(Ok(Launched {
                target,
                process: Some(record.host),
                task: TaskHandoff::Unconfirmed("acp-input"),
            })),
            _ => {
                self.stop(&target, Some(&record.host));
                Some(Err(LaunchError::Failed(
                    "Devin did not accept its initial task".into(),
                )))
            }
        }
    }

    fn launch_timeout_error(
        &self,
        process: Option<SpawnedProcess>,
        dir: &Path,
        launch: &Launch,
    ) -> LaunchError {
        if let Some(process) = process {
            self.stop_pending(process, &launch.session_id);
        }
        if launch.model_options.reasoning_effort.is_some()
            && dir
                .join(format!("{}.effort-refused", launch.session_id))
                .is_file()
        {
            return LaunchError::Failed("Devin did not confirm the requested reasoning effort. Choose a level offered by this model or omit reasoning_effort.".into());
        }
        LaunchError::Failed("Devin ACP session did not start; check `devin auth status` and sign in with `devin auth login`".into())
    }

    fn poll_ready(
        &self,
        pid: i32,
        process: Option<SpawnedProcess>,
        dir: &Path,
        launch: &Launch,
        started: Started,
    ) -> Result<Launched, LaunchError> {
        let deadline = Instant::now() + self.ready_timeout;
        let ready = dir.join(format!("{}.ready.json", launch.session_id));
        loop {
            if let Some(outcome) = self.try_accept_ready(&ready, launch, started) {
                return outcome;
            }
            if self.table.process_gone(pid) || Instant::now() >= deadline {
                return Err(self.launch_timeout_error(process, dir, launch));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub(super) fn launch_inner(
        &self,
        launch: &Launch,
        started: Started,
    ) -> Result<Launched, LaunchError> {
        let (executable, helper, dir) = self.launch_prerequisites(launch)?;
        let pid = self.start_host(executable, helper, &dir, launch)?;
        let placeholder = Target::new(SessionKind::Devin, launch.session_id.clone());
        let process = self.table.process(pid).map(SpawnedProcess::of);
        started(&placeholder, process);
        self.poll_ready(pid, process, &dir, launch, started)
    }

    pub(super) fn diagnose_launch_error(&self, launch: &Launch, error: LaunchError) -> LaunchError {
        let args = vec![
            "--permission-mode".into(),
            if launch.full_access {
                "dangerous"
            } else {
                "accept-edits"
            }
            .into(),
            "acp".into(),
        ];
        let log = runtime(&self.config).join(format!("{}.devin.log", launch.session_id));
        error.diagnose(
            self.executable.as_deref().unwrap_or(Path::new("devin")),
            &args,
            &log,
        )
    }
}
