//! Retire only exact terminal-message bytes; never create delivery authority.
use super::*;
// Produced terminal records contain receipt metadata and no rendered text.
// This keeps young-record recovery from reading every large active body.
const MAX_TERMINAL_RECORD: u64 = 4096;

pub(super) fn stage(inbox: &Path, receipt: &Receipt) -> io::Result<bool> {
    if !name_matches(&receipt.session, &receipt.file) {
        return Err(invalid("invalid terminal Devin receipt"));
    }
    let path = inbox.join(&receipt.file);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            sync_stage_directory(inbox)?;
            return Ok(true);
        }
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_file()
        || !private_fs::owned_by_current_user(&metadata)
        || !private_fs::private_to_owner(&metadata, 0o077)
    {
        return Err(invalid("unsafe terminal Devin stage"));
    }
    if hash(&staged_text(&path)?) != receipt.digest {
        return Ok(false);
    }
    // A byte-identical file at the same globally unique message name denotes
    // this terminal message. This is the existing receipt/digest cleanup
    // contract, not a persisted inode proof or permission for another send.
    #[cfg(test)]
    test_sync::io_event("terminal_stage_remove")?;
    std::fs::remove_file(&path)?;
    sync_stage_directory(inbox)?;
    Ok(true)
}
fn sync_stage_directory(inbox: &Path) -> io::Result<()> {
    #[cfg(test)]
    test_sync::io_event("terminal_stage_sync")?;
    private_fs::sync_dir(inbox)
}

pub(super) fn recover(directory: &Path, path: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if metadata.len() > MAX_TERMINAL_RECORD {
        return;
    }
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let Some(session) = name.split('.').next() else {
        return;
    };
    let Ok(record) =
        open_record(path, false).and_then(|mut file| read_record(&mut file, session, name))
    else {
        return;
    };
    let Some(inbox) = directory.parent() else {
        return;
    };
    match record.state {
        // A veto may already have published its durable terminal fence before
        // unlink failed. Retry exact-byte cleanup while retaining that fence.
        State::Undelivered if !matches!(stage(inbox, &record.receipt), Ok(true)) => return,
        State::Undelivered | State::Delivered => {}
        _ => return,
    }
    let old = metadata
        .modified()
        .ok()
        .and_then(|stamp| SystemTime::now().duration_since(stamp).ok())
        .is_some_and(|age| age >= TOMBSTONE_FOR);
    let absent = std::fs::symlink_metadata(inbox.join(name))
        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    if old && absent {
        // Undelivered cleanup synced the stage directory before reaching here.
        // Failed receipt removal stays counted and fences replay as before.
        let _ = std::fs::remove_file(path);
    }
}
