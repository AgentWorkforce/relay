//! Naming the session a request comes from.
use crate::relay::daemon::Core;
use crate::relay::sessions::{CallerMiss, Contest, DiscoveredSession, SessionDirectory};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How long after a request arrives a contested caller is still looked up
/// again. The look that finds it contested counts, but is not cut short.
/// A competing command that was still in the foreground when the caller
/// started must end before its chat can be ruled out. Antigravity caller
/// lookups can also be slow while verifying its installed app bundle.
pub(crate) const WAIT: Duration = Duration::from_secs(12);
/// How often it looks again. Every look proves the caller anew.
const RETRY: Duration = Duration::from_millis(200);

/// The supported live session the process `pid` runs inside, as the
/// session directory walks up to it. The relay-send socket names its caller
/// with this, and the bridge uses it to keep sessions from sending as the
/// person (`relay::person_guard`). A walk that could not finish names no
/// session.
pub(crate) async fn caller_session(core: &Core, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
    let directory = core.plugins.sessions.clone();
    tokio::task::spawn_blocking(move || directory.caller(pid))
        .await
        .unwrap_or_else(|_| {
            crate::relay::diagnostics::attribution_refused(pid, "socket_caller_lookup_failed");
            Err(CallerMiss::NotASession)
        })
}

/// The session of a caller found contested, looked up again until it no longer
/// is. One that still is at `give_up`, or whose lookup has not finished by
/// then, is nobody's.
pub(super) async fn settled(
    directory: &Arc<dyn SessionDirectory>,
    mut contest: Contest,
    give_up: Instant,
) -> Result<DiscoveredSession, CallerMiss> {
    let pid = contest.caller.pid;
    let settles = async {
        loop {
            tokio::time::sleep(RETRY).await;
            let directory = directory.clone();
            let look = tokio::task::spawn_blocking(move || directory.caller_again(&contest));
            match look.await.unwrap_or_else(|_| {
                crate::relay::diagnostics::attribution_refused(pid, "socket_caller_recheck_failed");
                Err(CallerMiss::Unattributed)
            }) {
                Err(CallerMiss::Contested(still)) => contest = *still,
                found => return found,
            }
        }
    };
    tokio::time::timeout_at(give_up, settles)
        .await
        .unwrap_or_else(|_| {
            crate::relay::diagnostics::attribution_refused(
                pid,
                "socket_contested_lookup_timed_out",
            );
            Err(CallerMiss::Unattributed)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::process::ProcessInfo;
    use crate::relay::store::{SessionKind, Target};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A caller contested between `left` sessions.
    fn contest(left: usize) -> Contest {
        let process = |pid| ProcessInfo {
            pid,
            parent: pid - 1,
            uid: 501,
            start: 100,
        };
        Contest {
            caller: process(7),
            host: process(6),
            child: process(7),
            sessions: vec!["chat".into(); left],
        }
    }

    /// Rules out one session at every look, each of which takes `look`, and
    /// names the last one left.
    struct Settles {
        look: Duration,
        asked: AtomicUsize,
    }

    impl SessionDirectory for Settles {
        fn sessions(&self) -> Vec<DiscoveredSession> {
            Vec::new()
        }

        fn caller_again(&self, before: &Contest) -> Result<DiscoveredSession, CallerMiss> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.look);
            match before.sessions.len() - 1 {
                1 => Ok(named()),
                left => Err(CallerMiss::Contested(Box::new(contest(left)))),
            }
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

    async fn settle(sessions: usize, look: Duration, wait: Duration) -> (bool, usize, Duration) {
        let settles = Arc::new(Settles {
            look,
            asked: AtomicUsize::new(0),
        });
        let directory: Arc<dyn SessionDirectory> = settles.clone();
        let began = Instant::now();
        let found = settled(&directory, contest(sessions), began + wait).await;
        assert!(matches!(found, Ok(_) | Err(CallerMiss::Unattributed)));
        let asked = settles.asked.load(Ordering::SeqCst);
        (found == Ok(named()), asked, began.elapsed())
    }

    /// Each look starts from what the one before it found.
    #[tokio::test(start_paused = true)]
    async fn a_contested_caller_is_looked_up_until_it_settles_or_time_is_up() {
        assert_eq!(settle(2, Duration::ZERO, WAIT).await, (true, 1, RETRY));
        assert_eq!(settle(5, Duration::ZERO, WAIT).await, (true, 4, RETRY * 4));
        // A live Antigravity probe failed after three seconds, 124 ms before
        // the competing command ended. It must still be retried then.
        assert_eq!(
            settle(17, Duration::ZERO, WAIT).await,
            (true, 16, RETRY * 16)
        );
        // A competing command that ends after eleven seconds clears the
        // contest before the client gives up.
        assert_eq!(
            settle(56, Duration::ZERO, WAIT).await,
            (true, 55, RETRY * 55)
        );
        let (found, asked, waited) = settle(99, Duration::ZERO, WAIT).await;
        let looks = (WAIT.as_millis() / RETRY.as_millis()) as usize;
        assert!(!found && (looks - 2..=looks).contains(&asked), "{asked}");
        assert_eq!(waited, WAIT);
    }

    /// A lookup that outlasts the time left names nobody, even if it succeeds.
    #[tokio::test]
    async fn a_contested_caller_is_not_waited_for_past_its_time() {
        let look = Duration::from_secs(1);
        let (found, asked, waited) = settle(2, look, RETRY * 2).await;
        assert!(!found && asked == 1, "{asked}");
        assert!(waited < look, "{waited:?}");
    }
}
