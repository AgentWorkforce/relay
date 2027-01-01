//! Private filesystem transport, locking, descriptors, receipts, and journals.

use super::model::{
    refused, uncertain, waiting, Descriptor, Input, MobileClaim, Offer, Paths, Receipt, Record,
};
use crate::platform::fs;
use crate::relay::{
    harness::claude::channel,
    inject::InjectOutcome,
    process::{ProcessInfo, ProcessTable},
};
use serde::Serialize;
use std::{
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{Duration, Instant},
};

pub(super) const LOCK_WAIT: Duration = Duration::from_secs(2);

pub(crate) struct MobileRoute {
    _lock: RouteLock,
    paths: Paths,
    input: Input,
    existing: bool,
}

pub(super) struct RouteLock(std::fs::File);

impl Drop for RouteLock {
    fn drop(&mut self) {
        // A concurrent fork can retain the descriptor briefly before exec.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

impl MobileRoute {
    pub(crate) fn claim(&self) -> Result<(), InjectOutcome> {
        // Repeat the durability barrier even if a failed save left the
        // claim's rename visible.
        if save(
            &self.paths,
            &self.paths.mobile(&self.input),
            &MobileClaim {
                binding: self.input.binding.clone(),
                journal: self.paths.journal.clone(),
            },
        )
        .is_err()
        {
            self.release_unsubmitted();
            return Err(waiting());
        }
        Ok(())
    }

    /// The caller still holds both locks and has not committed the queue.
    pub(crate) fn release_unsubmitted(&self) {
        if !self.existing && std::fs::remove_file(self.paths.mobile(&self.input)).is_ok() {
            let _ = fs::sync_dir(&self.paths.shared(&self.input));
        }
    }
}

/// Ancestors may be root-owned read-only paths, or sticky system temp dirs.
/// The transport objects themselves must be private to this OS user.
pub(super) fn private(path: &Path, directory: bool) -> io::Result<std::fs::Metadata> {
    if !path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let uid = crate::relay::peer::current_uid();
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
        || (directory && !metadata.is_dir())
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    for parent in path.ancestors().skip(1) {
        let m = std::fs::symlink_metadata(parent)?;
        if m.file_type().is_symlink()
            || !m.is_dir()
            || (m.uid() != 0 && m.uid() != uid)
            || (m.mode() & 0o022 != 0 && !(m.mode() & 0o1000 != 0 && m.uid() == 0))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(metadata)
}

pub(super) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let before = private(path, false)?;
    if !before.is_file() || before.len() > 16 * 1024 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let after = file.metadata()?;
    if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut bytes = Vec::new();
    file.take(16 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 16 * 1024 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn optional<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match read_json(path) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn descriptor(paths: &Paths, sid: &str) -> Result<Option<Descriptor>, InjectOutcome> {
    let path = paths.descriptor(sid);
    let Some(d): Option<Descriptor> = optional(&path).map_err(|_| refused())? else {
        return Ok(None);
    };
    private(&paths.registry, true).map_err(|_| refused())?;
    if !d.valid_for(sid) {
        return Err(refused());
    }
    private(&d.directory, true).map_err(|_| refused())?;
    private(&d.receipts, true).map_err(|_| refused())?;
    let log = private(&channel::log_path(&d.directory, sid), false).map_err(|_| refused())?;
    if !log.is_file() {
        return Err(refused());
    }
    let fifo = private(&channel::input_path(&d.directory, sid), false).map_err(|_| refused())?;
    if !fs::is_fifo(&fifo.file_type()) {
        return Err(refused());
    }
    Ok(Some(d))
}

pub(super) fn live(d: &Descriptor, table: &dyn ProcessTable) -> Option<(ProcessInfo, ProcessInfo)> {
    let table = table.uncached().unwrap_or(table);
    let runtime = table.process(d.runtime_pid)?;
    let child = table.process(d.child_pid)?;
    let uid = crate::relay::peer::current_uid();
    (runtime.uid == uid
        && child.uid == uid
        && child.parent == runtime.pid
        && !table.zombie(runtime.pid)
        && !table.zombie(child.pid))
    .then_some((runtime, child))
}

pub(super) fn receipt(
    d: &Descriptor,
    input: &Input,
    digest: &str,
) -> Result<Option<InjectOutcome>, ()> {
    let path = d.receipts.join(format!("{}.json", input.uuid));
    let Some(r): Option<Receipt> = optional(&path).map_err(|_| ())? else {
        return Ok(None);
    };
    if r.version != 1
        || r.session_id != input.binding.session_id
        || r.uuid != input.uuid
        || r.digest != digest
        || r.instance_id != d.instance_id
    {
        return Ok(Some(refused()));
    }
    Ok(Some(match r.state.as_str() {
        "accepted" | "completed" | "failed" => InjectOutcome::Delivered,
        _ => uncertain(),
    }))
}

pub(super) fn durable_dirs(path: &Path, home: &Path) -> io::Result<()> {
    durable_dirs_with(path, home, fs::sync_dir)
}

pub(super) fn durable_dirs_with(
    path: &Path,
    home: &Path,
    sync: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<()> {
    fs::create_private_dir_all(path)?;
    private(path, true)?;
    // Sync the homes of all links Core can create, up to the configured
    // home or a system-owned boundary Core cannot write. Include existing
    // links left visible by an earlier failed sync or a concurrent writer.
    let uid = crate::relay::peer::current_uid();
    for directory in path.ancestors().skip(1) {
        let metadata = std::fs::symlink_metadata(directory)?;
        if metadata.uid() != uid && metadata.mode() & 0o022 == 0 {
            break;
        }
        sync(directory)?;
        if directory == home {
            break;
        }
    }
    Ok(())
}

pub(super) fn save(paths: &Paths, path: &Path, record: &impl Serialize) -> io::Result<()> {
    #[cfg(test)]
    super::tests::save_fault(path)?;
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    durable_dirs(parent, &paths.home)?;
    fs::write_atomic(
        path,
        &serde_json::to_vec(record).map_err(|_| io::ErrorKind::InvalidData)?,
    )
}

pub(super) fn mobile_claim(
    paths: &Paths,
    input: &Input,
) -> Result<Option<MobileClaim>, InjectOutcome> {
    let claim: Option<MobileClaim> = optional(&paths.mobile(input)).map_err(|_| waiting())?;
    if claim
        .as_ref()
        .is_some_and(|claim| claim.binding != input.binding)
    {
        return Err(refused());
    }
    Ok(claim)
}

pub(super) fn other_route(paths: &Paths, input: &Input, prefer_existing: bool) -> Option<Offer> {
    match mobile_claim(paths, input) {
        Ok(Some(claim)) if claim.journal != paths.journal || !prefer_existing => {
            Some(Offer::Outcome(waiting()))
        }
        Err(outcome) => Some(Offer::Outcome(outcome)),
        _ if prefer_existing => Some(Offer::Absent),
        _ => None,
    }
}

pub(super) fn lock_route(paths: &Paths, input: &Input) -> Result<RouteLock, InjectOutcome> {
    let directory = paths.shared(input);
    durable_dirs(&directory, &paths.home).map_err(|_| waiting())?;
    fs::lock_exclusive_bounded(&directory.join(".lock"), LOCK_WAIT)
        .map(RouteLock)
        .map_err(|_| waiting())
}

pub(super) fn lock_mobile_route(paths: Paths, input: Input) -> Result<MobileRoute, InjectOutcome> {
    let lock = lock_route(&paths, &input)?;
    if let Some(record) = prior_record(&paths, &input)? {
        return Err(match settled_record(&record, &input) {
            Offer::Outcome(outcome) => outcome,
            _ => waiting(),
        });
    }
    let claim = mobile_claim(&paths, &input)?;
    if claim
        .as_ref()
        .is_some_and(|claim| claim.journal != paths.journal)
    {
        return Err(waiting());
    }
    Ok(MobileRoute {
        _lock: lock,
        paths,
        input,
        existing: claim.is_some(),
    })
}

/// Read-only discovery must not make ordinary routes depend on writable
/// managed storage, a descriptor, or another delivery's session lock.
pub(super) fn prior_record(paths: &Paths, input: &Input) -> Result<Option<Record>, InjectOutcome> {
    let mut prior: Option<Record> = None;
    let mut unreadable = false;
    for path in [
        paths.record(input),
        paths.shared(input).join(format!("{}.json", input.uuid)),
    ] {
        let record = match optional::<Record>(&path) {
            Ok(record) => record,
            Err(_) => {
                unreadable = true;
                continue;
            }
        };
        if let Some(record) = record {
            merge_prior_record(&mut prior, record, input)?;
        }
    }
    if unreadable && !prior.as_ref().is_some_and(|record| record.attempted) {
        return Err(waiting());
    }
    Ok(prior)
}

fn merge_prior_record(
    prior: &mut Option<Record>,
    record: Record,
    input: &Input,
) -> Result<(), InjectOutcome> {
    if !record.matches(input) {
        return Err(refused());
    }
    if let Some(old) = prior
        .as_ref()
        .filter(|old| old.attempted && record.attempted)
    {
        if old.digest != record.digest || old.descriptor != record.descriptor {
            return Err(uncertain());
        }
    }
    if prior.as_ref().is_none_or(|old| !old.attempted) {
        *prior = Some(record);
    }
    Ok(())
}

pub(super) fn settled_record(record: &Record, input: &Input) -> Offer {
    if record.attempted {
        Offer::Outcome(if accepted(record, input) {
            InjectOutcome::Delivered
        } else {
            uncertain()
        })
    } else {
        Offer::Ready
    }
}

pub(super) fn accepted(record: &Record, input: &Input) -> bool {
    matches!(
        receipt(&record.descriptor, input, &record.digest),
        Ok(Some(InjectOutcome::Delivered))
    )
}

fn observation_lock(paths: &Paths, input: &Input) -> io::Result<Option<std::fs::File>> {
    let path = paths.shared(input).join(".lock");
    let before = private(&path, false)?;
    if !before.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let after = file.metadata()?;
    if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    match fs2::FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(Some(file)),
        Err(error) if fs::lock_held(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn observe_record(paths: &Paths, record: &Record, input: &Input) -> Offer {
    if !record.attempted {
        return Offer::Ready;
    }
    if accepted(record, input) {
        return Offer::Outcome(InjectOutcome::Delivered);
    }
    // A write-ahead marker is not yet evidence of a completed/abandoned
    // attempt. Never terminally fail it while its writer can roll back a
    // proven zero-byte denial. This never creates a lock file or waits.
    let _lock = match observation_lock(paths, input) {
        Ok(None) => return Offer::Outcome(waiting()),
        Ok(Some(lock)) => lock,
        Err(_) => return Offer::Outcome(uncertain()),
    };
    match prior_record(paths, input) {
        Ok(Some(current)) => settled_record(&current, input),
        Ok(None) => Offer::Outcome(uncertain()),
        Err(outcome) => Offer::Outcome(outcome),
    }
}

pub(super) fn check_initial_offer(
    paths: &Paths,
    input: &Input,
    has_admit: bool,
    prefer_existing: bool,
) -> Option<Offer> {
    let initial = match prior_record(paths, input) {
        Ok(record) => record,
        Err(outcome) => return Some(Offer::Outcome(outcome)),
    };
    if let Some(record) = initial.as_ref().filter(|record| record.attempted) {
        return Some(observe_record(paths, record, input));
    }
    if initial.is_none() {
        if let Some(other) = other_route(paths, input, prefer_existing) {
            return Some(other);
        }
    }
    // A read-only probe with no receiver or selection leaves ordinary
    // delivery available without creating managed state.
    match descriptor(paths, &input.binding.session_id) {
        Ok(None) if initial.is_none() => Some(if has_admit {
            Offer::Outcome(waiting())
        } else {
            Offer::Absent
        }),
        Err(outcome) => Some(Offer::Outcome(outcome)),
        _ => None,
    }
}

pub(super) fn resolve_locked_descriptor(
    paths: &Paths,
    input: &Input,
    prior: Option<&Record>,
    has_admit: bool,
) -> Result<(Option<Descriptor>, Descriptor), Offer> {
    let current = descriptor(paths, &input.binding.session_id).map_err(Offer::Outcome)?;
    let Some(held) = prior.map(|r| &r.descriptor).or(current.as_ref()).cloned() else {
        return Err(if prior.is_some() || has_admit {
            Offer::Outcome(waiting())
        } else {
            Offer::Absent
        });
    };
    if private(&held.receipts, true).is_err() {
        return Err(Offer::Outcome(refused()));
    }
    Ok((current, held))
}

pub(super) fn wait_for_receipt(
    record: &Record,
    input: &Input,
    table: &dyn ProcessTable,
    processes: (ProcessInfo, ProcessInfo),
    timeout: Duration,
) -> Offer {
    let deadline = Instant::now() + timeout;
    loop {
        if accepted(record, input) {
            return Offer::Outcome(InjectOutcome::Delivered);
        }
        if Instant::now() >= deadline || live(&record.descriptor, table) != Some(processes) {
            return Offer::Outcome(uncertain());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
