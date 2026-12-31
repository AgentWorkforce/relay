//! File attachments carried by a Relaycast message.

use super::{one_line, string};
use serde_json::Value;
use std::path::PathBuf;

/// The most attachments read from one message.
pub const MAX_ATTACHMENTS: usize = 10;

/// A file a message carries, as Relaycast lists it:
/// `{"file_id","filename","content_type","size_bytes"}`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attachment {
    /// A plain token (letters, digits, `-`, `_`, `.`): it names a directory
    /// and appears in a suggested command.
    pub file_id: String,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub size_bytes: Option<u64>,
    /// Where it was saved on this computer, or why it was not; `None`
    /// before a download was tried.
    pub local: Option<Result<PathBuf, String>>,
    /// The command this session can run to fetch the file later through the
    /// session socket, when the socket is serving and can identify it.
    pub fetch_hint: Option<String>,
}

pub(crate) fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

impl Attachment {
    /// One entry, leniently: an object with `file_id` (or `id`), or a bare
    /// id. `None` without a plain id.
    pub fn parse(item: &Value) -> Option<Attachment> {
        let file_id = match item {
            Value::String(id) => Some(id.clone()),
            _ => string(&item["file_id"]).or_else(|| string(&item["id"])),
        }
        .filter(|id| is_plain_id(id))?;
        let size = |value: &Value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
        };
        Some(Attachment {
            file_id,
            filename: string(&item["filename"]).or_else(|| string(&item["name"])),
            content_type: string(&item["content_type"]).or_else(|| string(&item["mime_type"])),
            size_bytes: size(&item["size_bytes"]).or_else(|| size(&item["size"])),
            local: None,
            fetch_hint: None,
        })
    }

    /// The first non-empty `attachments` list among `places`.
    pub fn list(places: &[&Value]) -> Vec<Attachment> {
        places
            .iter()
            .find_map(|place| place["attachments"].as_array().filter(|a| !a.is_empty()))
            .into_iter()
            .flatten()
            .filter_map(Attachment::parse)
            .take(MAX_ATTACHMENTS)
            .collect()
    }

    /// The name as sent, on one line; `attachment` without one.
    pub fn display_name(&self) -> String {
        self.filename
            .as_deref()
            .map(one_line)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "attachment".into())
    }

    /// `shot.png (image/png, 153.1 KB) saved to /path`, or the file id, why
    /// it was not saved and the command that fetches it.
    pub fn line(&self) -> String {
        let details: Vec<String> = [
            self.content_type.as_deref().map(one_line),
            self.size_bytes.map(format_size),
        ]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect();
        let head = if details.is_empty() {
            self.display_name()
        } else {
            format!("{} ({})", self.display_name(), details.join(", "))
        };
        match &self.local {
            Some(Ok(path)) => format!("{head} saved to {}", path.display()),
            other => {
                let reason = match other {
                    Some(Err(reason)) => one_line(reason),
                    _ => "not fetched".into(),
                };
                let id = one_line(&self.file_id);
                // The socket route works with this app alone; the CLI command
                // needs an agent-relay with `message file download`.
                let fetch = self
                    .fetch_hint
                    .as_deref()
                    .map(one_line)
                    .unwrap_or_else(|| format!("agent-relay message file download {id}"));
                format!("{head} file {id} (not downloaded: {reason}); fetch with: {fetch}")
            }
        }
    }
}

/// `body` followed by an `Attachments:` list, or the list alone when the
/// message has no text.
pub fn with_attachments(body: String, attachments: &[Attachment]) -> String {
    if attachments.is_empty() {
        return body;
    }
    let block = attachment_list("Attachments:", attachments);
    if body.trim().is_empty() {
        block
    } else {
        format!("{body}\n\n{block}")
    }
}

/// `heading`, then a `- ` line for each of `attachments`.
pub fn attachment_list(heading: &str, attachments: &[Attachment]) -> String {
    let mut block = heading.to_string();
    for attachment in attachments {
        block.push_str("\n- ");
        block.push_str(&attachment.line());
    }
    block
}

/// A size in 1024-based units: `512 B`, `153.1 KB`, `2.4 MB`.
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / KB / KB)
    }
}
