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
        #[cfg(test)]
        stage_validation()?;
        let file = open_record(path, false)?;
        let metadata = file.metadata()?;
        Ok(Self {
            file: Arc::new(same_file::Handle::from_file(file)?),
            modified: metadata.modified()?,
            len: metadata.len(),
        })
    }
    pub(super) fn matches(&self, path: &Path) -> bool {
        self.matches_checked(path).unwrap_or(false)
    }
    pub(super) fn matches_checked(&self, path: &Path) -> io::Result<bool> {
        confirmed(Self::at(path)).map(|current| current.is_some_and(|current| current == *self))
    }
}
// A missing/invalid object is confirmed non-authority. An operational error
// cannot prove that the original source-known object ceased to exist.
fn confirmed<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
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
) -> io::Result<bool> {
    let inbox = config.inbox();
    let Some(_journal) = confirmed(journal_lock(&inbox, false))? else {
        return Ok(false);
    };
    let name = message_file(session, message);
    if let Some(origin) = staged {
        // Any existing claim, including unreadable/uncertain/terminal records,
        // outranks a leftover stage object. Permission errors are uncertainty.
        match std::fs::symlink_metadata(inbox.join(CLAIMED).join(&name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => return Ok(false),
            Err(error) => return Err(error),
        }
        let path = inbox.join(&name);
        if !origin.matches_checked(&path)? {
            return Ok(false);
        }
        return confirmed(staged_text(&path)).map(|staged| staged.as_deref() == Some(text));
    }
    let Some(expected) = receipt else {
        return Ok(false);
    };
    let Some(mut file) = confirmed(open_record(&inbox.join(CLAIMED).join(&name), false))? else {
        return Ok(false);
    };
    Ok(
        confirmed(read_record(&mut file, session, &name))?.is_some_and(|record| {
            record.receipt == *expected
                && matches!(record.state, State::Claimed | State::Submitted)
                && record.receipt.digest == hash(text)
                && record.text.as_deref() == Some(text)
        }),
    )
}

#[cfg(test)]
thread_local! {
    static STAGE_VALIDATION: std::cell::Cell<Option<(i32, usize)>> = const { std::cell::Cell::new(None) };
}
#[cfg(test)]
fn stage_validation() -> io::Result<()> {
    STAGE_VALIDATION.with(|slot| match slot.get() {
        Some((code, remaining)) if remaining > 0 => {
            slot.set(Some((code, remaining - 1)));
            Err(io::Error::from_raw_os_error(code))
        }
        _ => Ok(()),
    })
}
#[cfg(test)]
impl StagedOrigin {
    /// A thread-scoped operational failure at the actual stage-open boundary.
    /// Does not change process limits or affect other parallel tests.
    pub(in crate::relay::devin) fn with_validation_error<T>(
        code: i32,
        run: impl FnOnce() -> T,
    ) -> T {
        Self::with_validation_errors(code, usize::MAX, run)
    }
    pub(in crate::relay::devin) fn with_validation_errors<T>(
        code: i32,
        attempts: usize,
        run: impl FnOnce() -> T,
    ) -> T {
        struct Restore(Option<(i32, usize)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                STAGE_VALIDATION.with(|slot| slot.set(self.0));
            }
        }
        let restore = Restore(STAGE_VALIDATION.with(|slot| slot.replace(Some((code, attempts)))));
        let result = run();
        drop(restore);
        result
    }
}
