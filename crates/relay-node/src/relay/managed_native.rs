//! Private, exact-session transport to an external supervised Claude.
//! A descriptor proves only a local transport, never sender authority.
use crate::platform::fs;
use crate::relay::{
    daemon::{Config, Core},
    delivery::policy::{Delivery, MessageRef},
    harness::claude::channel::{self, SendError},
    inject::{CheckedAdmission, InjectOutcome, NativeAdmission},
    process::{ProcessInfo, ProcessTable, SystemProcesses},
    store::{Registration, SessionKind},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const RECEIPT_WAIT: Duration = Duration::from_secs(5);
const LOCK_WAIT: Duration = Duration::from_secs(2);
const FRAME_LIMIT: usize = 256 * 1024;

fn hash(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}
fn canonical_uuid(value: &str) -> bool {
    crate::relay::store::is_uuid(value)
        && !value.bytes().any(|b| b.is_ascii_uppercase())
        && value != "00000000-0000-0000-0000-000000000000"
}
fn eligible(r: &Registration) -> bool {
    r.target.kind == SessionKind::ClaudeTerminal
        && r.spawn.is_none()
        && canonical_uuid(&r.target.id)
}

#[derive(Clone)]
struct Paths {
    registry: PathBuf,
    journal: PathBuf,
}
impl Paths {
    #[cfg(test)]
    fn new(core: &Core) -> Self {
        Self::from_config(&core.config)
    }
    fn from_config(config: &Config) -> Self {
        let state = config
            .env
            .get("XDG_STATE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::fs::canonicalize(&config.home)
                    .unwrap_or_else(|_| config.home.clone())
                    .join(".local/state")
            });
        Self {
            registry: state.join("agent-relay/native-headless"),
            journal: config.app_data_dir.join("managed-native-claude"),
        }
    }
    fn descriptor(&self, sid: &str) -> PathBuf {
        self.registry
            .join(format!("{}.json", hash(format!("claude\0{sid}"))))
    }
    fn record(&self, input: &Input) -> PathBuf {
        self.journal
            .join(hash(&input.binding.session_id))
            .join(format!("{}.json", input.uuid))
    }
    fn shared(&self, input: &Input) -> PathBuf {
        self.registry
            .join(".core-input")
            .join(hash(&input.binding.session_id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Descriptor {
    version: u32,
    kind: String,
    session_id: String,
    instance_id: String,
    runtime_pid: i32,
    child_pid: i32,
    directory: PathBuf,
    receipts: PathBuf,
}
impl Descriptor {
    fn valid_for(&self, sid: &str) -> bool {
        self.version == 1
            && self.kind == "claude"
            && self.session_id == sid
            && canonical_uuid(sid)
            && canonical_uuid(&self.instance_id)
            && self.runtime_pid > 0
            && self.child_pid > 0
            && self.runtime_pid != self.child_pid
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    base_url: String,
    recipient_id: String,
    generation: Option<String>,
    session_id: String,
    delivery_id: String,
    message_id: String,
    sender_id: Option<String>,
    content_digest: String,
}
#[derive(Clone)]
struct Input {
    binding: Binding,
    uuid: String,
    digest: String,
    text: String,
}
impl Input {
    fn new(r: &Registration, d: &Delivery, text: &str) -> Self {
        let uuid = MessageRef::native_uuid(&MessageRef::of(&d.message_id));
        Self {
            digest: hash(format!("{}\0{uuid}\0{text}", r.target.id)),
            uuid,
            text: text.into(),
            binding: Binding {
                base_url: r.base_url.clone(),
                recipient_id: r.agent_id.clone(),
                generation: r.owner_input_generation.clone(),
                session_id: r.target.id.clone(),
                delivery_id: d.id.clone(),
                message_id: d.message_id.clone(),
                sender_id: d.sender_id.clone(),
                // Download results and local fetch hints may change on retry.
                // Bind the stored message, independently of rendered input.
                content_digest: hash(
                    serde_json::to_vec(&serde_json::json!([
                        d.text,
                        d.attachments
                            .iter()
                            .map(|a| (&a.file_id, &a.filename, &a.content_type, a.size_bytes))
                            .collect::<Vec<_>>()
                    ]))
                    .expect("message metadata is serializable"),
                ),
            },
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u32,
    binding: Binding,
    uuid: String,
    digest: String,
    descriptor: Descriptor,
    attempted: bool,
}
impl Record {
    fn matches(&self, input: &Input) -> bool {
        self.version == 1
            && self.binding == input.binding
            && self.uuid == input.uuid
            && self.descriptor.valid_for(&input.binding.session_id)
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    session_id: String,
    uuid: String,
    digest: String,
    instance_id: String,
    state: String,
}
#[derive(Debug)]
enum Offer {
    Absent,
    Ready,
    Outcome(InjectOutcome),
}
fn waiting() -> InjectOutcome {
    InjectOutcome::Waiting("Waiting for the exact managed Claude input channel.".into())
}
fn refused() -> InjectOutcome {
    InjectOutcome::Refused("The managed Claude channel or input binding changed.".into())
}
fn uncertain() -> InjectOutcome {
    InjectOutcome::InDoubt(
        "Managed Claude may have accepted this input; it will not be sent again.".into(),
    )
}

/// Ancestors may be root-owned read-only paths, or sticky system temp dirs.
/// The transport objects themselves must be private to this OS user.
fn private(path: &Path, directory: bool) -> io::Result<std::fs::Metadata> {
    if !path.is_absolute()
        || path.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let uid = crate::relay::peer::current_uid();
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
        || (directory && !metadata.is_dir())
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    for parent in path.ancestors().skip(1) {
        let m = std::fs::symlink_metadata(parent)?;
        if m.file_type().is_symlink()
            || !m.is_dir()
            || (m.uid() != 0 && m.uid() != uid)
            || (m.mode() & 0o022 != 0 && !(m.mode() & 0o1000 != 0 && m.uid() == 0))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(metadata)
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let before = private(path, false)?;
    if !before.is_file() || before.len() > 16 * 1024 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let after = file.metadata()?;
    if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut bytes = Vec::new();
    file.take(16 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 16 * 1024 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}
fn optional<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match read_json(path) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
fn descriptor(paths: &Paths, sid: &str) -> Result<Option<Descriptor>, InjectOutcome> {
    let path = paths.descriptor(sid);
    let Some(d): Option<Descriptor> = optional(&path).map_err(|_| refused())? else {
        return Ok(None);
    };
    private(&paths.registry, true).map_err(|_| refused())?;
    if !d.valid_for(sid) {
        return Err(refused());
    }
    private(&d.directory, true).map_err(|_| refused())?;
    private(&d.receipts, true).map_err(|_| refused())?;
    let log = private(&channel::log_path(&d.directory, sid), false).map_err(|_| refused())?;
    if !log.is_file() {
        return Err(refused());
    }
    let fifo = private(&channel::input_path(&d.directory, sid), false).map_err(|_| refused())?;
    if !fs::is_fifo(&fifo.file_type()) {
        return Err(refused());
    }
    Ok(Some(d))
}
fn live(d: &Descriptor, table: &dyn ProcessTable) -> Option<(ProcessInfo, ProcessInfo)> {
    let table = table.uncached().unwrap_or(table);
    let runtime = table.process(d.runtime_pid)?;
    let child = table.process(d.child_pid)?;
    let uid = crate::relay::peer::current_uid();
    (runtime.uid == uid
        && child.uid == uid
        && child.parent == runtime.pid
        && !table.zombie(runtime.pid)
        && !table.zombie(child.pid))
    .then_some((runtime, child))
}
fn receipt(d: &Descriptor, input: &Input, digest: &str) -> Result<Option<InjectOutcome>, ()> {
    let path = d.receipts.join(format!("{}.json", input.uuid));
    let Some(r): Option<Receipt> = optional(&path).map_err(|_| ())? else {
        return Ok(None);
    };
    if r.version != 1
        || r.session_id != input.binding.session_id
        || r.uuid != input.uuid
        || r.digest != digest
        || r.instance_id != d.instance_id
    {
        return Ok(Some(refused()));
    }
    Ok(Some(match r.state.as_str() {
        "accepted" | "completed" | "failed" => InjectOutcome::Delivered,
        _ => uncertain(),
    }))
}
fn durable_dirs(path: &Path) -> io::Result<()> {
    durable_dirs_with(path, fs::sync_dir)
}
fn durable_dirs_with(path: &Path, sync: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    fs::create_private_dir_all(path)?;
    private(path, true)?;
    // Persist every newly created link, including links above the record's
    // immediate parent. write_atomic alone only syncs that final parent.
    // Include existing links too: another creator or an earlier failed sync
    // can leave them visible without having made them durable yet.
    for directory in path.ancestors().skip(1) {
        sync(directory)?;
    }
    Ok(())
}
fn save(path: &Path, record: &Record) -> io::Result<()> {
    #[cfg(test)]
    tests::save_fault(path)?;
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    durable_dirs(parent)?;
    fs::write_atomic(
        path,
        &serde_json::to_vec(record).map_err(|_| io::ErrorKind::InvalidData)?,
    )
}
fn offer(
    paths: &Paths,
    input: &Input,
    table: &dyn ProcessTable,
    admit: Option<&(dyn NativeAdmission + Send + Sync)>,
    timeout: Duration,
) -> Offer {
    offer_route(paths, input, table, admit, timeout, false)
}
/// Read-only discovery must not make ordinary routes depend on writable
/// managed storage, a descriptor, or another delivery's session lock.
fn prior_record(paths: &Paths, input: &Input) -> Result<Option<Record>, InjectOutcome> {
    let mut prior: Option<Record> = None;
    for path in [
        paths.record(input),
        paths.shared(input).join(format!("{}.json", input.uuid)),
    ] {
        if let Some(record) = optional::<Record>(&path).map_err(|_| uncertain())? {
            if !record.matches(input) {
                return Err(refused());
            }
            if let Some(old) = prior
                .as_ref()
                .filter(|old| old.attempted && record.attempted)
            {
                if old.digest != record.digest || old.descriptor != record.descriptor {
                    return Err(uncertain());
                }
            }
            if prior.as_ref().is_none_or(|old| !old.attempted) {
                prior = Some(record);
            }
        }
    }
    Ok(prior)
}
fn settled_record(record: &Record, input: &Input) -> Offer {
    if record.attempted {
        Offer::Outcome(
            receipt(&record.descriptor, input, &record.digest)
                .ok()
                .flatten()
                .unwrap_or_else(uncertain),
        )
    } else {
        Offer::Ready
    }
}
fn observation_lock(paths: &Paths, input: &Input) -> io::Result<Option<std::fs::File>> {
    let path = paths.shared(input).join(".lock");
    let before = private(&path, false)?;
    if !before.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let after = file.metadata()?;
    if (before.dev(), before.ino()) != (after.dev(), after.ino()) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    match fs2::FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(Some(file)),
        Err(error) if fs::lock_held(&error) => Ok(None),
        Err(error) => Err(error),
    }
}
fn observe_record(paths: &Paths, record: &Record, input: &Input) -> Offer {
    if !record.attempted {
        return Offer::Ready;
    }
    if let Ok(Some(outcome @ (InjectOutcome::Delivered | InjectOutcome::Refused(_)))) =
        receipt(&record.descriptor, input, &record.digest)
    {
        return Offer::Outcome(outcome);
    }
    // A write-ahead marker is not yet evidence of a completed/abandoned
    // attempt. Never terminally fail it while its writer can roll back a
    // proven zero-byte denial. This never creates a lock file or waits.
    let _lock = match observation_lock(paths, input) {
        Ok(None) => return Offer::Outcome(waiting()),
        Ok(Some(lock)) => lock,
        Err(_) => return Offer::Outcome(uncertain()),
    };
    match prior_record(paths, input) {
        Ok(Some(current)) => settled_record(&current, input),
        Ok(None) => Offer::Outcome(uncertain()),
        Err(outcome) => Offer::Outcome(outcome),
    }
}
/// New submission serializes on registry/.core-input/<session-hash>/.lock.
/// Prior receipt observation tries that lock read-only only for a known
/// attempted message, without waiting or gating unrelated peer deliveries.
fn offer_route(
    paths: &Paths,
    input: &Input,
    table: &dyn ProcessTable,
    admit: Option<&(dyn NativeAdmission + Send + Sync)>,
    timeout: Duration,
    prefer_existing: bool,
) -> Offer {
    let initial = match prior_record(paths, input) {
        Ok(record) => record,
        Err(outcome) => return Offer::Outcome(outcome),
    };
    if let Some(record) = initial.as_ref().filter(|record| record.attempted) {
        return observe_record(paths, record, input);
    }
    if initial.is_none() && prefer_existing {
        return Offer::Absent;
    }
    // No receiver and no selection: existing native delivery needs no managed
    // directory creation, permission changes, fsync or advisory lock.
    match descriptor(paths, &input.binding.session_id) {
        Ok(None) if initial.is_none() => {
            return if admit.is_some() {
                Offer::Outcome(waiting())
            } else {
                Offer::Absent
            }
        }
        Err(outcome) => return Offer::Outcome(outcome),
        _ => {}
    }
    // This location and lock survive descriptor removal and are common to
    // every app-data directory. Observe them before considering another route.
    let shared_dir = paths.shared(input);
    if durable_dirs(&shared_dir).is_err() {
        return Offer::Outcome(waiting());
    }
    let _lock = match fs::lock_exclusive_bounded(&shared_dir.join(".lock"), LOCK_WAIT) {
        Ok(lock) => lock,
        Err(_) => return Offer::Outcome(waiting()),
    };
    let record_path = paths.record(input);
    let shared_path = shared_dir.join(format!("{}.json", input.uuid));
    let prior = match prior_record(paths, input) {
        Ok(record) => record,
        Err(outcome) => return Offer::Outcome(outcome),
    };
    if let Some(record) = prior.as_ref().filter(|record| record.attempted) {
        return settled_record(record, input);
    }
    if prior.is_none() && prefer_existing {
        return Offer::Absent;
    }
    let current = match descriptor(paths, &input.binding.session_id) {
        Ok(d) => d,
        // Already attempted input can still observe its original private receipt.
        Err(_) if prior.as_ref().is_some_and(|r| r.attempted) => None,
        Err(o) => return Offer::Outcome(o),
    };
    let Some(held) = prior
        .as_ref()
        .map(|r| &r.descriptor)
        .or(current.as_ref())
        .cloned()
    else {
        return if prior.is_some() || admit.is_some() {
            Offer::Outcome(waiting())
        } else {
            Offer::Absent
        };
    };
    if private(&held.receipts, true).is_err() {
        return Offer::Outcome(if prior.as_ref().is_some_and(|r| r.attempted) {
            uncertain()
        } else {
            refused()
        });
    }
    if admit.is_none() {
        return Offer::Ready;
    }
    let Some(d) = current else {
        return Offer::Outcome(waiting());
    };
    // A rotating runtime cannot change receipt directories while this route
    // is preparing input under a different session lock.
    if d.receipts != held.receipts {
        return Offer::Outcome(refused());
    }
    match receipt(&d, input, &input.digest) {
        Ok(Some(o)) => return Offer::Outcome(o),
        Err(_) => return Offer::Outcome(refused()),
        Ok(None) => {}
    }
    let Some(processes) = live(&d, table) else {
        return Offer::Outcome(waiting());
    };
    let fifo = channel::input_path(&d.directory, &d.session_id);
    let meta = match private(&fifo, false) {
        Ok(m) => m,
        Err(_) => return Offer::Outcome(refused()),
    };
    let frame = format!(
        "\n{}",
        channel::user_turn(&input.text, &input.binding.message_id)
    );
    if input.text.trim().is_empty() || frame.len() + 1 > FRAME_LIMIT {
        return Offer::Outcome(refused());
    }
    let admit = admit.unwrap();
    let guard = CheckedAdmission(|| {
        if descriptor(paths, &d.session_id).ok().flatten().as_ref() != Some(&d)
            || live(&d, table) != Some(processes)
        {
            return Err(refused());
        }
        // Proof expiry is checked after filesystem/process preparation,
        // including on the last check immediately before the first byte.
        admit.check()
    });
    if let Err(o) = guard.check() {
        return Offer::Outcome(o);
    }
    let mut record = Record {
        version: 1,
        binding: input.binding.clone(),
        uuid: input.uuid.clone(),
        digest: input.digest.clone(),
        descriptor: d.clone(),
        attempted: true,
    };
    if save(&record_path, &record)
        .and_then(|_| save(&shared_path, &record))
        .is_err()
    {
        // No writer was called. Correct every persisted marker while holding
        // the shared lock; otherwise conservatively preserve uncertainty.
        record.attempted = false;
        let local = save(&record_path, &record);
        let shared = save(&shared_path, &record);
        return Offer::Outcome(if local.is_ok() && shared.is_ok() {
            waiting()
        } else {
            uncertain()
        });
    }
    let sent = channel::send_checked_bound(&fifo, &frame, &guard, (meta.dev(), meta.ino()));
    match sent {
        Ok(()) => {}
        Err(SendError::Partial(_)) => return Offer::Outcome(uncertain()),
        Err(error) => {
            record.attempted = false;
            if save(&shared_path, &record)
                .and_then(|_| save(&record_path, &record))
                .is_err()
            {
                return Offer::Outcome(uncertain());
            }
            return Offer::Outcome(match error {
                SendError::Admission(o) => o,
                _ => waiting(),
            });
        }
    }
    let deadline = Instant::now() + timeout;
    loop {
        match receipt(&d, input, &input.digest) {
            Ok(Some(o @ InjectOutcome::Delivered)) | Ok(Some(o @ InjectOutcome::Refused(_))) => {
                return Offer::Outcome(o)
            }
            _ => {}
        }
        if Instant::now() >= deadline || live(&d, table) != Some(processes) {
            return Offer::Outcome(uncertain());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Core {
    /// Prior provider acceptance is an observation, even if fresh authority
    /// was revoked. This path never selects or submits a new managed turn.
    pub(crate) async fn observe_managed_headless(
        &self,
        r: &Registration,
        d: &Delivery,
        text: &str,
        hold_unattempted: bool,
    ) -> Option<InjectOutcome> {
        if r.target.kind != SessionKind::ClaudeTerminal || !canonical_uuid(&r.target.id) {
            return None;
        }
        let config = self.config.clone();
        let input = Input::new(r, d, text);
        match tokio::task::spawn_blocking(move || {
            let paths = Paths::from_config(&config);
            match prior_record(&paths, &input) {
                Ok(Some(record)) => observe_record(&paths, &record, &input),
                Ok(None) => Offer::Absent,
                Err(outcome) => Offer::Outcome(outcome),
            }
        })
        .await
        {
            Ok(Offer::Outcome(outcome)) => Some(outcome),
            Ok(Offer::Ready) if hold_unattempted => Some(waiting()),
            Ok(Offer::Absent | Offer::Ready) => None,
            Err(_) => Some(uncertain()),
        }
    }
    /// None preserves all existing routes when no managed transport exists.
    /// A selected managed route never falls back after disappearance.
    pub(crate) async fn deliver_managed_headless(
        &self,
        r: &Registration,
        d: &Delivery,
        text: &str,
    ) -> Option<InjectOutcome> {
        if r.target.kind != SessionKind::ClaudeTerminal || !canonical_uuid(&r.target.id) {
            return None;
        }
        let config = self.config.clone();
        let paths = match tokio::task::spawn_blocking(move || Paths::from_config(&config)).await {
            Ok(paths) => paths,
            Err(_) => return Some(waiting()),
        };
        let input = Input::new(r, d, text);
        let check_paths = paths.clone();
        let check_input = input.clone();
        let prefer_existing = !eligible(r) || self.mobile_handoff_enabled(r);
        let observed = tokio::task::spawn_blocking(move || {
            offer_route(
                &check_paths,
                &check_input,
                &SystemProcesses::default(),
                None,
                RECEIPT_WAIT,
                prefer_existing,
            )
        })
        .await;
        match observed {
            Ok(Offer::Absent) => return None,
            Ok(Offer::Outcome(o)) => return Some(o),
            Err(_) => return Some(uncertain()),
            Ok(Offer::Ready) => {}
        }
        if self.native_input_retired(r, d) {
            return Some(refused());
        }
        if let Some(o) = self.native_fence_outcome(r, d) {
            return Some(o);
        }
        let authority = match self.native_input_authority_checked(r, d).await {
            Ok(a) => a,
            Err(e) => return Some(e.outcome()),
        };
        if !self.pin_native_input(r, d) {
            if self.store.read(|s| {
                s.owner_input_intents
                    .as_ref()
                    .is_some_and(|pins| pins.len() >= crate::relay::store::REMEMBERED_DELIVERIES)
            }) {
                return Some(InjectOutcome::Refused(
                    "The unresolved native input journal is full; no peer fallback is permitted."
                        .into(),
                ));
            }
            return Some(waiting());
        }
        let Some(core) = self.arc() else {
            return Some(waiting());
        };
        let r = r.clone();
        let d = d.clone();
        Some(
            tokio::task::spawn_blocking(move || {
                let guard = CheckedAdmission(|| {
                    core.store.reload().map_err(|_| waiting())?;
                    authority.check(&core, &r).map_err(|e| e.outcome())?;
                    if core.native_input_retired(&r, &d) {
                        return Err(refused());
                    }
                    if core.store.read(|s| s.was_handled(&d.id)) {
                        return Err(waiting());
                    }
                    if let Some(o) = core.hand_over_held(&r, &d) {
                        return Err(o);
                    }
                    Ok(())
                });
                match offer(
                    &paths,
                    &input,
                    &SystemProcesses::default(),
                    Some(&guard),
                    RECEIPT_WAIT,
                ) {
                    Offer::Outcome(o) => o,
                    _ => waiting(),
                }
            })
            .await
            .unwrap_or_else(|_| uncertain()),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests;
