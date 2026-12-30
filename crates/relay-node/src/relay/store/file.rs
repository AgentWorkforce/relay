use super::{
    random_hex, random_uuid, session_refresh, Decoded, LaunchGates, Store, REMEMBERED_DELIVERIES,
};
use fs2::FileExt;
use std::path::{Path, PathBuf};
use std::{
    fmt, fs,
    io::{ErrorKind, Write},
};

/// Why the store could not be read or saved. Messages are safe to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The file did not decode; it was kept at `aside` and the core started
    /// without it.
    SetAside { aside: PathBuf },
    /// The file exists but cannot be read; nothing is saved until it can.
    Unreadable { path: PathBuf, reason: String },
    /// Another process wrote a form this version cannot read; this change
    /// was not saved.
    ChangedUnreadable { path: PathBuf },
    /// Writing failed.
    Write { path: PathBuf, reason: String },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::SetAside { aside } => write!(
                f,
                "Your saved agents could not be read. They were kept in {} and Agent Relay started without them.",
                aside.display()
            ),
            StoreError::Unreadable { path, reason } => write!(
                f,
                "Your saved agents at {} could not be read ({reason}), so changes are not being saved.",
                path.display()
            ),
            StoreError::ChangedUnreadable { path } => write!(
                f,
                "Another copy of Agent Relay wrote {} in a form this version cannot read, so this change was not saved.",
                path.display()
            ),
            StoreError::Write { path, reason } => {
                write!(f, "Could not save {} ({reason}).", path.display())
            }
        }
    }
}

impl std::error::Error for StoreError {}

pub(super) enum Contents {
    Missing,
    Store(Box<Decoded>),
    Undecodable,
    Unreadable(String),
}

/// The store on disk, with this process's last view of it.
pub struct StoreFile {
    pub(super) path: PathBuf,
    machine_prefix: String,
    /// The file as this process last read or wrote it: the common ancestor
    /// of this process's changes and anyone else's.
    pub(super) baseline: Store,
    pub(super) blocked: Option<StoreError>,
}

impl StoreFile {
    pub fn new(path: PathBuf, machine_prefix: &str) -> StoreFile {
        StoreFile {
            path,
            machine_prefix: machine_prefix.into(),
            baseline: Store::default(),
            blocked: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The stored agents, or an empty store and the reason there is none.
    /// A store in an earlier format is migrated and written back.
    pub fn load(&mut self) -> (Store, Option<StoreError>) {
        let result = self.with_lock(|file| match file.read() {
            Contents::Missing => {
                file.baseline = Store::default();
                Ok((Store::default(), None))
            }
            Contents::Store(decoded) => {
                // A migration that cannot be written back yet still loads:
                // the next save writes the migrated store.
                let error = match decoded.migrated {
                    true => file.write(&decoded.store).err(),
                    false => None,
                };
                file.baseline = decoded.store.clone();
                Ok((decoded.store, error))
            }
            Contents::Undecodable => {
                let aside = file.set_aside()?;
                file.baseline = Store::default();
                Ok((Store::default(), Some(StoreError::SetAside { aside })))
            }
            Contents::Unreadable(reason) => {
                let error = StoreError::Unreadable {
                    path: file.path.clone(),
                    reason,
                };
                file.blocked = Some(error.clone());
                Ok((Store::default(), Some(error)))
            }
        });
        match result {
            Ok(loaded) => loaded,
            Err(error) => {
                self.blocked = Some(error.clone());
                (Store::default(), Some(error))
            }
        }
    }

    /// Writes `store` merged with the file's current contents and returns
    /// what was written.
    pub fn save(&mut self, store: &Store) -> Result<Store, StoreError> {
        if let Some(blocked) = &self.blocked {
            return Err(blocked.clone());
        }
        self.with_lock(|file| {
            let merged = match file.read() {
                Contents::Missing => store.clone(),
                Contents::Store(theirs) => Store::merged(&file.baseline, store, &theirs.store),
                Contents::Undecodable => {
                    return Err(StoreError::ChangedUnreadable {
                        path: file.path.clone(),
                    })
                }
                Contents::Unreadable(reason) => {
                    return Err(StoreError::Unreadable {
                        path: file.path.clone(),
                        reason,
                    })
                }
            };
            file.check_owner_input_capacity(&merged)?;
            file.write(&merged)?;
            file.baseline = merged.clone();
            Ok(merged)
        })
    }

    pub(super) fn check_owner_input_capacity(&self, store: &Store) -> Result<(), StoreError> {
        if store
            .owner_input_intents
            .as_ref()
            .is_some_and(|pins| pins.len() > REMEMBERED_DELIVERIES)
        {
            return Err(StoreError::Write {
                path: self.path.clone(),
                reason: "The unresolved native input journal is full; no pins were evicted.".into(),
            });
        }
        Ok(())
    }

    pub(super) fn read(&self) -> Contents {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Contents::Missing,
            Err(error) => return Contents::Unreadable(error.kind().to_string()),
        };
        match Store::decode(&bytes, &self.machine_prefix) {
            Ok(decoded) => Contents::Store(Box::new(decoded)),
            Err(_) => Contents::Undecodable,
        }
    }

    fn set_aside(&self) -> Result<PathBuf, StoreError> {
        let stamp = chrono::Utc::now().format("%Y-%m-%dT%H%M%SZ");
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        let mut aside = self
            .path
            .with_file_name(format!("{name}.unreadable-{stamp}"));
        if aside.exists() {
            aside = self
                .path
                .with_file_name(format!("{name}.unreadable-{stamp}-{}", random_hex(8)));
        }
        fs::rename(&self.path, &aside).map_err(|error| StoreError::Unreadable {
            path: self.path.clone(),
            reason: error.kind().to_string(),
        })?;
        Ok(aside)
    }

    /// Agent tokens are in here: the file is created readable by this user
    /// only, then swapped into place.
    pub(super) fn write(&self, store: &Store) -> Result<(), StoreError> {
        let failed = |error: std::io::Error| StoreError::Write {
            path: self.path.clone(),
            reason: error.kind().to_string(),
        };
        let directory = self.path.parent().unwrap_or(Path::new("."));
        let temporary = directory.join(format!(".injectable-agents-{}.json", random_uuid()));
        let result = (|| {
            let mut file =
                crate::platform::fs::private(fs::OpenOptions::new().write(true).create_new(true))
                    .open(&temporary)?;
            file.write_all(&store.encode())?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)?;
            // The rename is durable once the directory is. The new file is
            // already in place, so a failure here does not undo the save.
            let _ = crate::platform::fs::sync_dir(directory);
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map_err(failed)
    }

    /// Runs `body` holding an exclusive `flock` on the sibling lock file, so
    /// another process's read-merge-write never interleaves with this one's.
    pub(super) fn with_lock<T>(
        &mut self,
        body: impl FnOnce(&mut StoreFile) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let unreadable = |path: &Path, error: std::io::Error| StoreError::Unreadable {
            path: path.to_path_buf(),
            reason: error.kind().to_string(),
        };
        let directory = self.path.parent().unwrap_or(Path::new(".")).to_path_buf();
        if !directory.exists() {
            fs::create_dir_all(&directory).map_err(|e| unreadable(&directory, e))?;
            let _ = crate::platform::fs::set_mode(&directory, 0o700);
        } else {
            keep_private(&directory);
        }
        let mut lock_path = self.path.clone().into_os_string();
        lock_path.push(".lock");
        let lock_path = PathBuf::from(lock_path);
        let lock = session_refresh::lock_file(&lock_path).map_err(|e| unreadable(&lock_path, e))?;
        let result = body(self);
        let _ = FileExt::unlock(&lock);
        result
    }
}

/// Tightens the store's folder (the app data folder) to this user alone
/// (clearing its group and other bits) when
/// it already existed with group or other access: the core did not create
/// it, or something loosened it since. A folder of another user's is left
/// as it is. Never fails the caller; a folder that cannot be tightened is
/// logged.
fn keep_private(directory: &Path) {
    let Ok(metadata) = fs::metadata(directory) else {
        return;
    };
    if !metadata.is_dir()
        || !crate::platform::fs::owned_by_current_user(&metadata)
        || crate::platform::fs::private_to_owner(&metadata, 0o077)
    {
        return;
    }
    let mode = crate::platform::fs::mode_of(&metadata).unwrap_or_default();
    // Only the group and other bits go: the owner's own bits are left as
    // they are (a folder made read-only stays read-only).
    let private = mode & 0o700;
    match crate::platform::fs::set_mode(directory, private) {
        Ok(()) => crate::relay::diagnostics::write(format_args!(
            "relay: app data folder {} was mode {mode:o}, open to other users; set it to {private:o}",
            directory.display()
        )),
        Err(error) => crate::relay::diagnostics::write(format_args!(
            "relay: app data folder {} is mode {mode:o}, open to other users, and could not be set to {private:o}: {error}",
            directory.display()
        )),
    }
}

/// The store as the daemon holds it: the in-memory copy every change goes
/// through, and the file it is saved to.
pub struct StoreHandle {
    pub(super) inner: std::sync::Mutex<HandleState>,
    /// Told whenever the store's error changes, for the status snapshot.
    on_error: std::sync::OnceLock<Box<dyn Fn(Option<String>) + Send + Sync>>,
}

pub(super) struct HandleState {
    pub(super) store: Store,
    pub(super) file: StoreFile,
    load_error: Option<StoreError>,
    pub(super) save_error: Option<StoreError>,
}

impl HandleState {
    pub(super) fn error(&self) -> Option<String> {
        self.save_error
            .as_ref()
            .or(self.load_error.as_ref())
            .map(ToString::to_string)
    }

    pub(super) fn saved(&mut self, saved: Store) {
        // A save adopts what other processes wrote, this setting included.
        crate::relay::codex::compact::adopt(saved.hides_relay_messages());
        crate::relay::session_tokens::set_enabled(saved.session_send_tokens_on());
        // The launch registrations and held send claims are never saved:
        // they stay as they are.
        let launch_gates = std::mem::take(&mut self.store.launch_gates);
        let held = std::mem::take(&mut self.store.held_socket_claims);
        self.store = saved;
        self.store.launch_gates = launch_gates;
        self.store.held_socket_claims = held;
        self.save_error = None;
        // A migration that could not be written back is written now.
        if matches!(self.load_error, Some(StoreError::Write { .. })) {
            self.load_error = None;
        }
    }
}

impl StoreHandle {
    /// Loads (and if need be migrates) the store at `path`.
    pub fn open(path: PathBuf, machine_prefix: &str) -> StoreHandle {
        let mut file = StoreFile::new(path, machine_prefix);
        let (store, load_error) = file.load();
        StoreHandle {
            inner: std::sync::Mutex::new(HandleState {
                store,
                file,
                load_error,
                save_error: None,
            }),
            on_error: std::sync::OnceLock::new(),
        }
    }

    /// Calls `report` with the store's error each time it changes.
    pub fn watch_errors(&self, report: impl Fn(Option<String>) + Send + Sync + 'static) {
        let _ = self.on_error.set(Box::new(report));
    }

    pub(super) fn report(&self, before: Option<String>, after: Option<String>) {
        if before != after {
            if let Some(report) = self.on_error.get() {
                report(after);
            }
        }
    }

    pub fn read<T>(&self, read: impl FnOnce(&Store) -> T) -> T {
        read(
            &self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .store,
        )
    }

    pub fn snapshot(&self) -> Store {
        self.read(Store::clone)
    }

    /// Applies `change` and saves, adopting what another process wrote
    /// since. When the save fails the change is undone, so memory never
    /// claims what disk does not hold.
    pub fn update<T>(&self, change: impl FnOnce(&mut Store) -> T) -> Result<T, StoreError> {
        blocking(|| self.update_now(change))
    }

    fn update_now<T>(&self, change: impl FnOnce(&mut Store) -> T) -> Result<T, StoreError> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = state.store.clone();
        let result = change(&mut state.store);
        if state.store == before {
            return Ok(result);
        }
        let error_before = state.error();
        let changed = state.store.clone();
        let outcome = match state.file.save(&changed) {
            Ok(saved) => {
                state.saved(saved);
                Ok(result)
            }
            Err(error) => {
                state.store = before;
                state.save_error = Some(error.clone());
                Err(error)
            }
        };
        let error_after = state.error();
        drop(state);
        self.report(error_before, error_after);
        outcome
    }

    /// Applies `change` and saves, keeping the change in memory even when
    /// the save fails: for delivery records, where forgetting that a message
    /// was injected would inject it again. A later `flush` makes it durable.
    pub fn remember<T>(&self, change: impl FnOnce(&mut Store) -> T) -> Result<T, StoreError> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = change(&mut state.store);
        drop(state);
        self.flush().map(|_| result)
    }

    /// Saves the current store again, to make in-memory records durable.
    pub fn flush(&self) -> Result<(), StoreError> {
        blocking(|| self.flush_now())
    }

    fn flush_now(&self) -> Result<(), StoreError> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let error_before = state.error();
        let store = state.store.clone();
        let outcome = match state.file.save(&store) {
            Ok(saved) => {
                state.saved(saved);
                Ok(())
            }
            Err(error) => {
                state.save_error = Some(error.clone());
                Err(error)
            }
        };
        let error_after = state.error();
        drop(state);
        self.report(error_before, error_after);
        outcome
    }

    /// Changes the launched agents' relaygate registrations, which live in
    /// memory alone: nothing is saved.
    pub fn launch_gates<T>(&self, change: impl FnOnce(&mut LaunchGates) -> T) -> T {
        change(
            &mut self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .store
                .launch_gates,
        )
    }

    /// Why the store could not be saved last time, or could not be read.
    pub fn error(&self) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .error()
    }
}

/// Runs a save, which waits for the file lock and syncs to disk, telling a
/// multi-threaded runtime to move its other tasks off this worker first.
pub(super) fn blocking<T>(save: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(save)
        }
        _ => save(),
    }
}
