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
pub use enrollment::*;
pub mod hook;
pub mod http;
pub mod journal;
#[cfg(test)]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Intent {
    /// The Engine's opaque workspace id and actor id, as enrollment
    /// returned them (never the Gate-local agent id).
    pub workspace_id: String,
    pub agent_id: String,
    pub incarnation_id: String,
    /// The send's Idempotency-Key.
    pub request_key: String,
    pub path: String,
    /// SHA-256 of the exact body bytes sent.
    pub body_sha256: String,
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
        std::fs::File::open(dir)?.sync_all()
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
            UNSUPPORTED.lock().unwrap().retain(|d| d != &self.0);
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
}

/// Runtime keys by Core-local actor id, in the core's private directory.
/// Callers outside `enrollment::run` must hold the actor's lock
/// (`SenderStates::lock`).
pub struct KeyStore {
    dir: PathBuf,
    sync: SyncDir,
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
        settle_dir(&self.dir, self.sync)
    }

    /// Makes whatever key entries are visible durable (see
    /// `SenderStates::settle`). A missing directory has nothing to settle.
    pub fn settle(&self) -> Result<(), ProofError> {
        settle_dir(&self.dir, self.sync)
            .map_err(|_| ProofError::Key("runtime key could not be made durable"))
    }

    /// The actor's key, if one was created.
    pub fn load(&self, agent_id: &str) -> Result<Option<RuntimeKey>, ProofError> {
        match std::fs::read(self.path(agent_id)?) {
            Ok(bytes) => RuntimeKey::from_pkcs8(&bytes).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(ProofError::Key("runtime key could not be read")),
        }
    }

    /// A fresh key for an explicit enrollment or replacement, durable (file
    /// and directory entry) before it is returned. An existing key is never
    /// overwritten here: replacement retires it first (`remove`).
    pub fn create(&self, agent_id: &str) -> Result<RuntimeKey, ProofError> {
        let path = self.path(agent_id)?;
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| ProofError::Key("runtime key could not be created"))?;
        write_private(&self.dir, &path, pkcs8.as_ref(), self.sync)?;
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
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if let Some(parent) = dir.parent() {
        sync(parent)?;
    }
    Ok(())
}

/// Makes `dir`'s visible entries, and its own entry in its parent, durable.
/// Nothing to do when `dir` does not exist.
pub(crate) fn settle_dir(dir: &Path, sync: SyncDir) -> std::io::Result<()> {
    if !dir.exists() {
        return Ok(());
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
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| ProofError::Key("runtime key could not be saved"))?;
    sync(dir).map_err(|_| ProofError::Key("runtime key could not be made durable"))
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
}
