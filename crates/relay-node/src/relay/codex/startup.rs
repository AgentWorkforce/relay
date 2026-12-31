//! Keep optional macOS CLI discovery off the daemon's startup thread.

use super::config::{resolve_executable, CodexConfig};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

#[cfg(target_os = "macos")]
pub(super) fn discover(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> CodexConfig {
    static PROBE_RUNNING: AtomicBool = AtomicBool::new(false);
    discover_with(
        env,
        home,
        &PROBE_RUNNING,
        Duration::from_millis(250),
        super::install::read_version_dirs,
        super::install::is_executable_file,
    )
}

fn discover_with(
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
    running: &'static AtomicBool,
    budget: Duration,
    read_dirs: impl Fn(&Path) -> std::io::Result<Vec<PathBuf>> + Send + 'static,
    is_executable: impl Fn(&Path) -> bool + Send + 'static,
) -> CodexConfig {
    let mut config = CodexConfig::for_state(env, home);
    if running.swap(true, Ordering::AcqRel) {
        return config;
    }
    // A timeout cannot cancel read_dir. Hold the slot until the probe exits.
    struct Slot(&'static AtomicBool);
    impl Drop for Slot {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let slot = Slot(running);
    let home = home.to_owned();
    let env: std::collections::BTreeMap<_, _> = [
        "RELAY_DESKTOP_CODEX",
        "MISE_DATA_DIR",
        "XDG_DATA_HOME",
        "PATH",
    ]
    .into_iter()
    .filter_map(|key| env(key).map(|value| (key, value)))
    .collect();
    let result = Arc::new(OnceLock::new());
    let publish = result.clone();
    let (send, recv) = mpsc::channel();
    if std::thread::Builder::new()
        .name("codex-cli-discovery".into())
        .spawn(move || {
            let env = |key: &str| env.get(key).cloned();
            let executable = resolve_executable(&env, &home, || {
                super::install::unix_executable_candidates(&env, &home, &read_dirs)
                    .find(|path| is_executable(path))
            });
            let _ = publish.set(executable);
            drop(slot);
            let _ = send.send(());
        })
        .is_ok()
    {
        let _ = recv.recv_timeout(budget);
        if let Some(executable) = result.get() {
            config.executable = executable.clone();
        } else {
            config.startup_executable = Some(result);
        }
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::codex::router::{CodexRoutes, QueueError, SystemCodexRoutes};
    use crate::relay::harness::{codex, HarnessContext, Registry};
    use crate::relay::process::FakeProcesses;
    use crate::relay::spawn::launch::{RegistrySpawner, Spawner};
    use std::io;
    use std::os::unix::fs::PermissionsExt;

    const DEADLINE: Duration = Duration::from_secs(5);
    const THREAD: &str = "11111111-1111-4111-8111-111111111111";

    fn executable(home: &Path, relative: &str) -> PathBuf {
        let path = home.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\nprintf 'Queued message fixture\\n'\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    // Ignore host installs so macOS developers can run these with the app
    // installed. Candidate ordering and executable checks are unchanged.
    fn in_fixture(home: &Path) -> impl Fn(&Path) -> bool + Send + 'static {
        let home = home.to_owned();
        move |path| path.starts_with(&home) && super::super::install::is_executable_file(path)
    }

    #[test]
    fn an_earlier_winner_does_not_read_version_directories() {
        static RUNNING: AtomicBool = AtomicBool::new(false);
        let home = tempfile::tempdir().unwrap();
        let cli = executable(home.path(), ".local/bin/codex");
        let config = discover_with(
            &|_| None,
            home.path(),
            &RUNNING,
            DEADLINE,
            |_| panic!("an earlier winner must short-circuit every version scan"),
            in_fixture(home.path()),
        );
        assert_eq!(config.executable(), Some(cli.as_path()));
    }

    #[test]
    fn a_denied_nvm_scan_falls_through_to_path() {
        static RUNNING: AtomicBool = AtomicBool::new(false);
        let home = tempfile::tempdir().unwrap();
        let nvm = home.path().join(".nvm/versions/node");
        let cli = executable(home.path(), "path-bin/codex");
        let bin = cli.parent().unwrap().display().to_string();
        let (denied, probe) = mpsc::channel();
        let config = discover_with(
            &|key| (key == "PATH").then(|| bin.clone()),
            home.path(),
            &RUNNING,
            DEADLINE,
            move |root| {
                if root == nvm {
                    denied.send(()).unwrap();
                    Err(io::ErrorKind::PermissionDenied.into())
                } else {
                    super::super::install::read_version_dirs(root)
                }
            },
            in_fixture(home.path()),
        );
        probe.try_recv().unwrap();
        assert_eq!(config.executable(), Some(cli.as_path()));
    }

    #[test]
    fn a_stalled_nvm_read_returns_on_budget_and_publishes_to_both_consumers() {
        static RUNNING: AtomicBool = AtomicBool::new(false);
        let home = tempfile::tempdir().unwrap();
        let nvm = home.path().join(".nvm/versions/node");
        let cli = executable(home.path(), ".nvm/versions/node/v22.1.0/bin/codex");
        executable(
            home.path(),
            ".codex/packages/app-server-daemon/current/bin/codex",
        );
        let (entered, reading) = mpsc::channel();
        let (release, stalled) = mpsc::channel::<()>();
        let (ready, startup_result) = mpsc::channel();
        let startup_home = home.path().to_owned();
        let (finished, finished_probe) = mpsc::channel();
        // The completion signal is sent as the probe's directory reader
        // is dropped, after the shared result was published.
        struct Finish(mpsc::Sender<()>);
        impl Drop for Finish {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let finish = Finish(finished);
        let startup = std::thread::spawn(move || {
            let config = discover_with(
                &|_| None,
                &startup_home,
                &RUNNING,
                Duration::from_millis(20),
                move |root| {
                    let _keep_until_probe_exits = &finish;
                    if root == nvm {
                        entered.send(()).unwrap();
                        let _ = stalled.recv();
                    }
                    super::super::install::read_version_dirs(root)
                },
                in_fixture(&startup_home),
            );
            ready.send(config).unwrap();
        });

        reading.recv_timeout(DEADLINE).unwrap();
        let config = startup_result
            .recv_timeout(DEADLINE)
            .expect("startup must return while read_dir is stalled");
        startup.join().unwrap();
        assert!(RUNNING.load(Ordering::Acquire));
        assert_eq!(config.home, home.path().join(".codex"));
        assert_eq!(config.ipc_socket, config.home.join("ipc/ipc.sock"));
        let table = Arc::new(FakeProcesses::default());
        let cx = HarnessContext {
            codex: Some(config.clone()),
            ..HarnessContext::system(&Default::default(), home.path(), home.path(), table.clone())
        };
        let spawner = RegistrySpawner(Registry::builtin(&cx));
        let plugin_routes = SystemCodexRoutes::new(config.clone(), table, 0);
        assert!(!spawner.is_available(codex::ID));
        assert!(matches!(
            plugin_routes.queue_send(THREAD, "hello"),
            Err(QueueError::NotInstalled)
        ));
        let refused = discover_with(
            &|_| None,
            home.path(),
            &RUNNING,
            DEADLINE,
            |_| panic!("a stalled read must retain the single probe slot"),
            in_fixture(home.path()),
        );
        assert!(refused.startup_executable.is_none());

        release.send(()).unwrap();
        finished_probe.recv_timeout(DEADLINE).unwrap();
        assert_eq!(config.executable(), Some(cli.as_path()));
        assert!(spawner.is_available(codex::ID));
        assert!(plugin_routes.queue_send(THREAD, "hello").is_ok());
    }
}
