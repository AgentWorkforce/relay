use crate::platform::fs::{create_private_dir, write_atomic};
use crate::relay::delivery::policy::MessageRef;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Message {
    pub id: String,
    pub delivery_id: String,
    pub from: Option<String>,
    pub sender_id: Option<String>,
    pub sender_proof: Option<String>,
    pub text: String,
    pub reason: Option<String>,
    pub channel_id: Option<String>,
    pub channel_name: Option<String>,
    pub thread_id: Option<String>,
    pub sequence: Option<u64>,
    #[serde(default, rename = "ref")]
    pub reference: String,
}

const PENDING: &str = "pending";
const CLAIMED: &str = "in-flight";
const HANDLED: &str = "handled";

pub(super) struct Spool<'a>(&'a Path);

pub(super) fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .truncate(false)
        .open(path)
}

impl<'a> Spool<'a> {
    pub fn open(root: &'a Path) -> io::Result<Self> {
        create_private_dir(root)?;
        for state in [HANDLED, CLAIMED, PENDING] {
            create_private_dir(&root.join(state))?;
        }
        File::open(root)?.sync_all()?;
        Ok(Self(root))
    }

    fn lock(&self) -> io::Result<File> {
        let file = lock_file(&self.0.join("spool.lock"))?;
        fs2::FileExt::lock_exclusive(&file)?;
        Ok(file)
    }

    fn path(&self, state: &str, name: &str) -> PathBuf {
        self.0.join(state).join(name)
    }

    pub fn store(&self, mut message: Message) -> io::Result<()> {
        if message.id.is_empty() || message.delivery_id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Missing Relay delivery identity",
            ));
        }
        let _locked = self.lock()?;
        let name = filename(&message.id);
        for state in [PENDING, CLAIMED, HANDLED] {
            if self.path(state, &name).try_exists()? {
                // A last attempt may have renamed this file before its sync failed.
                return File::open(self.0.join(state))?.sync_all();
            }
        }
        message.reference = MessageRef::of(&message.id);
        write_atomic(&self.path(PENDING, &name), &serde_json::to_vec(&message)?)
    }

    fn pending(&self) -> io::Result<Vec<String>> {
        fs::read_dir(self.0.join(PENDING))?
            .map(|entry| {
                let entry = entry?;
                let name = entry.file_name().into_string().unwrap_or_default();
                let is_message = name.strip_suffix(".json").is_some_and(|stem| {
                    stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit())
                });
                // If recovery leaves both sides of a move, evidence that a
                // worker could have received it wins over a pending copy.
                let unclaimed = is_message
                    && entry.file_type()?.is_file()
                    && !self.path(CLAIMED, &name).try_exists()?
                    && !self.path(HANDLED, &name).try_exists()?;
                Ok(unclaimed.then_some(name))
            })
            .filter_map(|entry| entry.transpose())
            .collect()
    }

    pub fn has_pending(&self) -> io::Result<bool> {
        Ok(!self.pending()?.is_empty())
    }

    fn move_message(&self, name: &str, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.path(from, name), self.path(to, name))?;
        File::open(self.0.join(to))?.sync_all()?;
        File::open(self.0.join(from))?.sync_all()
    }

    pub fn take(&self) -> io::Result<Option<Message>> {
        let _locked = self.lock()?;
        let mut oldest: Option<(Message, String)> = None;
        for name in self.pending()? {
            let message: Message = serde_json::from_slice(&fs::read(self.path(PENDING, &name))?)?;
            if filename(&message.id) != name {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid Muse spool record",
                ));
            }
            if oldest
                .as_ref()
                .is_none_or(|(current, _)| order(&message) < order(current))
            {
                oldest = Some((message, name));
            }
        }
        let Some((message, name)) = oldest else {
            return Ok(None);
        };
        // Claim durably before a worker sees the text. An interrupted worker
        // may already have acted, so a claim never expires back into pending.
        self.move_message(&name, PENDING, CLAIMED)?;
        Ok(Some(message))
    }

    pub fn finish(&self, id: &str) -> io::Result<()> {
        let _locked = self.lock()?;
        let name = filename(id);
        if self.path(HANDLED, &name).try_exists()? {
            return Ok(());
        }
        self.move_message(&name, CLAIMED, HANDLED)
    }
}

fn order(message: &Message) -> (u64, usize, &str) {
    // Relaycast decimal IDs can span widths. Older spool files without a
    // queue sequence retain stable message-ID order.
    (message.sequence.unwrap_or(0), message.id.len(), &message.id)
}

fn filename(id: &str) -> String {
    format!("{:x}.json", Sha256::digest(id.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, text: &str) -> Message {
        Message {
            id: id.into(),
            delivery_id: "del_1".into(),
            from: Some("alice@example".into()),
            sender_id: Some("456".into()),
            sender_proof: None,
            text: text.into(),
            reason: Some("dm".into()),
            channel_id: None,
            channel_name: None,
            thread_id: None,
            sequence: None,
            reference: String::new(),
        }
    }

    #[test]
    fn claims_delivery_sequence_before_message_hash_order() {
        let root = tempfile::tempdir().unwrap();
        let spool = Spool::open(root.path()).unwrap();
        let mut later = message("abc", "later");
        later.sequence = Some(2);
        let mut first = message("xyz", "first");
        first.sequence = Some(1);
        spool.store(later).unwrap();
        spool.store(first).unwrap();
        assert_eq!(spool.take().unwrap().unwrap().id, "xyz");
        assert_eq!(spool.take().unwrap().unwrap().id, "abc");
    }

    #[test]
    fn redelivery_is_deduplicated_before_claim_after_crash_and_after_completion() {
        let root = tempfile::tempdir().unwrap();
        let id = "../../anything";
        let original = message(id, "first\nline");
        let duplicate = message(id, "second");
        let spool = Spool::open(root.path()).unwrap();
        assert!(!spool.has_pending().unwrap());
        spool.store(original).unwrap();
        spool.store(duplicate.clone()).unwrap();
        assert!(spool.has_pending().unwrap());
        let claimed = spool.take().unwrap().unwrap();
        assert_eq!(claimed.id, id);
        assert_eq!(claimed.text, "first\nline");
        assert_eq!(claimed.reference, MessageRef::of(id));
        assert!(!spool.has_pending().unwrap());

        let reopened = Spool::open(root.path()).unwrap();
        fs::copy(
            reopened.path(CLAIMED, &filename(id)),
            reopened.path(PENDING, &filename(id)),
        )
        .unwrap();
        reopened.store(duplicate.clone()).unwrap();
        assert!(!reopened.has_pending().unwrap());
        assert!(reopened.take().unwrap().is_none());
        reopened.finish(id).unwrap();
        reopened.finish(id).unwrap();
        reopened.store(duplicate).unwrap();
        assert!(reopened.take().unwrap().is_none());
        assert_eq!(fs::read_dir(root.path().join(HANDLED)).unwrap().count(), 1);
    }

    #[test]
    fn competing_workers_only_claim_once() {
        let root = tempfile::tempdir().unwrap();
        let spool = Spool::open(root.path()).unwrap();
        spool.store(message("1", "hello")).unwrap();
        let (one, two) = std::thread::scope(|scope| {
            let one = scope.spawn(|| spool.take().unwrap());
            let two = scope.spawn(|| spool.take().unwrap());
            (one.join().unwrap(), two.join().unwrap())
        });
        assert_eq!(usize::from(one.is_some()) + usize::from(two.is_some()), 1);
    }
}
