//! Opening Aside for a message, where the person allows it on this computer
//! (`store_settings::ASIDE_OPEN_TO_DELIVER`).
//!
//! What opens it is `aside account list`, which changes no chat: like every Aside command, it opens a closed browser and waits up to a
//! minute for it. The message itself is handed over only afterwards, by the
//! ordinary route, so a start that fails can never leave a message's fate
//! unknown.
//!
//! One start serves every message waiting. A start that brings up nothing
//! (signed out, an update prompt, a locked desktop) is not repeated for each
//! message or each look, but after a pause that grows; the person opening
//! Aside ends the wait at any time. This is kept in memory, so a core that
//! restarts may try once more.

use super::*;
use crate::relay::openclaw::relay_tools::cli::run_unread;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

const OPENING: &str = "Opening Aside to deliver this message.";
const NOT_UP: &str = "Agent Relay opened Aside, but it did not start or was closed again. \
                      Waiting for Aside to be opened.";

/// How long after one start another may be made, by how many in a row
/// brought up no daemon. A person who quits Aside is also left alone for the
/// first of these.
const PAUSES: [Duration; 3] = [
    Duration::from_secs(15 * 60),
    Duration::from_secs(60 * 60),
    Duration::from_secs(4 * 60 * 60),
];

/// Whether a message for the chat with this id may open Aside.
pub type MayOpen = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Runs the command that opens Aside. Its output is not read: the browser it
/// starts may hold that open for as long as it runs.
fn start(cli: &Cli, timeout: Duration) -> Result<(), RunError> {
    const OPEN: [&str; 3] = ["account", "list", "--json"];
    // A browser started inside the core's job would close with the core. A
    // job that lets nothing leave refuses the start; then it runs inside.
    #[cfg(windows)]
    {
        let mut outside = cli.command(&OPEN);
        crate::platform::process::leave_job(&mut outside);
        match run_unread(outside, timeout) {
            Err(RunError::Missing) => {}
            ran => return ran,
        }
    }
    run_unread(command(cli, &OPEN), timeout)
}

#[derive(Default)]
struct Starts {
    /// A start is under way.
    opening: bool,
    last: Option<Instant>,
    /// Starts since the daemon was last seen.
    fruitless: usize,
    /// How far tests moved the clock on.
    skipped: Duration,
}

impl Starts {
    fn now(&self) -> Instant {
        Instant::now() + self.skipped
    }
}

/// Shared by every copy of one core's `AsideConfig`.
#[derive(Default)]
pub struct Opener {
    may: Mutex<Option<MayOpen>>,
    starts: Mutex<Starts>,
}

impl std::fmt::Debug for Opener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Opener")
    }
}

impl Opener {
    fn starts(&self) -> MutexGuard<'_, Starts> {
        self.starts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets who may open Aside. Until then nothing may.
    pub fn allow(&self, may: MayOpen) {
        *self.may.lock().unwrap_or_else(PoisonError::into_inner) = Some(may);
    }

    pub(super) fn may_open(&self, id: &str) -> bool {
        let may = self
            .may
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        may.is_some_and(|may| may(id))
    }

    /// Whether a start is under way: Aside may be up and not yet ready.
    pub(super) fn opening(&self) -> bool {
        self.starts().opening
    }

    /// The daemon runs: the next start is again a first one.
    pub(super) fn seen(&self) {
        self.starts().fruitless = 0;
    }

    /// Starts Aside, unless a start is under way or was made too recently,
    /// and says what the message waits for. Returns at once.
    pub(super) fn open(self: &Arc<Self>, cli: Cli, timeout: Duration) -> &'static str {
        let mut starts = self.starts();
        if starts.opening {
            return OPENING;
        }
        let now = starts.now();
        if let Some(last) = starts.last {
            let pause = PAUSES[starts.fruitless.saturating_sub(1).min(PAUSES.len() - 1)];
            if now.saturating_duration_since(last) < pause {
                return NOT_UP;
            }
        }
        starts.last = Some(now);
        starts.fruitless += 1;
        starts.opening = true;
        drop(starts);
        let opener = self.clone();
        let started = std::thread::Builder::new()
            .name("aside-open".into())
            .spawn(move || {
                // Its answer lists the person's accounts and is dropped.
                // Whether Aside came up is read from the kernel.
                let _ = start(&cli, timeout);
                opener.starts().opening = false;
            });
        if started.is_err() {
            self.starts().opening = false;
        }
        OPENING
    }

    #[cfg(all(test, unix))]
    pub(super) fn skip(&self, time: Duration) {
        self.starts().skipped += time;
    }
}
