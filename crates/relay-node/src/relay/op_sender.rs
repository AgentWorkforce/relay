//! OP sender incarnation v3, Core side: per-agent runtime keys and the
//! signed proofs a protected DM or DM-thread reply carries (layered-agents
//! OP#106, wire `op-sender-v3`).
//!
//! The Relaycast Engine is the only authority. It issues an opaque sender
//! incarnation after a challenge signed with the agent's runtime key and an
//! independently Control-approved enrollment; Core never mints, edits or
//! infers one. Core only:
//!
//! - keeps one Ed25519 runtime key per Relaycast actor (aliases are their own
//!   actors), in its private store, never logged or sent;
//! - signs the exact transcripts the wire defines, over the exact HTTP body
//!   bytes it sends.
//!
//! This milestone is the self-contained part: nothing here is wired into
//! registration or sends yet, and no resolver, translator or enrollment is
//! configured. Absent everything, sends stay ordinary (legacy, unknown).
#![allow(dead_code)] // wired into enrollment and sends in the next milestone

mod enrollment;
mod lock_namespace;
pub use enrollment::*;
pub mod hook;
pub mod http;
pub mod journal;
pub mod operator;
// Protected sends through the socket need real directory sync: Unix only
// (see the note on the protected test modules).
#[cfg(all(test, unix))]
mod socket_tests;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const INTENT_DOMAIN: &str = "relaycast.op-sender.intent.v3";
pub const ENROLLMENT_DOMAIN: &str = "relaycast.op-sender.enrollment.v3";
pub const INCARNATION_HEADER: &str = "Relay-Sender-Incarnation";
pub const PROOF_HEADER: &str = "Relay-Sender-Proof";

#[derive(Debug, PartialEq, Eq)]
pub enum ProofError {
    /// An id, key or reference outside visible ASCII, 1 to 255 bytes.
    InvalidField(&'static str),
    /// Not `/v1/dm` or `/v1/messages/<numeric parent>/replies`.
    UnsupportedPath,
    /// The runtime key could not be created, read or saved.
    Key(&'static str),
}

impl std::fmt::Display for ProofError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProofError::InvalidField(field) => write!(f, "invalid {field}"),
            ProofError::UnsupportedPath => f.write_str("unsupported path"),
            ProofError::Key(what) => f.write_str(what),
        }
    }
}

/// Visible ASCII, 1 to 255 bytes, as the wire bounds ids and request keys.
pub(crate) fn bounded(value: &str, field: &'static str) -> Result<(), ProofError> {
    let ok = (1..=255).contains(&value.len()) && value.bytes().all(|b| (0x21..=0x7e).contains(&b));
    ok.then_some(()).ok_or(ProofError::InvalidField(field))
}

/// The only proof operations: a DM, or a reply beneath a numeric parent. No
/// query string.
pub fn check_path(path: &str) -> Result<(), ProofError> {
    if path == "/v1/dm" {
        return Ok(());
    }
    let parent = path
        .strip_prefix("/v1/messages/")
        .and_then(|rest| rest.strip_suffix("/replies"))
        .ok_or(ProofError::UnsupportedPath)?;
    let numeric =
        !parent.is_empty() && parent.len() <= 255 && parent.bytes().all(|b| b.is_ascii_digit());
    numeric.then_some(()).ok_or(ProofError::UnsupportedPath)
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A compact UTF-8 JSON array of strings, as `JSON.stringify` writes it.
fn transcript(parts: &[&str]) -> String {
    serde_json::to_string(parts).expect("strings always serialize")
}

/// What one protected send signs. Built once per operation and frozen:
/// a retry reuses it unchanged, and a newer incarnation never replaces it.
/// Only [`Intent::new`] (or a journal entry that passes the same checks)
/// makes one, and nothing outside this crate can change it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(try_from = "IntentFields")]
pub struct Intent {
    /// The Engine's opaque workspace id and actor id, as enrollment
    /// returned them (never the Gate-local agent id).
    pub(crate) workspace_id: String,
    pub(crate) agent_id: String,
    pub(crate) incarnation_id: String,
    /// The send's Idempotency-Key.
    pub(crate) request_key: String,
    pub(crate) path: String,
    /// SHA-256 of the exact body bytes sent.
    pub(crate) body_sha256: String,
}

/// A stored intent as read, before [`Intent`]'s checks.
#[derive(serde::Deserialize)]
struct IntentFields {
    workspace_id: String,
    agent_id: String,
    incarnation_id: String,
    request_key: String,
    path: String,
    body_sha256: String,
}

impl TryFrom<IntentFields> for Intent {
    type Error = ProofError;

    fn try_from(f: IntentFields) -> Result<Intent, ProofError> {
        for (value, field) in [
            (&f.workspace_id, "workspace_id"),
            (&f.agent_id, "agent_id"),
            (&f.incarnation_id, "incarnation_id"),
            (&f.request_key, "request_key"),
        ] {
            bounded(value, field)?;
        }
        check_path(&f.path)?;
        if f.body_sha256.len() != 64
            || !f
                .body_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(ProofError::InvalidField("body_sha256"));
        }
        Ok(Intent {
            workspace_id: f.workspace_id,
            agent_id: f.agent_id,
            incarnation_id: f.incarnation_id,
            request_key: f.request_key,
            path: f.path,
            body_sha256: f.body_sha256,
        })
    }
}

impl Intent {
    pub fn new(
        workspace_id: &str,
        agent_id: &str,
        incarnation_id: &str,
        request_key: &str,
        path: &str,
        body: &[u8],
    ) -> Result<Intent, ProofError> {
        bounded(workspace_id, "workspace_id")?;
        bounded(agent_id, "agent_id")?;
        bounded(incarnation_id, "incarnation_id")?;
        bounded(request_key, "request_key")?;
        check_path(path)?;
        Ok(Intent {
            workspace_id: workspace_id.into(),
            agent_id: agent_id.into(),
            incarnation_id: incarnation_id.into(),
            request_key: request_key.into(),
            path: path.into(),
            body_sha256: sha256_hex(body),
        })
    }

    pub fn transcript(&self) -> String {
        transcript(&[
            INTENT_DOMAIN,
            &self.workspace_id,
            &self.agent_id,
            &self.incarnation_id,
            &self.request_key,
            "POST",
            &self.path,
            &self.body_sha256,
        ])
    }

    /// `original_proof_sha256`: the transcript digest, excluding the signature.
    pub fn digest(&self) -> String {
        sha256_hex(self.transcript().as_bytes())
    }
}

#[derive(Serialize)]
struct ProofObject<'a> {
    v: u8,
    workspace_id: &'a str,
    agent_id: &'a str,
    incarnation_id: &'a str,
    request_key: &'a str,
    method: &'a str,
    path: &'a str,
    body_sha256: &'a str,
    signature: &'a str,
}

/// The two headers a protected send adds, besides its Idempotency-Key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendHeaders {
    pub incarnation: String,
    pub proof: String,
}

/// An actor's runtime key. The private half stays in this process and in
/// its 0600 file; `Debug` never prints it.
pub struct RuntimeKey {
    pair: Ed25519KeyPair,
}

impl std::fmt::Debug for RuntimeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeKey")
            .field("public_key", &self.public_key())
            .finish_non_exhaustive()
    }
}

impl RuntimeKey {
    fn from_pkcs8(pkcs8: &[u8]) -> Result<RuntimeKey, ProofError> {
        Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8)
            .map(|pair| RuntimeKey { pair })
            .map_err(|_| ProofError::Key("unreadable runtime key"))
    }

    /// Raw 32-byte public key, base64url without padding.
    pub fn public_key(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.pair.public_key().as_ref())
    }

    fn sign(&self, message: &str) -> String {
        URL_SAFE_NO_PAD.encode(self.pair.sign(message.as_bytes()).as_ref())
    }

    /// The headers for one frozen intent.
    pub fn sign_send(&self, intent: &Intent) -> SendHeaders {
        let signature = self.sign(&intent.transcript());
        let object = ProofObject {
            v: 3,
            workspace_id: &intent.workspace_id,
            agent_id: &intent.agent_id,
            incarnation_id: &intent.incarnation_id,
            request_key: &intent.request_key,
            method: "POST",
            path: &intent.path,
            body_sha256: &intent.body_sha256,
            signature: &signature,
        };
        let json = serde_json::to_vec(&object).expect("proof always serializes");
        SendHeaders {
            incarnation: intent.incarnation_id.clone(),
            proof: URL_SAFE_NO_PAD.encode(json),
        }
    }

    /// The signature over an enrollment challenge (`enroll`, `renew` or
    /// `retire`). `expected_current_id` absent is signed as "".
    #[allow(clippy::too_many_arguments)]
    pub fn sign_enrollment(
        &self,
        operation: &str,
        workspace_id: &str,
        agent_id: &str,
        enrollment_request_id: &str,
        approved_enrollment_ref: &str,
        expected_current_id: Option<&str>,
        challenge_id: &str,
        challenge: &str,
    ) -> Result<String, ProofError> {
        if !matches!(operation, "enroll" | "renew" | "retire") {
            return Err(ProofError::InvalidField("operation"));
        }
        for (value, field) in [
            (workspace_id, "workspace_id"),
            (agent_id, "agent_id"),
            (enrollment_request_id, "enrollment_request_id"),
            (approved_enrollment_ref, "approved_enrollment_ref"),
            (challenge_id, "challenge_id"),
            (challenge, "challenge"),
        ] {
            bounded(value, field)?;
        }
        if let Some(current) = expected_current_id {
            bounded(current, "expected_current_id")?;
        }
        let public_key = self.public_key();
        Ok(self.sign(&transcript(&[
            ENROLLMENT_DOMAIN,
            operation,
            workspace_id,
            agent_id,
            enrollment_request_id,
            approved_enrollment_ref,
            expected_current_id.unwrap_or(""),
            &public_key,
            challenge_id,
            challenge,
        ])))
    }
}

/// A Core-local agent id usable as a file name: the id Core registered the
/// actor under (a Gate-local id for a gate agent, before enrollment tells it
/// the Engine's numeric actor). Letters, digits, `-` and `_` only.
pub(crate) fn local_id(agent_id: &str) -> Result<&str, ProofError> {
    bounded(agent_id, "agent_id")?;
    agent_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        .then_some(agent_id)
        .ok_or(ProofError::InvalidField("agent_id"))
}

/// Makes a directory entry change (create, rename, remove) durable: fsync of
/// the containing directory. Replaceable in tests to inject failures.
pub type SyncDir = fn(&Path) -> std::io::Result<()>;

/// The real directory sync. Where it cannot be done, the persistence
/// guarantee is refused rather than assumed.
pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if test_sync::unsupported(dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "directory sync is unsupported here (test)",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut options = std::fs::OpenOptions::new();
        // The general sync callback also syncs a private directory's parent,
        // whose path may be an ordinary supported alias. Require the opened
        // object to be a directory without blocking on a swapped FIFO.
        // settle_dir separately refuses a non-plain outbox/state entry.
        options
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK);
        let file = options.open(dir)?;
        if !file.metadata()?.is_dir() {
            return Err(std::io::Error::other("directory sync requires a directory"));
        }
        file.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "directory sync is unsupported here",
        ))
    }
}

#[cfg(all(test, unix))]
pub(crate) mod fifo_test_child;

/// Tests only: directory sync reported Unsupported (as on Windows) under a
/// registered directory, so the real core paths can be driven on Unix.
#[cfg(test)]
pub(crate) mod test_sync {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static UNSUPPORTED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    /// Withdraws its directory when dropped.
    #[must_use]
    pub struct Unsupported(PathBuf);

    impl Drop for Unsupported {
        fn drop(&mut self) {
            let mut paths = UNSUPPORTED.lock().unwrap();
            if let Some(at) = paths.iter().position(|d| d == &self.0) {
                paths.remove(at);
            }
        }
    }

    pub fn unsupported_under(dir: &Path) -> Unsupported {
        UNSUPPORTED.lock().unwrap().push(dir.to_path_buf());
        Unsupported(dir.to_path_buf())
    }

    pub(super) fn unsupported(dir: &Path) -> bool {
        UNSUPPORTED
            .lock()
            .unwrap()
            .iter()
            .any(|d| dir.starts_with(d))
    }

    #[test]
    fn overlapping_guards_with_the_same_directory_each_keep_their_registration() {
        let dir = tempfile::tempdir().unwrap();
        let first = unsupported_under(dir.path());
        let second = unsupported_under(dir.path());
        assert!(unsupported(dir.path()));
        drop(first);
        assert!(unsupported(dir.path()), "second guard still owns an entry");
        drop(second);
        assert!(!unsupported(dir.path()));
    }
}

/// Runtime keys by Core-local actor id, in the core's private directory.
/// Callers outside `enrollment::run` must hold the actor's lock
/// (`SenderStates::lock`).
#[derive(Clone)]
pub struct KeyStore {
    dir: PathBuf,
    sync: SyncDir,
}

// The descriptor check belongs to the open, even after an earlier lstat.
// A swapped writerless FIFO must fail without ever blocking for a writer.
fn open_runtime_key_after_stat(path: &Path) -> Result<Option<std::fs::File>, ProofError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Reject a symlink replacement, and never block opening a FIFO
        // swapped in after lstat. The opened descriptor is checked again.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(ProofError::Key("runtime key could not be read")),
    };
    if !file
        .metadata()
        .map_err(|_| ProofError::Key("runtime key could not be read"))?
        .is_file()
    {
        return Err(ProofError::Key("runtime key is not a regular file"));
    }
    Ok(Some(file))
}

impl KeyStore {
    pub fn new(private_dir: &Path) -> KeyStore {
        KeyStore::with_sync(private_dir, sync_dir)
    }

    pub fn with_sync(private_dir: &Path, sync: SyncDir) -> KeyStore {
        KeyStore {
            dir: private_dir.join("op-sender-keys"),
            sync,
        }
    }

    fn path(&self, agent_id: &str) -> Result<PathBuf, ProofError> {
        Ok(self.dir.join(format!("{}.pkcs8", local_id(agent_id)?)))
    }

    /// `settle` with the underlying I/O error kind kept.
    pub fn settle_io(&self) -> std::io::Result<()> {
        match std::fs::symlink_metadata(&self.dir) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "runtime key directory is not a directory",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        settle_dir(&self.dir, self.sync)
    }

    /// Makes whatever key entries are visible durable (see
    /// `SenderStates::settle`). A missing directory has nothing to settle.
    pub fn settle(&self) -> Result<(), ProofError> {
        self.settle_io()
            .map_err(|_| ProofError::Key("runtime key could not be made durable"))
    }

    /// The actor's key, if one was created.
    pub fn load(&self, agent_id: &str) -> Result<Option<RuntimeKey>, ProofError> {
        use std::io::Read as _;
        let path = self.path(agent_id)?;
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.is_file() => {
                return Err(ProofError::Key("runtime key is not a regular file"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(ProofError::Key("runtime key could not be read")),
        }
        let Some(file) = open_runtime_key_after_stat(&path)? else {
            return Ok(None);
        };
        // Ed25519 PKCS#8 is small; malformed regular files cannot force an
        // unbounded allocation while receipt recovery owns the actor lock.
        let mut bytes = Vec::new();
        file.take(65537)
            .read_to_end(&mut bytes)
            .map_err(|_| ProofError::Key("runtime key could not be read"))?;
        if bytes.len() > 65536 {
            return Err(ProofError::Key("runtime key is too large"));
        }
        RuntimeKey::from_pkcs8(&bytes).map(Some)
    }

    /// A fresh key for an explicit enrollment or replacement, durable (file
    /// and directory entry) before it is returned. An existing key is never
    /// overwritten here: replacement retires it first (`remove`).
    ///
    /// The key is written and synced under a temporary name, then published
    /// with a hard link, which never replaces an existing file. A failed or
    /// interrupted write therefore never leaves a partial key under the
    /// actor's name.
    pub fn create(&self, agent_id: &str) -> Result<RuntimeKey, ProofError> {
        let path = self.path(agent_id)?;
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| ProofError::Key("runtime key could not be created"))?;
        let temp = path.with_extension(format!("tmp-{}", crate::relay::store::random_uuid()));
        if let Err(error) = write_private(&self.dir, &temp, pkcs8.as_ref(), self.sync) {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
        let published = std::fs::hard_link(&temp, &path);
        let _ = std::fs::remove_file(&temp);
        published.map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => ProofError::Key("runtime key already exists"),
            _ => ProofError::Key("runtime key could not be saved"),
        })?;
        (self.sync)(&self.dir)
            .map_err(|_| ProofError::Key("runtime key could not be made durable"))?;
        RuntimeKey::from_pkcs8(pkcs8.as_ref())
    }

    /// Drops the actor's key on unregister, replacement or takeover, durably.
    pub fn remove(&self, agent_id: &str) -> Result<(), ProofError> {
        match std::fs::remove_file(self.path(agent_id)?) {
            Ok(()) => (self.sync)(&self.dir)
                .map_err(|_| ProofError::Key("runtime key removal could not be made durable")),
            // Already gone, perhaps by an earlier call whose directory sync
            // failed: sync again so the removal is durable before success.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                settle_dir(&self.dir, self.sync)
                    .map_err(|_| ProofError::Key("runtime key removal could not be made durable"))
            }
            Err(_) => Err(ProofError::Key("runtime key could not be removed")),
        }
    }
}

/// Creates the private directory durably and keeps it 0700. Its entry in the
/// parent is synced every time, not only when this call created it: a
/// previous creation whose parent sync failed is visible but not durable,
/// and a retry must repair it rather than trust that it exists.
pub(crate) fn private_dir(dir: &Path, sync: SyncDir) -> std::io::Result<()> {
    plain_private_dir(dir)?;
    if let Some(parent) = dir.parent() {
        sync(parent)?;
    }
    Ok(())
}

/// [`private_dir`] without the durability sync (a lock file's directory):
/// a plain 0700 directory, never a symlink or a non-directory.
pub(crate) fn plain_private_dir(dir: &Path) -> std::io::Result<()> {
    // Never through a symlink (which would redirect the writes and the
    // mode change to its target), and never over a non-directory.
    let refuse = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the private directory is not a plain directory",
        )
    };
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if !meta.file_type().is_dir() => return Err(refuse()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::create_dir_all(dir)?;
    if !std::fs::symlink_metadata(dir)?.file_type().is_dir() {
        return Err(refuse());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Makes `dir`'s visible entries, and its own entry in its parent, durable.
/// Nothing to do when `dir` does not exist.
pub(crate) fn settle_dir(dir: &Path, sync: SyncDir) -> std::io::Result<()> {
    // Only a directory that is positively absent has nothing to settle; one
    // whose metadata cannot be read is an error, never taken as absent.
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(std::io::Error::other(
                "directory settlement requires a plain directory",
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    sync(dir)?;
    match dir.parent() {
        Some(parent) => sync(parent),
        None => Ok(()),
    }
}

/// Creates `path` with mode 0600 inside a 0700 `dir`, refusing to replace an
/// existing file, and makes both the bytes and the directory entry durable
/// before returning.
pub(crate) fn write_private(
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    sync: SyncDir,
) -> Result<(), ProofError> {
    use std::io::Write as _;
    private_dir(dir, sync).map_err(|_| ProofError::Key("key directory could not be created"))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|_| ProofError::Key("runtime key already exists or could not be saved"))?;
    if file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .is_err()
    {
        // Only the file this call created: never leave partial bytes behind.
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(ProofError::Key("runtime key could not be saved"));
    }
    sync(dir).map_err(|_| ProofError::Key("runtime key could not be made durable"))
}

/// Where directory sync is Unsupported (off Unix), protected mode is
/// refused natively and ordinary sends are unaffected.
#[cfg(all(test, not(unix)))]
mod unsupported_platform_tests {
    use super::*;

    #[test]
    fn protected_mode_is_refused_where_directory_sync_is_unsupported() {
        let folder = tempfile::tempdir().unwrap();
        // Opting in is refused natively ...
        assert!(SenderStates::new(folder.path())
            .set_approved_ref("local-1", Some("ref"))
            .is_err());
        // ... and an approved state written by other means still never
        // admits a protected operation: it fails closed.
        let states = folder.path().join("op-sender-state");
        std::fs::create_dir_all(&states).unwrap();
        let approved = SenderState {
            approved_enrollment_ref: Some("ref".into()),
            ..Default::default()
        };
        std::fs::write(
            states.join("local-2.json"),
            serde_json::to_vec(&approved).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            hook::admit(folder.path(), "local-2", Some("k")),
            Err(http::SendError::Storage)
        ));
    }

    // Ordinary sends are unaffected.
    #[test]
    fn ordinary_admission_works_where_directory_sync_is_unsupported() {
        let folder = tempfile::tempdir().unwrap();
        let admission = hook::admit(folder.path(), "local-1", None).unwrap();
        assert_eq!(admission.mode, hook::Mode::Ordinary);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use ring::signature::{UnparsedPublicKey, ED25519};

    /// Public, test-only vectors shared with the Engine and Gate writers
    /// (op-sender-v3-vectors-20261201.json, SHA-256 11256ff5…).
    fn vectors() -> serde_json::Value {
        serde_json::from_str(include_str!("op_sender/v3-vectors.json")).unwrap()
    }

    /// A key directory that is a symlink is refused: nothing is written
    /// through it, and its target's mode is left alone.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_key_directory_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        let target = folder.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&target, folder.path().join("op-sender-keys")).unwrap();
        assert!(KeyStore::new(folder.path()).create("local-1").is_err());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        // Nor is a symlinked state directory, even just to take a lock.
        std::os::unix::fs::symlink(&target, folder.path().join("op-sender-state")).unwrap();
        assert!(SenderStates::new(folder.path())
            .lock_shared("local-1")
            .is_err());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
    }

    /// The vectors' Gate translation attestation is HMAC-SHA256 under the
    /// shared test translation key (base64url), not Ed25519 like the proof
    /// and enrollment signatures. Its transcript is relaygate 51a's
    /// `relaycast.op-sender.translation.v3` array over the claims and the
    /// proof's actor fields; Core never makes one, but checks the vector.
    #[test]
    fn the_translation_vector_is_hmac_sha256_over_its_transcript() {
        let v = vectors();
        let (t, p) = (&v["translation"], &v["proof"]);
        let s = |value: &serde_json::Value| value.as_str().unwrap().to_string();
        let transcript = serde_json::to_string(&[
            "relaycast.op-sender.translation.v3".to_string(),
            s(&t["translator_id"]),
            s(&t["key_id"]),
            s(&t["audience"]),
            s(&t["purpose"]),
            s(&t["issued_at"]),
            s(&t["expires_at"]),
            s(&p["workspace_id"]),
            s(&p["agent_id"]),
            s(&p["incarnation_id"]),
            s(&p["request_key"]),
            s(&t["original_proof_sha256"]),
            "POST".to_string(),
            s(&t["final_path"]),
            s(&t["final_body_sha256"]),
            s(&t["target_kind"]),
            s(&t["target_id"]),
            s(&t["mapping_revision"]),
        ])
        .unwrap();
        assert_eq!(transcript, s(&v["translation_transcript"]));
        let key = URL_SAFE_NO_PAD.decode(s(&v["translation_key"])).unwrap();
        let tag = ring::hmac::sign(
            &ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &key),
            transcript.as_bytes(),
        );
        assert_eq!(URL_SAFE_NO_PAD.encode(tag.as_ref()), s(&t["signature"]));
        assert_eq!(
            s(&t["original_proof_sha256"]),
            s(&v["original_proof_sha256"])
        );
    }

    fn test_key(v: &serde_json::Value) -> RuntimeKey {
        let pkcs8 = STANDARD
            .decode(v["test_private_key_pkcs8"].as_str().unwrap())
            .unwrap();
        RuntimeKey::from_pkcs8(&pkcs8).unwrap()
    }

    fn vector_intent(v: &serde_json::Value) -> Intent {
        let p = &v["proof"];
        let s = |k: &str| p[k].as_str().unwrap();
        Intent::new(
            s("workspace_id"),
            s("agent_id"),
            s("incarnation_id"),
            s("request_key"),
            s("path"),
            v["body"].as_str().unwrap().as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn send_proof_matches_the_shared_v3_vectors() {
        let v = vectors();
        let key = test_key(&v);
        assert_eq!(key.public_key(), v["public_key"].as_str().unwrap());
        let intent = vector_intent(&v);
        assert_eq!(
            intent.body_sha256,
            v["proof"]["body_sha256"].as_str().unwrap()
        );
        assert_eq!(
            intent.transcript(),
            v["intent_transcript"].as_str().unwrap()
        );
        assert_eq!(
            intent.digest(),
            v["original_proof_sha256"].as_str().unwrap()
        );
        let headers = key.sign_send(&intent);
        assert_eq!(headers.incarnation, "si_test");
        assert_eq!(headers.proof, v["proof_header"].as_str().unwrap());
        // The proof object carries a signature the public key verifies.
        let object: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&headers.proof).unwrap()).unwrap();
        assert_eq!(object, v["proof"]);
        let signature = URL_SAFE_NO_PAD
            .decode(object["signature"].as_str().unwrap())
            .unwrap();
        let public = URL_SAFE_NO_PAD.decode(key.public_key()).unwrap();
        UnparsedPublicKey::new(&ED25519, public)
            .verify(intent.transcript().as_bytes(), &signature)
            .unwrap();
    }

    #[test]
    fn enrollment_signature_matches_the_shared_v3_vectors() {
        let v = vectors();
        let key = test_key(&v);
        let e = &v["enrollment"];
        let s = |k: &str| e[k].as_str().unwrap();
        assert!(e["expected_current_id"].is_null());
        let signature = key
            .sign_enrollment(
                s("operation"),
                v["proof"]["workspace_id"].as_str().unwrap(),
                v["proof"]["agent_id"].as_str().unwrap(),
                s("enrollment_request_id"),
                s("approved_enrollment_ref"),
                None,
                v["challenge_id"].as_str().unwrap(),
                v["challenge"].as_str().unwrap(),
            )
            .unwrap();
        assert_eq!(signature, v["enrollment_signature"].as_str().unwrap());
    }

    #[test]
    fn every_bound_field_changes_the_signed_transcript() {
        let v = vectors();
        let key = test_key(&v);
        let base = vector_intent(&v);
        let original = key.sign_send(&base).proof;
        let body = v["body"].as_str().unwrap().as_bytes();
        let variants = [
            Intent::new(
                "rw_other",
                &base.agent_id,
                &base.incarnation_id,
                &base.request_key,
                &base.path,
                body,
            ),
            Intent::new(
                &base.workspace_id,
                "300000000000000009",
                &base.incarnation_id,
                &base.request_key,
                &base.path,
                body,
            ),
            Intent::new(
                &base.workspace_id,
                &base.agent_id,
                "si_newer",
                &base.request_key,
                &base.path,
                body,
            ),
            Intent::new(
                &base.workspace_id,
                &base.agent_id,
                &base.incarnation_id,
                "request-002",
                &base.path,
                body,
            ),
            Intent::new(
                &base.workspace_id,
                &base.agent_id,
                &base.incarnation_id,
                &base.request_key,
                "/v1/messages/42/replies",
                body,
            ),
            Intent::new(
                &base.workspace_id,
                &base.agent_id,
                &base.incarnation_id,
                &base.request_key,
                &base.path,
                b"{\"to\":\"worker\",\"text\":\"changed\"}",
            ),
        ];
        for variant in variants {
            let variant = variant.unwrap();
            assert_ne!(variant.digest(), base.digest(), "{variant:?}");
            assert_ne!(key.sign_send(&variant).proof, original);
        }
        // Re-signing the same frozen intent is byte-identical (retries).
        assert_eq!(key.sign_send(&base).proof, original);
    }

    #[test]
    fn only_dm_and_numeric_parent_replies_are_proof_operations() {
        for ok in ["/v1/dm", "/v1/messages/123/replies"] {
            assert_eq!(check_path(ok), Ok(()), "{ok}");
        }
        for bad in [
            "/v1/dm?x=1",
            "/v1/channels/general/messages",
            "/v1/messages/abc/replies",
            "/v1/messages//replies",
            "/v1/messages/12/replies?x",
            "/v1/messages/12/replies/",
            "v1/dm",
        ] {
            assert_eq!(check_path(bad), Err(ProofError::UnsupportedPath), "{bad}");
        }
        assert_eq!(
            Intent::new("rw test", "1", "si", "k", "/v1/dm", b"{}"),
            Err(ProofError::InvalidField("workspace_id"))
        );
        assert_eq!(
            Intent::new("rw", "1", "si", &"k".repeat(256), "/v1/dm", b"{}"),
            Err(ProofError::InvalidField("request_key"))
        );
    }

    // Real key durability: Unix only (see `unsupported_platform_tests`).
    #[cfg(unix)]
    #[test]
    fn runtime_keys_are_per_actor_private_and_never_overwritten() {
        let folder = tempfile::tempdir().unwrap();
        let store = KeyStore::new(folder.path());
        assert!(store.load("300000000000000001").unwrap().is_none());
        let first = store.create("300000000000000001").unwrap();
        let alias = store.create("300000000000000002").unwrap();
        assert_ne!(first.public_key(), alias.public_key());
        // Reloaded after a restart, the same key.
        let reloaded = store.load("300000000000000001").unwrap().unwrap();
        assert_eq!(reloaded.public_key(), first.public_key());
        // An existing key is never replaced silently.
        assert!(store.create("300000000000000001").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&folder.path().join("op-sender-keys")), 0o700);
            assert_eq!(
                mode(
                    &folder
                        .path()
                        .join("op-sender-keys/300000000000000001.pkcs8")
                ),
                0o600
            );
        }
        // Replacement: remove, then a fresh, different key.
        store.remove("300000000000000001").unwrap();
        store.remove("300000000000000001").unwrap();
        let replacement = store.create("300000000000000001").unwrap();
        assert_ne!(replacement.public_key(), first.public_key());
        // Only safe local ids name a key file; a Gate-local id is fine.
        assert!(store.load("../etc/passwd").is_err());
        assert!(store.create("a.b").is_err());
        assert!(store.create("gate-uuid-1").is_ok());
        // Debug shows the public key only.
        let shown = format!("{replacement:?}");
        assert!(shown.contains(&replacement.public_key()));
        assert!(!shown.to_lowercase().contains("pkcs8"));
    }
    #[cfg(unix)]
    #[test]
    fn n10_runtime_key_fifo_is_rejected_without_a_writer_and_regular_restore_still_loads() {
        use std::os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _};
        let Some(home) = fifo_test_child::home(concat!(
            module_path!(),
            "::",
            "n10_runtime_key_fifo_is_rejected_without_a_writer_and_regular_restore_still_loads"
        )) else {
            return;
        };
        let keys = KeyStore::new(&home);
        let public = keys.create("n10-actor").unwrap().public_key();
        let path = keys.path("n10-actor").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            keys.load("n10-actor").unwrap().unwrap().public_key(),
            public
        );
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        // Parent arms its load watchdog only after this explicit start. It
        // can kill/reap a blocking regression; no racy FIFO rescue writer exists.
        fifo_test_child::loading(&home);
        let result = keys.load("n10-actor");
        let still_fifo = std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_fifo();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let restored = keys.load("n10-actor").unwrap().unwrap().public_key();
        assert!(
            result.is_err() && still_fifo,
            "nonregular key refused and not replaced"
        );
        assert_eq!(restored, public);
        fifo_test_child::complete(&home);
    }

    #[cfg(unix)]
    #[test]
    fn n39_runtime_key_open_boundary_refuses_writerless_fifo_and_restores_regular_key() {
        use std::os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _};
        let Some(home) = fifo_test_child::home(concat!(
            module_path!(),
            "::",
            "n39_runtime_key_open_boundary_refuses_writerless_fifo_and_restores_regular_key"
        )) else {
            return;
        };
        let keys = KeyStore::new(&home);
        let public = keys.create("open-boundary-actor").unwrap().public_key();
        let path = keys.path("open-boundary-actor").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(std::fs::symlink_metadata(&path).unwrap().is_file());
        std::fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        fifo_test_child::loading(&home);
        // Invoke the SAME production open step after a real post-stat swap.
        // Without O_NONBLOCK, this no-writer open hangs and the parent fails.
        let refused = open_runtime_key_after_stat(&path).is_err();
        let still_fifo = std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_fifo();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let restored_open = open_runtime_key_after_stat(&path).unwrap().is_some();
        let restored_public = keys
            .load("open-boundary-actor")
            .unwrap()
            .unwrap()
            .public_key();
        assert!(refused && still_fifo && restored_open);
        assert_eq!(restored_public, public);
        fifo_test_child::complete(&home);
    }

    #[cfg(unix)]
    #[test]
    fn n10_runtime_key_symlink_and_oversized_regular_file_are_not_accepted_keys() {
        let folder = tempfile::tempdir().unwrap();
        let keys = KeyStore::new(folder.path());
        let public = keys.create("n10-actor").unwrap().public_key();
        let path = keys.path("n10-actor").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let target = folder.path().join("other.pkcs8");
        std::fs::write(&target, &bytes).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(
            keys.load("n10-actor").is_err(),
            "do not read a matching key through a symlink"
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, vec![0; 131072]).unwrap();
        assert!(matches!(
            keys.load("n10-actor"),
            Err(ProofError::Key("runtime key is too large"))
        ));
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(
            keys.load("n10-actor").unwrap().unwrap().public_key(),
            public
        );
    }
}

#[cfg(all(test, unix))]
mod settlement_directory_tests {
    use super::*;
    #[test]
    fn outbox_settlement_refuses_fifo_and_regular_file_with_absence_and_directory_positives() {
        use std::os::unix::{ffi::OsStrExt as _, fs::FileTypeExt as _};
        let Some(home) = fifo_test_child::home(concat!(
            module_path!(),
            "::",
            "outbox_settlement_refuses_fifo_and_regular_file_with_absence_and_directory_positives"
        )) else {
            return;
        };
        let outbox = journal::Outbox::new(&home);
        let dir = home.join("op-sender-outbox");
        assert!(
            outbox.settle().is_ok(),
            "confirmed absence needs no directory"
        );
        let states = SenderStates::new(&home);
        let owner = states.lock("settle-actor").unwrap();
        let name = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        fifo_test_child::loading(&home);
        assert!(outbox.settle().is_err());
        assert!(
            sync_dir(&dir).is_err(),
            "actual open refuses FIFO even after metadata changes"
        );
        assert!(std::fs::symlink_metadata(&dir)
            .unwrap()
            .file_type()
            .is_fifo());
        assert!(matches!(
            states.lock("settle-actor"),
            Err(EnrollError::Busy)
        ));
        std::fs::remove_file(&dir).unwrap();
        std::fs::write(&dir, b"not a directory").unwrap();
        assert!(outbox.settle().is_err());
        assert!(sync_dir(&dir).is_err());
        std::fs::remove_file(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        assert!(outbox.settle().is_ok());
        drop(owner);
        fifo_test_child::complete(&home);
    }
}
