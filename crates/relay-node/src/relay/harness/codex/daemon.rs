//! Codex's managed app-server daemon discovery, startup, proxy selection, and
//! thread archiving.

use super::{CodexAdapter, DAEMON_TIMEOUT, HOME_NOT_SHARED, START_TIMEOUT};
use crate::relay::codex::app_server;
use crate::relay::codex::processes;
use crate::relay::codex::runner::{stderr_tail, ProxyStream, RunOutcome};
use crate::relay::codex::CodexConfig;
use crate::relay::local::same_codex_home;
use crate::relay::spawn::launch::{scope_arguments, scope_unit};
use crate::relay::state::ProcessLiveness;
use crate::relay::store::random_uuid;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

/// Whether Codex can host a spawned thread here: a spawned thread runs on
/// Codex's app-server daemon, and `codex app-server daemon start` only works
/// for a Codex that manages its daemon (`packages/app-server-daemon`), for
/// the standalone install (`packages/standalone`), or when a daemon was
/// already set up (its control socket). A Codex installed only through npm
/// or a version manager has none, so Codex is not offered there. Files only:
/// whether a daemon happens to be running must not change what the node
/// offers. The package's own binary starts it ([`managed_daemon_executable`]);
/// an older command-line install cannot start the app-server package.
/// On Windows the same packages hold `codex.exe`.
pub fn codex_daemon_possible(home: &Path) -> bool {
    // A daemon already set up, or a managed binary the starter would run:
    // the same predicate as `managed_daemon_executable`, so a dangling link
    // or a file that is not executable is not offered.
    std::fs::symlink_metadata(home.join("app-server-control/app-server-control.sock")).is_ok()
        || managed_daemon_executable(home).is_some()
}

/// The managed packages' binaries under Codex home, the app-server package
/// before the older standalone installer; on Windows, their `codex.exe`
/// first. [`codex_daemon_possible`] and [`managed_daemon_executable`] both
/// read this one list, so the offer and the starter cannot disagree.
pub(super) fn managed_binaries() -> impl Iterator<Item = &'static str> {
    const UNIX: [&str; 2] = [
        "packages/app-server-daemon/current/bin/codex",
        "packages/standalone/current/codex",
    ];
    const WINDOWS: [&str; 2] = [
        "packages/app-server-daemon/current/bin/codex.exe",
        "packages/standalone/current/codex.exe",
    ];
    let windows: &[&str] = if cfg!(windows) { &WINDOWS } else { &[] };
    windows.iter().chain(UNIX.iter()).copied()
}

/// The managed package's own `codex`. `daemon start` from an older
/// command-line install looks only for `packages/standalone` and exits
/// with "managed standalone Codex install not found" when the home has
/// `packages/app-server-daemon` instead, so the proxy then closes before
/// a thread exists. The app-server package is preferred over the older
/// standalone installer when both are present.
pub fn managed_daemon_executable(home: &Path) -> Option<PathBuf> {
    managed_binaries()
        .map(|path| home.join(path))
        .find(|path| crate::platform::exe::is_executable(path))
}

/// Why `codex app-server daemon start` failed, in words; `None` when it
/// exited 0. A start that fails leaves only the proxy's own error (no
/// control socket) without this, which does not say why no daemon runs:
/// for example "managed standalone Codex install not found" from a
/// command-line Codex whose home has no managed package.
pub(super) fn daemon_start_problem(starter: &Path, outcome: &RunOutcome) -> Option<String> {
    let command = format!("`{} app-server daemon start`", starter.display());
    match outcome {
        RunOutcome::Exited { code: 0, .. } => None,
        RunOutcome::Exited {
            code,
            stdout,
            stderr,
        } => {
            let tail = stderr_tail(if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            });
            Some(if tail.is_empty() {
                format!("{command} exited {code} with no output")
            } else {
                format!("{command} exited {code}: {tail}")
            })
        }
        RunOutcome::TimedOut => Some(format!(
            "{command} did not finish within {}s",
            DAEMON_TIMEOUT.as_secs()
        )),
        RunOutcome::InputIncomplete => Some(format!("{command} did not take its input")),
        RunOutcome::NotStarted(error) => Some(format!("{command} could not run: {error}")),
    }
}

/// What Codex's app-server says of the threads it has loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CodexDaemon {
    /// No Codex runs here, so no app-server hosts a thread.
    NotRunning,
    /// These threads are loaded (lowercase); an empty answer says nothing.
    Loaded(BTreeSet<String>),
}

impl CodexDaemon {
    /// Running when loaded; otherwise unknown, never ended: only archiving
    /// ends a thread.
    pub fn hosts(&self, thread: &str) -> ProcessLiveness {
        match self {
            CodexDaemon::Loaded(loaded) if loaded.contains(&thread.to_lowercase()) => {
                ProcessLiveness::Running
            }
            CodexDaemon::NotRunning | CodexDaemon::Loaded(_) => ProcessLiveness::Unknown,
        }
    }
}

impl CodexAdapter {
    /// Starts the daemon if it is not running; one already running answers
    /// at once. Its answer does not stop the launch (the proxy fails if no
    /// daemon came up), but a failed start is returned in words so that
    /// failure can say why no daemon came up. The managed package's binary is used when it is
    /// installed, not `cli`: a version-managed CLI older than that package
    /// cannot start it. It starts in `config`'s home; with `account`,
    /// without the variables that would sign it in some other way
    /// (`CodexRunner::run_in_account`). Another home without a managed
    /// package of its own runs the default home's.
    pub(super) fn start_daemon_in(
        &self,
        cli: &Path,
        config: &CodexConfig,
        account: bool,
    ) -> Option<String> {
        let starter = managed_daemon_executable(&config.home)
            .or_else(|| managed_daemon_executable(&self.codex.home))
            .unwrap_or_else(|| cli.to_path_buf());
        let (home, sqlite_home) = (&config.home, &config.sqlite_home);
        let start = ["app-server", "daemon", "start"].map(String::from);
        let outcome = match &self.systemd_run {
            // A daemon started from the core's cgroup would end with it.
            Some(systemd_run) => {
                let arguments: Vec<String> = scope_arguments(&scope_unit(&random_uuid()))
                    .into_iter()
                    .chain(std::iter::once(starter.to_string_lossy().into_owned()))
                    .chain(start)
                    .collect();
                self.run_daemon(systemd_run, &arguments, home, sqlite_home, account)
            }
            None => self.run_daemon(&starter, &start, home, sqlite_home, account),
        };
        daemon_start_problem(&starter, &outcome)
    }

    fn run_daemon(
        &self,
        executable: &Path,
        arguments: &[String],
        home: &Path,
        sqlite_home: &Path,
        account: bool,
    ) -> RunOutcome {
        if account {
            self.runner
                .run_in_account(executable, arguments, DAEMON_TIMEOUT, home, sqlite_home)
        } else {
            self.runner
                .run_in_home(executable, arguments, DAEMON_TIMEOUT, home, sqlite_home)
        }
    }

    /// The home a Codex process without `CODEX_HOME` runs in: `~/.codex`.
    pub(super) fn implicit_home(&self) -> PathBuf {
        crate::relay::paths::home()
            .map(|home| home.join(".codex"))
            .unwrap_or_else(|_| self.codex.home.clone())
    }

    /// What `app-server proxy` runs for `config`'s home: the binary of the
    /// daemon running in that home, else the package its daemon is started
    /// with (its own, else the default home's), else `cli`, which started
    /// it. Any home, the default included: an app-server running in
    /// another home may be another version, so no running process is taken
    /// without knowing its home.
    pub(super) fn proxy_executable(&self, cli: &Path, config: &CodexConfig) -> PathBuf {
        let table = self.table.as_ref();
        processes::running_app_server_in(table, self.uid, &config.home, &self.implicit_home())
            .or_else(|| managed_daemon_executable(&config.home))
            .or_else(|| managed_daemon_executable(&self.codex.home))
            .unwrap_or_else(|| cli.to_path_buf())
    }

    pub(super) fn open_proxy(
        &self,
        cli: &Path,
        config: &CodexConfig,
        account: bool,
    ) -> io::Result<Box<dyn ProxyStream>> {
        let executable = self.proxy_executable(cli, config);
        if account {
            self.runner
                .proxy_in_account(&executable, &config.home, &config.sqlite_home)
        } else {
            self.runner
                .proxy_in_home(&executable, &config.home, &config.sqlite_home)
        }
    }

    /// Ends a Codex thread on the daemon that hosts it, saying why it could
    /// not: no Codex, no daemon reached, or Codex refused or did not answer.
    /// With `start`, a daemon not running is started first, as a launch
    /// does, so a thread whose daemon stopped can still be archived.
    pub(super) fn archive(&self, thread_id: &str, start: bool) -> Result<(), String> {
        let config = self
            .config_for(thread_id)
            .ok_or_else(|| HOME_NOT_SHARED.to_string())?;
        let other = !same_codex_home(&config.home, &self.codex.home);
        let cli = self.codex.executable().map(Path::to_path_buf);
        // A terminal Codex is not the daemon. Start the package when no
        // app-server is up, then proxy with that package rather than the CLI.
        // Started whenever it can be, as a launch does: a running
        // app-server may be another home's (the process says not which), and
        // starting one already running answers at once.
        if start
            && (codex_daemon_possible(&config.home)
                || (other && codex_daemon_possible(&self.codex.home)))
        {
            if let Some(cli) = &cli {
                let _ = self.start_daemon_in(cli, &config, other);
            }
        }
        let Some(cli) =
            cli.or_else(|| processes::running_executable(self.table.as_ref(), self.uid))
        else {
            return Err("Codex is not installed on this computer".into());
        };
        let mut stream = self
            .open_proxy(&cli, &config, other)
            .map_err(|error| format!("could not reach Codex's app-server: {error}"))?;
        app_server::archive_thread(stream.as_mut(), thread_id, START_TIMEOUT)
            .map_err(|error| format!("Codex did not archive its thread: {error}"))
    }
}
