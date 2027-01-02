//! Core types, digests, naming rules, and submission deadline checks for Devin inbox claims.

use super::{is_session_id, monotonic_ms, SUBMIT_WITHIN};
use crate::relay::process::{ProcessInfo, ProcessTable};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};

pub(in crate::relay::devin) const MAX_TEXT: u64 = 512 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessBirth {
    pub(super) pid: i32,
    pub(super) uid: u32,
    pub(super) start: u64,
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
    pub(super) fn definitely_dead(&self, table: &dyn ProcessTable) -> bool {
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

    pub(in crate::relay::devin) fn hook() -> io::Result<Self> {
        let process = crate::relay::process::SystemProcesses::default()
            .process(std::process::id() as i32)
            .ok_or_else(|| invalid("could not verify Devin hook process"))?;
        Ok(Self::Hook {
            process: process.into(),
        })
    }

    pub(super) fn live(&self, table: &dyn ProcessTable) -> bool {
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
    pub(super) nonce: String,
    pub(super) session: String,
    pub(super) file: String,
    pub(super) digest: String,
    pub(super) consumer: Consumer,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum State {
    Claimed,
    Submitted,
    Delivered,
    Undelivered,
    InDoubt,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) version: u8,
    pub(super) claimed_tick_ms: u64,
    pub(super) receipt: Receipt,
    pub(super) body_digest: String,
    pub(super) state: State,
    pub(super) text: Option<String>,
}

fn submission_age(record: &Record) -> Option<u64> {
    monotonic_ms().ok()?.checked_sub(record.claimed_tick_ms)
}

pub(super) fn submission_expired(record: &Record) -> bool {
    !matches!(record.receipt.consumer, Consumer::Hook { .. })
        && submission_age(record).is_some_and(|age| age > SUBMIT_WITHIN.as_millis() as u64)
}

pub(super) fn awaiting_submission(record: &Record) -> bool {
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
    pub(in crate::relay::devin) path: PathBuf,
}

pub(super) fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

// Core's closed frames place the sender body after the first blank line and
// before a reference-matched closing line. Only reply/authority scaffolding
// and downloaded-attachment presentation lie outside those boundaries. Never
// strip matching-looking lines out of the body. Unframed input is all content.
// policy::frame::body defangs a sender's imitation of the closing line, so
// only Core's own reference-matched delimiter can end the body here.
pub(in crate::relay::devin) fn body_digest(text: &str) -> String {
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

pub(in crate::relay::devin) fn staged_body_matches(path: &Path, text: &str) -> io::Result<bool> {
    super::staged_text(path).map(|old| body_digest(&old) == body_digest(text))
}

pub(super) fn name_matches(session: &str, name: &str) -> bool {
    is_session_id(session)
        && name.starts_with(&format!("{session}."))
        && name.ends_with(".msg")
        && name.len() <= 300
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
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
