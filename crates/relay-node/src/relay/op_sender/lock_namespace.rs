//! Private, read-only namespace evidence attached to a real shared actor lock.
//! It grants no exclusive/signing authority. This detects sequential path
//! rebinding; it does not claim atomicity against arbitrary hostile filesystem
//! mutation between checks and use (the existing actor-lock custody boundary).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

type Identity = (u64, u64);

#[cfg(unix)]
fn identity(file: &File) -> io::Result<Identity> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn identity(file: &File) -> io::Result<Identity> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

#[cfg(not(any(unix, windows)))]
fn identity(_: &File) -> io::Result<Identity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity unavailable",
    ))
}

fn directory(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // Refuse non-directories atomically, before a substituted writerless
        // FIFO can block open. Keep following an unchanged directory alias:
        // canonical and retained physical identity checks bind its target.
        options.custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
        options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_dir() {
        return Err(changed());
    }
    Ok(file)
}

fn lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    // Never accept a symlink/reparse-point alias as the physical lock witness.
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(changed());
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(changed());
    }
    Ok(file)
}

fn changed() -> io::Error {
    io::Error::other("OP sender shared lock namespace changed")
}

pub(super) struct Namespace {
    canonical: PathBuf,
    _directory: File,
    directory_id: Identity,
    lock_relative: PathBuf,
    lock_id: Identity,
}

impl Namespace {
    pub(super) fn capture(private: &Path, lock_relative: PathBuf, held: &File) -> io::Result<Self> {
        let canonical = private.canonicalize()?;
        let directory = directory(&canonical)?;
        let directory_id = identity(&directory)?;
        let lock_id = identity(held)?;
        let value = Self {
            canonical,
            _directory: directory,
            directory_id,
            lock_relative,
            lock_id,
        };
        if !value.matches(private) {
            return Err(changed());
        }
        Ok(value)
    }

    pub(super) fn matches(&self, private: &Path) -> bool {
        let check = || -> io::Result<bool> {
            if private.canonicalize()? != self.canonical {
                return Ok(false);
            }
            let current = directory(private)?;
            if identity(&current)? != self.directory_id {
                return Ok(false);
            }
            let lock = lock_file(&private.join(&self.lock_relative))?;
            Ok(identity(&lock)? == self.lock_id)
        };
        check().unwrap_or(false)
    }
}
