//! Private, read-only namespace evidence attached to a real actor lock.
//! The surrounding shared/exclusive guard determines its authority. This detects sequential path
//! rebinding; it does not claim atomicity against arbitrary hostile filesystem
//! mutation between checks and use (the existing actor-lock custody boundary).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(not(windows))]
type Identity = (u64, u64);
#[cfg(windows)]
type Identity = (u64, [u8; 16]);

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
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };
    // ReFS does not guarantee uniqueness of the legacy 64-bit file index.
    // Require full volume+128-bit identity; unsupported queries fail closed.
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    checked_windows_identity(info.VolumeSerialNumber, info.FileId.Identifier)
}

#[cfg(windows)]
fn checked_windows_identity(volume: u64, file_id: [u8; 16]) -> io::Result<Identity> {
    // Unsupported IDs are zero; an unknown unique ID is all ones. Neither
    // sentinel identifies an object even when the query itself succeeds.
    if file_id == [0; 16] || file_id == [u8::MAX; 16] {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "app-data storage has no usable physical file identity",
        ));
    }
    Ok((volume, file_id))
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
    io::Error::other("OP sender lock namespace changed")
}

/// Captures one directory independently of actor-state/key-store roots.
/// The retained descriptor prevents inode reuse while the preparation exists.
pub(super) struct DirectoryIdentity {
    canonical: PathBuf,
    _directory: File,
    id: Identity,
}
impl DirectoryIdentity {
    pub(super) fn capture(path: &Path) -> io::Result<Self> {
        let canonical = path.canonicalize()?;
        let directory = directory(path)?;
        let value = Self {
            canonical,
            id: identity(&directory)?,
            _directory: directory,
        };
        if !value.matches(path) {
            return Err(changed());
        }
        Ok(value)
    }
    /// All mutations target the retained descriptor, never a re-resolved path.
    /// The callback runs before rename so reentrant writes can be refused by
    /// the caller's exact expected-entry check. No user callback runs between
    /// that check and rename; the post-rename sync callback remains observable.
    pub(super) fn replace(
        &self,
        name: &std::ffi::OsStr,
        bytes: &[u8],
        sync_path: &Path,
        sync: super::SyncDir,
        before_publish: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::fd::{AsRawFd as _, FromRawFd as _};
            use std::os::unix::ffi::OsStrExt as _;
            if !matches!(
                Path::new(name).components().next(),
                Some(std::path::Component::Normal(_))
            ) || Path::new(name).components().count() != 1
            {
                return Err(changed());
            }
            let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| changed())?;
            let temp = std::ffi::CString::new(format!(
                "journal-tmp-{}",
                crate::relay::store::random_uuid()
            ))
            .map_err(|_| changed())?;
            let fd = unsafe {
                libc::openat(
                    self._directory.as_raw_fd(),
                    temp.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_CLOEXEC
                        | libc::O_NOFOLLOW
                        | libc::O_NONBLOCK,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut file = unsafe { File::from_raw_fd(fd) };
            struct Temp<'a> {
                directory: &'a File,
                name: std::ffi::CString,
                armed: bool,
            }
            impl Drop for Temp<'_> {
                fn drop(&mut self) {
                    if self.armed {
                        unsafe {
                            libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0);
                        }
                    }
                }
            }
            let mut temp = Temp {
                directory: &self._directory,
                name: temp,
                armed: true,
            };
            file.write_all(bytes)?;
            file.sync_all()?;
            self._directory.sync_all()?;
            sync(sync_path)?;
            before_publish()?;
            if unsafe {
                libc::renameat(
                    self._directory.as_raw_fd(),
                    temp.name.as_ptr(),
                    self._directory.as_raw_fd(),
                    name.as_ptr(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            temp.armed = false;
            self._directory.sync_all()?;
            sync(sync_path)
        }
        #[cfg(not(unix))]
        {
            let _ = (name, bytes, sync_path, sync, before_publish);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "anchored protected journal writes are unsupported here",
            ))
        }
    }

    pub(super) fn matches(&self, path: &Path) -> bool {
        let check = || -> io::Result<bool> {
            if path.canonicalize()? != self.canonical {
                return Ok(false);
            }
            Ok(identity(&directory(path)?)? == self.id)
        };
        check().unwrap_or(false)
    }
}

pub(super) struct Namespace {
    canonical: PathBuf,
    _directory: File,
    directory_id: Identity,
    _lock_directory: File,
    lock_directory_id: Identity,
    lock_relative: PathBuf,
    lock_id: Identity,
}

impl Namespace {
    pub(super) fn capture(private: &Path, lock_relative: PathBuf, held: &File) -> io::Result<Self> {
        let canonical = private.canonicalize()?;
        let directory = directory(&canonical)?;
        let directory_id = identity(&directory)?;
        let lock_parent = lock_relative.parent().ok_or_else(changed)?;
        let lock_directory = self::directory(&private.join(lock_parent))?;
        let lock_directory_id = identity(&lock_directory)?;
        let lock_id = identity(held)?;
        let value = Self {
            canonical,
            _directory: directory,
            directory_id,
            _lock_directory: lock_directory,
            lock_directory_id,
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
            let lock_parent = self.lock_relative.parent().ok_or_else(changed)?;
            let state = directory(&private.join(lock_parent))?;
            if identity(&state)? != self.lock_directory_id {
                return Ok(false);
            }
            let lock = lock_file(&private.join(&self.lock_relative))?;
            Ok(identity(&lock)? == self.lock_id)
        };
        check().unwrap_or(false)
    }
}

#[cfg(all(test, windows))]
mod windows_identity_tests {
    use super::*;
    #[test]
    fn full_file_identity_distinguishes_high_64_bits_and_volume() {
        let low = [0u8; 16];
        let mut high = low;
        high[15] = 1;
        let original: Identity = (1, low);
        assert_ne!(
            original,
            (1, high),
            "ReFS identity must retain upper 64 bits"
        );
        assert_ne!(
            original,
            (1u64 << 40, low),
            "volume must retain all 64 bits"
        );
    }
    #[test]
    fn zero_windows_file_identity_is_unsupported_without_truncating_real_ids() {
        assert_eq!(
            checked_windows_identity(7, [0; 16]).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        let mut high = [0; 16];
        high[15] = 1;
        assert_eq!(
            checked_windows_identity(1u64 << 40, high).unwrap(),
            (1u64 << 40, high)
        );
    }

    #[test]
    fn unknown_all_ones_windows_file_identity_is_refused_without_collapsing_nearby_ids() {
        assert_eq!(
            checked_windows_identity(7, [u8::MAX; 16])
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        let mut real = [u8::MAX; 16];
        real[15] -= 1;
        assert_eq!(checked_windows_identity(7, real).unwrap(), (7, real));
        assert_ne!(checked_windows_identity(8, real).unwrap(), (7, real));
    }

    #[test]
    fn actual_windows_file_ids_are_stable_and_distinct_for_two_live_files() {
        let dir = tempfile::tempdir().unwrap();
        let a = std::fs::File::create(dir.path().join("a")).unwrap();
        let b = std::fs::File::create(dir.path().join("b")).unwrap();
        let a_id = identity(&a).unwrap();
        assert_eq!(identity(&a).unwrap(), a_id);
        assert_ne!(identity(&b).unwrap(), a_id);
    }
}
