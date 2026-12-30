//! Path normalization and executable trust checks on Windows.

use super::super::{ProcessTable, SystemProcesses};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// Where Antigravity's Windows installer puts it: the one-click per-user
/// install folder its NSIS script names, `%LOCALAPPDATA%\Programs\antigravity`,
/// or the same name under Program Files for a machine-wide install.
fn antigravity_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(local).join("Programs").join("antigravity"));
    }
    for variable in ["ProgramW6432", "ProgramFiles"] {
        if let Some(programs) = std::env::var_os(variable).filter(|v| !v.is_empty()) {
            roots.push(PathBuf::from(programs).join("antigravity"));
        }
    }
    roots
}

pub(super) fn lossy<S: AsRef<OsStr> + ?Sized>(value: &S) -> String {
    value.as_ref().to_string_lossy().into_owned()
}

/// `\\?\C:\…` as `C:\…` and `\\?\UNC\server\…` as `\\server\…`, the forms
/// every other path in the core has.
pub(super) fn without_verbatim_prefix(path: String) -> PathBuf {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    PathBuf::from(
        path.strip_prefix(r"\\?\")
            .map(str::to_string)
            .unwrap_or(path),
    )
}

/// `codex.exe` in any case: the CLI (npm's native binary, the standalone
/// install) and the desktop app's bundled copy all have that name.
pub(super) fn is_codex_image_name(executable: &Path) -> bool {
    executable
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("codex.exe"))
}

/// Whether `path` is inside a packaged app's install folder,
/// `<drive>:\Program Files\WindowsApps\<package>\…`, in any case.
pub(super) fn in_windows_apps(path: &Path) -> bool {
    let mut parts = path.components().filter_map(|part| match part {
        Component::Normal(name) => name.to_str(),
        _ => None,
    });
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(program), Some(apps), Some(_package))
            if program.eq_ignore_ascii_case("Program Files")
                && apps.eq_ignore_ascii_case("WindowsApps")
    ) && path.is_absolute()
}

/// Whether the kernel's image path for `pid` is `executable`.
fn runs(system: &SystemProcesses, pid: i32, executable: &Path) -> bool {
    system
        .executable(pid)
        .is_some_and(|image| super::super::windows_signing::same_path(&image, executable))
}

pub(super) fn is_trusted_codex(executable: &Path) -> bool {
    is_codex_image_name(executable)
        && match std::fs::metadata(executable) {
            Ok(metadata) => metadata.is_file(),
            Err(error) => {
                error.kind() == std::io::ErrorKind::PermissionDenied && in_windows_apps(executable)
            }
        }
}

pub(super) fn is_trusted_vscode(system: &SystemProcesses, pid: i32, executable: &Path) -> bool {
    runs(system, pid, executable) && system.windows_signatures.trusted_vscode(executable)
}

pub(super) fn is_trusted_vscode_bundle(system: &SystemProcesses, bundle: &Path) -> bool {
    system
        .windows_signatures
        .trusted_vscode(&bundle.join("Code.exe"))
}

pub(super) fn is_trusted_copilot(system: &SystemProcesses, pid: i32, executable: &Path) -> bool {
    runs(system, pid, executable) && system.windows_signatures.trusted_copilot(executable)
}

pub(super) fn is_trusted_copilot_bundle(system: &SystemProcesses, bundle: &Path) -> bool {
    crate::relay::paths::home().is_ok_and(|home| {
        crate::relay::antigravity::proof::windows_key(bundle)
            == crate::relay::antigravity::proof::windows_key(
                &home.join("AppData/Local/Programs/GitHub Copilot"),
            )
    }) && system
        .windows_signatures
        .trusted_copilot(&bundle.join("github.exe"))
}

pub(super) fn is_trusted_relay_helper(
    system: &SystemProcesses,
    pid: i32,
    executable: &Path,
) -> bool {
    runs(system, pid, executable) && system.windows_signatures.trusted_helper(executable)
}

pub(super) fn is_trusted_hook_shell(system: &SystemProcesses, pid: i32, executable: &Path) -> bool {
    runs(system, pid, executable) && system.windows_signatures.trusted_shell(executable)
}

pub(super) fn is_trusted_antigravity(
    system: &SystemProcesses,
    pid: i32,
    executable: &Path,
) -> bool {
    let named = executable
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("Antigravity.exe")
                || name.eq_ignore_ascii_case("language_server.exe")
        });
    named
        && crate::relay::antigravity::proof::windows_in_install(executable, &antigravity_roots())
        && system.executable(pid).is_some_and(|running| {
            crate::relay::antigravity::proof::windows_key(&running)
                == crate::relay::antigravity::proof::windows_key(executable)
        })
        && system.windows_signatures.trusted_antigravity(executable)
}

pub(super) fn is_trusted_antigravity_cli(
    system: &SystemProcesses,
    pid: i32,
    executable: &Path,
) -> bool {
    crate::relay::antigravity::proof::cli_named(
        crate::relay::antigravity::proof::Platform::Windows,
        executable,
    ) && std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .is_some_and(|local| {
            crate::relay::antigravity::proof::windows_agy_install(executable, Path::new(&local))
        })
        && system.executable(pid).is_some_and(|running| {
            crate::relay::antigravity::proof::windows_key(&running)
                == crate::relay::antigravity::proof::windows_key(executable)
        })
        && system.windows_signatures.trusted_antigravity(executable)
}

pub(super) fn is_trusted_antigravity_bundle(bundle: &Path) -> bool {
    let key = crate::relay::antigravity::proof::windows_key(bundle);
    antigravity_roots()
        .iter()
        .any(|root| crate::relay::antigravity::proof::windows_key(root) == key)
        && std::fs::symlink_metadata(bundle).is_ok_and(|m| m.is_dir())
}

pub(super) fn is_trusted_aside_daemon(
    system: &SystemProcesses,
    pid: i32,
    executable: &Path,
) -> bool {
    runs(system, pid, executable) && system.windows_signatures.trusted_aside(executable)
}
