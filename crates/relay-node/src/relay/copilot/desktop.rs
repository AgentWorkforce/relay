//! GitHub Copilot desktop's signed Tauri host and downloaded SDK runtime.
use crate::relay::process::{ProcessInfo, ProcessTable};
use std::path::Path;

/// Copilot desktop starts `copilot-runtime --server --stdio` directly. Each
/// runtime can hold several native chats; the usual held-inode check still
/// selects the chat, never the process alone.
pub(super) fn runtime(
    table: &dyn ProcessTable,
    process: ProcessInfo,
    exe: &Path,
) -> Option<ProcessInfo> {
    let home = crate::relay::paths::home().ok()?;
    runtime_with_home(table, process, exe, &home)
}

fn valid_runtime_args(args: &[String]) -> bool {
    args.iter().any(|a| a == "--server")
        && args.iter().any(|a| a == "--stdio")
        && !args.iter().any(|a| a.starts_with("--inspect"))
}

fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
}

fn runtime_with_home(
    table: &dyn ProcessTable,
    process: ProcessInfo,
    exe: &Path,
    home: &Path,
) -> Option<ProcessInfo> {
    if cfg!(windows) {
        return windows_runtime_with_home(table, process, exe, home);
    }
    if !runtime_cache_path(exe, home)
        || !table.is_trusted_copilot(process.pid, exe)
        || !valid_runtime_args(&table.arguments(process.pid))
    {
        return None;
    }
    let host = table.process(process.parent)?;
    let host_exe = table.executable(host.pid)?;
    let bundle = host_exe.parent()?.parent()?.parent()?;
    if host.uid != process.uid
        || table.zombie(host.pid)
        || bundle.file_name()? != "GitHub Copilot.app"
        || host_exe != bundle.join("Contents/MacOS/github")
        || !table.is_trusted_copilot_host(host.pid, &host_exe, bundle)
    {
        return None;
    }
    (table.process(host.pid) == Some(host)
        && table.process(process.pid) == Some(process)
        && table.executable(host.pid).as_deref() == Some(host_exe.as_path()))
    .then_some(process)
}

/// The Windows app's per-user installer starts its version-pinned CLI from
/// the same user's local cache. The CLI's open hold still names the chat.
fn windows_runtime_with_home(
    table: &dyn ProcessTable,
    process: ProcessInfo,
    exe: &Path,
    home: &Path,
) -> Option<ProcessInfo> {
    let local = home.join("AppData/Local");
    if !windows_runtime_cache_path(exe, &local)
        || !table.is_trusted_copilot(process.pid, exe)
        || !valid_runtime_args(&table.arguments(process.pid))
    {
        return None;
    }
    let host = table.process(process.parent)?;
    let host_exe = table.executable(host.pid)?;
    let bundle = local.join("Programs/GitHub Copilot");
    let expected = bundle.join("github.exe");
    if host.uid != process.uid
        || table.zombie(host.pid)
        || !windows_same_path(&host_exe, &expected)
        || !table.is_trusted_copilot_host(host.pid, &host_exe, &bundle)
    {
        return None;
    }
    (table.process(host.pid) == Some(host)
        && table.process(process.pid) == Some(process)
        && table
            .executable(host.pid)
            .is_some_and(|path| windows_same_path(&path, &host_exe)))
    .then_some(process)
}

fn windows_same_path(left: &Path, right: &Path) -> bool {
    crate::relay::antigravity::proof::windows_key(left)
        == crate::relay::antigravity::proof::windows_key(right)
}

fn windows_runtime_cache_path(exe: &Path, local: &Path) -> bool {
    let Some(version_dir) = exe.parent() else {
        return false;
    };
    let Some(root) = version_dir.parent() else {
        return false;
    };
    windows_same_path(root, &local.join("github-copilot-sdk/cli"))
        && exe
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("copilot.exe"))
        && version_dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(valid_version)
}

fn runtime_cache_path(exe: &Path, home: &Path) -> bool {
    let layouts = [
        (
            "Library/Caches/github-copilot-sdk/cli",
            "copilot-sdk-runtime-",
        ),
        ("Library/Caches/copilot-sdk/cli", ""),
    ];
    layouts.iter().any(|(root, prefix)| {
        let Ok(relative) = exe.strip_prefix(home.join(root)) else {
            return false;
        };
        let parts: Vec<_> = relative.iter().collect();
        parts.len() == 2
            && parts[1] == "copilot-runtime"
            && parts[0]
                .to_str()
                .and_then(|version| version.strip_prefix(prefix))
                .is_some_and(valid_version)
    })
}

#[cfg(test)]
#[cfg(windows)]
mod windows_tests;

#[cfg(test)]
#[cfg(not(windows))]
mod tests;
