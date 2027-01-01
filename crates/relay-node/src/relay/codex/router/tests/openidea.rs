use super::*;
use crate::relay::codex::processes::tests::{process, writer, OTHER};
use crate::relay::codex::runner::ProxyStream;
use crate::relay::process::FakeProcesses;

#[test]
fn an_openidea_thread_uses_its_lock_holders_codex_without_a_configured_cli() {
    openidea_thread_uses_its_lock_holders_codex_without_a_configured_cli(false);
}

#[test]
fn an_environment_authorized_openidea_thread_queues_without_a_configured_cli() {
    openidea_thread_uses_its_lock_holders_codex_without_a_configured_cli(true);
}

fn openidea_thread_uses_its_lock_holders_codex_without_a_configured_cli(environment: bool) {
    let home = tempfile::tempdir().unwrap();
    let table = trusted_table();
    let bundled = PathBuf::from("/private/openidea/task-runtime/codex");
    table.trust(&bundled);
    table.insert(
        500,
        FakeProcess {
            executable: Some(processes::openidea_app()),
            ..process(1, 5)
        },
    );
    // The first trusted app-server belongs to a different task. It
    // must not supply the executable for THREAD's queue.
    table.insert(
        600,
        FakeProcess {
            parent: 500,
            open_files: vec![writer(home.path(), OTHER)],
            ..codex_process(10, &["codex", "app-server"])
        },
    );
    table.insert(
        700,
        FakeProcess {
            parent: 500,
            executable: Some(bundled.clone()),
            open_files: vec![writer(home.path(), THREAD)],
            environment: if environment {
                [("CODEX_THREAD_ID".into(), THREAD.into())].into()
            } else {
                Default::default()
            },
            ..codex_process(11, &["codex", "app-server"])
        },
    );
    let ok = || RunOutcome::Exited {
        code: 0,
        stdout: format!("Queued message q1 for thread {THREAD}.\n"),
        stderr: String::new(),
    };
    let runner = Arc::new(FakeRunner::answering([ok(), ok()]));
    let mut config = config(home.path());
    config.executable = None;
    let routes = SystemCodexRoutes::with_runner(config, Arc::new(table), UID, runner.clone());
    assert!(routes.terminal_live(THREAD));
    assert_eq!(routes.queue_send(THREAD, "hello"), Ok(()));
    let runs = runner.runs.lock().unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs.iter().all(|run| run.0 == bundled));
    assert_eq!(runs[0].1, ["queue", "--help"]);
    assert_eq!(runs[1].1, ["queue", "--thread", THREAD, "--message=hello"]);
    assert_eq!(
        *runner.run_homes.lock().unwrap(),
        vec![home.path().to_path_buf(); 2]
    );
}

#[test]
fn an_openidea_queue_without_support_falls_back_to_the_configured_cli() {
    let home = tempfile::tempdir().unwrap();
    let table = trusted_table();
    table.insert(
        500,
        FakeProcess {
            executable: Some(processes::openidea_app()),
            ..process(1, 5)
        },
    );
    table.insert(
        600,
        FakeProcess {
            parent: 500,
            open_files: vec![writer(home.path(), THREAD)],
            ..codex_process(10, &["codex", "app-server"])
        },
    );
    let exited = |code| RunOutcome::Exited {
        code,
        stdout: format!("Queued message q1 for thread {THREAD}.\n"),
        stderr: String::new(),
    };
    let runner = Arc::new(FakeRunner::answering([exited(2), exited(0), exited(0)]));
    let routes = system(home.path(), runner.clone(), table);
    assert_eq!(routes.queue_send(THREAD, "hello"), Ok(()));
    let runs = runner.runs.lock().unwrap();
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0].0, codex());
    assert_eq!(runs[0].1, ["queue", "--help"]);
    let configured = home.path().join("bin/codex");
    assert_eq!(runs[1].0, configured);
    assert_eq!(runs[1].1, ["queue", "--help"]);
    assert_eq!(runs[2].0, configured);
    assert_eq!(runs[2].1, ["queue", "--thread", THREAD, "--message=hello"]);
}

/// Simulate an idle task being stopped during the capability probe.
struct StopOnProbe(Arc<FakeProcesses>);

impl CodexRunner for StopOnProbe {
    fn run(&self, _: &Path, arguments: &[String], _: Duration) -> RunOutcome {
        assert_eq!(arguments, ["queue", "--help"]);
        self.0.remove(600);
        RunOutcome::Exited {
            code: 0,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
    fn proxy(&self, _: &Path) -> std::io::Result<Box<dyn ProxyStream>> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

#[test]
fn a_writer_lost_during_the_probe_never_receives_the_message() {
    let home = tempfile::tempdir().unwrap();
    let table = Arc::new(trusted_table());
    table.insert(
        500,
        FakeProcess {
            executable: Some(processes::openidea_app()),
            ..process(1, 5)
        },
    );
    let binary = if cfg!(target_os = "macos") {
        PathBuf::from("/Applications/OpenIDEA.app/Contents/Resources/codex")
    } else {
        codex()
    };
    table.trust(&binary);
    table.insert(
        600,
        FakeProcess {
            parent: 500,
            executable: Some(binary),
            open_files: vec![writer(home.path(), THREAD)],
            ..codex_process(10, &["codex", "app-server"])
        },
    );
    let routes = SystemCodexRoutes::with_runner(
        config(home.path()),
        table.clone(),
        UID,
        Arc::new(StopOnProbe(table)),
    );
    assert!(matches!(
        routes.queue_send(THREAD, "hello"),
        Err(QueueError::Failed(_))
    ));
}
