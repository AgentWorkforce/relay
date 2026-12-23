//! Naming the session a request comes from.
use crate::relay::daemon::Core;
use crate::relay::process::ProcessInfo;
use crate::relay::sessions::{CallerMiss, DiscoveredSession, SessionDirectory};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How long naming a contested caller may take, its first look included.
/// Programs that ask who they are give up after 5 seconds or more.
pub(super) const WAIT: Duration = Duration::from_secs(3);
/// How often it looks again. Every look proves the caller anew.
const RETRY: Duration = Duration::from_millis(200);

/// The supported live session the process `pid` runs inside, as the
/// session directory walks up to it. The relay-send socket names its caller
/// with this, and the bridge uses it to keep sessions from sending as the
/// person (`relay::person_guard`). A walk that could not finish names no
/// session.
pub(crate) async fn caller_session(core: &Core, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
    look_up(&core.plugins.sessions, pid).await
}

async fn look_up(
    directory: &Arc<dyn SessionDirectory>,
    pid: i32,
) -> Result<DiscoveredSession, CallerMiss> {
    let directory = directory.clone();
    tokio::task::spawn_blocking(move || directory.caller(pid))
        .await
        .unwrap_or(Err(CallerMiss::NotASession))
}

/// The session of `caller`, the process `pid`, which was
/// `CallerMiss::Contested`: looked up again until it no longer is, or until
/// `give_up`. A process that has ended names nobody, though its number may by
/// then be another's.
pub(super) async fn settled(
    directory: &Arc<dyn SessionDirectory>,
    pid: i32,
    caller: ProcessInfo,
    give_up: Instant,
) -> Result<DiscoveredSession, CallerMiss> {
    while Instant::now() + RETRY < give_up {
        tokio::time::sleep(RETRY).await;
        let found = look_up(directory, pid).await;
        let directory = directory.clone();
        let same = tokio::task::spawn_blocking(move || directory.is_still(pid, &caller)).await;
        if !same.unwrap_or(false) {
            return Err(CallerMiss::Unattributed);
        }
        if !matches!(found, Err(CallerMiss::Contested(_))) {
            return found;
        }
    }
    Err(CallerMiss::Contested(caller))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::store::{SessionKind, Target};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CALLER: ProcessInfo = ProcessInfo {
        pid: 7,
        parent: 6,
        uid: 501,
        start: 100,
    };

    /// Says `Contested` a number of times, then names a session. The caller
    /// runs until it has been asked for `ends` times.
    struct Settles {
        contested: usize,
        ends: usize,
        asked: AtomicUsize,
    }

    impl SessionDirectory for Settles {
        fn sessions(&self) -> Vec<DiscoveredSession> {
            Vec::new()
        }

        fn caller(&self, _: i32) -> Result<DiscoveredSession, CallerMiss> {
            match self.asked.fetch_add(1, Ordering::SeqCst) < self.contested {
                true => Err(CallerMiss::Contested(CALLER)),
                false => Ok(named()),
            }
        }

        fn is_still(&self, _: i32, caller: &ProcessInfo) -> bool {
            *caller == CALLER && self.asked.load(Ordering::SeqCst) < self.ends
        }
    }

    fn named() -> DiscoveredSession {
        DiscoveredSession {
            target: Target::new(SessionKind::Antigravity, "chat"),
            title: "chat".into(),
            directory: None,
            updated_at_ms: None,
            live: true,
            host: None,
            holder: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_contested_caller_is_looked_up_until_it_settles_ends_or_time_is_up() {
        let contested = || Err(CallerMiss::Contested(CALLER));
        for (times, ends, answer, asked) in [
            (0, usize::MAX, Ok(named()), 1),
            (3, usize::MAX, Ok(named()), 4),
            // Its number was given to another process, which is in a chat.
            (3, 4, Err(CallerMiss::Unattributed), 4),
            (9, 2, Err(CallerMiss::Unattributed), 2),
            (usize::MAX, usize::MAX, contested(), 14),
        ] {
            let settles = Arc::new(Settles {
                contested: times,
                ends,
                asked: AtomicUsize::new(0),
            });
            let directory: Arc<dyn SessionDirectory> = settles.clone();
            let began = Instant::now();
            assert_eq!(settled(&directory, 7, CALLER, began + WAIT).await, answer);
            assert_eq!(settles.asked.load(Ordering::SeqCst), asked);
            assert!(began.elapsed() < WAIT);
        }
    }
}
