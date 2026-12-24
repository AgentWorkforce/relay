//! A Claude command hook can be shared by clients that use different
//! shells and clients that predate the `args` field. Both shells can launch
//! the Windows inbox PowerShell with a bare executable and a base64 word.
//! Encoding the script keeps the executable path and arguments out of the
//! outer shell's parser. The script runs the probe with native arguments.

use base64::{engine::general_purpose::STANDARD, Engine};

const COMMAND_PREFIX: &str = "powershell.exe -NoProfile -NonInteractive -EncodedCommand ";
const SCRIPT_PREFIX: &str = "# Agent Relay Claude hook: ";

pub(super) fn wrap(command: &str) -> Option<String> {
    let (program, args) = super::exec_form(command)?;
    let arguments = args
        .iter()
        .map(|arg| windows_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    // Redirecting stdout makes Process.Start explicitly pass through the
    // inherited stdin and stderr handles. Copy the probe's stdout as bytes
    // and preserve its exit code, including Claude's blocking code 2.
    let script = format!(
        "{SCRIPT_PREFIX}{}\n\
         $ErrorActionPreference = 'Stop'\n\
         $info = New-Object System.Diagnostics.ProcessStartInfo\n\
         $info.FileName = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}'))\n\
         $info.Arguments = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}'))\n\
         $info.UseShellExecute = $false\n\
         $info.RedirectStandardOutput = $true\n\
         $process = [System.Diagnostics.Process]::Start($info)\n\
         $process.StandardOutput.BaseStream.CopyTo([Console]::OpenStandardOutput())\n\
         $process.WaitForExit()\n\
         exit $process.ExitCode\n",
        STANDARD.encode(command),
        STANDARD.encode(program),
        STANDARD.encode(arguments),
    );
    Some(format!("{COMMAND_PREFIX}{}", encode_script(&script)))
}

fn encode_script(script: &str) -> String {
    STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

/// A native Windows argument. A run of backslashes before a quote or the
/// closing delimiter must be doubled so it stays part of the argument.
fn windows_arg(arg: &str) -> String {
    let mut quoted = String::from("\"");
    let mut backslashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        if ch == '"' {
            backslashes = backslashes * 2 + 1;
        }
        quoted.extend(std::iter::repeat_n('\\', backslashes));
        quoted.push(ch);
        backslashes = 0;
    }
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

/// Recover only a launcher we would generate, so a user's unrelated
/// PowerShell hook with a matching comment is left alone.
pub(super) fn unwrap(command: &str) -> Option<String> {
    let script = STANDARD
        .decode(command.strip_prefix(COMMAND_PREFIX)?)
        .ok()?;
    if script.len() % 2 != 0 {
        return None;
    }
    let words: Vec<_> = script
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    let script = String::from_utf16(&words).ok()?;
    let marker = script.lines().next()?.strip_prefix(SCRIPT_PREFIX)?;
    let original = String::from_utf8(STANDARD.decode(marker).ok()?).ok()?;
    (wrap(&original).as_deref() == Some(command)).then_some(original)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_hook_preserves_native_quoting_and_only_recognizes_its_own_launcher() {
        assert_eq!(windows_arg(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(windows_arg(r#"slash\"quote"#), r#""slash\\\"quote""#);
        assert_eq!(windows_arg(""), "\"\"");
        let command = "'C:\\A $B\\o'\"'\"'b\\probe.exe' claude-session-hook --dev";
        let launcher = wrap(command).unwrap();
        assert!(launcher
            .split_ascii_whitespace()
            .last()
            .unwrap()
            .chars()
            .all(|c| { c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=') }));
        assert_eq!(unwrap(&launcher).as_deref(), Some(command));

        let altered = format!(
            "{SCRIPT_PREFIX}{}\nWrite-Output 'my own hook'",
            STANDARD.encode(command)
        );
        assert!(unwrap(&format!("{COMMAND_PREFIX}{}", encode_script(&altered))).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn windows_hook_passes_the_probes_streams_through_both_shells() {
        use crate::relay::claude::{CommandRunner, RunOutcome, SystemRunner};
        use std::path::PathBuf;
        use std::time::Duration;

        // Relay's Claude hooks return decisions in JSON with exit code 0.
        let body = "[Console]::Out.Write([Console]::In.ReadToEnd()); \
                    [Console]::Error.Write('hook stderr'); exit 0";
        let probe = format!("{COMMAND_PREFIX}{}", encode_script(body));
        let launcher = wrap(&probe).unwrap();
        let mut shells = vec![(
            PathBuf::from("powershell.exe"),
            vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
            ],
        )];
        if let Some(bash) = std::env::var_os("RELAY_TEST_GIT_BASH") {
            shells.push((PathBuf::from(bash), vec!["-c".into()]));
        }
        let input = br#"{"hook_event_name":"SessionStart"}"#;
        for (shell, mut args) in shells {
            args.push(launcher.clone());
            let result = SystemRunner::default().run(&shell, &args, input, Duration::from_secs(20));
            let RunOutcome::Exited {
                code,
                stdout,
                stderr,
            } = result
            else {
                panic!("{}: {result:?}", shell.display());
            };
            assert_eq!(code, 0, "{}: {stderr:?}", shell.display());
            assert_eq!(
                String::from_utf8_lossy(&stdout).trim().as_bytes(),
                input,
                "{}",
                shell.display()
            );
            assert!(
                String::from_utf8_lossy(&stderr).contains("hook stderr"),
                "{}: {stderr:?}",
                shell.display()
            );
        }
    }
}
