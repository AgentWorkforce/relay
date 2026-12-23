//! Prepare a complete terminal fence before replacing the exact owned claim.
use super::*;

pub(super) fn publish(
    path: &Path,
    held: &File,
    expected: &Record,
    directory: &Path,
) -> Result<(), DeferralFailure> {
    publish_using(path, held, expected, directory, |file, terminal| {
        serde_json::to_writer(&mut *file, terminal)
            .map_err(|_| invalid("could not write terminal Devin claim"))
    })
}
pub(super) fn publish_using(
    path: &Path,
    held: &File,
    expected: &Record,
    directory: &Path,
    write: impl FnOnce(&mut File, &Record) -> io::Result<()>,
) -> Result<(), DeferralFailure> {
    let mut temporary = tempfile::Builder::new()
        .prefix(ROLLBACK_TEMP_PREFIX)
        .suffix(ROLLBACK_TEMP_SUFFIX)
        .rand_bytes(ROLLBACK_TEMP_RANDOM)
        .tempfile_in(directory)?;
    private_fs::set_mode(temporary.path(), 0o600)?;
    let terminal = Record {
        version: expected.version,
        claimed_tick_ms: expected.claimed_tick_ms,
        receipt: expected.receipt.clone(),
        body_digest: expected.body_digest.clone(),
        state: State::Undelivered,
        text: None,
    };
    write(temporary.as_file_mut(), &terminal)?;
    #[cfg(test)]
    test_sync::io_event("veto-temp-sync")?;
    temporary.as_file().sync_all()?;
    #[cfg(test)]
    test_sync::io_event("veto-before-publish")?;
    verify_current(path, held, expected)?;
    #[cfg(test)]
    test_sync::io_event("veto-after-verify")?;
    // NamedTempFile::persist atomically replaces on Unix and Windows. The
    // journal serializes conforming writers; the identity check above is not
    // a kernel CAS against a nonconforming external path mutation.
    temporary.persist(path).map_err(|error| error.error)?;
    sync_publication(directory).map_err(|error| DeferralFailure {
        phase: DeferralPhase::TerminalCleanup,
        error,
    })
}
fn verify_current(path: &Path, held: &File, expected: &Record) -> io::Result<()> {
    let mut current = open_record(path, false)?;
    if !private_fs::private_to_owner(&current.metadata()?, 0o077)
        || same_file::Handle::from_file(current.try_clone()?)?
            != same_file::Handle::from_file(held.try_clone()?)?
    {
        return Err(invalid("terminal Devin claim file changed"));
    }
    let record = read_record(
        &mut current,
        &expected.receipt.session,
        &expected.receipt.file,
    )?;
    if record.version != expected.version
        || record.claimed_tick_ms != expected.claimed_tick_ms
        || record.receipt != expected.receipt
        || record.body_digest != expected.body_digest
        || record.state != expected.state
        || record.text != expected.text
    {
        return Err(invalid("terminal Devin claim receipt changed"));
    }
    Ok(())
}
fn sync_publication(directory: &Path) -> io::Result<()> {
    #[cfg(test)]
    test_sync::io_event("veto-dir-sync")?;
    private_fs::sync_dir(directory)
}
