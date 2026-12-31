//! OpenCode's server for one spawned agent: an `opencode serve` of its own,
//! started as probe-managed OpenCode sessions start theirs
//! (`opencode_serve`), a session in the spawn's folder carrying the spawn's
//! permission rules, its first message through the managed route's
//! injector and journal, and its status. Behind `OpenCodeServer`, so the
//! adapter is tested with fakes and no test starts OpenCode.

use crate::relay::claude::AgentEnvironment;
use crate::relay::opencode::{managed::spawned, OpenCodeConfig};
use crate::relay::opencode_existing::{
    inspect_session, route_authorization, transport, Api, Binding, Failure, HttpResponse,
    HttpTransport, OpenCodeInjector, Outcome, Request, SystemClock,
};
use crate::relay::opencode_serve::{self, Serve, Served};
use crate::relay::process::{ProcessInfo, ProcessTable};
use crate::relay::spawn::launch::{
    scope_unit, start_scoped_or_plain, stop_process, SpawnedProcess,
};
use crate::relay::store::random_uuid;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

/// The relay workspace a spawned session's binding names: the spawn's own
/// authority, not a person's. Its owner is the spawn's id.
pub const SPAWN_AUTHORITY: &str = "agent-relay-spawn";

/// How long a server gets to come up with its session. A cold OpenCode can
/// spend tens of seconds loading its database first.
const START_TIMEOUT: Duration = Duration::from_secs(45);
/// How long OpenCode gets to show the first message in its session.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a spawn refuses an OpenCode that drops its permission rules.
pub const RULES_REFUSED: &str = "this OpenCode did not keep the spawned session's permission rules, so it could stop at a prompt nobody answers; update OpenCode, then try again";

/// One server and session to start for a spawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerStart {
    pub executable: PathBuf,
    pub directory: PathBuf,
    /// The spawn's own id (its intent's session id): the binding's owner,
    /// and the name of its log and pending-server record.
    pub spawn_id: String,
    pub title: String,
    /// The session's permission rules (`harness::opencode::permission_rules`).
    pub rules: Value,
    /// The server `executable` runs: OpenCode 1's, or OpenCode 2's.
    pub api: Api,
    /// OpenCode 2's model and reasoning effort for the session, as
    /// `{providerID, modelID, variant?}`: OpenCode 2 takes them on the
    /// session, not on each prompt (`opencode_existing::V2Http`). `None` on
    /// OpenCode 1, whose prompts carry them, and when no model was asked for.
    pub model: Option<Value>,
}

/// What OpenCode's server does for a spawn.
pub trait OpenCodeServer: Send + Sync {
    /// Starts a server and a session on it, proved and read back, ready
    /// for delivery. A server that does not get there is ended.
    fn start(&self, start: &ServerStart) -> Result<Binding, String>;
    /// Hands the session one message, at most once under a deterministic
    /// id, as the managed route delivers.
    fn prompt(&self, binding: &Binding, message_id: &str, text: &str) -> Outcome;
    /// The session's status as OpenCode says it (`idle`, `busy`, `retry`);
    /// `None` when the server does not answer.
    fn status(&self, binding: &Binding) -> Option<String>;
    /// First model response: true once it completed successfully, false
    /// while unknown, or the harness's own error message.
    fn startup(&self, binding: &Binding) -> Result<bool, String>;
}

/// Where a spawn records the server it started before the session exists,
/// so a restart in between can end it.
pub fn pending_path(logs: &Path, spawn_id: &str) -> PathBuf {
    logs.join(format!("{spawn_id}.server.json"))
}

/// The server a spawn recorded before its session existed.
pub fn pending(logs: &Path, spawn_id: &str) -> Option<SpawnedProcess> {
    let bytes = std::fs::read(pending_path(logs, spawn_id)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The real server.
pub struct SystemServer {
    pub table: Arc<dyn ProcessTable>,
    pub http: Arc<dyn HttpTransport>,
    pub environment: Option<AgentEnvironment>,
    pub systemd_run: Option<PathBuf>,
    /// Where each server writes its output, `<spawn id>.log`.
    pub logs: PathBuf,
    /// The managed OpenCode route's delivery journal.
    pub journal: PathBuf,
    /// Where Agent Relay's OpenCode plugin is, and where it listens.
    pub opencode: OpenCodeConfig,
    pub owner_socket: Option<PathBuf>,
}

impl SystemServer {
    /// The person's environment, with Agent Relay's plugin added to the
    /// server's configuration (`opencode::managed::spawned`), so a shell of the
    /// session can reply over the relay-send socket. A server that cannot
    /// load it still starts; its agent replies through MCP only.
    pub(super) fn environment(&self, api: Api) -> BTreeMap<String, String> {
        let base: BTreeMap<String, String> = std::env::vars().collect();
        let mut environment =
            crate::relay::workspace::without_workspace_key_env(match &self.environment {
                Some(environment) => environment("opencode", base),
                None => base,
            });
        let uid = crate::relay::peer::current_uid();
        environment.remove("AGENT_RELAY_OPENCODE_OWNER_PROBE");
        environment.remove("AGENT_RELAY_OPENCODE_OWNER_SOCKET");
        if spawned::load_plugin_for(&self.opencode, uid, &mut environment, api).is_ok() {
            if let (Some(socket), Ok(probe)) = (&self.owner_socket, std::env::current_exe()) {
                if let (Some(socket), Some(probe)) = (socket.to_str(), probe.to_str()) {
                    environment.insert("AGENT_RELAY_OPENCODE_OWNER_PROBE".into(), probe.into());
                    environment.insert("AGENT_RELAY_OPENCODE_OWNER_SOCKET".into(), socket.into());
                }
            }
        }
        environment
    }

    /// Starts `opencode` detached, in a scope of its own where a systemd
    /// user manager runs, and records it as pending.
    fn launch(
        &self,
        start: &ServerStart,
        log: &Path,
        arguments: &[OsString],
        environment: &BTreeMap<String, String>,
    ) -> Result<i32, ()> {
        let run = |scope: Option<(&Path, &str)>| {
            let (executable, directory) = (&start.executable, &start.directory);
            crate::relay::detach::start(scope, executable, arguments, log, directory, environment)
        };
        let pid = match &self.systemd_run {
            Some(systemd_run) => {
                start_scoped_or_plain(systemd_run, &scope_unit(&random_uuid()), run)
            }
            None => run(None),
        }
        .map_err(|_| ())?;
        if let Some(process) = self.table.process(pid) {
            let record = serde_json::to_vec(&SpawnedProcess::of(process)).unwrap_or_default();
            let _ = std::fs::write(pending_path(&self.logs, &start.spawn_id), record);
        }
        Ok(pid)
    }

    /// Ready once the session exists on the proved server and reads back.
    /// Each server is asked to create it once, after it answers a read: a
    /// create whose answer is lost may still have made a session, so it is
    /// never sent again and the start fails instead. A server that replaced
    /// one that ended gets a session of its own. `Err` says which step has
    /// not passed yet, so a server that never gets there names it.
    pub(super) fn ready(
        &self,
        served: &Served,
        start: &ServerStart,
        created: &mut Option<(ProcessInfo, String)>,
    ) -> Result<Result<Binding, String>, NotReady> {
        let authority = (SPAWN_AUTHORITY, start.spawn_id.as_str());
        let candidate = |id: &str| Binding {
            api: start.api,
            ..served.binding(authority, id, &start.executable, &start.directory)
        };
        let on_this_server = created
            .as_ref()
            .filter(|(process, _)| *process == served.process)
            .map(|(_, id)| id.clone());
        let id = match on_this_server {
            Some(id) => id,
            None => {
                let probe = candidate("ses_pending");
                let authorization = route_authorization(&*self.table, &probe)
                    .map_err(|failure| NotReady::Unproved(self.unproved(&probe, failure)))?;
                let status = format!("{}/session/status", probe.endpoint);
                let serving = self
                    .request(&probe, "GET", &status, &authorization, start, None)
                    .ok_or(NotReady::StatusUnanswered)?;
                if serving.status != 200 {
                    return Err(NotReady::StatusRefused(serving.status));
                }
                let id = match self.create(&probe, &authorization, start) {
                    Ok(id) => id,
                    Err(reason) => return Ok(Err(reason)),
                };
                *created = Some((served.process, id.clone()));
                id
            }
        };
        let candidate = candidate(&id);
        let timeout = Duration::from_secs(3);
        let (project_id, opencode_workspace_id) =
            inspect_session(&*self.table, &*self.http, &candidate, timeout)
                .map_err(NotReady::Unread)?;
        Ok(Ok(Binding {
            project_id,
            opencode_workspace_id,
            ..candidate
        }))
    }

    /// Why the server's process could not be proved, as precisely as the
    /// kernel can say without reading its credentials: the binary it runs,
    /// then its listener, then the proof's own failure.
    fn unproved(&self, probe: &Binding, failure: Failure) -> String {
        let pid = probe.server_pid;
        let same_process = || {
            self.table.process(pid).is_some_and(|process| {
                process.start == probe.server_start && process.uid == probe.server_uid
            })
        };
        if failure == Failure::StaleServer && same_process() {
            let canonical = |path: &Path| std::fs::canonicalize(path).ok();
            let runs = self.table.executable(pid);
            let pinned = canonical(&probe.executable);
            if let Some(runs) = runs.filter(|runs| canonical(runs) != pinned) {
                if same_process() {
                    return format!(
                        "its process runs {} where {} was pinned",
                        runs.display(),
                        probe.executable.display()
                    );
                }
                return format!("{failure:?}");
            }
            let port = url::Url::parse(&probe.endpoint)
                .ok()
                .and_then(|endpoint| endpoint.port_or_known_default());
            if port.is_some_and(|port| !self.table.owns_tcp_listener(pid, "127.0.0.1", port))
                && same_process()
            {
                return "its process does not hold its port's listener".into();
            }
        }
        format!("{failure:?}")
    }
    /// `POST /session`, once, with the spawn's title and permission rules.
    fn create(
        &self,
        server: &Binding,
        authorization: &str,
        start: &ServerStart,
    ) -> Result<String, String> {
        let mut body = json!({"title": start.title, "permission": start.rules});
        if let Some(model) = &start.model {
            body["model"] = model.clone();
        }
        let body = body.to_string();
        let url = format!("{}/session", server.endpoint);
        let response = self
            .request(
                server,
                "POST",
                &url,
                authorization,
                start,
                Some(body.as_bytes()),
            )
            .ok_or("OpenCode did not answer the request to create its session")?;
        if response.status != 200 {
            return Err(format!(
                "OpenCode refused to create its session (HTTP {})",
                response.status
            ));
        }
        created_session(&response.body, &start.rules)
    }

    /// A request to `server`'s process, in its server's own routes.
    fn request(
        &self,
        server: &Binding,
        method: &str,
        url: &str,
        authorization: &str,
        start: &ServerStart,
        body: Option<&[u8]>,
    ) -> Option<HttpResponse> {
        let directory = &start.directory;
        transport(&*self.http, server).request(
            method,
            url,
            authorization,
            directory,
            body,
            REQUEST_TIMEOUT,
        )
    }

    /// The first model response as OpenCode 2's server says it: OpenCode 2
    /// keeps its transcript in tables of its own (`startup::read` reads
    /// OpenCode 1's), so its first assistant message is read over HTTP.
    fn startup_v2(&self, binding: &Binding) -> Result<bool, String> {
        let Ok(authorization) = route_authorization(&*self.table, binding) else {
            return Ok(false);
        };
        let url = format!(
            "{}/session/{}/message",
            binding.endpoint.trim_end_matches('/'),
            binding.session_id
        );
        let Some(response) = transport(&*self.http, binding).request(
            "GET",
            &url,
            &authorization,
            &binding.directory,
            None,
            REQUEST_TIMEOUT,
        ) else {
            return Ok(false);
        };
        if response.status != 200 {
            return Ok(false);
        }
        first_response(&response.body)
    }
}

impl OpenCodeServer for SystemServer {
    fn start(&self, start: &ServerStart) -> Result<Binding, String> {
        std::fs::create_dir_all(&self.logs)
            .map_err(|error| format!("could not make the spawn log folder: {error}"))?;
        let log = self.logs.join(format!("{}.log", start.spawn_id));
        let argv = std::sync::Mutex::new(Vec::new());
        let launch = |arguments: &[OsString], environment: &BTreeMap<String, String>| {
            *argv.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = arguments
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect();
            self.launch(start, &log, arguments, environment)
        };
        let terminate = |process: ProcessInfo| {
            stop_process(&*self.table, process.pid, Some(process.start));
        };
        let serve = Serve {
            table: &*self.table,
            owner_uid: crate::relay::peer::current_uid(),
            environment: self.environment(start.api),
            timeout: START_TIMEOUT,
            start: &launch,
            terminate: &terminate,
        };
        let mut created = None;
        let mut last = None;
        let mut waiting = None;
        let result = opencode_serve::serve(&serve, &mut |served| {
            last = Some(served.process);
            match self.ready(served, start, &mut created) {
                Ok(ready) => Some(ready),
                Err(reason) => {
                    waiting = Some(reason);
                    None
                }
            }
        });
        match result {
            Ok(Ok(binding)) => Ok(binding),
            Ok(Err(reason)) => {
                if let Some(process) = last {
                    terminate(process);
                }
                Err(super::super::diagnostics::launch_failure(
                    &reason,
                    &start.executable,
                    &argv.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
                    &log,
                ))
            }
            Err(_) => Err(super::super::diagnostics::launch_failure(
                &not_up(waiting.as_ref()),
                &start.executable,
                &argv.lock().unwrap_or_else(|poisoned| poisoned.into_inner()),
                &log,
            )),
        }
    }

    fn prompt(&self, binding: &Binding, message_id: &str, text: &str) -> Outcome {
        let clock = Arc::new(SystemClock);
        let injector =
            OpenCodeInjector::new(self.table.clone(), self.http.clone(), clock, &self.journal);
        let Ok(injector) = injector else {
            return Outcome::Refused(Failure::JournalUnavailable);
        };
        let cancelled = AtomicBool::new(false);
        injector.inject(&Request {
            binding,
            relay_workspace_id: &binding.relay_workspace_id,
            delivery_id: message_id,
            message_id,
            text,
            timeout: PROMPT_TIMEOUT,
            cancelled: &cancelled,
        })
    }

    fn startup(&self, binding: &Binding) -> Result<bool, String> {
        match binding.api {
            Api::V1 => super::startup::read(&self.opencode, &binding.session_id),
            Api::V2 => self.startup_v2(binding),
        }
    }

    fn status(&self, binding: &Binding) -> Option<String> {
        let authorization = route_authorization(&*self.table, binding).ok()?;
        let url = format!("{}/session/status", binding.endpoint.trim_end_matches('/'));
        let response = transport(&*self.http, binding).request(
            "GET",
            &url,
            &authorization,
            &binding.directory,
            None,
            REQUEST_TIMEOUT,
        )?;
        (response.status == 200).then_some(())?;
        session_status(&response.body, &binding.session_id)
    }
}

/// The step of `SystemServer::ready` a server has not passed yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum NotReady {
    /// Its process, listener and credentials could not be proved
    /// (`route_authorization`).
    Unproved(String),
    /// `GET /session/status` got no answer.
    StatusUnanswered,
    /// `GET /session/status` answered with another status than 200.
    StatusRefused(u16),
    /// The created session could not be read back (`inspect_session`).
    Unread(Failure),
}

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotReady::Unproved(why) => write!(f, "its server could not be proved: {why}"),
            NotReady::StatusUnanswered => f.write_str("its server did not answer /session/status"),
            NotReady::StatusRefused(status) => {
                write!(f, "its server answered /session/status with HTTP {status}")
            }
            NotReady::Unread(failure) => {
                write!(f, "its created session could not be read back: {failure:?}")
            }
        }
    }
}

/// The launch failure of a server that never came up with a session,
/// naming the last step it did not pass.
pub(super) fn not_up(waiting: Option<&NotReady>) -> String {
    match waiting {
        Some(step) => format!("its server did not come up with a session; last step: {step}"),
        None => "its server did not come up with a session; its process never started as this user"
            .into(),
    }
}

/// The id of the session `POST /session` created, once it is sure to carry
/// every one of `rules`; an OpenCode that drops them is refused.
pub fn created_session(body: &[u8], rules: &Value) -> Result<String, String> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| "OpenCode answered the new session unreadably".to_string())?;
    let id = value["id"]
        .as_str()
        .filter(|id| crate::relay::opencode::is_session_id(id))
        .ok_or("OpenCode created a session without a usable id")?;
    let kept = value["permission"].as_array();
    let all_kept = rules.as_array().is_some_and(|rules| {
        rules
            .iter()
            .all(|rule| kept.is_some_and(|kept| kept.contains(rule)))
    });
    if !all_kept {
        return Err(RULES_REFUSED.into());
    }
    Ok(id.to_string())
}

/// A session's status in `GET /session/status`, which lists only sessions
/// that are not idle.
pub fn session_status(body: &[u8], session_id: &str) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let statuses = value.as_object()?;
    let status = statuses
        .get(session_id)
        .and_then(|status| status["type"].as_str());
    Some(status.unwrap_or("idle").to_string())
}

/// Whether a transcript in OpenCode 1's message shape shows the first model
/// response completed (`true`), not yet (`false`), or failed: its error's
/// message, redacted.
pub fn first_response(body: &[u8]) -> Result<bool, String> {
    let Ok(messages) = serde_json::from_slice::<Vec<Value>>(body) else {
        return Ok(false);
    };
    let Some(info) = messages
        .iter()
        .map(|message| &message["info"])
        .find(|info| info["role"] == "assistant")
    else {
        return Ok(false);
    };
    if let Some(error) = info.get("error").filter(|error| !error.is_null()) {
        let reason = error
            .pointer("/data/message")
            .or_else(|| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("OpenCode's first model call failed");
        return Err(super::super::diagnostics::redact(reason));
    }
    Ok(info
        .pointer("/time/completed")
        .is_some_and(Value::is_number))
}
