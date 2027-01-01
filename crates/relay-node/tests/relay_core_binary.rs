//! The shipped `serve` binary. It lives in its own test process: the
//! children it spawns briefly inherit every descriptor across fork, which
//! would hold another test's instance lock.

use serde_json::Value;
use std::process::{Command, Stdio};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

/// Whether the daemon listens: its socket file on Unix; on Windows, where
/// no file stands for the pipe, whether the pipe answers.
fn listening(socket: &std::path::Path) -> bool {
    if cfg!(windows) {
        agent_relay_node::relay::transport::is_served(socket)
    } else {
        socket.exists()
    }
}

/// What a cleared environment still needs: Windows loads its system
/// libraries through SystemRoot and the MSYS2 runtime DLLs through PATH.
fn keep_system_environment(command: &mut Command) {
    if cfg!(windows) {
        for key in ["SystemRoot", "SystemDrive", "TEMP", "TMP", "PATH"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
    }
}

/// The shipped binary: `serve` refuses a second instance, answers
/// `call`, and stops when its hosting app closes stdin. The
/// environment is cleared so no real workspace key or Relaycast is reached.
#[test]
fn the_binary_serves_answers_calls_and_stops_with_its_host() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("core.sock");
    let mut startup_env = std::collections::BTreeMap::<String, String>::new();
    startup_env.insert(
        "XDG_CONFIG_HOME".into(),
        temp.path().join("config").display().to_string(),
    );
    let command = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-relay-node"));
        command
            .env_clear()
            .env("HOME", temp.path())
            .env("PATH", "/usr/bin:/bin")
            .envs(&startup_env)
            .args(args);
        keep_system_environment(&mut command);
        command
    };
    let data_dir = temp.path().join("app-data");
    let serve_args = [
        "serve",
        "--socket",
        socket.to_str().unwrap(),
        "--app-data-dir",
        data_dir.to_str().unwrap(),
        "--exit-on-stdin-eof",
        "--headless",
    ];
    let mut daemon = command(&serve_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    while !listening(&socket) {
        if daemon.try_wait().unwrap().is_some() || std::time::Instant::now() >= deadline {
            let _ = daemon.kill();
            let output = daemon.wait_with_output().unwrap();
            panic!(
                "the daemon did not listen: {:?}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let second = command(&serve_args[..3]).output().unwrap();
    assert!(!second.status.success());
    assert_eq!(
        String::from_utf8_lossy(&second.stderr).trim(),
        "Agent Relay core is already running for this socket."
    );

    let call = command(&[
        "call",
        "status.get",
        "--socket",
        socket.to_str().unwrap(),
        "--json",
    ])
    .output()
    .unwrap();
    assert!(call.status.success(), "{call:?}");
    let answer: Value = serde_json::from_slice(&call.stdout).unwrap();
    assert_eq!(answer["bridge_version"], 1);
    assert_eq!(
        answer["result"]["daemon"]["version"],
        agent_relay_build_info::VERSION
    );
    assert_eq!(
        answer["result"]["daemon"]["build_revision"],
        agent_relay_build_info::BUILD_REVISION
    );
    assert_eq!(answer["result"]["workspace"]["state"], "missing");
    assert_eq!(answer["result"]["account"]["state"], "signed_out");

    // The uploader's methods come with an account plugin, which this binary
    // does not build in: it answers `method_not_found`.
    let preview = command(&[
        "call",
        "uploader.sessions.preview",
        "--socket",
        socket.to_str().unwrap(),
        "--json",
    ])
    .output()
    .unwrap();
    assert!(!preview.status.success(), "{preview:?}");
    assert!(
        String::from_utf8_lossy(&preview.stderr).contains("has no such method"),
        "{preview:?}"
    );

    drop(daemon.stdin.take());
    // The core gives in-flight delivery up to ten seconds to settle, then
    // shuts down its workers and runtime. Allow that full graceful shutdown.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = daemon.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = daemon.kill();
            panic!("the daemon did not stop when stdin closed");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());
    assert!(!socket.exists());

    let gone = command(&["call", "status.get", "--socket", socket.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!gone.status.success());
    assert!(String::from_utf8_lossy(&gone.stderr).contains("is not running"));
}

/// The headless service and the GUI start together: starting the service
/// preserves the person's GUI entry, then the isolated test core stops on
/// SIGTERM. Linux's XDG autostart and signals only.
#[cfg(unix)]
#[test]
fn the_headless_service_preserves_the_apps_login_entry_and_stops_on_sigterm() {
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("core.sock");
    let entry = temp.path().join("config/autostart/agent-relay.desktop");
    std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
    let owned = "[Desktop Entry]\nType=Application\nName=Agent Relay\n\
                 Exec=/usr/bin/agent-relay --background\nIcon=agent-relay\n";
    let foreign = "[Desktop Entry]\nType=Application\nName=Agent Relay\n\
                   Exec=/opt/mine --background\nIcon=agent-relay\n";
    for text in [owned, foreign] {
        std::fs::write(&entry, text).unwrap();
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_agent-relay-node"))
            .env_clear()
            .env("HOME", temp.path())
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("XDG_RUNTIME_DIR", temp.path().join("run"))
            .args([
                "serve",
                "--headless",
                "--socket",
                socket.to_str().unwrap(),
                "--app-data-dir",
                temp.path().join("app-data").to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + WAIT;
        while !listening(&socket) {
            assert!(std::time::Instant::now() < deadline, "the daemon listens");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read_to_string(&entry).unwrap(), text);
        unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) };
        // Match the stdin-close test: settling delivery can take ten seconds,
        // followed by worker and runtime shutdown.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = daemon.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() > deadline {
                let _ = daemon.kill();
                panic!("the daemon did not stop on SIGTERM");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success());
        assert!(!socket.exists());
    }
}

/// The library has no version of its own (`build_info`): the shipped binary
/// stamps this build's before anything reads it, so `--version` and the
/// running core's status both report the stamp.
#[test]
fn the_binary_reports_the_stamped_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-relay-node"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("agent-relay-node {}\n", agent_relay_build_info::VERSION)
    );
    assert_ne!(
        agent_relay_build_info::VERSION,
        agent_relay_node::build_info::UNSTAMPED.version
    );
}

#[test]
fn local_model_proxy_command_is_removed() {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-relay-node"))
        .args(["credential-proxy", "serve"])
        .env("RELAY_DESKTOP_CREDENTIAL_PROXY", "1")
        .env("ANTHROPIC_API_KEY", "test-key-must-not-be-consumed")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("unrecognized subcommand"), "{error}");
    assert!(!error.contains("test-key-must-not-be-consumed"));
}

/// `production-binaries` is what relay's release builds ask for, and those
/// must keep the CLI's workspace selection and armadillo's keys.
#[test]
fn the_released_core_has_relay_cli() {
    assert!(cfg!(feature = "relay-cli"));
    assert!(agent_relay_node::relay::workspace::is_workspace_key(
        "ar_ws_0123456789abcdef"
    ));
}

/// One native Copilot hook run through the `acme` profile build's alias,
/// in a home of its own.
#[cfg(unix)]
fn run_copilot_profile_hook(home: &std::path::Path, event: &str) -> std::process::Output {
    run_copilot_hook(home, "agent-relay-probe-acme", event)
}

/// One native Copilot hook run as `name`, which names its build.
#[cfg(unix)]
fn run_copilot_hook(home: &std::path::Path, name: &str, event: &str) -> std::process::Output {
    use std::io::Write;

    let alias = home.join(name);
    if std::fs::symlink_metadata(&alias).is_err() {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_agent-relay-node"), &alias).unwrap();
    }
    let input: &[u8] = if event == "before" {
        br#"{"sessionId":"fixture-chat","toolName":"agentrelay-list_relay_agents","toolArgs":{}}"#
    } else {
        br#"{"sessionId":"fixture-chat"}"#
    };
    let mut child = Command::new(alias)
        .args(["copilot-hook", "--event", event])
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

/// Agent Relay's own socket and pointer in `home`, to show a profile
/// build's hook never asks it.
#[cfg(unix)]
fn stock_listener(home: &std::path::Path) -> std::os::unix::net::UnixListener {
    let socket = home.join("stock.sock");
    let production = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    production.set_nonblocking(true).unwrap();
    let pointers = home.join(".agentworkforce/desktop");
    std::fs::create_dir_all(&pointers).unwrap();
    std::fs::write(
        pointers.join("relay-socket"),
        format!("{}\n", socket.display()),
    )
    .unwrap();
    production
}

const COPILOT_PROFILE_NOT_RUNNING: &str = "[Agent Relay] The Agent Relay app for this Copilot setup is not running, so this chat is not connected to Agent Relay. Open the app to connect this chat. (Build: acme)\n";

/// A profile build that is not running (no pointer and no socket of its
/// own): its hooks stay quiet and successful, never ask Agent Relay, and
/// say how to recover once, when the chat starts.
#[cfg(unix)]
#[test]
fn copilot_profile_that_is_not_running_reports_recovery_without_contacting_production() {
    let home = tempfile::tempdir().unwrap();
    let production = stock_listener(home.path());

    for (event, stderr) in [("start", COPILOT_PROFILE_NOT_RUNNING), ("before", "")] {
        let output = run_copilot_profile_hook(home.path(), event);
        assert_eq!(output.status.code(), Some(0), "{event}");
        assert_eq!(output.stdout, b"", "{event}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), stderr, "{event}");
    }
    assert_eq!(
        production.accept().err().map(|err| err.kind()),
        Some(std::io::ErrorKind::WouldBlock),
        "a profile that is not running must not contact production"
    );

    // Agent Relay's own hook stays silent when Agent Relay is not running.
    let home = tempfile::tempdir().unwrap();
    let output = run_copilot_hook(home.path(), "agent-relay-probe", "start");
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(output.stdout, b"");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

/// A profile build that is running without its pointer: its hook asks the
/// build's own default socket, and still never Agent Relay's.
#[cfg(unix)]
#[test]
fn copilot_profile_hook_without_a_pointer_asks_its_own_default_socket() {
    use agent_relay_node::relay::{app_store, outbound, peer};

    let home = tempfile::tempdir().unwrap();
    let production = stock_listener(home.path());
    let env = |key: &str| (key == "TMPDIR").then(|| home.path().display().to_string());
    let data = app_store::default_data_dir(&env, home.path())
        .parent()
        .unwrap()
        .join("com.agentrelay.desktop.acme");
    let socket = outbound::default_socket(&env, &data, peer::current_uid());
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let profile = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    profile.set_nonblocking(true).unwrap();
    // Hang up on the first caller, so the hook is released at once.
    let asked = std::thread::spawn(move || {
        let until = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < until {
            if profile.accept().is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    });

    let output = run_copilot_profile_hook(home.path(), "start");

    assert_eq!(output.status.code(), Some(0));
    assert!(
        asked.join().unwrap(),
        "the profile's own socket was not asked"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains(COPILOT_PROFILE_NOT_RUNNING.trim_end()),
        "{stderr}"
    );
    assert_eq!(
        production.accept().err().map(|err| err.kind()),
        Some(std::io::ErrorKind::WouldBlock),
        "a missing profile pointer must not contact production"
    );
}

/// Run through a profile build's alias link, with no `--socket`, a bare
/// session command asks that build's socket (named by the link's name,
/// which Linux's `current_exe` resolves away) and, with that build not
/// running, never another build's: the error names its pointer.
#[cfg(unix)]
#[test]
fn a_bare_session_command_run_through_a_profile_alias_asks_that_build() {
    let temp = tempfile::tempdir().unwrap();
    let bin = temp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let alias = bin.join("agent-relay-probe-acme");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_agent-relay-node"), &alias).unwrap();
    let pointers = temp.path().join(".agentworkforce/desktop");
    std::fs::create_dir_all(&pointers).unwrap();
    std::fs::write(pointers.join("relay-socket"), "/stock/relay.sock\n").unwrap();
    for program in [
        alias.clone(),
        std::path::PathBuf::from("agent-relay-probe-acme"),
    ] {
        let mut command = Command::new(&program);
        command
            .env_clear()
            .env("HOME", temp.path())
            .env("TMPDIR", temp.path())
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .arg("whoami");
        keep_system_environment(&mut command);
        let output = command.output().unwrap();
        assert!(!output.status.success(), "{program:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with(
                "the acme profile build of Agent Relay is not running: this probe belongs to it (run as agent-relay-probe-acme), and it has no session socket at "
            ),
            "{program:?}: {stderr}"
        );
        assert!(
            stderr.contains(&pointers.join("relay-socket.acme").display().to_string()),
            "{stderr}"
        );
        assert!(!stderr.contains("/stock/relay.sock"), "{stderr}");
    }
}

/// Antigravity's shell runs it before a person's own command (#2557). It adds
/// nothing to what that prints, also where settings stop other commands.
#[test]
fn presenting_an_antigravity_ticket_is_silent() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-relay-node"));
        command
            .env_clear()
            .env("HOME", home.path())
            .env("AGENT_RELAY_CF_ACCESS_CLIENT_ID", "only-half-a-token")
            .args(args);
        keep_system_environment(&mut command);
        command.output().unwrap()
    };
    let ticket = "--ticket=0123456789abcdef0123456789abcdef";
    let presented = run(&["antigravity-call", ticket]);
    assert!(presented.status.success());
    assert_eq!((presented.stdout, presented.stderr), (vec![], vec![]));
    assert!(!run(&["antigravity-hook", "--event", "call"])
        .status
        .success());
}
