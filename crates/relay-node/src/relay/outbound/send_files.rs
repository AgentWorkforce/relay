//! The files a session's `POST /send` attaches: named as absolute paths,
//! read from where its agent may send files ([`files::confine`]) and
//! uploaded as its agent before the message is sent.

use super::OutboundError;
use crate::relay::files;
use crate::relay::workspace::Secret;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

struct PendingHistoryRead(Arc<AtomicBool>);
impl Drop for PendingHistoryRead {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn fingerprint(file: &files::LocalFile) -> String {
    // Hash the exact in-memory bytes later PUT, not a second path read. Order
    // is preserved by the surrounding vector. Filenames/types affect upload
    // semantics even when bytes happen to be equal.
    let bytes_sha256 = format!("{:x}", Sha256::digest(&file.bytes));
    let metadata = serde_json::json!([
        file.filename,
        file.content_type,
        file.bytes.len(),
        bytes_sha256
    ]);
    format!("{:x}", Sha256::digest(metadata.to_string().as_bytes()))
}

pub(super) fn uploaded_snapshot(
    attached: &[Attached],
) -> Option<crate::relay::store::ordinary_fallbacks::Uploaded> {
    if attached.is_empty() {
        return None;
    }
    Some(crate::relay::store::ordinary_fallbacks::Uploaded {
        fingerprints: attached
            .iter()
            .map(|file| file.fingerprint.clone())
            .collect(),
        file_ids: attached.iter().map(|file| file.file_id.clone()).collect(),
    })
}

/// The local paths a send's optional `"files"` names: a list of one to
/// [`files::MAX_SEND_FILES`] strings.
pub(super) fn requested_files(request: &Map<String, Value>) -> Result<Vec<String>, OutboundError> {
    let Some(value) = request.get("files") else {
        return Ok(Vec::new());
    };
    let invalid = || {
        OutboundError::new(
            400,
            "invalid_files",
            format!(
                "\"files\" must be a list of 1 to {} absolute file paths.",
                files::MAX_SEND_FILES
            ),
        )
    };
    let list = value.as_array().ok_or_else(invalid)?;
    if list.is_empty() || list.len() > files::MAX_SEND_FILES {
        return Err(invalid());
    }
    list.iter()
        .map(|path| {
            path.as_str()
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .ok_or_else(invalid)
        })
        .collect()
}

/// A file uploaded for a send.
pub(super) struct Attached {
    pub(super) file_id: String,
    pub(super) filename: String,
    pub(super) content_type: &'static str,
    pub(super) size_bytes: u64,
    fingerprint: String,
    pub(super) replay_scope: Option<crate::relay::store::ordinary_fallbacks::Scope>,
}

/// Reads and uploads each path, in order, as the agent holding `token`,
/// from where an agent working in `directory` may send files.
pub(super) async fn upload_files(
    base_url: &str,
    token: &Secret,
    paths: Vec<String>,
    (directory, config): (Option<String>, &crate::relay::daemon::Config),
    retry: Option<(&Arc<crate::relay::daemon::Core>, &str, &str)>,
) -> Result<Vec<Attached>, OutboundError> {
    // No upload identity is needed without files. The existing later full
    // operation Scope (attachments:[]) rejects stripping an OPEN operation;
    // closed NoWrite retargeting retains its prior conservative contract.
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let (home, app_data) = (config.home.clone(), config.app_data_dir.clone());
    let read = tokio::task::spawn_blocking(move || {
        let confine = files::AgentFiles::new(directory.as_deref(), &home, &app_data);
        paths
            .iter()
            .map(|path| files::read_agent_file(path, &confine))
            .collect::<Result<Vec<_>, _>>()
            .map(|local| {
                // Hash potentially large file bytes in the same blocking owner
                // that read them, before returning to the async worker.
                let fingerprints = local.iter().map(fingerprint).collect::<Vec<_>>();
                (local, fingerprints)
            })
    })
    .await
    .map_err(|_| OutboundError::new(500, "invalid_files", "The files could not be read."))?;
    let (local, fingerprints) = read.map_err(|error| match error {
        files::LocalFileError::TooLarge(message) => {
            OutboundError::new(413, "file_too_large", message)
        }
        files::LocalFileError::Invalid(message) => {
            OutboundError::new(400, "invalid_files", message)
        }
        files::LocalFileError::NotAllowed(message) => {
            OutboundError::new(403, "file_not_allowed", message)
        }
    })?;
    let reused = if let Some((core, actor, key)) = retry {
        let reader = core.clone();
        let actor = actor.to_owned();
        let origin = base_url.to_owned();
        let held_key = key.to_owned();
        let inputs = fingerprints.clone();
        let waiting = Arc::new(AtomicBool::new(true));
        let _pending_read = PendingHistoryRead(waiting.clone());
        // Fresh physical read only; no Store lock crosses an upload await.
        // On cancellation Drop stops both mutex/flock waits. Once its finite
        // raw callback begins it has no effects and never starts HTTP.
        let joined = core
            .spawn_blocking_write(move || {
                reader.store.read_current_while(
                    || waiting.load(Ordering::Acquire),
                    |store| match store.ordinary_fallback_history.as_ref() {
                        None => Ok(None),
                        Some(history) => {
                            history.uploaded_retry_for(&actor, &origin, &held_key, &inputs)
                        }
                    },
                )
            })
            .await;
        match joined {
            Ok(Ok(Some(Ok(ids)))) => ids,
            Err(error) => {
                if error.is_panic() {
                    crate::relay::server::discard_panic_payload(error.into_panic());
                }
                return Err(super::ordinary_history_error(key, true, true));
            }
            _ => return Err(super::ordinary_history_error(key, true, true)),
        }
    } else {
        None
    };
    let mut attached = Vec::new();
    for (index, file) in local.iter().enumerate() {
        let file_id = if let Some((ids, _)) = &reused {
            ids[index].clone() // validated exact count/order in History
        } else {
            files::upload(base_url, token, file)
                .await
                .map_err(|error| {
                    OutboundError::new(
                        error.status,
                        "attachment_upload_failed",
                        format!(
                            "Could not upload {}: {}. Nothing was sent.",
                            file.filename, error.reason
                        ),
                    )
                })?
        };
        attached.push(Attached {
            file_id,
            filename: file.filename.clone(),
            content_type: file.content_type,
            size_bytes: file.bytes.len() as u64,
            fingerprint: fingerprints[index].clone(),
            replay_scope: reused.as_ref().map(|(_, scope)| scope.clone()),
        });
    }
    Ok(attached)
}

#[cfg(test)]
mod fingerprint_tests {
    use super::*;
    #[test]
    fn n42_upload_fingerprint_uses_exact_bytes_and_upload_metadata_without_local_path() {
        let mut file = files::LocalFile {
            path: "/one/private/path/note.txt".into(),
            filename: "note.txt".into(),
            content_type: "text/plain",
            bytes: b"same-size-a".to_vec(),
        };
        let original = fingerprint(&file);
        file.path = "/another/location/note.txt".into();
        assert_eq!(
            fingerprint(&file),
            original,
            "local path grants no identity"
        );
        file.bytes = b"same-size-b".to_vec();
        assert_ne!(
            fingerprint(&file),
            original,
            "equal-length changed bytes refused"
        );
        file.bytes = b"same-size-a".to_vec();
        file.filename = "renamed.txt".into();
        assert_ne!(fingerprint(&file), original);
        file.filename = "note.txt".into();
        file.content_type = "application/octet-stream";
        assert_ne!(fingerprint(&file), original);
    }
}
