//! Native regression for macOS command provenance: no shell simulation.

use crate::relay::outbound::shell_quote;
use crate::relay::process::{ProcessTable, SystemProcesses};
use crate::relay::session_cli::{Recipient, SessionCommand};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn bash_preserves_redirect_and_heredoc_proofs_without_changing_the_command() {
    let dir = tempfile::tempdir().unwrap();
    let probe = dir.path().join("probe");
    let exe = std::env::current_exe().unwrap();
    fs::write(&probe, format!(
        "#!/bin/sh\nprintf '%s\\0' \"$@\" > \"$AGENT_RELAY_TEST_SHELL_ARGS\"\nexec {} --exact relay::codex::app_server::transcript::shell_tests::capture_shell_parent --nocapture\n",
        shell_quote(exe.to_str().unwrap()),
    )).unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
    let body = "it's \"ready\"\n$HOME `touch unwanted` && false";
    let command = SessionCommand::Send {
        recipient: Recipient::To("lead".into()),
        reply_to: None,
        thread: None,
        owner_approval: None,
        session_token: None,
    }
    .command_line(&probe, &dir.path().join("socket with spaces"), Some(body))
    .unwrap();

    for shell in ["/bin/zsh", "/bin/bash"] {
        for flag in ["-c", "-lc"] {
            for status in [0, 7] {
                for heredoc in [false, true] {
                    let stdout = dir.path().join("stdout");
                    let script = if heredoc {
                        format!("{command} <<'BODY'\noriginal stdin\nBODY")
                    } else {
                        format!("{command} > {}", shell_quote(stdout.to_str().unwrap()))
                    };
                    let capture = dir.path().join("parent.json");
                    let args = dir.path().join("args");
                    let mut child = Command::new(shell)
                        .args([flag, &script])
                        .env("AGENT_RELAY_TEST_SHELL_PARENT", &capture)
                        .env("AGENT_RELAY_TEST_SHELL_ARGS", &args)
                        .env("AGENT_RELAY_TEST_SHELL_STATUS", status.to_string())
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .unwrap();
                    let mut stdin = child.stdin.take().unwrap();
                    if !heredoc {
                        stdin.write_all(b"original stdin\n").unwrap();
                    }
                    drop(stdin);
                    let output = child.wait_with_output().unwrap();
                    assert_eq!(
                        output.status.code(),
                        Some(status),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    let observed = if heredoc {
                        output.stdout
                    } else {
                        fs::read(&stdout).unwrap()
                    };
                    assert!(observed.ends_with(b"original stdin\n"));
                    let argv: Vec<String> =
                        serde_json::from_slice(&fs::read(&capture).unwrap()).unwrap();
                    // zsh's optimization may change between versions. Only
                    // the Bash remedy is required to retain this script.
                    let retained = argv.last() == Some(&script);
                    if shell == "/bin/bash" {
                        assert!(retained, "{shell} {flag}: {argv:?}");
                    }
                    assert_eq!(
                        super::script_runs(&script, &argv),
                        retained,
                        "{shell} {flag}: {argv:?}"
                    );
                    let announced = [shell, flag, &script].map(str::to_owned);
                    assert_eq!(
                        super::super::watch::runs_command(&announced, &argv),
                        retained
                    );
                    let args = fs::read(&args).unwrap();
                    assert!(args.split(|b| *b == 0).any(|arg| arg == body.as_bytes()));
                }
            }
        }
    }
}

#[test]
fn bash_plain_command_keeps_verifiable_argv_and_original_stdin() {
    for flag in ["-c", "-lc"] {
        let script = "/bin/cat";
        let mut child = Command::new("/bin/bash")
            .args([flag, script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let table = SystemProcesses::default();
        let argv = table.arguments(child.id() as i32);
        assert!(super::script_runs(script, &argv), "{flag}: {argv:?}");
        let announced = ["/bin/bash", flag, script].map(str::to_owned);
        assert!(super::super::watch::runs_command(&announced, &argv));
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"original stdin\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"original stdin\n");
    }
}

#[test]
fn capture_shell_parent() {
    let Some(capture) = std::env::var_os("AGENT_RELAY_TEST_SHELL_PARENT") else {
        return;
    };
    let table = SystemProcesses::default();
    let me = table.process(std::process::id() as i32).unwrap();
    fs::write(
        capture,
        serde_json::to_vec(&table.arguments(me.parent)).unwrap(),
    )
    .unwrap();
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap();
    std::io::stdout().write_all(&input).unwrap();
    std::io::stdout().flush().unwrap();
    std::process::exit(
        std::env::var("AGENT_RELAY_TEST_SHELL_STATUS")
            .unwrap()
            .parse()
            .unwrap(),
    );
}
