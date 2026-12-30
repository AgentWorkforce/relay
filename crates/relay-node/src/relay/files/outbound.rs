//! Reading and uploading local files sent by a session through Relaycast.

use super::{relaycast_reason, MAX_FILE_BYTES};
use crate::relay::cf_access::hops::HopError;
use crate::relay::sdk_gaps;
use crate::relay::workspace::Secret;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

/// How long one upload's `PUT` may take.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// A local file a session asked to send, read and checked.
#[derive(Clone, Debug)]
pub struct LocalFile {
    pub path: PathBuf,
    pub filename: String,
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

/// The content type a file name suggests.
pub fn content_type_for(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "json" => "application/json",
        "md" => "text/markdown",
        _ => "application/octet-stream",
    }
}

/// Why a local file cannot be sent: a sentence for the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalFileError {
    Invalid(String),
    TooLarge(String),
    /// Somewhere an agent may not send files from ([`super::confine`]).
    NotAllowed(String),
}

impl LocalFileError {
    pub fn message(&self) -> &str {
        match self {
            LocalFileError::Invalid(message)
            | LocalFileError::TooLarge(message)
            | LocalFileError::NotAllowed(message) => message,
        }
    }
}

impl std::fmt::Display for LocalFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for LocalFileError {}

/// Reads `path` for sending: an absolute path to a regular, readable file of
/// at most 25 MB, from anywhere. An agent's send reads through
/// [`super::read_agent_file`] instead.
pub fn read_local_file(path: &str) -> Result<LocalFile, LocalFileError> {
    read_opened_file(path, |_| Ok(()))
}

/// [`read_local_file`], with `opened` judging the file once it is open and
/// before it is read.
pub(super) fn read_opened_file(
    path: &str,
    opened: impl FnOnce(&std::fs::File) -> Result<(), LocalFileError>,
) -> Result<LocalFile, LocalFileError> {
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err(LocalFileError::Invalid(format!(
            "{} is not an absolute path.",
            path.display()
        )));
    }
    let not_readable = || {
        LocalFileError::Invalid(format!(
            "{} is not a readable regular file.",
            path.display()
        ))
    };
    let meta = std::fs::metadata(&path).map_err(|_| not_readable())?;
    if !meta.is_file() {
        return Err(not_readable());
    }
    let larger = || LocalFileError::TooLarge(format!("{} is larger than 25 MB.", path.display()));
    if meta.len() > MAX_FILE_BYTES {
        return Err(larger());
    }
    let file = std::fs::File::open(&path).map_err(|_| not_readable())?;
    opened(&file)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| not_readable())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(larger());
    }
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "attachment".into());
    Ok(LocalFile {
        content_type: content_type_for(&filename),
        filename,
        path,
        bytes,
    })
}

/// Why an upload failed, in a few words, and the HTTP status to report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadError {
    pub status: u16,
    pub reason: String,
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for UploadError {}

/// Uploads `file` as the agent holding `token`; its Relaycast file id.
pub async fn upload(
    base_url: &str,
    token: &Secret,
    file: &LocalFile,
) -> Result<String, UploadError> {
    let relaycast = |what: &str, error: relaycast::RelayError| UploadError {
        status: error
            .status()
            .filter(|status| (400..600).contains(status))
            .unwrap_or(502),
        reason: relaycast_reason(what, &error),
    };
    let http = sdk_gaps::http(base_url, token).map_err(|error| relaycast("upload", error))?;
    let requested = sdk_gaps::request_upload(
        &http,
        &file.filename,
        file.content_type,
        file.bytes.len() as u64,
    )
    .await
    .map_err(|error| relaycast("upload request", error))?;
    let invalid = || UploadError {
        status: 502,
        reason: "Agent Relay gave no upload address".into(),
    };
    let file_id = requested["file_id"]
        .as_str()
        .or_else(|| requested["id"].as_str())
        .filter(|id| !id.is_empty())
        .ok_or_else(invalid)?
        .to_string();
    let url = requested["upload_url"]
        .as_str()
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .ok_or_else(invalid)?
        .to_string();
    let bytes = file.bytes.clone();
    let content_type = file.content_type;
    tokio::task::spawn_blocking(move || put(&url, content_type, &bytes))
        .await
        .unwrap_or_else(|_| Err("the upload stopped unexpectedly".into()))
        .map_err(|reason| UploadError {
            status: 502,
            reason,
        })?;
    sdk_gaps::complete_upload(&http, &file_id)
        .await
        .map_err(|error| relaycast("completing the upload", error))?;
    Ok(file_id)
}

fn put(url: &str, content_type: &str, bytes: &[u8]) -> Result<(), String> {
    put_with_access(crate::relay::cf_access::config(), url, content_type, bytes)
}

/// [`put`] with the Cloudflare Access configuration given.
pub(super) fn put_with_access(
    configured: Option<&crate::relay::cf_access::Config>,
    url: &str,
    content_type: &str,
    bytes: &[u8],
) -> Result<(), String> {
    let access = configured.filter(|access| access.admits(url));
    // An upload to the site carries the service token and so follows no
    // redirect; one to a storage provider keeps ureq's default.
    let mut builder = ureq::AgentBuilder::new().timeout(UPLOAD_TIMEOUT);
    if access.is_some() {
        builder = builder.redirects(0);
    }
    let request = builder.build().put(url).set("Content-Type", content_type);
    match crate::relay::cf_access::hops::with_headers(request, access, url).send_bytes(bytes) {
        Ok(response) if access.is_some() && (300..400).contains(&response.status()) => {
            // Access's login redirect says which setting to check; any
            // other redirect is refused without being followed.
            let status = response.status();
            let location = response.header("location");
            if crate::relay::cf_access::is_access_block(url, status, location, None, b"") {
                crate::relay::cf_access::report_block(url);
                Err(crate::relay::cf_access::blocked_message_with(
                    configured, url,
                ))
            } else {
                Err(format!("upload refused (HTTP {status})"))
            }
        }
        Ok(_) => Ok(()),
        Err(error) => Err(match crate::relay::cf_access::hops::failure(url, error) {
            HopError::Refused(status) => format!("upload refused (HTTP {status})"),
            HopError::Blocked(message) => message,
            HopError::Unreachable => "could not reach the file host".into(),
        }),
    }
}
