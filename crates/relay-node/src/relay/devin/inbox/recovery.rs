//! Oversized legacy frames are retained beside the inbox under a deterministic
//! name. Lookup needs no directory scan or new index; the ordinary isolated
//! inbox migration carries these owned files too. They are never auto-delivered.
use super::*;

pub(super) fn retained_path(inbox: &Path, name: &str) -> PathBuf {
    inbox.join(format!(".oversized-{}.msg", hash(name)))
}
pub(in crate::relay::devin) fn retained(inbox: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    let path = retained_path(inbox, name);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(meta) if meta.is_file() && private_fs::owned_by_current_user(&meta) => Ok(Some(path)),
        Ok(_) => Err(invalid("invalid retained Devin message")),
    }
}

pub(in crate::relay::devin) fn oversized(
    inbox: &Path,
    staged: &Path,
) -> io::Result<Option<PathBuf>> {
    let _journal = route_lock(inbox)?;
    oversized_locked(inbox, staged)
}
pub(in crate::relay::devin) fn oversized_locked(
    inbox: &Path,
    staged: &Path,
) -> io::Result<Option<PathBuf>> {
    let Some(name) = staged.file_name().and_then(|n| n.to_str()) else {
        return Err(invalid("invalid Devin recovery name"));
    };
    let meta = match std::fs::symlink_metadata(staged) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return retained(inbox, name),
        Err(e) => return Err(e),
    };
    if !meta.is_file() || !private_fs::owned_by_current_user(&meta) || meta.len() <= MAX_TEXT {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    let source = private_fs::no_follow(&mut options).open(staged)?;
    let meta = source.metadata()?;
    if !meta.is_file() || !private_fs::owned_by_current_user(&meta) || meta.len() <= MAX_TEXT {
        return Ok(None);
    }
    let held = same_file::Handle::from_file(source)?;
    let target = retained_path(inbox, name);
    match std::fs::hard_link(staged, &target) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let target =
        retained(inbox, name)?.ok_or_else(|| invalid("retained Devin message disappeared"))?;
    private_fs::sync_dir(inbox)?; // Persist the exclusive link before unlink.
                                  // A collision keeps both originals; no retained bytes are overwritten.
    if same_file::Handle::from_path(&target)? == held
        && same_file::Handle::from_path(staged).is_ok_and(|h| h == held)
    {
        std::fs::remove_file(staged)?;
        private_fs::sync_dir(inbox)?;
    }
    crate::relay::diagnostics::write(format_args!(
        "[devin] oversized legacy message retained for recovery: {}",
        target.display()
    ));
    Ok(Some(target))
}
