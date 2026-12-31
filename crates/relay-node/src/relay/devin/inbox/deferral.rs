//! Deferral and rollback fencing for unsubmitted Devin inbox claims.

use super::*;

/// Return an exact claim only when the authenticated controller proves no
/// provider write was attempted. Uncertain/lost grants must use `in_doubt`.
/// Staged bytes are durable before the old claim disappears. A crash before
/// that removal leaves the old claim authoritative and cannot replay it.
pub fn defer_unsubmitted(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    defer_origin(config, receipt).map(|_| ())
}

#[derive(Clone, Debug)]
pub(in crate::relay::devin) enum DeferralPhase {
    BeforeUnlink,
    FenceRestored,
    FenceAwaitingSync,
    VisibleUnknown(StagedOrigin),
    TerminalCleanup,
    Removed,
}

#[derive(Debug)]
pub(in crate::relay::devin) struct DeferralFailure {
    pub(in crate::relay::devin) phase: DeferralPhase,
    pub(super) error: io::Error,
}

impl From<io::Error> for DeferralFailure {
    fn from(error: io::Error) -> Self {
        Self {
            phase: DeferralPhase::BeforeUnlink,
            error,
        }
    }
}

impl std::fmt::Display for DeferralFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let phase = match self.phase {
            DeferralPhase::BeforeUnlink => "before claim unlink",
            DeferralPhase::FenceRestored => "original claim fence restored",
            DeferralPhase::FenceAwaitingSync => {
                "complete original fence awaits directory sync; authority unverified"
            }
            DeferralPhase::VisibleUnknown(_) => {
                "commit uncertain; restored message may already be queued; do not repeat"
            }
            DeferralPhase::TerminalCleanup => {
                "terminal claim remains fenced; staged cleanup awaits retry"
            }
            DeferralPhase::Removed => "offer removed; original claim remains fenced",
        };
        write!(f, "Devin deferral failed ({phase}): {}", self.error)
    }
}

impl std::error::Error for DeferralFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl DeferralFailure {
    pub(in crate::relay::devin) fn into_io(self) -> io::Error {
        io::Error::new(self.error.kind(), self)
    }
}

pub(in crate::relay::devin) fn defer_origin(
    config: &DevinConfig,
    receipt: &Receipt,
) -> io::Result<StagedOrigin> {
    defer_origin_if(config, receipt, |_| true).map_err(DeferralFailure::into_io)
}

/// Publish Core's renewed source identity while the journal still excludes
/// normal hooks. Removed authority discards the exact restored object instead
/// of exposing a stage that no longer belongs to a queued delivery.
pub(in crate::relay::devin) fn defer_origin_if(
    config: &DevinConfig,
    receipt: &Receipt,
    complete: impl FnOnce(&StagedOrigin) -> bool,
) -> Result<StagedOrigin, DeferralFailure> {
    let inbox = config.inbox();
    if !name_matches(&receipt.session, &receipt.file) {
        return Err(invalid("invalid Devin receipt").into());
    }
    let _journal = journal_lock(&inbox, true)?;
    let path = inbox.join(CLAIMED).join(&receipt.file);
    let mut file = open_record(&path, true)?;
    file.lock_exclusive()?;
    let record = read_record(&mut file, &receipt.session, &receipt.file)?;
    if record.receipt != *receipt || !matches!(record.state, State::Claimed | State::Submitted) {
        return Err(invalid("Devin claim cannot be deferred").into());
    }
    let staged = inbox.join(&receipt.file);
    let origin = restore_deferred_stage(&inbox, receipt, &record)?;
    #[cfg(test)]
    test_sync::defer_restored();
    // Linearization point: the durable claim remains authoritative through
    // Core's completion decision. A later ordinary removal follows a deferral
    // that already won; no global delivery mutex spans the filesystem commit.
    if !complete(&origin) {
        terminal_publish::publish(&path, &file, &record, &inbox.join(CLAIMED))?;
        terminal_cleanup::stage(&inbox, receipt).map_err(|error| DeferralFailure {
            phase: DeferralPhase::TerminalCleanup,
            error,
        })?;
        return Err(DeferralFailure {
            phase: DeferralPhase::Removed,
            error: invalid("Devin offer was removed before deferral completed"),
        });
    }
    #[cfg(test)]
    test_sync::defer_commit()?;
    std::fs::remove_file(&path)?;
    let committed = sync_deferred_unlink(&inbox.join(CLAIMED));
    if let Err(error) = committed {
        // Still under the journal: recreate and durably sync the exact old
        // fence before touching the stage. A failed rollback is explicit,
        // never confused with a pre-unlink failure or a positive deferral.
        let restored = restore_claim_fence(&path, &record, &inbox.join(CLAIMED));
        let (phase, error) = match restored {
            Ok(()) => {
                if origin.matches(&staged) {
                    let _ =
                        std::fs::remove_file(&staged).and_then(|_| private_fs::sync_dir(&inbox));
                }
                (DeferralPhase::FenceRestored, error)
            }
            Err(RollbackFailure::AwaitingSync(rollback)) => (
                DeferralPhase::FenceAwaitingSync,
                io::Error::new(error.kind(), format!("{error}; rollback: {rollback}")),
            ),
            Err(RollbackFailure::Unpublished(rollback)) => (
                DeferralPhase::VisibleUnknown(origin),
                io::Error::new(error.kind(), format!("{error}; rollback: {rollback}")),
            ),
        };
        return Err(DeferralFailure { phase, error });
    }
    Ok(origin)
}

fn sync_deferred_unlink(directory: &Path) -> io::Result<()> {
    #[cfg(test)]
    test_sync::defer_unlinked()?;
    private_fs::sync_dir(directory)
}

#[derive(Debug)]
pub(super) enum RollbackFailure {
    Unpublished(io::Error),
    AwaitingSync(io::Error),
}

impl From<io::Error> for RollbackFailure {
    fn from(error: io::Error) -> Self {
        Self::Unpublished(error)
    }
}

pub(super) fn restore_claim_fence(
    path: &Path,
    record: &Record,
    directory: &Path,
) -> Result<(), RollbackFailure> {
    #[cfg(test)]
    test_sync::defer_rollback()?;
    restore_claim_fence_using(path, record, directory, |file, record| {
        serde_json::to_writer(&mut *file, record)
            .map_err(|_| invalid("could not write rollback claim"))?;
        file.sync_all()
    })
}

pub(super) fn restore_claim_fence_using(
    path: &Path,
    record: &Record,
    directory: &Path,
    write: impl FnOnce(&mut File, &Record) -> io::Result<()>,
) -> Result<(), RollbackFailure> {
    let mut temporary = tempfile::Builder::new()
        .prefix(ROLLBACK_TEMP_PREFIX)
        .suffix(ROLLBACK_TEMP_SUFFIX)
        .rand_bytes(ROLLBACK_TEMP_RANDOM)
        .tempfile_in(directory)?;
    private_fs::set_mode(temporary.path(), 0o600)?;
    write(temporary.as_file_mut(), record)?;
    // Same-filesystem hard-link publication is atomic and never replaces a
    // foreign final path. Only a complete, synced private record can appear.
    std::fs::hard_link(temporary.path(), path)?;
    #[cfg(test)]
    test_sync::io_event("rollback-dir-sync").map_err(RollbackFailure::AwaitingSync)?;
    private_fs::sync_dir(directory).map_err(RollbackFailure::AwaitingSync)
}

/// Operational uncertainty cannot become authority by a plain cache restore.
/// A later caller may re-establish this exact known-zero-write receipt only
/// after both its record and directory have been synced under the journal.
pub(in crate::relay::devin) fn confirm_unwritten_claim(
    config: &DevinConfig,
    receipt: &Receipt,
    text: &str,
) -> io::Result<bool> {
    let inbox = config.inbox();
    let _journal = journal_lock(&inbox, true)?;
    let mut file = match open_record(&inbox.join(CLAIMED).join(&receipt.file), true) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    file.lock_exclusive()?;
    let record = read_record(&mut file, &receipt.session, &receipt.file)?;
    if record.receipt != *receipt
        || !matches!(record.state, State::Claimed | State::Submitted)
        || record.text.as_deref() != Some(text)
    {
        return Ok(false);
    }
    file.sync_all()?;
    private_fs::sync_dir(&inbox.join(CLAIMED))?;
    Ok(true)
}

fn restore_deferred_stage(
    inbox: &Path,
    receipt: &Receipt,
    record: &Record,
) -> io::Result<StagedOrigin> {
    let text = record
        .text
        .as_deref()
        .ok_or_else(|| invalid("Devin claim has no retained text"))?;
    let staged = inbox.join(&receipt.file);
    match staged_text(&staged) {
        Ok(previous) if previous != text => return Err(invalid("Devin staged content changed")),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            private_fs::write_atomic(&staged, text.as_bytes())?;
        }
        Err(error) => return Err(error),
    }
    private_fs::sync_dir(inbox)?;
    StagedOrigin::at(&staged)
}
