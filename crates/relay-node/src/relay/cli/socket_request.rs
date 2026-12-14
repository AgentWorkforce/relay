//! `socket-request`: the probe's own client for this core's session
//! socket, limited to the routes sessions use.

use super::{socket_exchange, socket_request_timeout};
use crate::relay::daemon::SafeError;
use anyhow::Result;
use std::io::Read;
use std::path::Path;

/// A small socket client for session-scoped requests, for people and
/// debugging. Apple's /usr/bin/curl does not expose CODEX_THREAD_ID to
/// KERN_PROCARGS2; this executable does, so the core can identify its
/// calling thread. No sandbox or permission rule allows it: it can reach
/// setting, setup and registration routes, so the hints a session is handed
/// name the self-limiting commands in `session_cli` instead. On
/// Windows the session socket is a named pipe, which curl cannot open, so
/// this is the only client there: it also carries the agent-led setup
/// routes ("The relay-send socket" in `docs/relay-core.md`) that a script drives with curl over
/// the Unix socket elsewhere.
pub(super) fn socket_request_allowed(method: &str, path: &str) -> bool {
    if path.bytes().any(|byte| byte <= b' ' || byte == 0x7f) {
        return false;
    }
    match method {
        "POST" => {
            path == "/send"
                || path.starts_with("/send?")
                || path.starts_with("/attachments/fetch?file_id=")
                || path.starts_with("/delegation/redeem?approval=")
                || path.starts_with("/delegation/withdraw?approval=")
                || path == "/connect/send"
                || path.starts_with("/connect/send?")
                || path.starts_with("/channels/subscribe?channel=")
                || path.starts_with("/channels?channel=")
                || matches!(
                    path,
                    "/channels"
                        | "/register"
                        | "/connect/leave"
                        | "/integrations/subscribe"
                        | "/setup/sign-in"
                        | "/setup/sharing"
                        | "/setup/auto-activate"
                        | "/setup/direct-delivery"
                        | "/webhooks"
                )
        }
        "GET" => {
            path.starts_with("/messages?ref=")
                || path
                    .strip_prefix("/messages?sent_message_id=")
                    .is_some_and(crate::relay::delivery::policy::is_plain_id)
                || matches!(
                    path,
                    "/agents" | "/setup/status" | "/whoami" | "/connect/status" | "/settings"
                )
        }
        "PATCH" => path == "/settings",
        "DELETE" => {
            path.starts_with("/channels/subscribe?channel=")
                || matches!(path, "/register" | "/integrations/subscribe" | "/webhooks")
        }
        _ => false,
    }
}

/// The route `--path` names, undoing what a shell did to it on the way in.
///
/// Git Bash (MSYS2) rewrites an argument that looks like a POSIX path before
/// it starts a native Windows program, so `--path /register` arrives as
/// `C:/Program Files/Git/register` unless the caller set
/// `MSYS_NO_PATHCONV=1`. An absolute Windows path whose leading directories
/// are an MSYS installation (it holds `usr/bin/msys-2.0.dll`) is taken back
/// to the route after that root; any other Windows path is left alone and
/// refused. A route given without its leading slash (`register`,
/// `setup/status`), the form hints use because no shell rewrites it, gains
/// one.
pub(super) fn normalize_route(path: &str) -> String {
    normalize_route_with(path, is_msys_root)
}

fn is_msys_root(directory: &str) -> bool {
    Path::new(directory)
        .join("usr")
        .join("bin")
        .join("msys-2.0.dll")
        .is_file()
}

fn normalize_route_with(path: &str, is_msys_root: impl Fn(&str) -> bool) -> String {
    if path.starts_with('/') {
        return path.to_owned();
    }
    let bytes = path.as_bytes();
    let windows_absolute = bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\');
    if windows_absolute {
        // Only the part before any query is a file path; a query value may
        // hold slashes of its own.
        let (file_part, query) = match path.find('?') {
            Some(at) => path.split_at(at),
            None => (path, ""),
        };
        let separators: Vec<usize> = file_part
            .match_indices(['/', '\\'])
            .map(|(at, _)| at)
            .collect();
        for &at in &separators {
            // `C:/` itself is never an MSYS root worth undoing.
            if at < 3 {
                continue;
            }
            if is_msys_root(&file_part[..at]) {
                let route = file_part[at..].replace('\\', "/");
                return format!("{route}{query}");
            }
        }
        return path.to_owned();
    }
    if bytes.first().is_some_and(u8::is_ascii_alphanumeric) {
        return format!("/{path}");
    }
    path.to_owned()
}

/// `socket-request`: `body` is the request body (`--body`); without
/// it a POST, DELETE or PATCH reads its body from standard input.
pub fn socket_request(socket: &Path, method: &str, path: &str, body: Option<&str>) -> Result<()> {
    let path = &normalize_route(path);
    if !socket_request_allowed(method, path) {
        return Err(SafeError("Unsupported relay socket request.".into()).into());
    }
    let sends_body = matches!(method, "POST" | "DELETE" | "PATCH");
    let body = match body {
        Some(_) if !sends_body => {
            return Err(SafeError(format!("A {method} request takes no --body.")).into());
        }
        Some(body) => body.as_bytes().to_vec(),
        None => {
            let mut body = Vec::new();
            if sends_body {
                std::io::stdin().read_to_end(&mut body)?;
            }
            body
        }
    };
    socket_exchange(socket, method, path, &body, socket_request_timeout(path))
}

#[cfg(test)]
mod tests {
    use super::{is_msys_root, normalize_route, normalize_route_with, socket_request_allowed};

    const GIT: &str = "C:/Program Files/Git";

    fn under_git(directory: &str) -> bool {
        // `Path` takes either separator on Windows; so does this stand-in.
        directory.replace('\\', "/") == GIT
    }

    #[test]
    fn a_route_with_its_slash_is_unchanged() {
        for path in ["/register", "/whoami", "/messages?ref=a/b", "/send?to=ada"] {
            assert_eq!(normalize_route_with(path, under_git), path);
        }
    }

    #[test]
    fn git_bash_rewritten_routes_are_taken_back() {
        for (given, route) in [
            ("C:/Program Files/Git/register", "/register"),
            ("C:/Program Files/Git/whoami", "/whoami"),
            ("C:/Program Files/Git/setup/status", "/setup/status"),
            ("C:\\Program Files\\Git\\setup\\sharing", "/setup/sharing"),
            (
                "C:/Program Files/Git/messages?ref=a/b:c",
                "/messages?ref=a/b:c",
            ),
            (
                "C:/Program Files/Git/channels/subscribe?channel=x",
                "/channels/subscribe?channel=x",
            ),
        ] {
            assert_eq!(normalize_route_with(given, under_git), route, "{given}");
        }
        assert!(socket_request_allowed(
            "POST",
            &normalize_route_with("C:/Program Files/Git/register", under_git)
        ));
    }

    #[test]
    fn other_windows_paths_stay_refused() {
        for path in [
            "C:/Windows/register",
            "C:/register",
            "D:/Program Files/Git/register",
            "C:/Program Files/Gitx/register",
        ] {
            let normalized = normalize_route_with(path, under_git);
            assert_eq!(normalized, path);
            assert!(!socket_request_allowed("POST", &normalized), "{path}");
        }
    }

    #[test]
    fn a_route_without_its_slash_gains_one() {
        for (given, route) in [
            ("register", "/register"),
            ("setup/status", "/setup/status"),
            ("messages?ref=abc", "/messages?ref=abc"),
        ] {
            assert_eq!(normalize_route_with(given, under_git), route);
        }
        assert!(socket_request_allowed("POST", &normalize_route("register")));
        // Nothing else is invented: empty, relative-dot and odd paths are
        // passed through for the allow list to refuse.
        for path in ["", "./register", "../register", "?x"] {
            assert_eq!(normalize_route_with(path, under_git), path);
            assert!(!socket_request_allowed("POST", path));
        }
    }

    #[test]
    fn an_msys_root_is_found_by_its_runtime() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("usr").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("msys-2.0.dll"), b"").unwrap();
        let root_text = root.path().to_str().unwrap().replace('\\', "/");
        let other = tempfile::tempdir().unwrap();
        let other_text = other.path().to_str().unwrap().replace('\\', "/");
        // The installation check itself is a plain file lookup, so it is
        // asserted on every platform.
        assert!(is_msys_root(&root_text), "{root_text}");
        assert!(!is_msys_root(&other_text), "{other_text}");
        // Git Bash rewrites into a drive-letter path, which only Windows has.
        if cfg!(windows) {
            assert_eq!(
                normalize_route(&format!("{root_text}/register")),
                "/register"
            );
            let unrewritten = format!("{other_text}/register");
            assert_eq!(normalize_route(&unrewritten), unrewritten);
        }
    }
}
