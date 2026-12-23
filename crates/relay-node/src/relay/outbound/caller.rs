//! Naming the session a request comes from.
use crate::relay::daemon::Core;
use crate::relay::sessions::{CallerMiss, DiscoveredSession, SessionDirectory};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How long `settled` waits. Programs that ask who they are give up after 5
/// seconds or more.
const WAIT: Duration = Duration::from_secs(4);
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

/// The session of a caller that was `CallerMiss::Contested`, looked up again
/// until it no longer is or `WAIT` has passed.
pub(super) async fn settled(
    directory: &Arc<dyn SessionDirectory>,
    pid: i32,
) -> Result<DiscoveredSession, CallerMiss> {
    let give_up = Instant::now() + WAIT;
    loop {
        tokio::time::sleep(RETRY).await;
        let found = look_up(directory, pid).await;
        if found != Err(CallerMiss::Contested) || Instant::now() >= give_up {
            return found;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Says `Contested` a number of times, then `after`.
    struct Settles {
        contested: usize,
        after: CallerMiss,
        asked: AtomicUsize,
    }

    impl SessionDirectory for Settles {
        fn sessions(&self) -> Vec<DiscoveredSession> {
            Vec::new()
        }

        fn caller(&self, _: i32) -> Result<DiscoveredSession, CallerMiss> {
            let asked = self.asked.fetch_add(1, Ordering::SeqCst);
            Err(match asked < self.contested {
                true => CallerMiss::Contested,
                false => self.after.clone(),
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_contested_caller_is_looked_up_until_it_settles_or_time_is_up() {
        for (contested, answer, asked) in [
            (0, CallerMiss::Unattributed, 1),
            (3, CallerMiss::Unattributed, 4),
            (usize::MAX, CallerMiss::Contested, 20),
        ] {
            let settles = Arc::new(Settles {
                contested,
                after: CallerMiss::Unattributed,
                asked: AtomicUsize::new(0),
            });
            let directory: Arc<dyn SessionDirectory> = settles.clone();
            let began = Instant::now();
            assert_eq!(settled(&directory, 1).await, Err(answer));
            assert_eq!(settles.asked.load(Ordering::SeqCst), asked);
            assert!(began.elapsed() <= WAIT + RETRY);
        }
    }
}
