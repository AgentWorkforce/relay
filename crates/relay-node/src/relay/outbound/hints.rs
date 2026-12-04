//! The commands an injected message hands a session for replying, finding
//! peers and fetching attachments over this core's session socket: the
//! probe's own client where curl cannot serve (`super::probe_client`) or
//! Agent Relay's rules allow it (`super::prefers_probe_client`), else curl.

use super::{fetch, prefers_probe_client, probe_client};
use crate::relay::session_cli::{Recipient, SessionCommand};
use crate::relay::store::SessionKind;
use std::path::Path;

/// The line an injected message carries so the session can answer beneath
/// it, and find other participants. The recipient comes from the sender,
/// so it is percent-encoded and every argument shell-quoted: a name cannot
/// break out of the suggested command.
pub fn reply_hint(
    socket: &Path,
    to: Option<&str>,
    address: Option<&str>,
    reply_to: &str,
    kind: SessionKind,
    needs_probe: bool,
) -> Option<String> {
    reply_hint_with_token(socket, to, address, reply_to, kind, needs_probe, None)
}

/// [`reply_hint`] whose send command also carries the session's send token
/// (`relay::session_tokens`), when one is given: only this session's own
/// turns are handed it.
pub fn reply_hint_with_token(
    socket: &Path,
    to: Option<&str>,
    address: Option<&str>,
    reply_to: &str,
    kind: SessionKind,
    needs_probe: bool,
    session_token: Option<&str>,
) -> Option<String> {
    let session_token =
        session_token.filter(|token| crate::relay::session_tokens::well_formed(token));
    let (key, recipient) = match (to, address) {
        (Some(to), None) => ("to", to),
        (None, Some(address)) => ("address", address),
        _ => return None,
    };
    if reply_to.is_empty() {
        return None;
    }
    let path = socket.to_str()?;
    let mut request_path = format!(
        "/send?{key}={}&reply_to={}",
        query_encode(recipient),
        query_encode(reply_to)
    );
    if let Some(token) = session_token {
        request_path.push_str(&format!("&{}={token}", crate::relay::session_tokens::QUERY));
    }
    if probe_client(needs_probe) || prefers_probe_client(kind) {
        let probe = (|| {
            let recipient = match key {
                "to" => Recipient::To(recipient.to_string()),
                _ => Recipient::Address(recipient.to_string()),
            };
            let reply = SessionCommand::Send {
                recipient,
                reply_to: Some(reply_to.to_string()),
                thread: None,
                owner_approval: None,
                session_token: session_token.map(str::to_string),
            };
            let send = probe_session_command(socket, &reply, Some("your reply"))?;
            let agents = probe_session_command(socket, &SessionCommand::Agents, None)?;
            Some(format!("[reply: {send}]\n[agents: {agents}]\n[protected sending: add --idempotency-key <stable-key> to send; for this shell example use only ASCII letters, digits, '.', '_' and '-' in the key; other valid keys need shell quoting instead of textual substitution; choose the key once and reuse it with the exact recipient, parent and text on every retry.]"))
        })();
        // Only where curl cannot reach the socket is there no fallback.
        if probe.is_some() || probe_client(needs_probe) {
            return probe;
        }
    }
    let url = format!("http://relay{request_path}");
    let send = [
        "curl",
        "-s",
        "--unix-socket",
        path,
        &url,
        "--data-raw",
        "your reply",
    ];
    let agents = ["curl", "-s", "--unix-socket", path, "http://relay/agents"];
    // Put the caller-owned placeholder inside the command before the
    // Codex eval wrapper quotes it. Appending a header to eval reparses it.
    let keyed_send = [
        "curl",
        "-s",
        "--unix-socket",
        path,
        &url,
        "--header",
        "Idempotency-Key: <stable-key>",
        "--data-raw",
        "your reply",
    ];
    Some(format!(
        "[reply: {}]\n[agents: {}]\n[protected sending: choose the key once and reuse it with the exact recipient, parent and text on every retry. For this shell example use only ASCII letters, digits, '.', '_' and '-' in the key; other valid keys need shell quoting instead of textual substitution. Replace only the <stable-key> placeholder in the Idempotency-Key header; keep the socket path unchanged. This is a conditional example before use: {}]",
        curl_hint(&send, kind),
        curl_hint(&agents, kind),
        curl_hint(&keyed_send, kind)
    ))
}

/// The command a session runs to fetch an attachment it could not get in
/// time, through `POST /attachments/fetch` on the session socket. Built like
/// [`reply_hint`]: the probe on macOS where Apple's curl hides the session's
/// environment, curl elsewhere; the id was checked to be a plain token.
pub fn fetch_hint(
    socket: &Path,
    file_id: &str,
    kind: SessionKind,
    needs_probe: bool,
) -> Option<String> {
    let path = socket.to_str()?;
    let request_path = format!("/attachments/fetch?file_id={}", query_encode(file_id));
    if probe_client(needs_probe) || prefers_probe_client(kind) {
        let fetch = SessionCommand::FetchAttachment {
            file_id: file_id.to_string(),
        };
        let probe = probe_session_command(socket, &fetch, None);
        if probe.is_some() || probe_client(needs_probe) {
            return probe;
        }
    }
    let url = format!("http://relay{request_path}");
    Some(curl_hint(
        &["curl", "-s", "-X", "POST", "--unix-socket", path, &url],
        kind,
    ))
}

pub(crate) fn curl_hint(parts: &[&str], kind: SessionKind) -> String {
    let preserve_shell = cfg!(target_os = "linux") && kind == SessionKind::Codex;
    let quote: fn(&str) -> String = if preserve_shell {
        quote_eval_word
    } else {
        shell_quote
    };
    let command = parts
        .iter()
        .map(|part| quote(part))
        .collect::<Vec<_>>()
        .join(" ");
    if preserve_shell {
        // Bash and zsh can exec the final curl after running earlier commands.
        // The eval builtin keeps that shell and its full script visible to
        // the shared Codex witness. It runs one generated command whose
        // arguments are already quoted, with curl's stdin, stdout and status.
        return format!("eval {}", quote(&command));
    }
    command
}

fn quote_eval_word(value: &str) -> String {
    // Fish also escapes backslashes inside single quotes. Put them outside
    // quoted segments so both shell parses preserve every literal backslash.
    value
        .split('\\')
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(r"\\")
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn linux_codex_curl_hints_keep_stdio_status_and_argument_quoting() {
    use std::process::Command;

    let argument = r"literal 'quote', \\ and $(printf surprise)";
    let hint = curl_hint(&["curl", argument], SessionKind::Codex);
    let script = format!(
        "curl() {{ printf '%s\\n' \"$1\"; cat; return 7; }}\n{hint} <<'BODY'\nreply from stdin\nBODY\n"
    );
    let output = Command::new("sh").args(["-c", &script]).output().unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{argument}\nreply from stdin\n")
    );
    assert_eq!(output.status.code(), Some(7));
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn linux_codex_curl_hint_keeps_bash_script_after_command_substitution() {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let curl = dir.path().join("curl");
    fs::write(
        &curl,
        r#"#!/usr/bin/env bash
readarray -d '' -t parent_argv < "/proc/$PPID/cmdline"
printf '%s\0' "${parent_argv[-1]}" "$@"
exit 7
"#,
    )
    .unwrap();
    fs::set_permissions(&curl, Permissions::from_mode(0o700)).unwrap();
    let body = "patch line one\npatch line two";
    let hint = curl_hint(
        &[curl.to_str().unwrap(), "--data-binary", body],
        SessionKind::Codex,
    );
    let script =
        format!("prepared=$(printf '%s' ready)\n[[ $prepared == ready ]] || exit 3\n{hint}");
    let output = Command::new("bash")
        .args(["--noprofile", "--norc", "-c", &script])
        .env_remove("BASH_ENV")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{script}\0--data-binary\0{body}\0")
    );
    assert_eq!(output.status.code(), Some(7));
}

/// `command` through the current probe executable, as a hint names it: one
/// of the self-limiting session commands (`session_cli`) that Codex's
/// sandbox rules and Claude Code's permission rules allow.
pub(crate) fn probe_session_command(
    socket: &Path,
    command: &SessionCommand,
    body: Option<&str>,
) -> Option<String> {
    command.command_line(&fetch::probe_executable()?, socket, body)
}

/// `socket-request` through the current probe executable, whose
/// environment remains inspectable on macOS when Apple's system curl does
/// not expose CODEX_THREAD_ID or AGENT_RELAY_OPENCODE_SESSION. For a route
/// no session command serves (`/register`, `/whoami`, a channel
/// subscription); no rule allows it, so it asks.
pub(crate) fn probe_socket_command(socket: &Path, method: &str, path: &str) -> Option<String> {
    probe_command(socket, method, path, None)
}

/// [`probe_socket_command`] with its request body as `--body`.
pub(crate) fn probe_socket_command_with_body(
    socket: &Path,
    method: &str,
    path: &str,
    body: &str,
) -> Option<String> {
    probe_command(socket, method, path, Some(body))
}

fn probe_command(socket: &Path, method: &str, path: &str, body: Option<&str>) -> Option<String> {
    probe_command_for(&fetch::probe_executable()?, socket, method, path, body)
}

/// [`probe_command`] through `executable`.
pub(crate) fn probe_command_for(
    executable: &Path,
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Option<String> {
    let mut parts = vec![
        executable.to_str()?,
        "socket-request",
        "--socket",
        socket.to_str()?,
        "--method",
        method,
        "--path",
        path,
    ];
    if let Some(body) = body {
        parts.extend(["--body", body]);
    }
    Some(
        parts
            .iter()
            .map(|part| shell_quote(part))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

pub(crate) fn query_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~@".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

pub fn shell_quote(value: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "%+,-./:=@_".contains(c);
    if !value.is_empty() && value.chars().all(safe) {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod keyed_eval_tests {
    use super::*;
    #[test]
    fn a_keyed_curl_example_keeps_its_header_one_argument_inside_the_codex_eval() {
        let hint = reply_hint(
            Path::new("/public fixture/relay.sock"),
            Some("alice"),
            None,
            "42",
            SessionKind::Codex,
            false,
        )
        .unwrap();
        let lines: Vec<_> = hint.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(
            !lines[0].contains("Idempotency-Key"),
            "ordinary command remains keyless"
        );
        let command = lines[2]
            .split_once("conditional example before use: ")
            .unwrap()
            .1
            .strip_suffix(']')
            .unwrap();
        assert!(
            command.starts_with("eval "),
            "exercise the actual Linux Codex wrapper"
        );
        assert!(command.contains("<stable-key>"));
        assert!(lines[2].contains("only ASCII letters, digits, '.', '_' and '-' in the key"));
        assert!(lines[2]
            .contains("other valid keys need shell quoting instead of textual substitution"));
        // The API still accepts apostrophes; only the literal shell example
        // has a substitution subset. Do not narrow the wire key contract.
        assert!(crate::relay::op_sender::bounded("reply'42", "idempotency key").is_ok());
        // The fixture supplies its stable example key. curl is a local
        // shell function: this executes the real eval quoting, never HTTP.
        for (key, body) in [
            ("reply-42", "your reply"),
            ("Reply_42.v1", "@/not-a-reply-file"),
            ("AZaz09._-", "@literal-reply"),
        ] {
            assert!(crate::relay::op_sender::bounded(key, "idempotency key").is_ok());
            let script = format!(
                "curl() {{ printf '%s\\0' \"$@\"; }}; {}",
                command
                    .replace("<stable-key>", key)
                    .replace("your reply", body)
            );
            struct Owned(Option<std::process::Child>);
            impl Drop for Owned {
                fn drop(&mut self) {
                    if let Some(c) = self.0.as_mut() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
            }
            let mut owned = Owned(Some(
                std::process::Command::new("bash")
                    .args(["--noprofile", "--norc", "-c", &script])
                    .env_remove("BASH_ENV")
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .unwrap(),
            ));
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if owned.0.as_mut().unwrap().try_wait().unwrap().is_some() {
                    break;
                }
                assert!(
                    std::time::Instant::now() < end,
                    "owned quoting child deadline"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let output = owned.0.take().unwrap().wait_with_output().unwrap();
            assert!(output.status.success());
            let text = String::from_utf8(output.stdout).unwrap();
            let args: Vec<_> = text.split('\0').filter(|s| !s.is_empty()).collect();
            assert_eq!(
                args,
                vec![
                    "-s",
                    "--unix-socket",
                    "/public fixture/relay.sock",
                    "http://relay/send?to=alice&reply_to=42",
                    "--header",
                    &format!("Idempotency-Key: {key}"),
                    "--data-raw",
                    body
                ]
            );
        }
    }
}
