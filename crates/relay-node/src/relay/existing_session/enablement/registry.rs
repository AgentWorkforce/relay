//! Immutable file-backed registry of already-open Grok leader bindings.

use crate::relay::existing_session::grok::{self, Authority};
use crate::relay::existing_session::platform::{self, DirBuilderExt, MetadataExt, OpenOptionsExt};
use crate::relay::existing_session::{
    Binding, Eligibility, Failure, Gate, Outcome, Provider, Transport,
};
use crate::relay::store::{random_hex, SessionKind, Target};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StoredBinding {
    workspace_id: String,
    session_id: String,
    owner_id: String,
    owner_uid: u32,
    cwd: PathBuf,
    model_id: String,
    agent_version: String,
    executable: PathBuf,
    leader_pid: i32,
    leader_start: u64,
    socket_path: PathBuf,
    socket_device: u64,
    socket_inode: u64,
    /// The references of the bindings this one replaced, newest first: each
    /// was rebound only after its leader was proven gone, under the same
    /// workspace, owner and uid. An agent pinned to any of them is still
    /// pinned to this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lineage: Vec<String>,
}

/// How many replaced references a binding remembers.
const LINEAGE_LIMIT: usize = 16;

impl StoredBinding {
    /// The same binding, regardless of what it replaced.
    fn same_identity(&self, other: &StoredBinding) -> bool {
        let mut left = self.clone();
        left.lineage.clear();
        let mut right = other.clone();
        right.lineage.clear();
        left == right
    }

    fn from_binding(binding: &Binding) -> Option<Self> {
        if binding.provider != Provider::Grok
            || binding.transport != Transport::Acp
            || !binding.endpoint_id.is_empty()
            || !binding.auth_id.is_empty()
            || !binding.protocol_id.is_empty()
            || binding.credential_reference != grok::existing_reference(binding)
        {
            return None;
        }
        Some(Self {
            workspace_id: binding.workspace_id.clone(),
            session_id: binding.session_id.clone(),
            owner_id: binding.owner_id.clone(),
            owner_uid: binding.owner_uid,
            cwd: binding.cwd.clone(),
            model_id: binding.model_id.clone(),
            agent_version: binding.agent_version.clone(),
            executable: binding.executable.clone(),
            leader_pid: binding.leader_pid,
            leader_start: binding.leader_start,
            socket_path: binding.socket_path.clone(),
            socket_device: binding.socket_device,
            socket_inode: binding.socket_inode,
            lineage: Vec::new(),
        })
    }

    fn binding(&self) -> Binding {
        let mut binding = Binding {
            provider: Provider::Grok,
            transport: Transport::Acp,
            workspace_id: self.workspace_id.clone(),
            session_id: self.session_id.clone(),
            endpoint_id: String::new(),
            owner_id: self.owner_id.clone(),
            credential_reference: String::new(),
            owner_uid: self.owner_uid,
            auth_id: String::new(),
            protocol_id: String::new(),
            cwd: self.cwd.clone(),
            model_id: self.model_id.clone(),
            agent_version: self.agent_version.clone(),
            executable: self.executable.clone(),
            leader_pid: self.leader_pid,
            leader_start: self.leader_start,
            socket_path: self.socket_path.clone(),
            socket_device: self.socket_device,
            socket_inode: self.socket_inode,
        };
        // Derived from the stored identity, so it cannot drift from it.
        binding.credential_reference = grok::existing_reference(&binding);
        binding
    }
}

pub struct Registry {
    directory: PathBuf,
}

impl Registry {
    pub fn open(directory: impl AsRef<Path>) -> std::io::Result<Self> {
        let directory = directory.as_ref().to_path_buf();
        match fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
        {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(&directory)?;
        // Owner read as well as write and search: a directory that cannot be
        // enumerated would hide rows that delivery could still reach.
        if !metadata.is_dir()
            || metadata.uid() != platform::getuid()
            || metadata.mode() & 0o777 != 0o700
        {
            return Err(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "binding directory is not private",
            ));
        }
        Ok(Self { directory })
    }

    fn lock(&self) -> std::io::Result<File> {
        crate::platform::fs::lock_exclusive(&self.directory.join(".lock"))
    }

    pub(crate) fn path_for(&self, session_id: &str) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(session_id.as_bytes());
        self.directory
            .join(format!("{:x}.binding", hasher.finalize()))
    }

    fn read_file(&self, path: &Path) -> std::io::Result<StoredBinding> {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_file()
            || metadata.uid() != platform::getuid()
            || metadata.mode() & 0o077 != 0
        {
            return Err(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "binding file is not private",
            ));
        }
        let text = fs::read_to_string(path)?;
        serde_json::from_str(&text)
            .map_err(|error| std::io::Error::new(ErrorKind::InvalidData, error))
    }

    fn write_temp(&self, temp: &Path, path: &Path, stored: &StoredBinding) -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(platform::O_NOFOLLOW)
            .mode(0o600)
            .open(temp)?;
        let body = serde_json::to_vec(stored)
            .map_err(|error| std::io::Error::new(ErrorKind::InvalidData, error))?;
        file.write_all(&body)?;
        file.sync_all()?;
        fs::rename(temp, path)?;
        File::open(&self.directory)?.sync_all()
    }

    fn write_new(&self, path: &Path, stored: &StoredBinding) -> std::io::Result<()> {
        // A unique name, so a crash between create and rename cannot leave a
        // file that blocks every later registration of this session.
        let temp = path.with_extension(format!("binding.{}.tmp", random_hex(16)));
        let result = self.write_temp(&temp, path, stored);
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    /// Stores `binding` when the authority proves it. The same binding may be
    /// repeated. A different binding for that session is refused and the
    /// stored bytes stay as they were, unless the stored leader is dead and
    /// the new binding has the same workspace, owner and uid: like a managed
    /// relaunch, a session is rebound only under the authority it had.
    pub fn register(&self, binding: &Binding, authority: &dyn Authority) -> Result<(), Failure> {
        if binding.provider != Provider::Grok || binding.transport != Transport::Acp {
            return Err(Failure::UnsupportedRoute);
        }
        if !Target::new(SessionKind::GrokOpen, binding.session_id.as_str()).is_valid() {
            return Err(Failure::IdentityMismatch);
        }
        if Gate::enabled([Provider::Grok]).eligibility(binding) != Eligibility::Eligible
            || !authority.verify(binding)
        {
            return Err(Failure::IdentityMismatch);
        }
        let mut stored = StoredBinding::from_binding(binding).ok_or(Failure::UnsupportedRoute)?;
        let file = self.lock().map_err(|_| Failure::JournalUnavailable)?;
        let path = self.path_for(&binding.session_id);
        let result = self.store_locked(&path, &mut stored, authority);
        FileExt::unlock(&file).ok();
        result
    }

    fn store_locked(
        &self,
        path: &Path,
        stored: &mut StoredBinding,
        authority: &dyn Authority,
    ) -> Result<(), Failure> {
        if !path.exists() {
            return self
                .write_new(path, stored)
                .map_err(|_| Failure::JournalUnavailable);
        }
        match self.read_file(path) {
            Ok(existing) if existing.same_identity(stored) => Ok(()),
            Ok(existing)
                if (
                    &existing.workspace_id,
                    &existing.owner_id,
                    existing.owner_uid,
                ) == (&stored.workspace_id, &stored.owner_id, stored.owner_uid)
                    && authority.dead(&existing.binding()) =>
            {
                // The replaced binding's reference, and what it replaced,
                // stay with the session so a pinned agent follows it.
                stored.lineage = std::iter::once(existing.binding().credential_reference)
                    .chain(existing.lineage.iter().cloned())
                    .take(LINEAGE_LIMIT)
                    .collect();
                self.write_new(path, stored)
                    .map_err(|_| Failure::JournalUnavailable)
            }
            Ok(_) => Err(Failure::IdentityMismatch),
            Err(_) => Err(Failure::JournalUnavailable),
        }
    }

    /// The stored binding of `session_id` whether or not it still proves:
    /// what a rebinding keeps (workspace, owner, uid, directory). `None` when
    /// nothing is stored under that session's own name.
    pub fn stored(&self, session_id: &str) -> Result<Option<Binding>, Failure> {
        let file = self.lock().map_err(|_| Failure::JournalUnavailable)?;
        let path = self.path_for(session_id);
        let result = if !path.exists() {
            Ok(None)
        } else {
            match self.read_file(&path) {
                Ok(stored) if stored.session_id == session_id => Ok(Some(stored.binding())),
                Ok(_) => Ok(None),
                Err(_) => Err(Failure::JournalUnavailable),
            }
        };
        FileExt::unlock(&file).ok();
        result
    }

    /// Whether an agent pinned to `pinned` may be delivered through
    /// `binding`: it is that binding, or one the binding replaced after its
    /// leader was proven gone under the same workspace, owner and uid.
    pub fn pin_accepts(&self, binding: &Binding, pinned: &str) -> Result<bool, Failure> {
        if pinned == binding.credential_reference {
            return Ok(true);
        }
        let file = self.lock().map_err(|_| Failure::JournalUnavailable)?;
        let result = match self.read_file(&self.path_for(&binding.session_id)) {
            Ok(stored) if stored.binding() == *binding => {
                Ok(stored.lineage.iter().any(|replaced| replaced == pinned))
            }
            Ok(_) => Ok(false),
            Err(_) => Err(Failure::JournalUnavailable),
        };
        FileExt::unlock(&file).ok();
        result
    }

    /// The stored binding when it still proves. One that does not, even with
    /// its leader dead, is kept but not returned: it pins the session's
    /// workspace and owner for any later rebinding. `Ok(None)` means there is
    /// nothing that may be sent.
    pub fn proved_binding(
        &self,
        session_id: &str,
        authority: &dyn Authority,
    ) -> Result<Option<Binding>, Failure> {
        let file = self.lock().map_err(|_| Failure::JournalUnavailable)?;
        // Delivery fails exactly when listing does: a registry `proved`
        // cannot enumerate is unavailable here too. One transient gap is
        // left: an I/O error partway through `proved`'s enumeration empties
        // the listing while this open-only check still succeeds. That never
        // hides one session while serving it, and clears on the next read.
        if fs::read_dir(&self.directory).is_err() {
            FileExt::unlock(&file).ok();
            return Err(Failure::JournalUnavailable);
        }
        let path = self.path_for(session_id);
        let result = self.read_proved_locked(&path, session_id, authority);
        FileExt::unlock(&file).ok();
        result
    }

    fn read_proved_locked(
        &self,
        path: &Path,
        session_id: &str,
        authority: &dyn Authority,
    ) -> Result<Option<Binding>, Failure> {
        if !path.exists() {
            return Ok(None);
        }
        match self.read_file(path) {
            Ok(stored) => {
                let binding = stored.binding();
                if binding.session_id != session_id {
                    fs::remove_file(path).map_err(|_| Failure::JournalUnavailable)?;
                    return Ok(None);
                }
                match authority.check_delivery(&binding) {
                    Ok(()) => Ok(Some(binding)),
                    Err(Outcome::Retry(failure) | Outcome::Waiting(failure)) => Err(failure),
                    Err(_) => Ok(None),
                }
            }
            Err(_) => Err(Failure::JournalUnavailable),
        }
    }

    /// Every stored binding that still proves. A binding file that cannot be
    /// read is skipped rather than failing the whole listing: its own session
    /// is not listed, and `proved_binding` refuses it with an error, so its
    /// deliveries retry while every other session is unaffected.
    pub fn proved(&self, authority: &dyn Authority) -> Result<Vec<Binding>, Failure> {
        let file = self.lock().map_err(|_| Failure::JournalUnavailable)?;
        let mut proved = Vec::new();
        let entries = fs::read_dir(&self.directory).map_err(|_| Failure::JournalUnavailable)?;
        for entry in entries {
            let entry = entry.map_err(|_| Failure::JournalUnavailable)?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.ends_with(".binding") || name.ends_with(".tmp") {
                continue;
            }
            let Ok(stored) = self.read_file(&entry.path()) else {
                continue;
            };
            let binding = stored.binding();
            // A record not stored under its own session's name is one
            // `proved_binding` refuses, so it is not listed either.
            if entry.path() != self.path_for(&binding.session_id) {
                continue;
            }
            if authority.verify(&binding) {
                proved.push(binding);
            }
        }
        FileExt::unlock(&file).ok();
        Ok(proved)
    }
}
