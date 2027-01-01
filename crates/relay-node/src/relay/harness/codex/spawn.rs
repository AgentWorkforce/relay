//! Codex thread launch and guarded follow-up delivery.

use super::{
    codex_daemon_possible, CodexAdapter, SpawnFacet, CODEX_NO_DAEMON, HOME_NOT_SHARED,
    START_TIMEOUT,
};
use crate::relay::codex::app_server::{self, Access, StartedThread, TurnError};
use crate::relay::codex::{processes, CodexConfig};
use crate::relay::inject::{InjectOutcome, NativeAdmission};
use crate::relay::local::same_codex_home;
use crate::relay::spawn::launch::{Launch, LaunchError, Launched, Message, Started, TaskHandoff};
use crate::relay::store::{SessionKind, Target};
use std::path::{Path, PathBuf};

struct LaunchTarget {
    cli: PathBuf,
    config: CodexConfig,
    other_home: Option<PathBuf>,
    account: bool,
}

fn with_daemon(daemon: &Option<String>, message: String) -> String {
    match daemon {
        Some(problem) => format!("{message}; {problem}"),
        None => message,
    }
}

impl CodexAdapter {
    fn resolve_launch_target(&self, launch: &Launch) -> Result<LaunchTarget, LaunchError> {
        let Some(cli) = self.codex.executable().map(Path::to_path_buf) else {
            return Err(LaunchError::Unavailable(
                "Codex is not installed on this computer".into(),
            ));
        };
        // The chosen home, as watched; `None` is the default home. It
        // was checked before the spawn took its place, but its owner
        // may have stopped sharing it since.
        let chosen = match &launch.account {
            None => None,
            Some(account) => Some(self.shared_home(account).ok_or_else(|| {
                LaunchError::Failed(format!(
                    "{} is no longer a shared Codex home",
                    account.display()
                ))
            })?),
        };
        let config = chosen
            .as_ref()
            .map_or_else(|| self.codex.clone(), |(_, config)| config.clone());
        let other_home = chosen
            .as_ref()
            .filter(|(path, _)| !same_codex_home(path, &self.codex.home))
            .map(|(path, _)| path.clone());
        if !codex_daemon_possible(&config.home) && !codex_daemon_possible(&self.codex.home) {
            return Err(LaunchError::Unavailable(CODEX_NO_DAEMON.into()));
        }
        let account = launch.account.is_some();
        // A daemon already up there keeps the environment it started
        // with: one signed in by an API key would run the thread on it.
        if account {
            if let Some(problem) = processes::app_server_login_problem(
                self.table.as_ref(),
                self.uid,
                &config.home,
                &self.implicit_home(),
            ) {
                return Err(LaunchError::Failed(problem));
            }
        }
        Ok(LaunchTarget {
            cli,
            config,
            other_home,
            account,
        })
    }

    fn finish_started_thread(&self, started: StartedThread) -> Result<Launched, LaunchError> {
        let target = Target::new(SessionKind::Codex, started.thread_id.to_lowercase());
        let task = match started.turn {
            Ok(()) => TaskHandoff::Confirmed,
            Err(TurnError::InDoubt(_)) => TaskHandoff::Unconfirmed("in_doubt"),
            Err(TurnError::Refused(reason)) => {
                // The thread exists but has no agent: archive it, as a
                // release would, rather than leave it loaded.
                let _ = self.archive(&started.thread_id, false);
                return Err(LaunchError::Failed(format!(
                    "Codex refused the first turn: {reason}"
                )));
            }
        };
        Ok(Launched {
            target,
            process: None,
            task,
        })
    }

    pub(super) fn launch_inner(
        &self,
        launch: &Launch,
        on_started: Started,
    ) -> Result<Launched, LaunchError> {
        let spec = self.resolve_launch_target(launch)?;
        let daemon = self.start_daemon_in(&spec.cli, &spec.config, spec.account);
        let stream = self
            .open_proxy(&spec.cli, &spec.config, spec.account)
            .map_err(|error| {
                LaunchError::Failed(with_daemon(
                    &daemon,
                    format!("could not reach Codex's app-server: {error}"),
                ))
            })?;
        let access = if launch.full_access {
            Access::Full
        } else {
            Access::Workspace
        };
        // The thread runs on the person's own app-server with their own
        // configuration, MCP servers included, as the broker's workers do.
        let started = app_server::start_spawned_thread(
            stream,
            &launch.directory.to_string_lossy(),
            access,
            &launch.text,
            &launch.message_id,
            START_TIMEOUT,
            app_server::StartOptions {
                model: launch.model_options.model.as_deref(),
                reasoning_effort: launch.model_options.reasoning_effort.as_deref(),
                created: Some(&|thread| {
                    // Bound before anything else learns of it, so every
                    // later read and delivery finds it in its own home.
                    if let Some(home) = &spec.other_home {
                        self.index.bind_found(thread, home);
                    }
                    on_started(
                        &Target::new(SessionKind::Codex, thread.to_lowercase()),
                        None,
                    )
                }),
                ended: Some(&|thread| self.turn_ended(&spec.config, thread, &launch.message_id)),
                fork: launch.fork.as_deref(),
            },
        )
        .map_err(|error| {
            LaunchError::Failed(with_daemon(
                &daemon,
                format!("Codex did not start a thread: {error}"),
            ))
        })?;
        self.finish_started_thread(started)
    }

    fn delivery_proxy(
        &self,
        codex: &CodexConfig,
        other: bool,
    ) -> Result<Box<dyn crate::relay::codex::runner::ProxyStream>, InjectOutcome> {
        // Proxy as a launch does: the live app-server's own binary, else the
        // managed package, never an older terminal Codex that cannot reach
        // the daemon a spawned thread runs on.
        let Some(live) = processes::running_app_server_executable(self.table.as_ref(), self.uid)
            .or_else(|| processes::running_executable(self.table.as_ref(), self.uid))
        else {
            return Err(InjectOutcome::Waiting(
                "Codex's app-server is not running".into(),
            ));
        };
        self.open_proxy(&live, codex, other)
            .map_err(|_| InjectOutcome::Waiting("Codex's app-server is unavailable".into()))
    }

    pub(super) fn deliver_guarded(
        &self,
        target: &Target,
        message: &Message,
        admit: Option<&(dyn NativeAdmission + Send + Sync)>,
    ) -> Option<InjectOutcome> {
        if !self.owns(target) {
            return None;
        }
        // Fails closed: an unreadable rollout, or a turn this process is
        // starting or still drives (which the rollout may not show yet), is
        // a busy thread. The claim holds the thread until its connection
        // closes, so no second turn can start meanwhile.
        let Some(codex) = self.config_for(&target.id) else {
            return Some(InjectOutcome::Refused(HOME_NOT_SHARED.into()));
        };
        let other = !same_codex_home(&codex.home, &self.codex.home);
        // A daemon there restarted with an API key would run the turn on it.
        if other {
            if let Some(problem) = processes::app_server_login_problem(
                self.table.as_ref(),
                self.uid,
                &codex.home,
                &self.implicit_home(),
            ) {
                return Some(InjectOutcome::Waiting(problem));
            }
        }
        let claim = app_server::drive::claim(&target.id)
            .filter(|_| crate::relay::codex::rollout::idle(&codex, &target.id));
        let Some(claim) = claim else {
            return Some(InjectOutcome::WaitingForTurn(
                crate::relay::inject::SPAWNED_CODEX_BUSY.into(),
            ));
        };
        // An archived thread is never resumed: it was released.
        if crate::relay::codex::threads::contains_unarchived(&codex, &target.id) != Some(true) {
            return Some(InjectOutcome::Waiting(
                crate::relay::codex::router::NOT_RUNNING.into(),
            ));
        }
        let stream = match self.delivery_proxy(&codex, other) {
            Ok(stream) => stream,
            Err(outcome) => return Some(outcome),
        };
        let denied = std::sync::Mutex::new(None);
        let check = || {
            if let Some(admit) = admit {
                if let Err(outcome) = admit.check() {
                    *denied.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
                    return Err(TurnError::Refused("Native admission deferred.".into()));
                }
            }
            Ok(())
        };
        let result = app_server::send_spawned_checked(
            stream,
            (
                claim,
                self.turn_ended(&codex, &target.id, message.message_id),
            ),
            (message.text, message.message_id),
            // As every Codex delivery: a peer-framed message is hidden
            // when relay messages are (`show_relay_messages` off); native
            // input (the owner's plain text, or a requester's or leader's
            // text under the native-input header) stays visible.
            match crate::relay::codex::compact::enabled() {
                true => app_server::Hide::IfAble,
                false => app_server::Hide::Never,
            },
            START_TIMEOUT,
            message.codex_full_access_cwd,
            Some(&check),
        );
        if let Some(outcome) = denied.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Some(outcome);
        }
        Some(match result {
            Ok(true) => InjectOutcome::Delivered,
            Ok(false) => InjectOutcome::Waiting("Codex has not loaded its thread".into()),
            Err(TurnError::Refused(reason)) => InjectOutcome::Retry(reason),
            Err(TurnError::InDoubt(reason)) => InjectOutcome::InDoubt(reason),
        })
    }
}
