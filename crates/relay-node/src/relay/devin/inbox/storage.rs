//! Filesystem layout, journal locking, capacity checks, and record I/O for Devin inbox claims.

use super::*;

pub(super) fn private_dir(path: &Path) -> io::Result<()> {
    let root = path
        .ancestors()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("relay"))
        .and_then(Path::parent)
        .ok_or_else(|| invalid("invalid Devin inbox root"))?;
    private_dir_with(path, root, private_fs::sync_dir)
}

pub(super) fn private_dir_with(
    path: &Path,
    root: &Path,
    mut sync: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    // Devin creates its data root. Core never creates this anchor or assumes
    // that a partial Core mkdir made it durable. Only Relay descendants are
    // created here; every one and its parent are re-synced on retry.
    if !path.starts_with(root) || !std::fs::metadata(root)?.is_dir() {
        return Err(invalid("Devin's established data root is unavailable"));
    }
    private_fs::create_private_dir_all(path)?;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_dir() || !private_fs::owned_by_current_user(&meta) {
        return Err(invalid("Devin inbox directory is not private"));
    }
    private_fs::set_mode(path, 0o700)?;
    let chain: Vec<_> = path
        .ancestors()
        .take_while(|p| *p != root)
        .chain(std::iter::once(root))
        .collect();
    for directory in chain.into_iter().rev() {
        sync(directory)?;
    }
    Ok(())
}

pub(super) fn open_record(path: &Path, write: bool) -> io::Result<File> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file()
        || !private_fs::owned_by_current_user(&meta)
        || meta.len() > MAX_RECORD
    {
        return Err(invalid("invalid Devin claim file"));
    }
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    private_fs::no_follow(&mut options).open(path)
}

pub(super) fn journal_lock(inbox: &Path, exclusive: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    let file =
        private_fs::no_follow(private_fs::private(&mut options)).open(inbox.join(".claim.lock"))?;
    #[cfg(test)]
    test_sync::journal_event(false);
    if exclusive {
        file.lock_exclusive()?;
    } else {
        FileExt::lock_shared(&file)?;
    }
    #[cfg(test)]
    test_sync::journal_event(true);
    Ok(file)
}

pub(in crate::relay::devin) fn route_lock(inbox: &Path) -> io::Result<File> {
    private_dir(inbox)?;
    journal_lock(inbox, true)
}

// Called under the source route lock, before reporting a staged acceptance.
pub(in crate::relay::devin) fn capacity_locked(inbox: &Path) -> io::Result<bool> {
    let directory = inbox.join(CLAIMED);
    match std::fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
        Ok(meta) if !meta.is_dir() => return Err(invalid("invalid Devin claim directory")),
        Ok(_) => {}
    }
    prune_settled(&directory)?;
    Ok(claim_count(&directory)? < MAX_CLAIMS)
}

pub(super) fn claim_count(directory: &Path) -> io::Result<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(directory)?.take(MAX_CLAIMS + 1) {
        entry?;
        count += 1;
    }
    Ok(count)
}

pub(in crate::relay::devin) fn capacity_outcome(inbox: &Path) -> Option<InjectOutcome> {
    match capacity_locked(inbox) {
        Ok(true) => None,
        Ok(false) => Some(InjectOutcome::Waiting(
            "Devin delivery is paused because its local receipt storage is full. Existing messages are retained.".into(),
        )),
        Err(_) => Some(InjectOutcome::Retry(
            "Could not check Devin's local delivery storage.".into(),
        )),
    }
}

pub(in crate::relay::devin) fn staged_exact(
    config: &DevinConfig,
    session: &str,
    message_id: &str,
    text: &str,
) -> bool {
    pending_exact(config, session, message_id).unwrap_or(false)
        && staged_text(&config.inbox().join(message_file(session, message_id)))
            .is_ok_and(|staged| staged == text)
}

pub(super) fn staged_paths(inbox: &Path, session: &str) -> io::Result<Vec<PathBuf>> {
    if !is_session_id(session) {
        return Err(invalid("invalid Devin session"));
    }
    let entries = match std::fs::read_dir(inbox) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut oldest = std::collections::BinaryHeap::new();
    for entry in entries {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| name_matches(session, n) && !inbox.join(CLAIMED).join(n).exists())
        {
            if staged_text(&path).is_err() {
                let _ = recovery::oversized(inbox, &path);
                continue;
            }
            let stamp = std::fs::symlink_metadata(&path)
                .and_then(|m| m.modified())
                .ok();
            oldest.push((stamp, path));
            if oldest.len() > MAX_CLAIMS {
                oldest.pop();
            }
        }
    }
    Ok(oldest
        .into_sorted_vec()
        .into_iter()
        .map(|(_, path)| path)
        .collect())
}

pub(super) fn staged_text(path: &Path) -> io::Result<String> {
    let mut file = open_record(path, false)?;
    let mut text = String::new();
    (&mut file).take(MAX_TEXT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_TEXT || text.trim().is_empty() {
        return Err(invalid("invalid Devin message size"));
    }
    Ok(text)
}

pub(super) fn rollback_temporary_name(name: &str) -> bool {
    name.strip_prefix(ROLLBACK_TEMP_PREFIX)
        .and_then(|tail| tail.strip_suffix(ROLLBACK_TEMP_SUFFIX))
        .is_some_and(|random| {
            random.len() == ROLLBACK_TEMP_RANDOM
                && random.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

// The caller holds the exclusive journal, so no conforming rollback writer
// can still own a temporary entry. Claim names start with a native session ID
// and cannot use this reserved dot-prefixed namespace. Unlink only: a temp may
// be a hard link to the complete published receipt, whose bytes must survive.
fn recover_rollback_temporaries(directory: &Path) -> io::Result<()> {
    // At most MAX_CLAIMS records plus one publishing temp fit the protocol.
    // Unknown/foreign entries are retained, never evicted to create capacity.
    for entry in std::fs::read_dir(directory)?.take(MAX_CLAIMS + 1) {
        let entry = entry?;
        if !entry
            .file_name()
            .to_str()
            .is_some_and(rollback_temporary_name)
        {
            continue;
        }
        let metadata = std::fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_file()
            && private_fs::owned_by_current_user(&metadata)
            && private_fs::private_to_owner(&metadata, 0o077)
        {
            // A failed unlink remains counted by the capacity check. It must
            // not prevent unrelated work while other journal slots are free.
            let _ = remove_rollback_temporary(&entry.path());
        }
    }
    Ok(())
}

fn remove_rollback_temporary(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    test_sync::io_event("rollback_orphan_remove")?;
    std::fs::remove_file(path)
}

pub(super) fn prune_settled(directory: &Path) -> io::Result<()> {
    recover_rollback_temporaries(directory)?;
    terminal_cleanup::recover(directory)?;
    private_fs::sync_dir(directory)
}

pub(super) fn read_record(file: &mut File, session: &str, name: &str) -> io::Result<Record> {
    let mut data = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_RECORD {
        return Err(invalid("Devin claim too large"));
    }
    let record: Record =
        serde_json::from_slice(&data).map_err(|_| invalid("unreadable Devin claim"))?;
    if record.version != 2
        || record.receipt.session != session
        || record.receipt.file != name
        || !name_matches(session, name)
        || record
            .text
            .as_ref()
            .is_some_and(|t| hash(t) != record.receipt.digest)
    {
        return Err(invalid("Devin claim identity changed"));
    }
    Ok(record)
}

/// Non-consuming metadata check, suitable for a bounded cancellable long-poll.
/// It never creates a directory, reserves a message or returns its text.
pub fn pending_exact(config: &DevinConfig, session: &str, message_id: &str) -> io::Result<bool> {
    if !is_session_id(session) || message_id.is_empty() {
        return Err(invalid("invalid Devin session"));
    }
    let name = message_file(session, message_id);
    let path = config.inbox().join(&name);
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            Ok(meta.file_type().is_file() && !config.inbox().join(CLAIMED).join(name).exists())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
