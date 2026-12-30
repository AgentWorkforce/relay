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
        let probe = probe_reply_hint(socket, to, address, reply_to, session_token);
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
        "--data-binary",
        "your reply",
    ];
    let agents = ["curl", "-s", "--unix-socket", path, "http://relay/agents"];
    Some(format!(
        "[reply: {}]\n[agents: {}]",
        curl_hint(&send, kind),
        curl_hint(&agents, kind)
    ))
}

/// A reply and roster hint using the typed session commands that Codex's
/// sandbox rules allow on this core's socket.
pub(crate) fn probe_reply_hint(
    socket: &Path,
    to: Option<&str>,
    address: Option<&str>,
    reply_to: &str,
    session_token: Option<&str>,
) -> Option<String> {
    let recipient = match (to, address) {
        (Some(to), None) => Recipient::To(to.to_string()),
        (None, Some(address)) => Recipient::Address(address.to_string()),
        _ => return None,
    };
    let reply = SessionCommand::Send {
        recipient,
        reply_to: Some(reply_to.to_string()),
        thread: None,
        owner_approval: None,
        session_token: session_token
            .filter(|token| crate::relay::session_tokens::well_formed(token))
            .map(str::to_string),
    };
    let send = probe_session_command(socket, &reply, Some("your reply"))?;
    let agents = probe_session_command(socket, &SessionCommand::Agents, None)?;
    Some(format!("[reply: {send}]\n[agents: {agents}]"))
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

/// Quotes `value` as one shell word. An apostrophe is written `'"'"'`
/// (close, a double-quoted apostrophe, reopen), never `'\''`: Codex's sandbox
/// rules match a command only when Codex can read every word literally, and
/// it cannot read the `\'` word, so a hint quoted that way ran inside the
/// sandbox, which refuses the session socket. The `'"'"'` form keeps every
/// other character, double quotes included, exactly as it is.
pub fn shell_quote(value: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "%+,-./:=@_".contains(c);
    if !value.is_empty() && value.chars().all(safe) {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

#[cfg(test)]
mod tests {
    use super::shell_quote;

    #[test]
    fn an_apostrophe_is_quoted_without_a_backslash() {
        assert_eq!(shell_quote("/tmp/relay.sock"), "/tmp/relay.sock");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(
            shell_quote("/Users/o'brien/run.sock"),
            r#"'/Users/o'"'"'brien/run.sock'"#
        );
        // Both quote kinds and shell specials survive unchanged.
        assert_eq!(
            shell_quote(r#"It's marked "ready" for $HOME `now`!"#),
            r#"'It'"'"'s marked "ready" for $HOME `now`!'"#
        );
        for (value, quoted) in [
            ("it's", r#"'it'"'"'s'"#),
            (r#"it's "x""#, r#"'it'"'"'s "x"'"#),
            ("a'b'c", r#"'a'"'"'b'"'"'c'"#),
            ("'", r#"''"'"''"#),
        ] {
            assert_eq!(shell_quote(value), quoted, "{value}");
        }
    }
}
