//! File-object identity for a source-known stage; bytes alone are not origin.
use super::*;
use std::sync::Arc;
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::relay::devin) struct StagedOrigin {
    // Keeping the bounded handle open prevents inode/file-index reuse after
    // a foreign claim removes the old stage. No paths are scanned or adopted.
    file: Arc<same_file::Handle>,
    modified: SystemTime,
    len: u64,
}
impl StagedOrigin {
    pub(super) fn at(path: &Path) -> io::Result<Self> {
        let file = open_record(path, false)?;
        let metadata = file.metadata()?;
        Ok(Self {
            file: Arc::new(same_file::Handle::from_file(file)?),
            modified: metadata.modified()?,
            len: metadata.len(),
        })
    }
    pub(super) fn matches(&self, path: &Path) -> bool {
        Self::at(path).is_ok_and(|current| current == *self)
    }
}
pub(in crate::relay::devin) fn staged_origin(
    config: &DevinConfig,
    session: &str,
    message: &str,
    text: &str,
) -> Option<StagedOrigin> {
    let inbox = config.inbox();
    let _journal = journal_lock(&inbox, false).ok()?;
    let path = inbox.join(message_file(session, message));
    if !staged_exact(config, session, message, text) {
        return None;
    }
    StagedOrigin::at(&path).ok()
}
/// One atomic journal view. Only the exact source-stage object or this
/// Core's exact receipt may retain its cached offer.
pub(in crate::relay::devin) fn retained_exact(
    config: &DevinConfig,
    session: &str,
    message: &str,
    text: &str,
    staged: Option<&StagedOrigin>,
    receipt: Option<&Receipt>,
) -> bool {
    let inbox = config.inbox();
    let Ok(_journal) = journal_lock(&inbox, false) else {
        return false;
    };
    let name = message_file(session, message);
    if let Some(origin) = staged {
        // Any existing claim, including unreadable/uncertain/terminal records,
        // outranks a leftover stage object. Permission errors are uncertainty.
        match std::fs::symlink_metadata(inbox.join(CLAIMED).join(&name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return false,
        }
        return origin.matches(&inbox.join(&name)) && staged_exact(config, session, message, text);
    }
    let Some(expected) = receipt else {
        return false;
    };
    let Ok(mut file) = open_record(&inbox.join(CLAIMED).join(&name), false) else {
        return false;
    };
    read_record(&mut file, session, &name).is_ok_and(|record| {
        record.receipt == *expected
            && matches!(record.state, State::Claimed | State::Submitted)
            && record.receipt.digest == hash(text)
            && record.text.as_deref() == Some(text)
    })
}
