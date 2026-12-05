//! Coalesce expensive verification only while a path names the same binary.
//! No map lock is held during verification, and no trust exists until the
//! verifier succeeds and the file identity is checked again.
//!
//! A verdict is reused for a limited time. An acceptance is checked again
//! after `TRUST_FOR`, so a signature whose certificate has since expired (an
//! untimestamped one) stops being trusted. A rejection is retried after
//! `REJECT_FOR`, so a file that could not be verified for a moment (busy,
//! briefly unreadable) is not refused until it changes or the process ends.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long an accepted file stays accepted without verifying it again.
const TRUST_FOR: Duration = Duration::from_secs(10 * 60);
/// How long a rejected file stays rejected without verifying it again.
const REJECT_FOR: Duration = Duration::from_secs(30);

struct Flight<I> {
    identity: I,
    verdict: OnceLock<(bool, Instant)>,
}

impl<I> Flight<I> {
    fn new(identity: I) -> Arc<Self> {
        Arc::new(Self {
            identity,
            verdict: OnceLock::new(),
        })
    }
}

pub(super) struct Cache<I> {
    paths: Mutex<HashMap<PathBuf, Arc<Flight<I>>>>,
    trust_for: Duration,
    reject_for: Duration,
}
impl<I> Default for Cache<I> {
    fn default() -> Self {
        Self::with_lifetimes(TRUST_FOR, REJECT_FOR)
    }
}
impl<I> Cache<I> {
    fn with_lifetimes(trust_for: Duration, reject_for: Duration) -> Self {
        Self {
            paths: Mutex::new(HashMap::new()),
            trust_for,
            reject_for,
        }
    }
}
impl<I: Copy + Eq> Cache<I> {
    pub(super) fn trusted(
        &self,
        path: &Path,
        identity: impl Fn(&Path) -> Option<I>,
        verify: impl FnOnce(&Path) -> bool,
    ) -> bool {
        let Some(before) = identity(path) else {
            return false;
        };
        let flight = {
            let mut paths = self
                .paths
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let flight = paths
                .entry(path.into())
                .or_insert_with(|| Flight::new(before));
            // An unfinished verification is shared; a finished one only
            // until its verdict's lifetime ends.
            let expired = flight.verdict.get().is_some_and(|(trusted, at)| {
                at.elapsed()
                    >= if *trusted {
                        self.trust_for
                    } else {
                        self.reject_for
                    }
            });
            if flight.identity != before || expired {
                *flight = Flight::new(before);
            }
            flight.clone()
        };
        let (trusted, _) = *flight.verdict.get_or_init(|| {
            let valid = verify(path);
            (identity(path) == Some(before) && valid, Instant::now())
        });
        // Waiting for another caller must not lend its old verdict to a
        // replaced file. The old flight never overwrites a newer identity.
        trusted && identity(path) == Some(before)
    }
}

#[cfg(test)]
mod tests;
