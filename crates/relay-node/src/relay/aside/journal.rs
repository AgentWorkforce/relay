//! Receipts for messages handed to `aside session queue`, which takes no
//! idempotency key: one small file per message, created before the command
//! runs. While it exists the message is never sent again. It holds no text.

use crate::platform::fs as pfs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Longer than any delivery is offered again.
const KEEP_SECONDS: i64 = 90 * 24 * 60 * 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    /// The command was about to run, or ran without a clear end.
    Pending,
    /// Aside took the message.
    Accepted,
    /// The message was seen in a turn.
    Delivered,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct Entry {
    pub state: State,
    /// When the hand-over began, in Unix seconds.
    pub at: i64,
}

impl Entry {
    pub fn age(&self) -> Duration {
        Duration::from_secs(u64::try_from(now() - self.at).unwrap_or(0))
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(super) struct Receipt {
    directory: PathBuf,
    path: PathBuf,
}

impl Receipt {
    pub fn new(directory: &Path, session: &str, message: &str) -> Receipt {
        let digest = Sha256::digest(format!("{session}\0{message}").as_bytes());
        let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        Receipt {
            path: directory.join(format!("{name}.json")),
            directory: directory.to_path_buf(),
        }
    }

    /// The receipt, if this message has one. One that cannot be read or does
    /// not parse is an error: it may stand for a message already sent.
    pub fn read(&self) -> io::Result<Option<Entry>> {
        let mut options = OpenOptions::new();
        let mut file = match pfs::no_follow(options.read(true)).open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        // Created and not yet written, by a hand-over that stopped there.
        if text.is_empty() {
            let modified = chrono::DateTime::<chrono::Utc>::from(file.metadata()?.modified()?);
            return Ok(Some(Entry {
                state: State::Pending,
                at: modified.timestamp(),
            }));
        }
        serde_json::from_str(&text)
            .map(Some)
            .map_err(io::Error::other)
    }

    /// Claims the message, durably, for one hand-over. `None` when another
    /// has it.
    pub fn begin(&self) -> io::Result<Option<Entry>> {
        let created: Vec<&Path> = self
            .directory
            .ancestors()
            .take_while(|directory| !directory.is_dir())
            .collect();
        pfs::create_private_dir_all(&self.directory)?;
        // A new directory outlives a crash only once its parent is synced.
        for parent in created.iter().filter_map(|directory| directory.parent()) {
            pfs::sync_dir(parent)?;
        }
        self.prune();
        let entry = Entry {
            state: State::Pending,
            at: now(),
        };
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = match pfs::no_follow(pfs::private(&mut options)).open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Ok(None),
            Err(error) => return Err(error),
        };
        let written = file
            .write_all(&serde_json::to_vec(&entry)?)
            .and_then(|()| file.sync_all())
            .and_then(|()| pfs::sync_dir(&self.directory));
        if let Err(error) = written {
            // Nothing ran yet.
            let _ = std::fs::remove_file(&self.path);
            return Err(error);
        }
        Ok(Some(entry))
    }

    /// Forgets a message that certainly was not sent.
    pub fn clear(&self) -> io::Result<()> {
        std::fs::remove_file(&self.path)?;
        pfs::sync_dir(&self.directory)
    }

    pub fn accepted(&self, entry: Entry) -> Entry {
        self.advance(entry, State::Accepted)
    }

    pub fn delivered(&self, entry: Entry) -> Entry {
        self.advance(entry, State::Delivered)
    }

    /// Best effort: a receipt left in its earlier state still keeps the
    /// message from being sent again.
    fn advance(&self, entry: Entry, state: State) -> Entry {
        let next = Entry { state, ..entry };
        if entry.state != state {
            if let Ok(body) = serde_json::to_vec(&next) {
                let _ = pfs::write_atomic(&self.path, &body);
            }
        }
        next
    }

    fn prune(&self) {
        let old = std::time::SystemTime::now()
            .checked_sub(Duration::from_secs(KEEP_SECONDS.unsigned_abs()));
        for entry in std::fs::read_dir(&self.directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            let modified = entry.metadata().and_then(|meta| meta.modified()).ok();
            if modified
                .zip(old)
                .is_some_and(|(modified, old)| modified < old)
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}
