//! A durable journal of protected sends: each frozen request is saved before
//! its first network call and resolved only by resending exactly it or by
//! asking for its outcome.
//!
//! One file per actor and Idempotency-Key, in the core's private directory,
//! written under the actor's lock (write, fsync, rename, directory sync). It
//! holds the exact body bytes, path, intent and proof headers, plus the
//! actor and enrollment binding they were signed under. It never holds a
//! bearer, service credential or private key.
//!
//! - Pending: no definite answer yet. A later call with the same key
//!   resends the identical request, or, if the actor's approved enrollment
//!   or incarnation has changed since, only asks for the original's outcome.
//! - Accepted: the receipt, saved before anything else; later calls return
//!   it without any network call.
//! - Refused: a definite refusal, returned again without resending.
//!
//! No new request key, epoch or ref is ever adopted, and a protected send
//! never falls back to an unsigned one.

use super::enrollment::{Refusal, SenderStates};
use super::http::{lock_actor, Client, ProtectedSend, Receipt, SendError};
use super::{local_id, settle_dir, sha256_hex, sync_dir, write_private, Intent, KeyStore, SyncDir};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Status {
    Pending,
    Accepted { receipt: Receipt },
    Refused { refusal: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    agent: String,
    /// The normalized HTTPS origin the request was frozen for. A retry over
    /// any other origin makes no HTTP call at all.
    origin: String,
    approved_enrollment_ref: String,
    incarnation_id: String,
    path: String,
    /// The exact body bytes, base64.
    body: String,
    intent: Intent,
    incarnation_header: String,
    proof_header: String,
    #[serde(flatten)]
    status: Status,
}

impl Entry {
    /// The entry's own fields agree: the incarnation it names, its path and
    /// body digest, and the header naming the incarnation.
    fn consistent(&self) -> bool {
        let body = STANDARD.decode(&self.body).ok();
        self.intent.incarnation_id == self.incarnation_id
            && self.incarnation_header == self.incarnation_id
            && self.intent.path == self.path
            && body.is_some_and(|b| sha256_hex(&b) == self.intent.body_sha256)
    }
}

fn refusal_name(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::Stale => "stale",
        Refusal::Invalid => "invalid",
        Refusal::EnrollmentConflict => "enrollment_conflict",
        Refusal::IdempotencyReused => "idempotency_reused",
        Refusal::OriginalUnavailable => "original_unavailable",
        Refusal::Unauthorized => "unauthorized",
        Refusal::RateLimited => "rate_limited",
        Refusal::Other => "other",
    }
}

fn refusal_from(name: &str) -> Refusal {
    match name {
        "stale" => Refusal::Stale,
        "invalid" => Refusal::Invalid,
        "enrollment_conflict" => Refusal::EnrollmentConflict,
        "idempotency_reused" => Refusal::IdempotencyReused,
        "original_unavailable" => Refusal::OriginalUnavailable,
        "unauthorized" => Refusal::Unauthorized,
        "rate_limited" => Refusal::RateLimited,
        _ => Refusal::Other,
    }
}

/// Journaled protected sends, beside the OP sender state.
pub struct Outbox {
    dir: PathBuf,
    sync: SyncDir,
}

/// Collaborators and request identity for [`Outbox::send`].
pub struct SendRequest<'a> {
    pub states: &'a SenderStates,
    pub keys: &'a KeyStore,
    pub agent: &'a str,
    pub path: &'a str,
    pub body: &'a Value,
    pub request_key: &'a str,
    pub client: &'a Client,
}

enum ExistingEntry {
    Done(Receipt),
    Pending(Entry),
}

fn validate_existing_entry(
    entry: Entry,
    request: &SendRequest<'_>,
    body_bytes: &[u8],
) -> Result<ExistingEntry, SendError> {
    // A corrupted entry is a storage failure, never mistaken
    // for another request under the same key.
    if !entry.consistent() {
        return Err(SendError::Storage);
    }
    // Same key, different request: never sent under that key.
    if entry.path != request.path
        || STANDARD.decode(&entry.body).ok().as_deref() != Some(body_bytes)
    {
        return Err(SendError::Refused(Refusal::IdempotencyReused));
    }
    if entry.origin != request.client.origin() || entry.agent != request.agent {
        // Frozen for another origin or actor: never sent here,
        // nor asked about here.
        return Err(SendError::Unconfigured);
    }
    // The actor's current (settled) Engine workspace and actor
    // must be the ones this was frozen with. A known difference
    // means another actor: no cached receipt, no network.
    let current = request
        .states
        .load(request.agent)
        .map_err(|_| SendError::Storage)?;
    if let Some(incarnation) = &current.incarnation {
        if incarnation.workspace_id != entry.intent.workspace_id
            || incarnation.agent_id != entry.intent.agent_id
        {
            return Err(SendError::Unconfigured);
        }
    }
    match &entry.status {
        Status::Accepted { receipt } => Ok(ExistingEntry::Done(receipt.clone())),
        Status::Refused { refusal } => {
            // The same error as when it was first learned.
            Err(match refusal_from(refusal) {
                Refusal::OriginalUnavailable => SendError::OriginalUnavailable,
                other => SendError::Refused(other),
            })
        }
        Status::Pending => Ok(ExistingEntry::Pending(entry)),
    }
}

fn dispatch_entry(entry: &Entry, request: &SendRequest<'_>) -> Result<Receipt, SendError> {
    let frozen = ProtectedSend {
        path: entry.path.clone(),
        body: STANDARD
            .decode(&entry.body)
            .map_err(|_| SendError::Storage)?,
        intent: entry.intent.clone(),
        incarnation_header: entry.incarnation_header.clone(),
        proof_header: entry.proof_header.clone(),
    };
    // The actor's approved enrollment or incarnation changed since this
    // was signed: never resend it; only learn what became of it.
    let state = request
        .states
        .load(request.agent)
        .map_err(|_| SendError::Storage)?;
    let still_bound = state.pending.is_none()
        && state.approved_enrollment_ref.as_deref()
            == Some(entry.approved_enrollment_ref.as_str())
        && state.incarnation.as_ref().is_some_and(|i| {
            i.id == entry.incarnation_id
                && i.workspace_id == entry.intent.workspace_id
                && i.agent_id == entry.intent.agent_id
        });
    if still_bound {
        return frozen.send(request.client);
    }
    match frozen.outcome(request.client) {
        Ok(receipt) => Ok(receipt),
        Err(SendError::NotAccepted) => Err(SendError::Unconfigured),
        Err(other) => Err(other),
    }
}

impl Outbox {
    pub fn new(private_dir: &Path) -> Outbox {
        Outbox::with_sync(private_dir, sync_dir)
    }

    pub fn with_sync(private_dir: &Path, sync: SyncDir) -> Outbox {
        Outbox {
            dir: private_dir.join("op-sender-outbox"),
            sync,
        }
    }

    fn path(&self, agent: &str, request_key: &str) -> Result<PathBuf, SendError> {
        let agent = local_id(agent).map_err(SendError::Proof)?;
        // The key itself never names a file; its digest does.
        Ok(self.dir.join(format!(
            "{agent}-{}.json",
            &sha256_hex(request_key.as_bytes())[..32]
        )))
    }

    fn load(&self, path: &Path) -> Result<Option<Entry>, SendError> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| SendError::Storage),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(SendError::Storage),
        }
    }

    /// Durably replaces one entry; only then may the caller go on.
    fn save(&self, path: &Path, entry: &Entry) -> Result<(), SendError> {
        let bytes = serde_json::to_vec(entry).map_err(|_| SendError::Storage)?;
        let temp = path.with_extension(format!("tmp-{}", crate::relay::store::random_uuid()));
        if write_private(&self.dir, &temp, &bytes, self.sync).is_err() {
            // The temporary copy holds the exact body: never left behind.
            let _ = std::fs::remove_file(&temp);
            return Err(SendError::Storage);
        }
        std::fs::rename(&temp, path).map_err(|_| {
            let _ = std::fs::remove_file(&temp);
            SendError::Storage
        })?;
        (self.sync)(&self.dir).map_err(|_| SendError::Storage)
    }

    fn create_pending(
        &self,
        file: &Path,
        request: &SendRequest<'_>,
        owner: &super::enrollment::ActorLock,
    ) -> Result<Entry, SendError> {
        let state = request
            .states
            .load(request.agent)
            .map_err(|_| SendError::Storage)?;
        let frozen = ProtectedSend::build_locked(
            request.states,
            request.keys,
            request.agent,
            request.path,
            request.body,
            request.request_key,
            owner,
        )?;
        let entry = Entry {
            agent: request.agent.to_string(),
            origin: request.client.origin().to_string(),
            approved_enrollment_ref: state.approved_enrollment_ref.unwrap_or_default(),
            incarnation_id: frozen.intent.incarnation_id.clone(),
            path: frozen.path.clone(),
            body: STANDARD.encode(&frozen.body),
            intent: frozen.intent.clone(),
            incarnation_header: frozen.incarnation_header.clone(),
            proof_header: frozen.proof_header.clone(),
            status: Status::Pending,
        };
        // Durable before the first network call.
        self.save(file, &entry)?;
        Ok(entry)
    }

    fn record_outcome(
        &self,
        file: &Path,
        entry: &mut Entry,
        result: Result<Receipt, SendError>,
    ) -> Result<Receipt, SendError> {
        match result {
            Ok(receipt) => {
                entry.status = Status::Accepted {
                    receipt: receipt.clone(),
                };
                self.save(file, entry)?;
                Ok(receipt)
            }
            // Rate limited: nothing was accepted; stay pending for an exact retry.
            Err(SendError::Refused(Refusal::RateLimited)) => {
                Err(SendError::Refused(Refusal::RateLimited))
            }
            Err(SendError::Refused(refusal)) => {
                entry.status = Status::Refused {
                    refusal: refusal_name(refusal).into(),
                };
                self.save(file, entry)?;
                Err(SendError::Refused(refusal))
            }
            Err(SendError::OriginalUnavailable) => {
                entry.status = Status::Refused {
                    refusal: refusal_name(Refusal::OriginalUnavailable).into(),
                };
                self.save(file, entry)?;
                Err(SendError::OriginalUnavailable)
            }
            // No definite answer: the entry stays pending for an exact retry.
            Err(other) => Err(other),
        }
    }

    /// Sends (or resolves) the protected request identified by `request.agent`
    /// and `request.request_key`, journaling it first.
    pub fn send(&self, request: SendRequest<'_>) -> Result<Receipt, SendError> {
        let owner = lock_actor(request.states, request.agent)?;
        // Everything read below must be durable, not merely visible: the
        // journal, the actor's state and its keys.
        settle_dir(&self.dir, self.sync).map_err(|_| SendError::Storage)?;
        request.states.settle().map_err(|_| SendError::Storage)?;
        request.keys.settle().map_err(|_| SendError::Storage)?;
        let file = self.path(request.agent, request.request_key)?;
        let body_bytes = request.body.to_string().into_bytes();
        let mut entry = match self.load(&file)? {
            Some(entry) => match validate_existing_entry(entry, &request, &body_bytes)? {
                ExistingEntry::Done(receipt) => return Ok(receipt),
                ExistingEntry::Pending(entry) => entry,
            },
            None => self.create_pending(&file, &request, &owner)?,
        };
        let result = dispatch_entry(&entry, &request);
        self.record_outcome(&file, &mut entry, result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::enrollment::SenderStates;
    use super::super::http::tests::{dm, enrolled, enrollment_answer, fail, fake_engine, Seen};
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// A fake Engine whose DM replays by Idempotency-Key, like the real one:
    /// the same key yields the same message, so duplicates are visible as a
    /// second distinct id. `drop` loses answers while set.
    fn engine(
        drop: Arc<Mutex<bool>>,
        missing: bool,
    ) -> (
        String,
        Arc<Mutex<Vec<Seen>>>,
        Arc<Mutex<HashMap<String, String>>>,
    ) {
        let created: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let made = created.clone();
        let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
            "/v1/dm" => {
                let key = r.header("Idempotency-Key").unwrap().to_string();
                let mut made = made.lock().unwrap();
                let next = format!("70000000000000000{}", made.len() + 1);
                let id = made.entry(key).or_insert(next).clone();
                if *drop.lock().unwrap() {
                    return None;
                }
                Some((
                    201,
                    serde_json::json!({"ok": true, "data": {"id": id, "message": {"id": id}}})
                        .to_string(),
                ))
            }
            "/v1/agent/sender-incarnation/outcome" if missing => {
                Some((200, r#"{"ok":true,"data":{"status":"missing"}}"#.into()))
            }
            "/v1/agent/sender-incarnation/outcome" => None,
            "/v1/messages/9/replies" => fail(409, "sender_incarnation_stale"),
            _ => enrollment_answer(r),
        }));
        (url, seen, created)
    }

    fn dm_requests(seen: &Arc<Mutex<Vec<Seen>>>) -> Vec<Seen> {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|r| r.path == "/v1/dm")
            .cloned()
            .collect()
    }

    #[test]
    fn a_lost_answer_stays_pending_and_resolves_to_exactly_one_message_after_a_restart() {
        let drop = Arc::new(Mutex::new(true));
        let (url, seen, created) = engine(drop.clone(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert_eq!(
            outbox.send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-1",
                client: &client,
            }),
            Err(SendError::NotAccepted)
        );
        // A restart: fresh handles on the same directory.
        *drop.lock().unwrap() = false;
        let (states2, keys2, outbox2) = (
            SenderStates::new(folder.path()),
            KeyStore::new(folder.path()),
            Outbox::new(folder.path()),
        );
        let receipt = outbox2
            .send(SendRequest {
                states: &states2,
                keys: &keys2,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-1",
                client: &client,
            })
            .unwrap();
        let sent = dm_requests(&seen);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body, sent[1].body, "identical bytes");
        assert_eq!(
            sent[0].header(super::super::PROOF_HEADER),
            sent[1].header(super::super::PROOF_HEADER)
        );
        assert_eq!(created.lock().unwrap().len(), 1, "exactly one message");
        // Accepted: answered from the journal, no network.
        assert_eq!(
            outbox2
                .send(SendRequest {
                    states: &states2,
                    keys: &keys2,
                    agent: "local-1",
                    path: "/v1/dm",
                    body: &dm(),
                    request_key: "op-1",
                    client: &client,
                })
                .unwrap(),
            receipt
        );
        assert_eq!(dm_requests(&seen).len(), 2);
    }

    #[test]
    fn nothing_is_sent_unless_the_journal_entry_is_durable() {
        fn failing(dir: &Path) -> std::io::Result<()> {
            if dir.file_name().is_some_and(|n| n == "op-sender-outbox") {
                return Err(std::io::Error::other("injected"));
            }
            sync_dir(dir)
        }
        let (url, seen, _created) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::with_sync(folder.path(), failing);
        assert_eq!(
            outbox.send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-2",
                client: &client,
            }),
            Err(SendError::Storage)
        );
        assert!(dm_requests(&seen).is_empty());
    }

    #[test]
    fn a_changed_enrollment_is_never_resent_only_asked_about() {
        let drop = Arc::new(Mutex::new(true));
        let (url, seen, _created) = engine(drop.clone(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert!(outbox
            .send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-3",
                client: &client,
            })
            .is_err());
        *drop.lock().unwrap() = false;
        states
            .set_approved_ref("local-1", Some("another-approval"))
            .unwrap();
        assert_eq!(
            outbox.send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-3",
                client: &client,
            }),
            Err(SendError::Unconfigured)
        );
        assert_eq!(
            dm_requests(&seen).len(),
            1,
            "not resent under a changed approval"
        );
        let last = seen.lock().unwrap().last().unwrap().path.clone();
        assert_eq!(last, "/v1/agent/sender-incarnation/outcome");
    }

    #[test]
    fn a_reused_key_with_another_body_and_a_definite_refusal_are_not_resent() {
        let (url, seen, _created) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        outbox
            .send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-4",
                client: &client,
            })
            .unwrap();
        let other = serde_json::json!({"to": "worker", "text": "different", "mode": "wait"});
        assert_eq!(
            outbox.send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &other,
                request_key: "op-4",
                client: &client,
            }),
            Err(SendError::Refused(Refusal::IdempotencyReused))
        );
        assert_eq!(dm_requests(&seen).len(), 1);
        let reply = serde_json::json!({"text": "x"});
        let stale = outbox.send(SendRequest {
            states: &states,
            keys: &keys,
            agent: "local-1",
            path: "/v1/messages/9/replies",
            body: &reply,
            request_key: "op-5",
            client: &client,
        });
        assert_eq!(stale, Err(SendError::Refused(Refusal::Stale)));
        let replies = |s: &Arc<Mutex<Vec<Seen>>>| {
            s.lock()
                .unwrap()
                .iter()
                .filter(|r| r.path == "/v1/messages/9/replies")
                .count()
        };
        assert_eq!(replies(&seen), 1);
        assert_eq!(
            outbox.send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/messages/9/replies",
                body: &reply,
                request_key: "op-5",
                client: &client,
            }),
            stale
        );
        assert_eq!(replies(&seen), 1, "a recorded refusal is not resent");
    }

    #[test]
    fn the_journal_holds_no_bearer_or_private_key() {
        let (url, _seen, _created) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        outbox
            .send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-6",
                client: &client,
            })
            .unwrap();
        let key_file = std::fs::read(folder.path().join("op-sender-keys/local-1.pkcs8")).unwrap();
        let key_b64 = STANDARD.encode(&key_file);
        for file in std::fs::read_dir(folder.path().join("op-sender-outbox")).unwrap() {
            let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
            assert!(!text.contains("at_test"), "bearer in journal");
            assert!(!text.contains(&key_b64), "private key in journal");
        }
    }

    #[test]
    fn an_entry_is_never_sent_or_asked_about_over_another_origin() {
        let drop = Arc::new(Mutex::new(true));
        let (url, _seen, _created) = engine(drop.clone(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert!(outbox
            .send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-7",
                client: &client,
            })
            .is_err());
        // A second server on another origin: it must see nothing at all.
        let (other_url, other_seen, _c) = engine(Arc::default(), true);
        let other = Client::loopback_for_tests(&other_url, "at_test");
        assert_ne!(other.origin(), client.origin());
        assert_eq!(
            outbox.send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-7",
                client: &other,
            }),
            Err(SendError::Unconfigured)
        );
        assert!(
            other_seen.lock().unwrap().is_empty(),
            "no HTTP to another origin"
        );
    }

    #[test]
    fn a_rate_limited_send_stays_pending_and_is_accepted_once_after_a_restart() {
        let limited = Arc::new(Mutex::new(true));
        let created: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let (l, made) = (limited.clone(), created.clone());
        let (url, seen) = fake_engine(Box::new(move |r| match r.path.as_str() {
            "/v1/dm" if *l.lock().unwrap() => fail(429, "rate_limited"),
            "/v1/dm" => {
                let key = r.header("Idempotency-Key").unwrap().to_string();
                let mut made = made.lock().unwrap();
                let next = format!("80000000000000000{}", made.len() + 1);
                let id = made.entry(key).or_insert(next).clone();
                Some((
                    201,
                    serde_json::json!({"ok": true, "data": {"id": id}}).to_string(),
                ))
            }
            _ => enrollment_answer(r),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        assert_eq!(
            outbox.send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-8",
                client: &client,
            }),
            Err(SendError::Refused(Refusal::RateLimited))
        );
        *limited.lock().unwrap() = false;
        let (states2, keys2, outbox2) = (
            SenderStates::new(folder.path()),
            KeyStore::new(folder.path()),
            Outbox::new(folder.path()),
        );
        let receipt = outbox2
            .send(SendRequest {
                states: &states2,
                keys: &keys2,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-8",
                client: &client,
            })
            .unwrap();
        let sent = dm_requests(&seen);
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].body, sent[1].body, "the same frozen request");
        assert_eq!(created.lock().unwrap().len(), 1, "accepted once");
        assert_eq!(
            outbox2
                .send(SendRequest {
                    states: &states2,
                    keys: &keys2,
                    agent: "local-1",
                    path: "/v1/dm",
                    body: &dm(),
                    request_key: "op-8",
                    client: &client,
                })
                .unwrap(),
            receipt
        );
        assert_eq!(dm_requests(&seen).len(), 2);
    }

    thread_local! {
        static FAIL_STATE_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// State-directory syncs still allowed once failing is switched on.
        static STATE_SYNCS_ALLOWED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn state_sync(dir: &Path) -> std::io::Result<()> {
        if FAIL_STATE_SYNC.with(std::cell::Cell::get)
            && dir.file_name().is_some_and(|n| n == "op-sender-state")
        {
            let allowed = STATE_SYNCS_ALLOWED.with(std::cell::Cell::get);
            if allowed == 0 {
                return Err(std::io::Error::other("injected"));
            }
            STATE_SYNCS_ALLOWED.with(|n| n.set(allowed - 1));
        }
        sync_dir(dir)
    }

    #[test]
    fn a_visible_but_unsynced_re_enabled_ref_never_leads_to_a_resend() {
        let drop = Arc::new(Mutex::new(true));
        let (url, seen, _created) = engine(drop.clone(), true);
        let (folder, _states, keys, client) = enrolled(&url);
        let states = SenderStates::with_sync(folder.path(), state_sync);
        let outbox = Outbox::new(folder.path());
        assert!(outbox
            .send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-9",
                client: &client,
            })
            .is_err());
        *drop.lock().unwrap() = false;
        // The operator disables the ref durably, then re-enables it, but the
        // state directory sync after that rename fails: visible, not durable.
        states.set_approved_ref("local-1", None).unwrap();
        // Its save syncs the temp file's directory (allowed), renames, then
        // the sync after the rename fails.
        STATE_SYNCS_ALLOWED.with(|n| n.set(1));
        FAIL_STATE_SYNC.with(|f| f.set(true));
        assert!(states
            .set_approved_ref("local-1", Some("enrollment-test"))
            .is_err());
        assert_eq!(
            states
                .load("local-1")
                .unwrap()
                .approved_enrollment_ref
                .as_deref(),
            Some("enrollment-test"),
            "visible after the failed sync"
        );
        let before = seen.lock().unwrap().len();
        assert_eq!(
            outbox.send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-9",
                client: &client,
            }),
            Err(SendError::Storage)
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            before,
            "no HTTP while it cannot be settled"
        );
        FAIL_STATE_SYNC.with(|f| f.set(false));
    }

    #[test]
    fn a_cached_original_unavailable_is_the_same_error_as_when_first_learned() {
        let (url, seen) = fake_engine(Box::new(|r| match r.path.as_str() {
            "/v1/messages/8/replies" => fail(410, "sender_original_unavailable"),
            _ => enrollment_answer(r),
        }));
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        let reply = serde_json::json!({"text": "x"});
        let first = outbox.send(SendRequest {
            states: &states,
            keys: &keys,
            agent: "local-1",
            path: "/v1/messages/8/replies",
            body: &reply,
            request_key: "op-10",
            client: &client,
        });
        assert_eq!(first, Err(SendError::OriginalUnavailable));
        let sends = seen.lock().unwrap().len();
        assert_eq!(
            outbox.send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/messages/8/replies",
                body: &reply,
                request_key: "op-10",
                client: &client,
            }),
            first
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            sends,
            "answered from the journal"
        );
    }

    /// Rewrites the actor's stored incarnation (the immutable Engine ids)
    /// to simulate a different actor or workspace now behind the same id.
    fn change_engine_ids(folder: &Path, workspace: Option<&str>, actor: Option<&str>) {
        let file = folder.join("op-sender-state/local-1.json");
        let mut state: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        if let Some(w) = workspace {
            state["incarnation"]["workspace_id"] = w.into();
        }
        if let Some(a) = actor {
            state["incarnation"]["agent_id"] = a.into();
        }
        std::fs::write(&file, serde_json::to_vec(&state).unwrap()).unwrap();
    }

    #[test]
    fn a_changed_engine_workspace_or_actor_gets_no_cached_receipt_and_no_network() {
        for (workspace, actor) in [(Some("9999"), None), (None, Some("300000000000000099"))] {
            // Accepted entry.
            let (url, seen, _c) = engine(Arc::default(), true);
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            outbox
                .send(SendRequest {
                    states: &states,
                    keys: &keys,
                    agent: "local-1",
                    path: "/v1/dm",
                    body: &dm(),
                    request_key: "op-11",
                    client: &client,
                })
                .unwrap();
            change_engine_ids(folder.path(), workspace, actor);
            let before = seen.lock().unwrap().len();
            assert_eq!(
                outbox.send(SendRequest {
                    states: &states,
                    keys: &keys,
                    agent: "local-1",
                    path: "/v1/dm",
                    body: &dm(),
                    request_key: "op-11",
                    client: &client,
                }),
                Err(SendError::Unconfigured),
                "accepted {workspace:?} {actor:?}"
            );
            assert_eq!(seen.lock().unwrap().len(), before);
            // Pending entry: not resent and not asked about either.
            let drop = Arc::new(Mutex::new(true));
            let (url, seen, _c) = engine(drop.clone(), true);
            let (folder, states, keys, client) = enrolled(&url);
            let outbox = Outbox::new(folder.path());
            assert!(outbox
                .send(SendRequest {
                    states: &states,
                    keys: &keys,
                    agent: "local-1",
                    path: "/v1/dm",
                    body: &dm(),
                    request_key: "op-12",
                    client: &client,
                })
                .is_err());
            *drop.lock().unwrap() = false;
            change_engine_ids(folder.path(), workspace, actor);
            let before = seen.lock().unwrap().len();
            assert_eq!(
                outbox.send(SendRequest {
                    states: &states,
                    keys: &keys,
                    agent: "local-1",
                    path: "/v1/dm",
                    body: &dm(),
                    request_key: "op-12",
                    client: &client,
                }),
                Err(SendError::Unconfigured),
                "pending {workspace:?} {actor:?}"
            );
            assert_eq!(
                seen.lock().unwrap().len(),
                before,
                "no outcome lookup either"
            );
        }
    }

    #[test]
    fn an_inconsistent_entry_is_a_storage_error_with_no_network() {
        let (url, seen, _c) = engine(Arc::default(), true);
        let (folder, states, keys, client) = enrolled(&url);
        let outbox = Outbox::new(folder.path());
        outbox
            .send(SendRequest {
                states: &states,
                keys: &keys,
                agent: "local-1",
                path: "/v1/dm",
                body: &dm(),
                request_key: "op-13",
                client: &client,
            })
            .unwrap();
        let file = std::fs::read_dir(folder.path().join("op-sender-outbox"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
            .unwrap();
        let entry: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let original = entry.clone();
        let before = seen.lock().unwrap().len();
        let corruptions: [&dyn Fn(&mut Value); 3] = [
            &|e| e["incarnation_header"] = "si_other".into(),
            // Stored bytes that no longer match their digest: a storage
            // failure, not "another request under this key".
            &|e| e["body"] = STANDARD.encode(b"{\"to\":\"worker\"}").into(),
            // A stored intent that fails Intent's own checks never loads.
            &|e| e["intent"]["path"] = "/v1/channels/x/messages".into(),
        ];
        for corrupt in corruptions {
            let mut entry = original.clone();
            corrupt(&mut entry);
            std::fs::write(&file, serde_json::to_vec(&entry).unwrap()).unwrap();
            assert_eq!(
                outbox.send(SendRequest {
                    states: &states,
                    keys: &keys,
                    agent: "local-1",
                    path: "/v1/dm",
                    body: &dm(),
                    request_key: "op-13",
                    client: &client,
                }),
                Err(SendError::Storage)
            );
        }
        assert_eq!(seen.lock().unwrap().len(), before);
    }
}
