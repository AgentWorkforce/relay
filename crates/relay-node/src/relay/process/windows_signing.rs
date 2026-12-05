//! Windows Authenticode checks for the process table, cached per file.
//!
//! The macOS table asks the kernel for a live process's code identity.
//! Windows has no such guarantee: a process of the same user may write into
//! another's memory, so these checks name an installed, validly signed
//! program and its file, not a tamper-proof process. They keep a copied,
//! unsigned or differently signed binary, a script host or a recycled pid
//! from passing as VS Code, its Copilot runtime or this program; they do not
//! defend against other code already running as this person.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use windows_sys::Win32::Foundation::{FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::Cryptography::{
    szOID_ORGANIZATION_NAME, CertGetNameStringW, CERT_NAME_ATTR_TYPE,
};
use windows_sys::Win32::Security::WinTrust::{
    WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust,
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_FILE_INFO,
    WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
};

/// The organization VS Code itself (`Code.exe`) is signed by.
pub(super) const MICROSOFT: &str = "Microsoft Corporation";
/// The organization VS Code's bundled Copilot SDK runtime is signed by.
pub(super) const GITHUB: &str = "GitHub, Inc.";

/// One file's identity: replacing or rewriting the file changes it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Identity {
    volume: u32,
    index: u64,
    size: u64,
    written: u64,
}

fn ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

fn handle_identity(handle: HANDLE) -> Option<Identity> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `handle` is an open file handle and `info` is writable.
    if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
        return None;
    }
    Some(Identity {
        volume: info.dwVolumeSerialNumber,
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        size: (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow),
        written: ticks(info.ftLastWriteTime),
    })
}

/// Opens `path` for reading while refusing writers and deleters, so the file
/// checked is the file named for as long as the handle is held. A reparse
/// point is opened as itself, never followed.
fn open_pinned(path: &Path) -> Option<std::fs::File> {
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    use std::os::windows::fs::MetadataExt;
    (metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
        .then_some(file)
}

/// The identity of the file `path` names now.
pub(super) fn identity(path: &Path) -> Option<Identity> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0x7)
        .custom_flags(0x0020_0000)
        .open(path)
        .ok()?;
    handle_identity(file.as_raw_handle() as HANDLE)
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Whether the file at `path` carries a valid embedded Authenticode
/// signature that chains to a trusted root, and the leaf signer's
/// organization is one of `organizations`. Revocation is not fetched: like
/// the macOS check, this must answer offline and quickly.
pub(super) fn signed_by(path: &Path, organizations: &[&str]) -> bool {
    let Some(file) = open_pinned(path) else {
        return false;
    };
    let handle = file.as_raw_handle() as HANDLE;
    let Some(before) = handle_identity(handle) else {
        return false;
    };
    let name = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: name.as_ptr(),
        hFile: handle,
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
        ..Default::default()
    };
    data.Anonymous.pFile = &mut info;
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and `info` outlive both calls; the state is closed below.
    let status = unsafe {
        WinVerifyTrust(
            INVALID_HANDLE_VALUE,
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast::<c_void>(),
        )
    };
    let organization = (status == 0)
        .then(|| signer_organization(data.hWVTStateData))
        .flatten();
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: closes the state the verify call opened.
    unsafe {
        WinVerifyTrust(
            INVALID_HANDLE_VALUE,
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast::<c_void>(),
        );
    }
    status == 0
        && organization.is_some_and(|o| organizations.contains(&o.as_str()))
        && handle_identity(handle) == Some(before)
        && identity(path) == Some(before)
}

/// The leaf signer certificate's organization (`O=`).
fn signer_organization(state: HANDLE) -> Option<String> {
    // SAFETY: `state` is the open verify state; each pointer is checked.
    unsafe {
        let provider = WTHelperProvDataFromStateData(state);
        if provider.is_null() {
            return None;
        }
        let signer = WTHelperGetProvSignerFromChain(provider, 0, 0, 0);
        if signer.is_null() || (*signer).csCertChain == 0 || (*signer).pasCertChain.is_null() {
            return None;
        }
        let certificate = (*(*signer).pasCertChain).pCert;
        if certificate.is_null() {
            return None;
        }
        let kind = szOID_ORGANIZATION_NAME.cast::<c_void>();
        let length = CertGetNameStringW(
            certificate,
            CERT_NAME_ATTR_TYPE,
            0,
            kind,
            std::ptr::null_mut(),
            0,
        );
        if length <= 1 {
            return None;
        }
        let mut buffer = vec![0u16; length as usize];
        let written = CertGetNameStringW(
            certificate,
            CERT_NAME_ATTR_TYPE,
            0,
            kind,
            buffer.as_mut_ptr(),
            length,
        );
        if written <= 1 {
            return None;
        }
        Some(String::from_utf16_lossy(&buffer[..written as usize - 1]))
    }
}

/// Whether two files have identical contents. Used for a copy of this
/// program, which is unsigned on Windows.
fn same_contents(left: &Path, right: &Path) -> bool {
    use sha2::{Digest, Sha256};
    fn digest(path: &Path) -> Option<(u64, [u8; 32])> {
        let mut file = open_pinned(path)?;
        let mut hasher = Sha256::new();
        let size = std::io::copy(&mut file, &mut hasher).ok()?;
        Some((size, hasher.finalize().into()))
    }
    matches!((digest(left), digest(right)), (Some(a), Some(b)) if a == b)
}

/// Signature validation reads the whole file; its result is kept while the
/// path names the same unchanged file.
#[derive(Default)]
pub struct SignatureCache {
    vscode: super::signature_cache::Cache<Identity>,
    runtime: super::signature_cache::Cache<Identity>,
    helper: super::signature_cache::Cache<Identity>,
}

impl SignatureCache {
    /// VS Code's own executable, signed by Microsoft, or its bundled Copilot
    /// SDK runtime, signed by GitHub.
    pub(super) fn trusted_vscode(&self, path: &Path) -> bool {
        let code = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("Code.exe"));
        if code {
            self.vscode
                .trusted(path, identity, |path| signed_by(path, &[MICROSOFT]))
        } else {
            self.runtime
                .trusted(path, identity, |path| signed_by(path, &[GITHUB]))
        }
    }

    /// Windows PowerShell, which Copilot runs a hook command with, where
    /// Windows installs it: a system folder only administrators write. It is
    /// catalog-signed, so it has no embedded signature to check. Copilot
    /// starts `powershell.exe`, never PowerShell 7's `pwsh.exe`.
    pub(super) fn trusted_shell(&self, path: &Path) -> bool {
        windows_powershell().is_some_and(|expected| same_path(path, &expected))
    }

    /// A copy of this program: this very file, or one with the same bytes.
    /// Release builds are not code-signed on Windows.
    pub(super) fn trusted_helper(&self, path: &Path) -> bool {
        let Ok(own) = std::env::current_exe() else {
            return false;
        };
        same_file::is_same_file(path, &own).unwrap_or(false)
            || self
                .helper
                .trusted(path, identity, |path| same_contents(path, &own))
    }
}

/// `<Windows>\System32\WindowsPowerShell\v1.0\powershell.exe`, with the Windows
/// folder from the system, not from `SystemRoot`, which any caller can set.
fn windows_powershell() -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut buffer = [0u16; 260];
    // SAFETY: the buffer is writable for its stated length in UTF-16 units.
    let length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    let length = usize::try_from(length)
        .ok()
        .filter(|n| *n > 0 && *n < buffer.len())?;
    let root = std::ffi::OsString::from_wide(&buffer[..length]);
    Some(
        Path::new(&root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe"),
    )
}

/// Windows paths compare without regard to case.
pub(super) fn same_path(left: &Path, right: &Path) -> bool {
    left.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsigned_file_is_not_signed_by_anyone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Code.exe");
        std::fs::write(&path, b"MZ not a program").unwrap();
        assert!(!signed_by(&path, &[MICROSOFT, GITHUB]));
        assert!(!SignatureCache::default().trusted_vscode(&path));
        assert!(!signed_by(&dir.path().join("missing.exe"), &[MICROSOFT]));
    }

    #[test]
    fn a_system_file_signed_by_microsoft_is_recognized_by_its_organization() {
        // Windows ships some programs with embedded signatures; skip quietly
        // on an image that catalog-signs all of them.
        let root = std::env::var_os("SystemRoot").unwrap();
        let candidates = [
            "explorer.exe",
            r"System32\WindowsPowerShell\v1.0\powershell.exe",
        ];
        for candidate in candidates {
            let path = Path::new(&root).join(candidate);
            if signed_by(&path, &[MICROSOFT]) {
                assert!(!signed_by(&path, &[GITHUB]));
                return;
            }
        }
    }

    #[test]
    fn only_windows_powershell_in_its_system_folder_is_the_hook_shell() {
        let cache = SignatureCache::default();
        assert!(cache.trusted_shell(&windows_powershell().unwrap()));
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join("powershell.exe");
        std::fs::write(&copy, b"MZ").unwrap();
        assert!(!cache.trusted_shell(&copy));
        assert!(!cache.trusted_shell(&dir.path().join("cmd.exe")));
    }

    #[test]
    fn this_program_is_the_helper_and_only_identical_bytes_match_it() {
        let cache = SignatureCache::default();
        assert!(cache.trusted_helper(&std::env::current_exe().unwrap()));
        let dir = tempfile::tempdir().unwrap();
        assert!(!cache.trusted_helper(&dir.path().join("agent-relay-probe.exe")));
        // The copy check, on files small enough to hash quickly.
        let [own, copy, edited] = ["own.exe", "copy.exe", "edited.exe"].map(|n| dir.path().join(n));
        std::fs::write(&own, b"MZ agent relay").unwrap();
        std::fs::write(&copy, b"MZ agent relay").unwrap();
        std::fs::write(&edited, b"MZ agent relay!").unwrap();
        assert!(same_contents(&copy, &own));
        assert!(!same_contents(&edited, &own));
        assert!(!same_contents(&dir.path().join("missing.exe"), &own));
    }
}
