//! Exclusive ownership of Devin inbox messages. Authorization stays with the
//! caller: these operations grant no permission to discover or drive a chat.
//!
//! Both a lifecycle hook and an authenticated managed transport use the same
//! create-new claim. A crash, malformed claim or changed process generation is
//! observable as in doubt; it never makes the original message replayable.

use super::{is_session_id, DevinConfig};
use crate::platform::fs as private_fs;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::{ProcessInfo, ProcessTable, SystemProcesses};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
mod origin;
pub(super) mod recovery;
pub(super) use origin::{retained_exact, staged_origin, StagedOrigin};
#[cfg(test)]
pub(super) mod test_sync;

const CLAIMED: &str = "claimed";
pub(super) const MAX_TEXT: u64 = 512 * 1024;
const MAX_RECORD: u64 = MAX_TEXT * 6 + 4096;
const MAX_BATCH: usize = 32;
const MAX_CLAIMS: usize = 4096;
const ROLLBACK_TEMP_PREFIX: &str = ".devin-rollback-v1-";
const ROLLBACK_TEMP_SUFFIX: &str = ".tmp";
const ROLLBACK_TEMP_RANDOM: usize = 16;
// Cursor's inbox uses the same replay horizon: Relaycast redrives for an hour.
// Only settled tombstones age out; an ambiguous or active claim never does.
const TOMBSTONE_FOR: Duration = Duration::from_secs(24 * 60 * 60);
const SUBMIT_WITHIN: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessBirth {
    pid: i32,
    uid: u32,
    start: u64,
}

impl From<ProcessInfo> for ProcessBirth {
    fn from(process: ProcessInfo) -> Self {
        Self {
            pid: process.pid,
            uid: process.uid,
            start: process.start,
        }
    }
}

impl ProcessBirth {
    fn definitely_dead(&self, table: &dyn ProcessTable) -> bool {
        let table = table.uncached().unwrap_or(table);
        table.process_gone(self.pid)
            || table.zombie(self.pid)
            || table
                .process(self.pid)
                .is_some_and(|p| p.uid != self.uid || p.start != self.start)
    }
    fn live(&self, table: &dyn ProcessTable) -> bool {
        let table = table.uncached().unwrap_or(table);
        !table.zombie(self.pid)
            && table
                .process(self.pid)
                .is_some_and(|p| p.uid == self.uid && p.start == self.start)
    }
}

/// The private layer must authenticate this consumer and its exact session,
/// account and opt-in before claiming, and again immediately before submitting.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Consumer {
    Hook {
        process: ProcessBirth,
    },
    Acp {
        helper: ProcessBirth,
        controller: ProcessBirth,
        child: ProcessBirth,
        generation: String,
    },
}

impl Consumer {
    fn definitely_dead(&self, table: &dyn ProcessTable) -> bool {
        match self {
            Self::Hook { process } => process.definitely_dead(table),
            Self::Acp {
                helper,
                controller,
                child,
                ..
            } => {
                helper.definitely_dead(table)
                    || controller.definitely_dead(table)
                    || child.definitely_dead(table)
            }
        }
    }
    pub fn acp(
        helper: ProcessInfo,
        controller: ProcessInfo,
        child: ProcessInfo,
        generation: &str,
    ) -> io::Result<Self> {
        if helper.uid != controller.uid
            || child.uid != helper.uid
            || child.parent != helper.pid
            || helper.pid <= 0
            || controller.pid <= 0
            || helper.start == 0
            || controller.start == 0
            || child.pid <= 0
            || child.start == 0
            || !valid_generation(generation)
        {
            return Err(invalid("invalid Devin consumer generation"));
        }
        Ok(Self::Acp {
            helper: helper.into(),
            controller: controller.into(),
            child: child.into(),
            generation: generation.into(),
        })
    }

    pub(super) fn hook() -> io::Result<Self> {
        let process = SystemProcesses::default()
            .process(std::process::id() as i32)
            .ok_or_else(|| invalid("could not verify Devin hook process"))?;
        Ok(Self::Hook {
            process: process.into(),
        })
    }

    fn live(&self, table: &dyn ProcessTable) -> bool {
        match self {
            Self::Hook { process } => process.live(table),
            Self::Acp {
                helper,
                controller,
                child,
                ..
            } => helper.live(table) && controller.live(table) && child.live(table),
        }
    }
}

fn valid_generation(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Distinguishes retries by the same still-live consumer. Older records
    /// have no nonce and remain readable, but every new claim gets one.
    #[serde(default)]
    nonce: String,
    session: String,
    file: String,
    digest: String,
    consumer: Consumer,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum State {
    Claimed,
    Submitted,
    Delivered,
    Undelivered,
    InDoubt,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    claimed_tick_ms: u64,
    receipt: Receipt,
    body_digest: String,
    state: State,
    text: Option<String>,
}

#[cfg(unix)]
fn monotonic_ms() -> io::Result<u64> {
    let mut stamp: libc::timespec = unsafe { std::mem::zeroed() };
    // The admission deadline includes suspend, unlike Linux CLOCK_MONOTONIC.
    #[cfg(target_os = "linux")]
    let clock = libc::CLOCK_BOOTTIME;
    #[cfg(target_os = "macos")]
    let clock = libc::CLOCK_MONOTONIC_RAW;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let clock = libc::CLOCK_MONOTONIC;
    if unsafe { libc::clock_gettime(clock, &mut stamp) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let seconds =
        u64::try_from(stamp.tv_sec).map_err(|_| invalid("invalid Devin monotonic clock"))?;
    let nanos =
        u64::try_from(stamp.tv_nsec).map_err(|_| invalid("invalid Devin monotonic clock"))?;
    let tick = seconds
        .checked_mul(1000)
        .and_then(|s| s.checked_add(nanos / 1_000_000))
        .ok_or_else(|| invalid("invalid Devin monotonic clock"))?;
    Ok(test_clock_offset(tick))
}
#[cfg(windows)]
fn monotonic_ms() -> io::Result<u64> {
    Ok(test_clock_offset(unsafe {
        windows_sys::Win32::System::SystemInformation::GetTickCount64()
    }))
}

#[cfg(test)]
thread_local! { static CLOCK_OFFSET: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
fn test_clock_offset(tick: u64) -> u64 {
    #[cfg(test)]
    {
        return CLOCK_OFFSET.with(|offset| tick.saturating_add(offset.get()));
    }
    #[cfg(not(test))]
    {
        tick
    }
}

fn submission_age(record: &Record) -> Option<u64> {
    monotonic_ms().ok()?.checked_sub(record.claimed_tick_ms)
}
fn submission_expired(record: &Record) -> bool {
    !matches!(record.receipt.consumer, Consumer::Hook { .. })
        && submission_age(record).is_some_and(|age| age > SUBMIT_WITHIN.as_millis() as u64)
}

fn awaiting_submission(record: &Record) -> bool {
    // Hooks can wait for a Core advisory before printing. Their process birth
    // remains the liveness fence; the managed helper's admission deadline must
    // not invalidate a hook answer that was positively written later.
    if matches!(record.receipt.consumer, Consumer::Hook { .. }) {
        return true;
    }
    submission_age(record).is_some_and(|age| age <= SUBMIT_WITHIN.as_millis() as u64)
}

pub struct Claim {
    pub receipt: Receipt,
    pub text: String,
    pub(super) path: PathBuf,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

// Core's closed frames place the sender body after the first blank line and
// before a reference-matched closing line. Only reply/authority scaffolding
// and downloaded-attachment presentation lie outside those boundaries. Never
// strip matching-looking lines out of the body. Unframed input is all content.
// policy::frame::body defangs a sender's imitation of the closing line, so
// only Core's own reference-matched delimiter can end the body here.
pub(super) fn body_digest(text: &str) -> String {
    let Some((head, tail)) = text.split_once("\n\n") else {
        return hash(text);
    };
    let header = head.lines().next().unwrap_or("");
    if !crate::relay::delivery::policy::RELAYED_PREFIXES
        .iter()
        .any(|prefix| header.starts_with(prefix))
    {
        return hash(text);
    }
    let Some(reference) = header
        .rsplit_once(" · ref ")
        .and_then(|(_, r)| r.strip_suffix(']'))
    else {
        return hash(text);
    };
    if reference.len() != 12 || !reference.bytes().all(|b| b.is_ascii_hexdigit()) {
        return hash(text);
    }
    let close = crate::relay::delivery::policy::frame::closing_line(reference);
    if tail == close || tail.starts_with(&format!("{close}\n")) {
        return hash("");
    }
    let marker = format!("\n{close}");
    let Some((body, after)) = tail.split_once(&marker) else {
        return hash(text);
    };
    if !after.is_empty() && !after.starts_with('\n') {
        return hash(text);
    }
    hash(body)
}

pub(super) fn staged_body_matches(path: &Path, text: &str) -> io::Result<bool> {
    staged_text(path).map(|old| body_digest(&old) == body_digest(text))
}

fn name_matches(session: &str, name: &str) -> bool {
    is_session_id(session)
        && name.starts_with(&format!("{session}."))
        && name.ends_with(".msg")
        && name.len() <= 300
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn private_dir(path: &Path) -> io::Result<()> {
    let root = path
        .ancestors()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("relay"))
        .and_then(Path::parent)
        .ok_or_else(|| invalid("invalid Devin inbox root"))?;
    private_dir_with(path, root, private_fs::sync_dir)
}

fn private_dir_with(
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

fn open_record(path: &Path, write: bool) -> io::Result<File> {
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

fn journal_lock(inbox: &Path, exclusive: bool) -> io::Result<File> {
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

pub(super) fn route_lock(inbox: &Path) -> io::Result<File> {
    private_dir(inbox)?;
    journal_lock(inbox, true)
}

// Called under the source route lock, before reporting a staged acceptance.
pub(super) fn capacity_locked(inbox: &Path) -> io::Result<bool> {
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

fn claim_count(directory: &Path) -> io::Result<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(directory)?.take(MAX_CLAIMS + 1) {
        entry?;
        count += 1;
    }
    Ok(count)
}

pub(super) fn capacity_outcome(inbox: &Path) -> Option<InjectOutcome> {
    match capacity_locked(inbox) {
        Ok(true) => None,
        Ok(false) => Some(InjectOutcome::Waiting("Devin delivery is paused because its local receipt storage is full. Existing messages are retained.".into())),
        Err(_) => Some(InjectOutcome::Retry("Could not check Devin's local delivery storage.".into())),
    }
}

pub(super) fn staged_exact(
    config: &DevinConfig,
    session: &str,
    message_id: &str,
    text: &str,
) -> bool {
    pending_exact(config, session, message_id).unwrap_or(false)
        && staged_text(&config.inbox().join(message_file(session, message_id)))
            .is_ok_and(|staged| staged == text)
}

fn staged_paths(inbox: &Path, session: &str) -> io::Result<Vec<PathBuf>> {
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

fn staged_text(path: &Path) -> io::Result<String> {
    let mut file = open_record(path, false)?;
    let mut text = String::new();
    (&mut file).take(MAX_TEXT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_TEXT || text.trim().is_empty() {
        return Err(invalid("invalid Devin message size"));
    }
    Ok(text)
}

fn rollback_temporary_name(name: &str) -> bool {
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
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn prune_settled(directory: &Path) -> io::Result<()> {
    recover_rollback_temporaries(directory)?;
    for entry in std::fs::read_dir(directory)?.take(MAX_CLAIMS) {
        let path = entry?.path();
        let old = std::fs::symlink_metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .is_some_and(|age| age >= TOMBSTONE_FOR);
        if !old {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(session) = name.split('.').next() else {
            continue;
        };
        let record = open_record(&path, false).and_then(|mut f| read_record(&mut f, session, name));
        let staged_gone = directory.parent().is_some_and(|inbox| {
            std::fs::symlink_metadata(inbox.join(name))
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        });
        if staged_gone
            && record.is_ok_and(|r| matches!(r.state, State::Delivered | State::Undelivered))
        {
            // A tombstone that cannot be removed still fences replay. It
            // must not prevent unrelated messages from being claimed.
            let _ = std::fs::remove_file(path);
        }
    }
    private_fs::sync_dir(directory)
}

fn read_record(file: &mut File, session: &str, name: &str) -> io::Result<Record> {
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

/// Claim only a message the controller independently knows belongs to its
/// current registered delivery. `message_id` is the Relay message ID, not the
/// delivery ID; the controller must establish that association separately.
/// A session ID alone is not account authority:
/// the global legacy inbox can contain mail staged by another installation.
pub fn claim_exact(
    config: &DevinConfig,
    session: &str,
    message_id: &str,
    expected_text: &str,
    consumer: &Consumer,
) -> io::Result<Option<Claim>> {
    claim_exact_if(config, session, message_id, expected_text, consumer, || {
        true
    })
}

/// Like `claim_exact`, but rechecks the caller's current authority after
/// acquiring the journal lock, immediately before the claim is created.
/// `admit` must use memory-only policy reads and never enter this journal.
pub fn claim_exact_if(
    config: &DevinConfig,
    session: &str,
    message_id: &str,
    expected_text: &str,
    consumer: &Consumer,
    mut admit: impl FnMut() -> bool,
) -> io::Result<Option<Claim>> {
    if message_id.is_empty() {
        return Err(invalid("missing Devin message ID"));
    }
    let inbox = config.inbox();
    let path = inbox.join(message_file(session, message_id));
    let mut claims = claim_using_checked(
        &inbox,
        session,
        consumer,
        vec![path],
        Some(expected_text),
        1,
        &mut publish_record,
        &mut || Ok(admit()),
    )?;
    Ok(claims.pop())
}

/// Pins the exact source-stage object in addition to the caller's policy.
/// This private guard performs no recursive journal acquisition.
pub(super) fn claim_origin_if(
    config: &DevinConfig,
    session: &str,
    message_id: &str,
    text: &str,
    consumer: &Consumer,
    origin: &StagedOrigin,
    mut admit: impl FnMut() -> bool,
) -> io::Result<Option<Claim>> {
    let inbox = config.inbox();
    let path = inbox.join(message_file(session, message_id));
    let mut claims = claim_using_checked(
        &inbox,
        session,
        consumer,
        vec![path.clone()],
        Some(text),
        1,
        &mut publish_record,
        &mut || Ok(origin.matches_checked(&path)? && admit()),
    )?;
    Ok(claims.pop())
}

pub(super) fn claim_in(
    inbox: &Path,
    session: &str,
    consumer: &Consumer,
    limit: usize,
) -> io::Result<Vec<Claim>> {
    if !is_session_id(session) {
        return Err(invalid("invalid Devin session"));
    }
    if limit == 0 {
        return Ok(Vec::new());
    }
    if !matches!(consumer, Consumer::Hook { .. }) {
        return Err(invalid("ACP claims require an exact controller delivery"));
    }
    claim_selected(
        inbox,
        session,
        consumer,
        staged_paths(inbox, session)?
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .is_some_and(|name| !inbox.join(CLAIMED).join(name).exists())
            })
            .collect(),
        None,
        limit.min(MAX_BATCH),
    )
}

fn claim_selected(
    inbox: &Path,
    session: &str,
    consumer: &Consumer,
    paths: Vec<PathBuf>,
    expected: Option<&str>,
    limit: usize,
) -> io::Result<Vec<Claim>> {
    claim_using(
        inbox,
        session,
        consumer,
        paths,
        expected,
        limit,
        &mut publish_record,
    )
}

fn publish_record(file: &mut File, record: &Record, directory: &Path) -> io::Result<()> {
    serde_json::to_writer(&mut *file, record)
        .map_err(|_| invalid("could not write Devin claim"))?;
    file.sync_all()?;
    private_fs::sync_dir(directory)
}

fn claim_nonce() -> io::Result<String> {
    #[cfg(test)]
    test_sync::io_event("claim-nonce")?;
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut nonce = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            nonce.push('-');
        }
        nonce.push_str(&format!("{byte:02x}"));
    }
    Ok(nonce)
}

fn create_claim_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    private_fs::private(&mut options).open(path)
}

fn claim_using(
    inbox: &Path,
    session: &str,
    consumer: &Consumer,
    paths: Vec<PathBuf>,
    expected: Option<&str>,
    limit: usize,
    publish: &mut impl FnMut(&mut File, &Record, &Path) -> io::Result<()>,
) -> io::Result<Vec<Claim>> {
    claim_using_checked(
        inbox,
        session,
        consumer,
        paths,
        expected,
        limit,
        publish,
        &mut || Ok(true),
    )
}

#[allow(clippy::too_many_arguments)]
fn claim_using_checked(
    inbox: &Path,
    session: &str,
    consumer: &Consumer,
    paths: Vec<PathBuf>,
    expected: Option<&str>,
    limit: usize,
    publish: &mut impl FnMut(&mut File, &Record, &Path) -> io::Result<()>,
    admit: &mut impl FnMut() -> io::Result<bool>,
) -> io::Result<Vec<Claim>> {
    if !is_session_id(session) {
        return Err(invalid("invalid Devin session"));
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    private_dir(inbox)?;
    let directory = inbox.join(CLAIMED);
    private_dir(&directory)?;
    // Readers share this lock so they cannot mistake a new record's write
    // window for corruption. A crashed writer leaves an explicitly ambiguous
    // record, which readers report as in doubt after the lock is released.
    let _journal = journal_lock(inbox, true)?;
    prune_settled(&directory)?;
    let count = claim_count(&directory)?;
    if count >= MAX_CLAIMS {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "Devin claim journal is full; messages remain queued",
        ));
    }
    let mut claimed = Vec::new();
    let claimed_tick_ms = monotonic_ms()?;
    let mut slots = MAX_CLAIMS - count;
    let hook = matches!(consumer, Consumer::Hook { .. });
    for staged in paths {
        if slots == 0 || claimed.len() >= limit.min(MAX_BATCH) {
            break;
        }
        let Some(name) = staged
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| name_matches(session, n))
        else {
            continue;
        };
        if directory.join(name).exists() {
            continue;
        }
        let text = match staged_text(&staged) {
            Ok(text) => text,
            Err(_) if hook => continue,
            Err(error) => return Err(error),
        };
        if expected.is_some_and(|expected| text != expected) {
            return Err(invalid(
                "Devin staged content does not match the controller's delivery",
            ));
        }
        if !admit()? {
            return Ok(claimed);
        }
        let nonce = match claim_nonce() {
            Ok(nonce) => nonce,
            Err(_) if hook => continue,
            Err(error) => return Err(error),
        };
        let path = directory.join(name);
        // create_new provides exclusive ownership on Unix AND Windows. Never
        // use an overwriting rename or a check-then-rename as the claim.
        let mut file = match create_claim_file(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) if hook => continue,
            Err(e) => return Err(e),
        };
        slots -= 1;
        let receipt = Receipt {
            nonce,
            session: session.into(),
            file: name.into(),
            digest: hash(&text),
            consumer: consumer.clone(),
        };
        let record = Record {
            version: 2,
            claimed_tick_ms,
            receipt: receipt.clone(),
            body_digest: body_digest(&text),
            state: State::Claimed,
            text: Some(text.clone()),
        };
        let published = publish(&mut file, &record, &directory);
        if let Err(error) = published {
            // The exclusive record may already be visible. Do not leave a
            // live consumer looking as though it received a failed handoff.
            // If this write also fails, an unreadable record or the bounded
            // unsubmitted deadline still reports uncertainty, never a replay.
            let uncertain = Record {
                state: State::InDoubt,
                text: None,
                ..record
            };
            let _ = file
                .seek(SeekFrom::Start(0))
                .and_then(|_| file.set_len(0))
                .and_then(|_| {
                    serde_json::to_writer(&mut file, &uncertain)
                        .map_err(|_| invalid("could not record Devin uncertainty"))
                })
                .and_then(|_| file.sync_all())
                .and_then(|_| private_fs::sync_dir(&directory));
            if hook {
                continue;
            }
            return Err(error);
        }
        // An older hook binary does not understand claims. If its staged
        // bytes cannot be removed, withhold this new handoff rather than
        // giving both versions the text. The durable claim stays uncertain.
        #[cfg(test)]
        let removed = test_sync::remove_stage(&staged).and_then(|_| std::fs::remove_file(&staged));
        #[cfg(not(test))]
        let removed = std::fs::remove_file(&staged);
        if let Err(error) = removed {
            let uncertain = Record {
                state: State::InDoubt,
                text: None,
                ..record
            };
            let _ = file
                .seek(SeekFrom::Start(0))
                .and_then(|_| file.set_len(0))
                .and_then(|_| {
                    serde_json::to_writer(&mut file, &uncertain)
                        .map_err(|_| invalid("could not record Devin uncertainty"))
                })
                .and_then(|_| file.sync_all())
                .and_then(|_| private_fs::sync_dir(&directory));
            if hook {
                continue;
            }
            return Err(error);
        }
        let _ = private_fs::sync_dir(inbox);
        claimed.push(Claim {
            receipt,
            text,
            path,
        });
    }
    Ok(claimed)
}

fn transition(inbox: &Path, receipt: &Receipt, state: State) -> io::Result<()> {
    transition_if(inbox, receipt, state, || true)
}

fn transition_if(
    inbox: &Path,
    receipt: &Receipt,
    state: State,
    admit: impl FnOnce() -> bool,
) -> io::Result<()> {
    if !name_matches(&receipt.session, &receipt.file) {
        return Err(invalid("invalid Devin receipt"));
    }
    let path = inbox.join(CLAIMED).join(&receipt.file);
    let _journal = journal_lock(inbox, true)?;
    let mut file = open_record(&path, true)?;
    file.lock_exclusive()?;
    let mut record = read_record(&mut file, &receipt.session, &receipt.file)?;
    if record.receipt != *receipt {
        return Err(invalid("Devin claim generation changed"));
    }
    if !admit() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Devin admission was revoked",
        ));
    }
    if record.state == state {
        file.sync_all()?;
        if matches!(record.state, State::Delivered | State::Undelivered) {
            cleanup_staged(inbox, receipt);
        }
        return Ok(());
    }
    if record.state == State::Claimed && state == State::Submitted && !awaiting_submission(&record)
    {
        return Err(invalid(
            "Devin claim submission deadline passed; outcome is in doubt",
        ));
    }
    let allowed = record.state == state
        || matches!(
            (&record.state, &state),
            (
                State::Claimed,
                State::Submitted | State::Undelivered | State::InDoubt
            ) | (
                State::Submitted,
                State::Delivered | State::Undelivered | State::InDoubt
            )
        );
    if !allowed {
        return Err(invalid("invalid Devin claim transition"));
    }
    record.state = state;
    if matches!(
        record.state,
        State::Delivered | State::Undelivered | State::InDoubt
    ) {
        record.text = None;
    }
    file.seek(SeekFrom::Start(0))?;
    file.set_len(0)?;
    serde_json::to_writer(&mut file, &record)
        .map_err(|_| invalid("could not settle Devin claim"))?;
    file.sync_all()?;
    if matches!(record.state, State::Delivered | State::Undelivered) {
        cleanup_staged(inbox, receipt);
    }
    Ok(())
}

fn cleanup_staged(inbox: &Path, receipt: &Receipt) {
    let staged = inbox.join(&receipt.file);
    if staged_text(&staged).is_ok_and(|text| hash(&text) == receipt.digest) {
        let _ = std::fs::remove_file(staged);
        let _ = private_fs::sync_dir(inbox);
    }
}

/// Persist immediately before provider submission, after current authorization
/// and held-child checks. A lost response or child disconnect must not replay it.
pub fn submitted(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    transition(&config.inbox(), receipt, State::Submitted)
}

/// Final current-policy check under the acquired journal and claim locks.
/// An already-issued submission is not re-authorized by this operation.
pub fn submitted_if(
    config: &DevinConfig,
    receipt: &Receipt,
    admit: impl FnOnce() -> bool,
) -> io::Result<()> {
    transition_if(&config.inbox(), receipt, State::Submitted, admit)
}

/// Return an exact claim only when the authenticated controller proves no
/// provider write was attempted. Uncertain/lost grants must use `in_doubt`.
/// Staged bytes are durable before the old claim disappears. A crash before
/// that removal leaves the old claim authoritative and cannot replay it.
pub fn defer_unsubmitted(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    defer_origin(config, receipt).map(|_| ())
}
#[derive(Clone, Debug)]
pub(super) enum DeferralPhase {
    BeforeUnlink,
    FenceRestored,
    FenceAwaitingSync,
    VisibleUnknown(StagedOrigin),
    Removed,
}
#[derive(Debug)]
pub(super) struct DeferralFailure {
    pub(super) phase: DeferralPhase,
    error: io::Error,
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
    pub(super) fn into_io(self) -> io::Error {
        io::Error::new(self.error.kind(), self)
    }
}
pub(super) fn defer_origin(config: &DevinConfig, receipt: &Receipt) -> io::Result<StagedOrigin> {
    defer_origin_if(config, receipt, |_| true).map_err(DeferralFailure::into_io)
}
/// Publish Core's renewed source identity while the journal still excludes
/// normal hooks. Removed authority discards the exact restored object instead
/// of exposing a stage that no longer belongs to a queued delivery.
pub(super) fn defer_origin_if(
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
        let terminal = Record {
            state: State::Undelivered,
            text: None,
            ..record
        };
        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        publish_record(&mut file, &terminal, &inbox.join(CLAIMED))?;
        if origin.matches(&staged) {
            std::fs::remove_file(&staged)?;
            private_fs::sync_dir(&inbox)?;
        }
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
enum RollbackFailure {
    Unpublished(io::Error),
    AwaitingSync(io::Error),
}
impl From<io::Error> for RollbackFailure {
    fn from(error: io::Error) -> Self {
        Self::Unpublished(error)
    }
}
fn restore_claim_fence(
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
fn restore_claim_fence_using(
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
pub(super) fn confirm_unwritten_claim(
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

/// The caller must hold a correlated positive provider insertion confirmation.
pub fn delivered(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    transition(&config.inbox(), receipt, State::Delivered)
}

pub fn in_doubt(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    transition(&config.inbox(), receipt, State::InDoubt)
}

/// Only for a confirmed non-submission; revocation never silently requeues it.
pub fn undelivered(config: &DevinConfig, receipt: &Receipt) -> io::Result<()> {
    transition(&config.inbox(), receipt, State::Undelivered)
}

pub fn observe_claim(
    config: &DevinConfig,
    table: &dyn ProcessTable,
    session: &str,
    message_id: &str,
    text: &str,
) -> Option<InjectOutcome> {
    observe(
        &config.inbox(),
        table,
        session,
        &message_file(session, message_id),
        text,
    )
}

/// The legacy queue spelling, retained so an upgrade finds existing mail.
pub fn message_file(session: &str, message_id: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut nonce: String = message_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .take(120)
        .collect();
    if nonce.is_empty() || nonce != message_id {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        message_id.hash(&mut hasher);
        nonce = format!("{nonce}-{:x}", hasher.finish());
    }
    format!("{session}.{nonce}.msg")
}

pub(super) fn observe(
    inbox: &Path,
    table: &dyn ProcessTable,
    session: &str,
    name: &str,
    text: &str,
) -> Option<InjectOutcome> {
    if !name_matches(session, name) {
        return Some(InjectOutcome::Refused(
            "Invalid Devin claim identity.".into(),
        ));
    }
    let path = inbox.join(CLAIMED).join(name);
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return None;
    }
    Some(match journal_lock(inbox, true) {
        Ok(_guard) => observed(
            observation_record(&path, session, name, table),
            table,
            Some(text),
        ),
        Err(error) => observed(Err(error), table, Some(text)),
    })
}

// Core's redrive identifies the Relay message, whose generated reply hints can
// change between attempts. Exact byte checks remain mandatory for managed
// claims/receipts, but do not invalidate an existing source-owned handoff.
// The caller already holds the route/claim journal exclusively.
pub(super) fn observe_source_locked(
    inbox: &Path,
    table: &dyn ProcessTable,
    session: &str,
    name: &str,
    text: &str,
) -> Option<InjectOutcome> {
    let path = inbox.join(CLAIMED).join(name);
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
        return None;
    }
    let record = observation_record(&path, session, name, table);
    Some(match record {
        Ok(record) if record.body_digest != body_digest(text) => InjectOutcome::Refused(
            "The same Devin message ID was reused with a different body.".into(),
        ),
        record => observed(record, table, None),
    })
}

// The caller holds the exclusive journal lock. Only a proven dead incarnation
// or an irrevocably expired unsubmitted helper claim permits lazy scrubbing;
// a transient process lookup failure is not proof of abandonment.
fn observation_record(
    path: &Path,
    session: &str,
    name: &str,
    table: &dyn ProcessTable,
) -> io::Result<Record> {
    let mut record =
        open_record(path, false).and_then(|mut f| read_record(&mut f, session, name))?;
    let abandoned = matches!(record.state, State::Claimed | State::Submitted)
        && (record.receipt.consumer.definitely_dead(table)
            || (record.state == State::Claimed && submission_expired(&record)));
    if abandoned {
        record.state = State::InDoubt;
        record.text = None;
        let mut file = open_record(path, true)?;
        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        publish_record(
            &mut file,
            &record,
            path.parent()
                .ok_or_else(|| invalid("invalid claim directory"))?,
        )?;
    }
    Ok(record)
}

fn observed(
    record: io::Result<Record>,
    table: &dyn ProcessTable,
    text: Option<&str>,
) -> InjectOutcome {
    match record {
        Ok(record) if text.is_some_and(|text| record.receipt.digest != hash(text)) => InjectOutcome::Refused("The same Devin message ID was reused with different content.".into()),
        Ok(record) => match record.state {
            State::Delivered => InjectOutcome::Delivered,
            State::Undelivered => InjectOutcome::Refused("Devin did not receive this message; its claimed route was stopped before submission.".into()),
            State::Claimed if awaiting_submission(&record) && record.receipt.consumer.live(table) => InjectOutcome::Accepted("Devin's bound consumer is preparing this exact message.".into()),
            State::Submitted if record.receipt.consumer.live(table) => InjectOutcome::Accepted("Devin's bound consumer is handling this exact message.".into()),
            _ => InjectOutcome::InDoubt("Devin's message claim has no confirmed outcome; it is not sent again.".into()),
        },
        Err(_) => InjectOutcome::InDoubt("Devin's message claim could not be verified; it is not sent again.".into()),
    }
}

pub(super) fn settle_hook(path: &Path) -> io::Result<()> {
    let migrated;
    let path = if !path.exists() {
        let old = path
            .parent()
            .and_then(|p| p.parent())
            .ok_or_else(|| invalid("invalid legacy hook claim"))?;
        if let Some(current) = super::migrated_legacy_inbox(old) {
            migrated = current.join(CLAIMED).join(
                path.file_name()
                    .ok_or_else(|| invalid("invalid legacy claim name"))?,
            );
            migrated.as_path()
        } else {
            path
        }
    } else {
        path
    };
    let directory = path
        .parent()
        .ok_or_else(|| invalid("invalid hook claim path"))?;
    if directory.file_name().and_then(|n| n.to_str()) != Some(CLAIMED) {
        return Err(invalid("not a hook claim"));
    }
    let inbox = directory
        .parent()
        .ok_or_else(|| invalid("invalid hook inbox"))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| invalid("invalid hook name"))?;
    let session = name
        .split('.')
        .next()
        .ok_or_else(|| invalid("invalid hook session"))?;
    let record = open_record(path, false).and_then(|mut f| read_record(&mut f, session, name))?;
    if !matches!(record.receipt.consumer, Consumer::Hook { .. }) {
        return Err(invalid("claim belongs to ACP"));
    }
    transition(inbox, &record.receipt, State::Submitted)?;
    transition(inbox, &record.receipt, State::Delivered)?;
    // Keep the legacy completion marker too. New readers verify the claim's
    // digest first; an older sender still recognizes the completed handoff.
    let drained = inbox.join(super::DRAINED_DIR);
    private_dir(&drained)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    match private_fs::private(&mut options).open(drained.join(name)) {
        Ok(file) => file.sync_all()?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    super::prune_drained(&drained);
    private_fs::sync_dir(&drained)
}

#[cfg(test)]
mod tests;
