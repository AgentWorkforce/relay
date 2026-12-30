//! Keep optional macOS CLI discovery off the daemon's startup thread.

use super::config::{resolve_executable, CodexConfig};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

#[cfg(target_os = "macos")]
pub(super) fn discover(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> CodexConfig {
    static PROBE_RUNNING: AtomicBool = AtomicBool::new(false);
    discover_with(
        env,
        home,
        &PROBE_RUNNING,
        Duration::from_millis(250),
        super::executable_candidates,
    )
}

fn discover_with(
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
    running: &'static AtomicBool,
    budget: Duration,
    candidates: impl FnOnce(&dyn Fn(&str) -> Option<String>, &Path) -> Vec<PathBuf> + Send + 'static,
) -> CodexConfig {
    CodexConfig::with_executable(env, home, || {
        if running.swap(true, Ordering::AcqRel) {
            return None;
        }
        // A timeout cannot cancel read_dir on a volume that never replies.
        // Hold the slot until the probe really exits, even after timeout.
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
        let (send, recv) = mpsc::channel();
        std::thread::Builder::new()
            .name("codex-cli-discovery".into())
            .spawn(move || {
                let result = resolve_executable(&|key| env.get(key).cloned(), &home, candidates);
                drop(slot);
                let _ = send.send(result);
            })
            .ok()?;
        recv.recv_timeout(budget).ok().flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn denied_version_directory_keeps_the_next_candidate() {
        static RUNNING: AtomicBool = AtomicBool::new(false);
        let home = tempfile::tempdir().unwrap();
        let fallback = home.path().join("codex");
        std::fs::write(&fallback, "").unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700)).unwrap();

        let config = discover_with(
            &|_| None,
            home.path(),
            &RUNNING,
            Duration::from_secs(5),
            |_, home| {
                let root = home.join(".nvm/versions/node");
                let mut candidates = super::super::versions_with(&root, &["bin/codex"], &|path| {
                    assert_eq!(path, root);
                    Err(io::ErrorKind::PermissionDenied.into())
                });
                candidates.push(home.join("codex"));
                candidates
            },
        );
        assert_eq!(config.executable, Some(fallback));
        assert!(!RUNNING.load(Ordering::Acquire));
    }

    #[test]
    fn startup_config_returns_while_version_directory_is_stalled() {
        static RUNNING: AtomicBool = AtomicBool::new(false);
        let home = tempfile::tempdir().unwrap();
        let (entered, started) = mpsc::channel();
        // The directory read has no deadline. Release the fixture only after
        // startup has returned and a second probe has been refused.
        let (release, stalled) = mpsc::channel::<()>();
        let (ready, startup_result) = mpsc::channel();
        let startup_home = home.path().to_owned();
        let startup = std::thread::spawn(move || {
            let config = discover_with(
                &|_| None,
                &startup_home,
                &RUNNING,
                Duration::from_millis(20),
                move |_, home| {
                    super::super::versions_with(
                        &home.join(".nvm/versions/node"),
                        &["bin/codex"],
                        &|_| {
                            entered.send(()).unwrap();
                            let _ = stalled.recv();
                            Ok(Vec::new())
                        },
                    )
                },
            );
            ready.send(config).unwrap();
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let config = startup_result
            .recv_timeout(Duration::from_secs(5))
            .expect("startup must continue before the directory read returns");
        startup.join().unwrap();
        assert!(RUNNING.load(Ordering::Acquire));
        assert_eq!(config.home, home.path().join(".codex"));
        assert_eq!(config.ipc_socket, config.home.join("ipc/ipc.sock"));
        assert_eq!(config.executable, None);
        let fallback = home.path().join("codex");
        std::fs::write(&fallback, "").unwrap();
        std::fs::set_permissions(&fallback, std::fs::Permissions::from_mode(0o700)).unwrap();
        let second = discover_with(
            &|_| None,
            home.path(),
            &RUNNING,
            Duration::from_secs(5),
            move |_, _| vec![fallback],
        );
        assert_eq!(second, config);
        drop(release);
    }
}
