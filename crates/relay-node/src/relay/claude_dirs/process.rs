//! Discover the configuration folders of native Claude Code processes.

use super::*;

/// `CLAUDE_CONFIG_DIR` of each running Claude Code process of this user.
pub fn running_config_dirs(table: &dyn ProcessTable) -> Vec<PathBuf> {
    let uid = crate::relay::peer::current_uid();
    let mut found = Vec::new();
    for pid in table.all_pids() {
        if table.process(pid).is_none_or(|p| p.uid != uid) {
            continue;
        }
        if !is_claude_code(table, pid) {
            continue;
        }
        let Some(dir) = table
            .environment_var(pid, "CLAUDE_CONFIG_DIR")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        let path = PathBuf::from(dir);
        if path.is_absolute() && !found.contains(&path) {
            found.push(path);
        }
    }
    found
}

/// Whether a file name is Claude Code's program: `claude`, and on Windows
/// the native `claude.exe` or npm's `claude.cmd` shim, in any letter case.
pub(crate) fn is_claude_name(name: &str) -> bool {
    if cfg!(windows) {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "claude" | "claude.exe" | "claude.cmd"
        )
    } else {
        name == "claude"
    }
}

/// Whether `path` ends in npm's native Claude Code binary,
/// `@anthropic-ai/claude-code/bin/claude.exe`, the name the package gives it
/// on every platform. Its postinstall hardlinks or copies the platform package's
/// binary there, so the kernel reports that path as the executable. The
/// components are compared as given: callers that trust the answer pass a
/// canonical path.
pub(crate) fn is_npm_native_claude(path: &Path) -> bool {
    let mut components = path.components().rev().map(|part| part.as_os_str());
    ["claude.exe", "bin", "claude-code", "@anthropic-ai"]
        .iter()
        .all(|expected| components.next().is_some_and(|part| part == *expected))
}

/// Recognize Claude Code by its first two arguments. On Unix a bare
/// `claude.exe` needs the kernel's package path or a resolved `claude`
/// target. Only look it up for that candidate during a process scan.
pub(crate) fn is_claude_code(table: &dyn ProcessTable, pid: i32) -> bool {
    let arguments = table.arguments(pid);
    arguments
        .iter()
        .take(2)
        .enumerate()
        .any(|(index, argument)| {
            let name = Path::new(argument)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            is_claude_name(name)
                || argument.contains("@anthropic-ai/claude-code/")
                || (cfg!(windows) && argument.contains("@anthropic-ai\\claude-code\\"))
                || (index == 0
                    && name == "claude.exe"
                    && table.executable(pid).is_some_and(|path| {
                        path.ends_with("claude") || is_npm_native_claude(&path)
                    }))
        })
}
