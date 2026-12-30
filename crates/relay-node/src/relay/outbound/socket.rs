//! Socket file ownership, pointer files, HTTP/1.1 framing, and accept loop
//! for the relay-send socket.

use super::error::closed;
use super::http::{self, connection};
use super::{Outbound, OutboundError, Request, MAX_BODY_BYTES, MAX_HEADER_BYTES};
use crate::relay::peer::current_uid;
use crate::relay::transport::{self, CoreListener, CoreStream};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Reads one HTTP/1.1 request; `None` when the peer closed without one (a
/// liveness probe).
pub(super) async fn read_request(stream: &mut CoreStream) -> Result<Option<Request>, OutboundError> {
    let mut data = Vec::new();
    let Some(header_end) = read_request_head(stream, &mut data).await? else {
        return Ok(None);
    };
    let head = String::from_utf8_lossy(&data[..header_end - 4]).into_owned();
    let (method, target, headers) = parse_request_head(&head)?;
    let length = parse_content_length(&headers)?;
    let body = read_request_body(stream, &data[header_end..], length).await?;
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };
    Ok(Some(Request {
        method,
        path: path.to_string(),
        query: url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect(),
        headers,
        body,
    }))
}

async fn read_request_head(
    stream: &mut CoreStream,
    data: &mut Vec<u8>,
) -> Result<Option<usize>, OutboundError> {
    loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(Some(at + 4));
        }
        if data.len() > MAX_HEADER_BYTES {
            return Err(OutboundError::new(
                400,
                "bad_request",
                "HTTP headers are too large.",
            ));
        }
        let mut buffer = [0u8; 8192];
        let read = stream.read(&mut buffer).await.map_err(|_| closed())?;
        if read == 0 {
            return if data.is_empty() {
                Ok(None)
            } else {
                Err(closed())
            };
        }
        data.extend_from_slice(&buffer[..read]);
    }
}

fn parse_request_head(head: &str) -> Result<(String, &str, HashMap<String, String>), OutboundError> {
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let parts: Vec<&str> = first.split_whitespace().collect();
    let [method, target, version] = parts.as_slice() else {
        return Err(OutboundError::new(
            400,
            "bad_request",
            "Invalid HTTP request line.",
        ));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(OutboundError::new(
            400,
            "bad_request",
            "Invalid HTTP request line.",
        ));
    }
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_lowercase(), value.trim().to_string());
        }
    }
    if headers.contains_key("transfer-encoding") {
        return Err(OutboundError::new(
            400,
            "bad_request",
            "Chunked request bodies are not supported.",
        ));
    }
    Ok((method.to_uppercase(), target, headers))
}

fn parse_content_length(headers: &HashMap<String, String>) -> Result<usize, OutboundError> {
    let too_large = || {
        OutboundError::new(
            413,
            "too_large",
            format!("Send at most {MAX_BODY_BYTES} bytes."),
        )
    };
    let length = match headers.get("content-length") {
        None => 0,
        Some(raw) => raw.parse::<usize>().map_err(|_| too_large())?,
    };
    if length > MAX_BODY_BYTES {
        return Err(too_large());
    }
    Ok(length)
}

async fn read_request_body(
    stream: &mut CoreStream,
    initial: &[u8],
    length: usize,
) -> Result<Vec<u8>, OutboundError> {
    let mut body = initial.to_vec();
    while body.len() < length {
        let mut buffer = vec![0u8; (length - body.len()).min(8192)];
        let read = stream.read(&mut buffer).await.map_err(|_| closed())?;
        if read == 0 {
            return Err(closed());
        }
        body.extend_from_slice(&buffer[..read]);
    }
    body.truncate(length);
    Ok(body)
}

pub(super) async fn write_response(stream: &mut CoreStream, status: u16, payload: &Value) {
    write_response_after(stream, status, payload, None).await;
}

pub(super) async fn write_response_after(
    stream: &mut CoreStream,
    status: u16,
    payload: &Value,
    retry_after_secs: Option<u64>,
) {
    let response = http_response(status, payload, retry_after_secs);
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// One complete HTTP/1.1 response; `Retry-After` only when the failure
/// named one, so a caller backs off as long as the upstream asked.
pub(super) fn http_response(
    status: u16,
    payload: &Value,
    retry_after_secs: Option<u64>,
) -> String {
    let body = format!("{payload}\n");
    let retry_after = retry_after_secs
        .map(|secs| format!("Retry-After: {secs}\r\n"))
        .unwrap_or_default();
    format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\n{retry_after}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        http::reason(status),
        body.len()
    )
}

pub(super) async fn write_error(stream: &mut CoreStream, error: &OutboundError) {
    let payload = json!({"ok": false, "error": {"code": error.code, "message": error.message}});
    write_response_after(stream, error.status, &payload, error.retry_after_secs).await;
}

/// One file's identity, so cleanup removes only what this core created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Identity {
    device: u64,
    inode: u64,
}

impl Identity {
    #[cfg(unix)]
    pub(super) fn of(metadata: &fs::Metadata) -> Identity {
        Identity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    /// Windows' stable std has no file index: a file's creation and last
    /// write times tell a rewritten pointer (a new file, renamed into place)
    /// from the one this core wrote.
    #[cfg(windows)]
    pub(super) fn of(metadata: &fs::Metadata) -> Identity {
        use std::os::windows::fs::MetadataExt;
        Identity {
            device: metadata.creation_time(),
            inode: metadata.last_write_time(),
        }
    }

    /// A named pipe has no file; it goes when its last instance closes.
    #[cfg(windows)]
    pub(super) const PIPE: Identity = Identity {
        device: 0,
        inode: 0,
    };
}

/// This user's socket at `path`, if one is there; an error for anything
/// else, which is never deleted.
#[cfg(unix)]
pub(super) fn owned_socket(path: &Path) -> Result<Option<Identity>, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
        Ok(metadata) if !metadata.file_type().is_socket() => Err(format!(
            "Refusing to replace non-socket entry at {}.",
            path.display()
        )),
        Ok(metadata) if metadata.uid() != current_uid() => Err(format!(
            "Refusing to replace a socket not owned by this user at {}.",
            path.display()
        )),
        Ok(metadata) => Ok(Some(Identity::of(&metadata))),
    }
}

/// No file stands for a named pipe, so nothing is ever there to replace.
#[cfg(windows)]
pub(super) fn owned_socket(_path: &Path) -> Result<Option<Identity>, String> {
    Ok(None)
}

#[cfg(unix)]
pub(super) fn remove_socket(path: &Path, expected: Identity) -> bool {
    owned_socket(path) == Ok(Some(expected)) && fs::remove_file(path).is_ok()
}

#[cfg(windows)]
pub(super) fn remove_socket(_path: &Path, _expected: Identity) -> bool {
    true
}

pub(super) fn answers(path: &Path) -> bool {
    transport::is_served(path)
}

/// A directory only this user owns, made private.
#[cfg(unix)]
pub(super) fn private_directory(path: &Path) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|e| e.to_string())?;
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if metadata.file_type().is_symlink() {
        // A private runtime directory may be reached through a user-owned
        // link (for example when volatile state lives on tmpfs). Never
        // chmod through it, or accept a target another user can access.
        let target = fs::metadata(path).map_err(|e| e.to_string())?;
        if metadata.uid() == current_uid()
            && target.is_dir()
            && target.uid() == current_uid()
            && target.mode() & 0o077 == 0
        {
            return Ok(());
        }
        return Err(format!(
            "{} must link to a private directory this user owns.",
            path.display()
        ));
    }
    if !metadata.is_dir() || metadata.uid() != current_uid() {
        return Err(format!(
            "{} must be a directory this user owns.",
            path.display()
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())
}

/// A directory, created if missing. Windows has no mode bits to set: the
/// directory inherits the user profile's ACL, which is already private.
#[cfg(windows)]
pub(super) fn private_directory(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|e| e.to_string())?;
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !metadata.is_dir() {
        return Err(format!("{} must be a directory.", path.display()));
    }
    Ok(())
}

pub(super) fn write_pointer(pointer: &Path, socket: &Path) -> Result<Identity, String> {
    let directory = pointer.parent().ok_or("The pointer has no directory.")?;
    private_directory(directory)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".relay-socket.")
        .tempfile_in(directory)
        .map_err(|e| e.to_string())?;
    use std::io::Write;
    // Windows: the file inherits the user profile's private ACL.
    #[cfg(unix)]
    temporary
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;
    writeln!(temporary, "{}", socket.display()).map_err(|e| e.to_string())?;
    temporary.as_file().sync_all().map_err(|e| e.to_string())?;
    temporary.persist(pointer).map_err(|e| e.to_string())?;
    let metadata = fs::symlink_metadata(pointer).map_err(|e| e.to_string())?;
    Ok(Identity::of(&metadata))
}

/// Removes the pointer only while it is still the file this core wrote and
/// still names its socket: a newer core's pointer stays.
pub(super) fn remove_pointer(pointer: &Path, socket: &Path, expected: Identity) {
    let Ok(metadata) = fs::symlink_metadata(pointer) else {
        return;
    };
    let names_ours =
        fs::read_to_string(pointer).is_ok_and(|text| text.trim() == socket.display().to_string());
    if Identity::of(&metadata) == expected && names_ours {
        let _ = fs::remove_file(pointer);
    }
}

/// How long a stopping socket waits for requests in flight.
const DRAIN: Duration = Duration::from_secs(1);

pub(super) async fn accept_loop(
    mut listener: CoreListener,
    outbound: Arc<Outbound>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(stream) => {
                    connections.spawn(connection(outbound.clone(), stream));
                }
                // Out of descriptors, typically: pause rather than spin.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            _ = stop.changed() => break,
        }
    }
    drop(listener);
    let _ = tokio::time::timeout(DRAIN, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
}
