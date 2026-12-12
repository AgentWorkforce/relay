//! Retire only exact terminal-message bytes; never create delivery authority.
use super::*;
// Produced terminal records contain receipt metadata and no rendered text.
// This keeps young-record recovery from reading every large active body.
const MAX_TERMINAL_RECORD: u64 = 4096;

enum StageRemoval {
    Absent,
    Removed,
    Foreign,
}

pub(super) fn stage(inbox: &Path, receipt: &Receipt) -> io::Result<bool> {
    if matches!(remove_stage(inbox, receipt)?, StageRemoval::Foreign) {
        return Ok(false);
    }
    // Explicit settlement/veto cleanup must durably establish absence before
    // returning. Recovery below batches this same boundary across its pass.
    sync_stage_directory(inbox)?;
    Ok(true)
}
fn remove_stage(inbox: &Path, receipt: &Receipt) -> io::Result<StageRemoval> {
    if !name_matches(&receipt.session, &receipt.file) {
        return Err(invalid("invalid terminal Devin receipt"));
    }
    let path = inbox.join(&receipt.file);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(StageRemoval::Absent),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_file()
        || !private_fs::owned_by_current_user(&metadata)
        || !private_fs::private_to_owner(&metadata, 0o077)
    {
        return Err(invalid("unsafe terminal Devin stage"));
    }
    if hash(&staged_text(&path)?) != receipt.digest {
        return Ok(StageRemoval::Foreign);
    }
    // A byte-identical file at the same globally unique message name denotes
    // this terminal message. This is the existing receipt/digest cleanup
    // contract, not a persisted inode proof or permission for another send.
    #[cfg(test)]
    test_sync::io_event("terminal_stage_remove")?;
    std::fs::remove_file(&path)?;
    Ok(StageRemoval::Removed)
}
fn sync_stage_directory(inbox: &Path) -> io::Result<()> {
    #[cfg(test)]
    test_sync::io_event("terminal_stage_sync")?;
    private_fs::sync_dir(inbox)
}

#[derive(Default)]
struct Recovery {
    sync_inbox: bool,
    retire: Vec<PathBuf>,
}
impl Recovery {
    fn consider(&mut self, inbox: &Path, path: &Path) {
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
        let old = metadata
            .modified()
            .ok()
            .and_then(|stamp| SystemTime::now().duration_since(stamp).ok())
            .is_some_and(|age| age >= TOMBSTONE_FOR);
        match record.state {
            State::Undelivered => match remove_stage(inbox, &record.receipt) {
                Ok(StageRemoval::Removed) => self.sync_inbox = true,
                Ok(StageRemoval::Absent) => {}
                _ => return,
            },
            State::Delivered
                if old
                    && std::fs::symlink_metadata(inbox.join(name))
                        .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
            _ => return,
        }
        if old {
            self.sync_inbox = true;
            self.retire.push(path.into());
        }
    }
}
/// The caller holds the exclusive journal throughout this bounded pass.
/// Remove matching stages first, then sync their directory once before any
/// aged fence is retired. Young, already-absent stages need no sync at all.
pub(super) fn recover(directory: &Path) -> io::Result<()> {
    let Some(inbox) = directory.parent() else {
        return Ok(());
    };
    let mut recovery = Recovery::default();
    for entry in std::fs::read_dir(directory)?.take(MAX_CLAIMS) {
        recovery.consider(inbox, &entry?.path());
    }
    if recovery.sync_inbox && sync_stage_directory(inbox).is_err() {
        return Ok(()); // All candidate fences remain authoritative/countable.
    }
    for path in recovery.retire {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}
