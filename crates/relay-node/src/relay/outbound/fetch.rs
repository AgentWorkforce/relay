//! Routes that hand a session what it was sent but did not get whole: an
//! attachment that could not be fetched in time, and a message it was given
//! as a pointer (`message_pointer`).
//!
//! ```text
//! POST /attachments/fetch?file_id=<id>     save the file, answer its path
//! GET  /messages?ref=<12 hex>              the message's full text
//! ```

use super::{Outbound, OutboundError};
use crate::relay::files;
use crate::relay::message_pointer::{self, DeliveredTexts};
use crate::relay::state::now_ms;
use serde_json::{json, Value};

/// The probe a session runs for socket commands, reply hints and pointers'
/// `read` alike: this build's own executable, which every install has
/// without a skill, PATH change or link (the app bundle's helper on macOS,
/// the package's on Linux). While the core keeps a space-free link to it for
/// Codex's and Claude Code's rules (`probe_alias`), the link.
pub(crate) fn probe_executable() -> Option<std::path::PathBuf> {
    crate::relay::probe_alias::active().or_else(|| std::env::current_exe().ok())
}

impl Outbound {
    /// Saves a file the calling session was sent, as its own agent, and
    /// answers with where it is: the recovery route for an attachment that
    /// could not be fetched before its message was put into the session.
    pub async fn fetch_attachment(
        &self,
        pid: i32,
        uid: u32,
        query: &[(String, String)],
    ) -> Result<Value, OutboundError> {
        let file_id = query
            .iter()
            .rev()
            .find(|(k, _)| k == "file_id")
            .map(|(_, v)| v.as_str())
            .filter(|id| crate::relay::delivery::policy::is_plain_id(id))
            .ok_or_else(|| {
                OutboundError::new(
                    400,
                    "invalid_file_id",
                    "Name the file: ?file_id=<id> from the message's attachment.",
                )
            })?;
        let (session, registration, token) = self.authorize(pid, uid).await?;
        self.admit(&session.target.key())?;
        let source = files::RelaycastFiles::new(&registration.base_url, &token);
        let root = self.core.config.app_data_dir.join(files::ATTACHMENTS_DIR);
        let attachment =
            files::fetch_by_id_owned(&self.core, &source, &root, file_id, files::FETCH_TIMEOUT)
                .await
                .map_err(|reason| {
                    OutboundError::new(
                        502,
                        "attachment_fetch_failed",
                        format!("Could not fetch {file_id}: {reason}."),
                    )
                })?;
        let path = match &attachment.local {
            Some(Ok(path)) => path.display().to_string(),
            _ => String::new(),
        };
        Ok(json!({
            "file_id": attachment.file_id,
            "filename": attachment.filename,
            "content_type": attachment.content_type,
            "size_bytes": attachment.size_bytes,
            "path": path,
        }))
    }

    /// `GET /messages?ref=…`: the full text of a message the calling session
    /// was handed as a pointer. Only that session can read it.
    pub async fn read_message(
        &self,
        pid: i32,
        uid: u32,
        query: &[(String, String)],
    ) -> Result<Value, OutboundError> {
        let (session, registration, token) = self.authorize(pid, uid).await?;
        if let Some((_, message_id)) = query.iter().find(|(key, _)| key == "sent_message_id") {
            if !crate::relay::delivery::policy::is_plain_id(message_id) {
                return Err(OutboundError::new(
                    400,
                    "invalid_message_id",
                    "Use a sent message ID.",
                ));
            }
            let path = format!("/v1/messages/{message_id}/deliveries");
            let aliases = registration.alias_credential().into_iter();
            let retired = registration.retired_credentials();
            let original = std::iter::once((registration.clone(), token));
            let credentials = aliases.chain(original).chain(retired);
            let mut not_found = None;
            let mut auth_rejected = None;
            for (sender, token) in credentials {
                let http = crate::relay::sdk_gaps::http(&sender.base_url, &token)
                    .map_err(|error| OutboundError::relaycast(&error))?;
                match http.get(&path, None, None).await {
                    Ok(snapshot) => return Ok(snapshot),
                    Err(error) if error.is_auth_rejection() => {
                        auth_rejected.get_or_insert_with(|| OutboundError::relaycast(&error));
                    }
                    Err(error) => {
                        let error = OutboundError::relaycast(&error);
                        if error.status != 404 {
                            return Err(error);
                        }
                        not_found.get_or_insert(error);
                    }
                }
            }
            return Err(not_found
                .or(auth_rejected)
                .expect("the original credential is always tried"));
        }
        let kept = DeliveredTexts::under(&self.core.config.app_data_dir);
        let record = message_pointer::lookup(&kept, &session.target.key(), query, now_ms())
            .map_err(|(status, code, message)| OutboundError::new(status, code, message))?;
        // A framing the seal cannot prove (kept before this core started) is
        // checked again against Relaycast, as the session's own agent.
        let rechecked = match message_pointer::needs_recheck(&record) {
            true => {
                self.core
                    .recheck_kept_framing(&registration, &token, &record)
                    .await
            }
            false => None,
        };
        Ok(message_pointer::render(&record, rechecked.as_ref()))
    }
}
