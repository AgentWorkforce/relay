//! HTTP/1.1 transport over loopback TCP and plugin Unix sockets, plus response
//! parsing and non-blocking connect error classification.

use super::types::{HttpResponse, HttpTransport, MAX_BODY};
use std::io::Read;
#[cfg(unix)]
use std::io::Write;
use std::path::Path;
use std::time::Duration;

pub struct SystemHttp;

impl HttpTransport for SystemHttp {
    fn request(
        &self,
        method: &str,
        url: &str,
        authorization: &str,
        directory: &Path,
        body: Option<&[u8]>,
        timeout: Duration,
    ) -> Option<HttpResponse> {
        if let Some(rest) = url.strip_prefix("unix:") {
            return unix_request(method, rest, body, timeout);
        }
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .try_proxy_from_env(false)
            .timeout(timeout)
            .timeout_connect(timeout)
            .timeout_read(timeout)
            .timeout_write(timeout)
            .build();
        let request = agent
            .request(method, url)
            .set("Authorization", authorization)
            .set("Accept", "application/json")
            .set("X-OpenCode-Directory", &directory.to_string_lossy());
        let result = match body {
            Some(body) => request
                .set("Content-Type", "application/json")
                .send_bytes(body),
            None => request.call(),
        };
        let response = match result {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(_)) => return None,
        };
        let status = response.status();
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take((MAX_BODY + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() <= MAX_BODY).then_some(HttpResponse {
            status,
            body: bytes,
        })
    }
}

#[cfg(unix)]
pub(super) enum ConnectAction {
    Connected,
    Retry,
    Poll,
}

#[cfg(unix)]
pub(super) fn classify_connect_error(
    error: std::io::Error,
    remaining: Duration,
) -> std::io::Result<ConnectAction> {
    if remaining.is_zero() {
        return Err(std::io::Error::from(std::io::ErrorKind::TimedOut));
    }
    match error.raw_os_error() {
        // Linux refuses at once while the backlog is full: try again.
        Some(libc::EAGAIN) => {
            std::thread::sleep(remaining.min(Duration::from_millis(20)));
            Ok(ConnectAction::Retry)
        }
        // macOS (and Linux in some cases) connects in the background.
        Some(libc::EINPROGRESS) | Some(libc::EALREADY) => Ok(ConnectAction::Poll),
        Some(libc::EISCONN) => Ok(ConnectAction::Connected),
        Some(libc::EINTR) => Ok(ConnectAction::Retry),
        _ => Err(error),
    }
}

#[cfg(unix)]
pub(super) enum PollOutcome {
    Ready,
    Retry,
}

#[cfg(unix)]
pub(super) fn classify_poll_result(
    ready: libc::c_int,
    left: Duration,
) -> std::io::Result<PollOutcome> {
    if ready > 0 {
        return Ok(PollOutcome::Ready);
    }
    if ready < 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
        && !left.is_zero()
    {
        return Ok(PollOutcome::Retry);
    }
    Err(std::io::Error::from(std::io::ErrorKind::TimedOut))
}

#[cfg(unix)]
pub(super) fn check_socket_error(read: libc::c_int, pending: libc::c_int) -> std::io::Result<()> {
    if read != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if pending != 0 {
        return Err(std::io::Error::from_raw_os_error(pending));
    }
    Ok(())
}

/// One HTTP/1.1 request over a plugin socket, `rest` being
/// `<socket path><request path>`. The connection is refused unless the
/// kernel reports its peer as this user and the pid the socket is named
/// for, so a socket another process bound in its place answers nothing.
#[cfg(unix)]
fn unix_request(
    method: &str,
    rest: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Option<HttpResponse> {
    let split = rest.rfind(".sock/")? + ".sock".len();
    let (socket, path) = rest.split_at(split);
    let pid = Path::new(socket)
        .file_stem()?
        .to_str()?
        .parse::<i32>()
        .ok()?;
    if !path.starts_with('/') || path.bytes().any(|byte| byte <= b' ' || byte == 0x7f) {
        return None;
    }
    let mut stream = super::connect_unix(Path::new(socket), timeout).ok()?;
    let peer = crate::relay::peer::peer_credentials(&stream).ok()?;
    if peer.uid != crate::relay::peer::current_uid() || peer.pid != Some(pid) {
        return None;
    }
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    let body = body.unwrap_or_default();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if !body.is_empty() {
        head.push_str("Content-Type: application/json\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).ok()?;
    stream.write_all(body).ok()?;
    let mut raw = Vec::new();
    stream
        .take((MAX_BODY + 65_536) as u64)
        .read_to_end(&mut raw)
        .ok()?;
    parse_http_response(&raw)
}

/// No plugin socket answers on Windows, where OpenCode's plugin route is
/// not available.
#[cfg(windows)]
fn unix_request(
    _method: &str,
    _rest: &str,
    _body: Option<&[u8]>,
    _timeout: Duration,
) -> Option<HttpResponse> {
    None
}

#[cfg_attr(windows, allow(dead_code))]
fn parse_http_headers(head: &str) -> Option<(u16, Option<usize>, bool)> {
    let mut lines = head.split("\r\n");
    let mut status_line = lines.next()?.splitn(3, ' ');
    if !status_line.next()?.starts_with("HTTP/1.") {
        return None;
    }
    let status = status_line.next()?.parse::<u16>().ok()?;
    let mut length = None;
    let mut chunked = false;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.parse::<usize>().ok()?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.eq_ignore_ascii_case("chunked");
        }
    }
    Some((status, length, chunked))
}

#[cfg_attr(windows, allow(dead_code))]
fn decode_chunked_body(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = rest.windows(2).position(|window| window == b"\r\n")?;
        let size_text = std::str::from_utf8(&rest[..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        let next = size.checked_add(2)?;
        if body.len().saturating_add(size) > MAX_BODY
            || rest.len() < next
            || &rest[size..next] != b"\r\n"
        {
            return None;
        }
        body.extend_from_slice(&rest[..size]);
        rest = &rest[next..];
    }
    Some(body)
}

/// A complete HTTP/1.1 response: a status line, headers, and a body framed
/// by `Content-Length`, chunked encoding, or the connection's close.
#[cfg_attr(windows, allow(dead_code))]
pub(super) fn parse_http_response(raw: &[u8]) -> Option<HttpResponse> {
    let end = raw.windows(4).position(|window| window == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..end]).ok()?;
    let (status, length, chunked) = parse_http_headers(head)?;
    let rest = &raw[end + 4..];
    let body = if chunked {
        decode_chunked_body(rest)?
    } else if let Some(length) = length {
        rest.get(..length)?.to_vec()
    } else {
        rest.to_vec()
    };
    (body.len() <= MAX_BODY).then_some(HttpResponse { status, body })
}
