//! Exclusive ownership of Devin inbox messages. Authorization stays with the
//! caller: these operations grant no permission to discover or drive a chat.
//!
//! Both a lifecycle hook and an authenticated managed transport use the same
//! create-new claim. A crash, malformed claim or changed process generation is
//! observable as in doubt; it never makes the original message replayable.

use super::{is_session_id, DevinConfig};
use crate::platform::fs as private_fs;
use crate::relay::inject::InjectOutcome;
use crate::relay::process::ProcessTable;
use fs2::FileExt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

mod claim;
mod deferral;
mod observe;
mod origin;
pub(super) mod recovery;
mod storage;
mod terminal_cleanup;
mod terminal_publish;
#[cfg(test)]
pub(super) mod test_sync;
mod types;

pub(super) use claim::claim_in;
pub(super) use claim::claim_origin_if;
pub use claim::{
    claim_exact, claim_exact_if, delivered, in_doubt, submitted, submitted_if, undelivered,
};
#[cfg(test)]
use claim::{claim_nonce, claim_using, create_claim_file};
use claim::{publish_record, transition};
pub use deferral::defer_unsubmitted;
pub(super) use deferral::{confirm_unwritten_claim, defer_origin_if};
#[cfg(test)]
use deferral::{restore_claim_fence, restore_claim_fence_using, RollbackFailure};
pub(super) use deferral::{DeferralFailure, DeferralPhase};
#[cfg(test)]
use observe::observe;
pub use observe::observe_claim;
pub(super) use observe::{observe_source_locked, settle_hook};
pub(super) use origin::{retained_exact, staged_origin, StagedOrigin};
#[cfg(test)]
use storage::capacity_locked;
pub use storage::pending_exact;
pub(super) use storage::{capacity_outcome, route_lock, staged_exact};
use storage::{
    claim_count, journal_lock, open_record, private_dir, prune_settled, read_record, staged_paths,
    staged_text,
};
#[cfg(test)]
use storage::{private_dir_with, rollback_temporary_name};
use types::{awaiting_submission, hash, invalid, name_matches, submission_expired, Record, State};
pub(super) use types::{body_digest, staged_body_matches, MAX_TEXT};
pub use types::{message_file, Claim, Consumer, ProcessBirth, Receipt};

const CLAIMED: &str = "claimed";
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

#[cfg(test)]
mod tests;
