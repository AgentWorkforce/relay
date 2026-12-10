//! Preserve pre-limit staged messages without reading their unbounded text or
//! letting them block every future hook boundary. No recovery file is delivered
//! automatically; the sender is told it needs recovery.
use super::*;
const MAX_RECOVERY: usize = 32;

pub(in crate::relay::devin) fn oversized(
    inbox: &Path,
    staged: &Path,
) -> io::Result<Option<PathBuf>> {
    let Some(name) = staged.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    let directory = inbox.join("recovery");
    let prefix = format!("{}-", hash(name));
    let existing = || {
        let meta = std::fs::symlink_metadata(&directory).ok()?;
        if !meta.is_dir() || !private_fs::owned_by_current_user(&meta) {
            return None;
        }
        std::fs::read_dir(&directory)
            .ok()?
            .take(MAX_RECOVERY)
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(&prefix))
            })
    };
    let meta = match std::fs::symlink_metadata(staged) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(existing()),
        Err(error) => return Err(error),
    };
    if !meta.is_file() || !private_fs::owned_by_current_user(&meta) || meta.len() <= MAX_TEXT {
        return Ok(None);
    }
    let _journal = route_lock(inbox)?;
    let mut options = OpenOptions::new();
    options.read(true);
    let source = private_fs::no_follow(&mut options).open(staged)?;
    let meta = source.metadata()?;
    if !meta.is_file() || !private_fs::owned_by_current_user(&meta) || meta.len() <= MAX_TEXT {
        return Ok(None);
    }
    let held = same_file::Handle::from_file(source)?;
    private_dir(&directory)?;
    let reusable = existing().filter(|path| {
        std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
            && same_file::Handle::from_path(path).is_ok_and(|h| h == held)
    });
    let target = if let Some(path) = reusable {
        path
    } else {
        if std::fs::read_dir(&directory)?.take(MAX_RECOVERY).count() >= MAX_RECOVERY {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Devin's recovery storage is full; the original message is retained",
            ));
        }
        let target = directory.join(format!(
            "{prefix}{}.msg",
            crate::relay::store::random_uuid()
        ));
        // hard_link creates exclusively on all supported filesystems, retains
        // the original bytes without an unbounded copy, and never overwrites.
        std::fs::hard_link(staged, &target)?;
        target
    };
    if !std::fs::symlink_metadata(&target)?.is_file()
        || same_file::Handle::from_path(&target)? != held
    {
        return Err(invalid("Devin recovery source changed"));
    }
    private_fs::sync_dir(&directory)?;
    if same_file::Handle::from_path(staged).is_ok_and(|h| h == held) {
        std::fs::remove_file(staged)?;
        private_fs::sync_dir(inbox)?;
    }
    crate::relay::diagnostics::write(format_args!(
        "[devin] oversized legacy message retained for recovery: {}",
        target.display()
    ));
    Ok(Some(target))
}
