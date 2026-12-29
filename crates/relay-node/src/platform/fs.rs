//! Owner-only files and folders, and the file facts Unix keeps in a mode.
//!
//! Unix gets its modes and `O_NOFOLLOW`. Windows has no mode bits: a file
//! created inside the person's profile (`%USERPROFILE%`, `%LOCALAPPDATA%`)
//! inherits an access list that admits only them, SYSTEM and
//! administrators, which is what `0600`/`0700` promise on Unix. So on
//! Windows the private variants create files and folders plainly, report
//! no mode, and never rewrite an access list.

use std::fs::{DirBuilder, FileType, Metadata, OpenOptions};
use std::io;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// `options` creating files with `mode` (Unix); unchanged on Windows.
pub fn with_mode(options: &mut OpenOptions, mode: u32) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode)
    }
    #[cfg(windows)]
    {
        let _ = mode;
        options
    }
}

/// `options` creating files readable and writable by this user only.
pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
    with_mode(options, 0o600)
}

/// `options` refusing to open through a symbolic link at the last path
/// component (`O_NOFOLLOW`). Windows opens through it: creating a symbolic
/// link there takes Developer Mode or an administrator, and another
/// account cannot plant one inside this person's profile.
pub fn no_follow(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW)
    }
    #[cfg(windows)]
    {
        options
    }
}

/// `builder` creating folders with `mode` (Unix); unchanged on Windows.
pub fn dir_with_mode(builder: &mut DirBuilder, mode: u32) -> &mut DirBuilder {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(mode)
    }
    #[cfg(windows)]
    {
        let _ = mode;
        builder
    }
}

/// `builder` creating folders only this user can enter.
pub fn private_dir(builder: &mut DirBuilder) -> &mut DirBuilder {
    dir_with_mode(builder, 0o700)
}

/// Creates `path` and its missing parents as private folders.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    private_dir(DirBuilder::new().recursive(true)).create(path)
}

/// Sets `path`'s permission bits (Unix). Windows keeps the inherited access
/// list and succeeds.
pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// The permission bits (`0o7777`) of `metadata`; `None` on Windows, which
/// has none.
pub fn mode_of(metadata: &Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        None
    }
}

/// Whether `metadata` is private to its owner: no group or other bits in
/// `mask` on Unix (`0o077` for "nobody else", `0o022` for "nobody else may
/// write"). Always on Windows, where profile files are private by their
/// inherited access list (see the module comment).
pub fn private_to_owner(metadata: &Metadata, mask: u32) -> bool {
    mode_of(metadata).is_none_or(|mode| mode & mask == 0)
}

/// Whether this process's user owns the file. Windows answers yes: the
/// callers only ask about files inside this person's own profile, which
/// another account cannot write (see the module comment).
pub fn owned_by_current_user(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        metadata.uid() == unsafe { libc::geteuid() }
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        true
    }
}

/// Whether the file's owner is root or this user (Unix). Yes on Windows, as
/// for `owned_by_current_user`.
pub fn owned_by_root_or_current_user(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.uid() == 0 || owned_by_current_user(metadata)
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        true
    }
}

/// The file's inode (Unix). `None` on Windows: std's file index is not
/// stable there, so callers fall back to the path and size they also keep.
pub fn inode(metadata: &Metadata) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(metadata.ino())
    }
    #[cfg(windows)]
    {
        let _ = metadata;
        None
    }
}

/// What Windows reports for one open file. Its volume and NTFS file index
/// name the file itself: not its creation time, which NTFS "tunnels" from a
/// deleted or renamed file to one created under the same name moments
/// later. Size and last write time change when it is rewritten in place.
#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FileIndex {
    pub volume: u32,
    pub index: u64,
    pub size: u64,
    pub written: u64,
}

/// The volume, file index, size and last write time of an open file.
#[cfg(windows)]
pub fn file_index(file: &std::fs::File) -> Option<FileIndex> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` is open for this call and `info` is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) } == 0 {
        return None;
    }
    let join = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    Some(FileIndex {
        volume: info.dwVolumeSerialNumber,
        index: join(info.nFileIndexHigh, info.nFileIndexLow),
        size: join(info.nFileSizeHigh, info.nFileSizeLow),
        written: join(
            info.ftLastWriteTime.dwHighDateTime,
            info.ftLastWriteTime.dwLowDateTime,
        ),
    })
}

/// Opens `path` to read with any sharing, so no writer or deleter is ever
/// refused, and a reparse point (a link) as itself, never followed.
#[cfg(windows)]
pub fn open_shared(path: &Path) -> io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_ALL: u32 = 0x7;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Whether `file_type` is a named pipe (FIFO). Never on Windows, whose
/// named pipes are not files on a disk.
pub fn is_fifo(file_type: &FileType) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        file_type.is_fifo()
    }
    #[cfg(windows)]
    {
        let _ = file_type;
        false
    }
}

/// Makes `link` a symbolic link to `original`. On Windows that needs
/// Developer Mode or an administrator, and fails with the OS error without.
pub fn symlink(original: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(original, link)
    }
    #[cfg(windows)]
    {
        if original.is_dir() {
            std::os::windows::fs::symlink_dir(original, link)
        } else {
            std::os::windows::fs::symlink_file(original, link)
        }
    }
}

/// Flushes a folder's entries (a rename or a new file in it) to disk. A
/// folder cannot be opened for flushing on Windows, whose file system
/// journals its entries, so it succeeds there.
pub fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(path)?.sync_all()
    }
    #[cfg(windows)]
    {
        let _ = path;
        Ok(())
    }
}

/// Whether `error`, from a `try_lock_shared` or `try_lock_exclusive` call,
/// says another handle holds the lock. Unix answers `EWOULDBLOCK`, which is
/// `ErrorKind::WouldBlock`; Windows answers `ERROR_LOCK_VIOLATION`, which
/// std leaves uncategorized, so matching the kind alone turns every held
/// lock there into a failure.
pub fn lock_held(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock
        || (error.raw_os_error().is_some()
            && error.raw_os_error() == fs2::lock_contended_error().raw_os_error())
}

/// Opens `path` as a private, non-symlink regular file owned by this user
/// (`0600`, no group or other access on Unix), creating any missing parent
/// directories as private (`0700`) first.
pub fn open_private_lock(path: &Path) -> io::Result<std::fs::File> {
    open_lock(path, false)
}

fn open_lock(path: &Path, migrate_legacy_readonly: bool) -> io::Result<std::fs::File> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    let file = no_follow(private(&mut options)).open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !owned_by_current_user(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("lock file {} is not private", path.display()),
        ));
    }
    if !private_to_owner(&metadata, 0o077) {
        // Legacy locks created under the default umask (e.g. 0644) had no
        // group/other write bits. Tighten the opened descriptor in place so
        // its inode stays the same for concurrent processes holding flock.
        if !migrate_legacy_readonly || !private_to_owner(&metadata, 0o7022) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("lock file {} is not private", path.display()),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let tightened = file.metadata()?;
        if !private_to_owner(&tightened, 0o077) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("lock file {} is not private", path.display()),
            ));
        }
    }
    Ok(file)
}

fn lock_retrying(mut acquire: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    loop {
        match acquire() {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Acquires an exclusive advisory lock on a private lock file at `path`.
/// The lock is released when the returned `File` is dropped.
pub fn lock_exclusive(path: &Path) -> io::Result<std::fs::File> {
    let file = open_private_lock(path)?;
    lock_retrying(|| fs2::FileExt::lock_exclusive(&file))?;
    Ok(file)
}

/// Acquires an exclusive advisory lock on a private lock file at `path`,
/// waiting with bounded exponential backoff up to `max_wait` so a stalled
/// peer process cannot block callers forever.
pub fn lock_exclusive_bounded(path: &Path, max_wait: Duration) -> io::Result<std::fs::File> {
    let file = open_private_lock(path)?;
    let deadline = Instant::now() + max_wait;
    let mut backoff = Duration::from_millis(5);
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if lock_held(&error) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("timed out waiting for exclusive lock {}", path.display()),
                    ));
                }
                std::thread::sleep(backoff.min(deadline - now));
                backoff = (backoff * 2).min(Duration::from_millis(100));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Acquires an exclusive advisory lock on `path`, migrating a pre-existing
/// owner-owned regular lock file that has no group/other write bits (such as
/// a legacy `0644` file created under umask `022`) to `0600` in place via its
/// open descriptor so concurrent processes continue sharing the same inode.
pub fn lock_exclusive_migrating_legacy(path: &Path) -> io::Result<std::fs::File> {
    let file = open_lock(path, true)?;
    lock_retrying(|| fs2::FileExt::lock_exclusive(&file))?;
    Ok(file)
}

/// Acquires a shared advisory lock on a private lock file at `path`.
/// The lock is released when the returned `File` is dropped.
pub fn lock_shared(path: &Path) -> io::Result<std::fs::File> {
    let file = open_private_lock(path)?;
    lock_retrying(|| fs2::FileExt::lock_shared(&file))?;
    Ok(file)
}

/// Attempts to acquire an exclusive advisory lock on a private lock file at
/// `path` without blocking. Returns `Ok(None)` when another handle holds it.
pub fn try_lock_exclusive(path: &Path) -> io::Result<Option<std::fs::File>> {
    let file = open_private_lock(path)?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(error) if lock_held(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Creates `dir` and any missing parents, private to this user. A `dir`
/// that already exists is used only when it is a real directory (not a
/// symlink) this user owns and no one else can write to; its permissions
/// are never changed, so a planted path cannot be re-permissioned.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        builder.mode(0o700);
        builder.create(dir)?;
        let entry = std::fs::symlink_metadata(dir)?;
        if !entry.is_dir()
            || entry.uid() != crate::relay::peer::current_uid()
            || entry.mode() & 0o022 != 0
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "{} must be a directory only you can write to",
                    dir.display()
                ),
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    builder.create(dir)
}

fn make_private_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Replaces `path` with `body` atomically: a reader sees the old file or the
/// new one, never a mix. The file is private to this user. Any failure is an
/// error, including one after `path` was replaced; a caller that keeps state
/// in step with the file tells those apart with [`write_atomic_outcome`].
pub fn write_atomic(path: &Path, body: &[u8]) -> std::io::Result<()> {
    write_atomic_outcome(path, body).map_err(std::io::Error::from)
}

/// Why [`write_atomic_outcome`] failed.
#[derive(Debug)]
pub enum AtomicWriteError {
    /// `path` still holds what it held before.
    NotReplaced(std::io::Error),
    /// `path` holds the new body, but its directory could not be synced, so
    /// a crash may still bring the old file back.
    ReplacedUnsynced(std::io::Error),
}

impl std::fmt::Display for AtomicWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AtomicWriteError::NotReplaced(error) => write!(f, "file not replaced: {error}"),
            AtomicWriteError::ReplacedUnsynced(error) => {
                write!(f, "file replaced, but its directory not synced: {error}")
            }
        }
    }
}

impl std::error::Error for AtomicWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            AtomicWriteError::NotReplaced(error) | AtomicWriteError::ReplacedUnsynced(error) => {
                Some(error)
            }
        }
    }
}

impl From<AtomicWriteError> for std::io::Error {
    fn from(error: AtomicWriteError) -> std::io::Error {
        match error {
            AtomicWriteError::NotReplaced(error) | AtomicWriteError::ReplacedUnsynced(error) => {
                error
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Fails the directory sync after the rename, on this thread.
    pub(crate) static FAIL_DIRECTORY_SYNC: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// An absolute extended path for Win32 APIs, without querying the filesystem.
#[cfg(windows)]
fn extended_windows_path(path: &Path) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Prefix};

    // GetFullPathNameW normalizes relative paths, separators and dot segments
    // without opening the directory. canonicalize would require querying its
    // ancestors' normalized names, which a writable SMB share may forbid.
    let absolute = std::path::absolute(path)?;
    let mut extended = OsString::from(r"\\?\");
    match absolute.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) => extended.push(absolute.as_os_str()),
            Prefix::UNC(..) => {
                extended.push(r"UNC\");
                let rest: Vec<u16> = absolute.as_os_str().encode_wide().skip(2).collect();
                extended.push(OsString::from_wide(&rest));
            }
            // Already verbatim, or a device namespace whose spelling must stay.
            _ => return Ok(absolute),
        },
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected an absolute Windows path",
            ));
        }
    }
    Ok(PathBuf::from(extended))
}

/// [`write_atomic`], telling a failure that left the old file in place from
/// one after `path` was replaced.
pub fn write_atomic_outcome(path: &Path, body: &[u8]) -> Result<(), AtomicWriteError> {
    use AtomicWriteError::{NotReplaced, ReplacedUnsynced};
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // tempfile passes these paths directly to Win32 when it persists a file.
    // Rust's ordinary file APIs accept long paths, but MoveFileExW needs the
    // extended path form. Normalize the parent without opening it before
    // creating the temporary file, so both sides of the rename use that form
    // even though the destination does not exist yet.
    #[cfg(windows)]
    let (parent, path) = {
        let parent = extended_windows_path(parent).map_err(NotReplaced)?;
        let name = path.file_name().ok_or_else(|| {
            NotReplaced(io::Error::new(
                io::ErrorKind::InvalidInput,
                "atomic write requires a file name",
            ))
        })?;
        let path = parent.join(name);
        (parent, path)
    };
    // The rename is durable only once the directory is synced; callers rely
    // on it (a recovery intent must outlive a crash). The directory is
    // opened before the rename, so one that cannot be opened fails the
    // write with the old file intact. Windows cannot open a directory for
    // syncing.
    #[cfg(unix)]
    let directory = std::fs::File::open(parent).map_err(NotReplaced)?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(NotReplaced)?;
    make_private_file(file.path()).map_err(NotReplaced)?;
    std::io::Write::write_all(&mut file, body).map_err(NotReplaced)?;
    file.as_file().sync_all().map_err(NotReplaced)?;
    file.persist(path)
        .map_err(|error| NotReplaced(error.error))?;
    #[cfg(test)]
    if FAIL_DIRECTORY_SYNC.with(std::cell::Cell::get) {
        return Err(ReplacedUnsynced(std::io::Error::other(
            "injected directory sync failure",
        )));
    }
    #[cfg(unix)]
    directory.sync_all().map_err(ReplacedUnsynced)?;
    Ok(())
}

/// Writes `bytes` to `path` as a 0600 file in 0700 directories, swapped
/// into place.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let failed = |error: std::io::Error| format!("Could not save the file ({error}).");
    let directory = path.parent().ok_or("No directory.")?;
    create_private_dir_all(directory).map_err(failed)?;
    let temporary = directory.join(format!(".{}.tmp", crate::relay::store::random_uuid()));
    let result = (|| {
        let mut file =
            private(std::fs::OpenOptions::new().write(true).create_new(true)).open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn extended_paths_normalize_without_querying_directories() {
        // These need not exist: conversion must not open a local directory
        // or query a share whose ancestors may deny normalized-name access.
        for (input, expected) in [
            (
                r"C:/relay-path-test-missing/child/../journal",
                r"\\?\C:\relay-path-test-missing\journal",
            ),
            (
                r"\\relay-path-test.invalid\share\child\..\journal",
                r"\\?\UNC\relay-path-test.invalid\share\journal",
            ),
            (r"\\?\C:\journal", r"\\?\C:\journal"),
            (
                r"\\?\UNC\relay-path-test.invalid\share\journal",
                r"\\?\UNC\relay-path-test.invalid\share\journal",
            ),
        ] {
            assert_eq!(
                extended_windows_path(Path::new(input)).unwrap(),
                Path::new(expected)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn atomic_write_normalizes_parent_dot_segments() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("journal");
        std::fs::create_dir(&parent).unwrap();
        let path = root
            .path()
            .join("unused")
            .join("..")
            .join("journal")
            .join("selection.json");
        write_atomic(&path, b"selection").unwrap();
        assert_eq!(
            std::fs::read(parent.join("selection.json")).unwrap(),
            b"selection"
        );
        assert_eq!(std::fs::read_dir(parent).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn atomic_write_creates_and_replaces_files_beyond_max_path() {
        let root = tempfile::tempdir().unwrap();
        let parent = root
            .path()
            .join("journal")
            .join("a".repeat(96))
            .join("b".repeat(96));
        std::fs::create_dir_all(&parent).unwrap();
        let path = parent.join(format!(
            "{}_{}.verified.json",
            "b".repeat(64),
            "c".repeat(36)
        ));
        assert!(path.as_os_str().len() > 260);

        write_atomic(&path, b"first selection").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first selection");
        write_atomic(&path, b"verified selection").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"verified selection");
        assert_eq!(std::fs::read_dir(parent).unwrap().count(), 1);
    }

    /// A directory that cannot be opened for its sync fails the write
    /// before the rename: the old file stays, and nothing was replaced.
    #[cfg(unix)]
    #[test]
    fn an_unopenable_directory_fails_before_the_rename() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("d");
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("state.json");
        write_atomic(&path, b"old").unwrap();
        // Writable and searchable, so a temporary file and a rename would
        // work, but not readable, so it cannot be opened.
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o300)).unwrap();
        // SAFETY: geteuid has no preconditions and cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        let outcome = write_atomic_outcome(&path, b"new");
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        if root {
            return; // root opens any directory
        }
        assert!(
            matches!(outcome, Err(AtomicWriteError::NotReplaced(_))),
            "{outcome:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(
            std::fs::read_dir(&folder).unwrap().count(),
            1,
            "no stray file"
        );
    }

    /// A failure after the rename says the file was replaced.
    #[test]
    fn a_failure_after_the_rename_reports_the_file_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_atomic(&path, b"old").unwrap();
        FAIL_DIRECTORY_SYNC.with(|fail| fail.set(true));
        let outcome = write_atomic_outcome(&path, b"new");
        FAIL_DIRECTORY_SYNC.with(|fail| fail.set(false));
        assert!(
            matches!(outcome, Err(AtomicWriteError::ReplacedUnsynced(_))),
            "{outcome:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn a_lock_another_handle_holds_is_held_on_every_platform() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("collector.lock");
        let open = || {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap()
        };
        let holder = open();
        fs2::FileExt::lock_exclusive(&holder).unwrap();
        let error = fs2::FileExt::try_lock_exclusive(&open()).unwrap_err();
        assert!(lock_held(&error), "{error:?}");
        fs2::FileExt::unlock(&holder).unwrap();
        fs2::FileExt::try_lock_exclusive(&open()).unwrap();
    }

    #[test]
    fn other_errors_are_not_a_held_lock() {
        assert!(!lock_held(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refused"
        )));
        assert!(!lock_held(&io::Error::from_raw_os_error(2)));
    }

    #[test]
    fn private_lock_helpers_serialize_and_reject_insecure_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("shared.lock");
        let held = lock_exclusive(&path).unwrap();
        assert!(try_lock_exclusive(&path).unwrap().is_none());
        assert_eq!(
            lock_exclusive_bounded(&path, Duration::from_millis(15))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        drop(held);
        let bounded = lock_exclusive_bounded(&path, Duration::from_millis(50)).unwrap();
        drop(bounded);
        let acquired = try_lock_exclusive(&path).unwrap();
        assert!(acquired.is_some());
        drop(acquired);
        let shared = lock_shared(&path).unwrap();
        assert!(try_lock_exclusive(&path).unwrap().is_none());
        drop(shared);

        #[cfg(unix)]
        {
            let loose = dir.path().join("loose.lock");
            std::fs::write(&loose, b"").unwrap();
            set_mode(&loose, 0o644).unwrap();
            assert_eq!(
                lock_exclusive(&loose).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            let link = dir.path().join("link.lock");
            symlink(&path, &link).unwrap();
            assert!(lock_exclusive(&link).is_err());

            // Legacy migration tightens owner-only-writable 0644 files in place
            // without replacing the inode, while rejecting group/world-writable
            // files and symlinks.
            let before_inode = inode(&std::fs::metadata(&loose).unwrap());
            let migrated = lock_exclusive_migrating_legacy(&loose).unwrap();
            let after_meta = migrated.metadata().unwrap();
            assert_eq!(mode_of(&after_meta), Some(0o600));
            assert_eq!(inode(&after_meta), before_inode);
            drop(migrated);

            let group_writable = dir.path().join("group_writable.lock");
            std::fs::write(&group_writable, b"").unwrap();
            set_mode(&group_writable, 0o664).unwrap();
            assert_eq!(
                lock_exclusive_migrating_legacy(&group_writable)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(lock_exclusive_migrating_legacy(&link).is_err());
        }
    }
}
