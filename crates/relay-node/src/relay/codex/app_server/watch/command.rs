//! Process command matching and identifier checks for the app-server command
//! watcher.

use serde_json::Value;

/// How far apart the process's kernel start time and the announced start may
/// be. Linux reads its boot time in whole seconds, so this allows for that.
pub(super) const START_SKEW_MS: i64 = 3_000;

/// The caller's ancestor directly under the app-server, as the kernel shows
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawned {
    pub pid: i32,
    /// The kernel's start value (`ProcessInfo::start`).
    pub start: u64,
    /// The same, in milliseconds since the epoch.
    pub start_ms: i64,
    pub argv: Vec<String>,
}

/// Whether a process running `argv` is the command Codex announced as
/// `announced`. Codex runs a command as `<shell> -lc <script>`; the process
/// is that shell (which may show `-c` for `-lc`), or, when the shell replaced
/// itself with a lone simple command, that command's own words.
pub fn runs_command(announced: &[String], argv: &[String]) -> bool {
    if announced.is_empty() || argv.is_empty() {
        return false;
    }
    if announced == argv {
        return true;
    }
    let [shell, flag, script] = announced else {
        return false;
    };
    if !matches!(flag.as_str(), "-c" | "-lc") {
        return false;
    }
    let name = |path: &str| path.rsplit('/').next().unwrap_or(path).to_string();
    let as_shell = argv.len() >= 3
        && name(&argv[0]) == name(shell)
        && matches!(argv[argv.len() - 2].as_str(), "-c" | "-lc")
        && argv[argv.len() - 1] == *script;
    #[cfg(target_os = "macos")]
    if name(shell) == "zsh" && super::super::matches_retained_zsh_script(script, argv) {
        return true;
    }
    as_shell || shell_words::split(script).is_ok_and(|words| words == argv)
}

pub(super) fn thread_id(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_lowercase)
        .filter(|id| crate::relay::store::is_uuid(id))
}

/// A tool call id as Codex writes one: short, and nothing but letters,
/// digits, `-` and `_`.
pub fn is_call_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
