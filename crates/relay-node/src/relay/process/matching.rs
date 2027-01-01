//! Executable trust, start-time matching, terminal detection, and Codex
//! writer-lock path matching helpers.

use super::{OpenFilesError, ProcessInfo, ProcessTable, StartClock, MAX_ANCESTRY};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub(super) fn terminal_device(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.starts_with("/dev/tty") || text.starts_with("/dev/pts/")
}

#[cfg(target_os = "linux")]
pub(super) fn linux_has_terminal(stdin: Option<&Path>, tty_number: Option<&str>) -> bool {
    // An inspectable fd 0 decides alone: a process can retain a controlling
    // terminal while its stdin is a pipe (`echo ... | claude`). The stat
    // fallback is only for procfs/container configurations that hide fd 0.
    match stdin {
        Some(path) => terminal_device(path),
        None => tty_number.is_some_and(|tty| tty != "0"),
    }
}

#[cfg(target_os = "linux")]
pub(super) fn split_nul(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

/// Whether Claude Code's recorded `procStart` names this very process, so a
/// recycled pid is never mistaken for the session.
pub fn claude_start_matches(clock: StartClock, recorded: &str, process: &ProcessInfo) -> bool {
    match clock {
        StartClock::Ticks => recorded.trim() == process.start.to_string(),
        StartClock::Micros => claude_start_seconds(recorded)
            .is_some_and(|seconds| process.start / 1_000_000 == seconds),
        StartClock::Windows => windows_start_matches(recorded, process.start),
    }
}

/// Whether a recorded `procStart` names a Windows process that started at
/// `start` microseconds since the epoch. Claude Code's Windows form is not
/// pinned down, so each form it could take is matched at the precision it
/// carries: the macOS `ctime` string or an RFC 3339 time (whole seconds or
/// milliseconds), or a number of seconds, milliseconds or microseconds
/// since the epoch, or a raw `FILETIME` (100 ns since 1601). Anything else
/// matches nothing, as on the other platforms.
pub fn windows_start_matches(recorded: &str, start: u64) -> bool {
    /// Microseconds from 1601-01-01 to the Unix epoch.
    const FILETIME_EPOCH_MICROS: u64 = 11_644_473_600_000_000;
    let recorded = recorded.trim();
    if let Some(seconds) = claude_start_seconds(recorded) {
        return start / 1_000_000 == seconds;
    }
    if let Ok(time) = chrono::DateTime::parse_from_rfc3339(recorded) {
        let whole_seconds = time.timestamp_subsec_millis() == 0
            && u64::try_from(time.timestamp()).is_ok_and(|seconds| start / 1_000_000 == seconds);
        let millis = u64::try_from(time.timestamp_millis()).is_ok_and(|ms| start / 1_000 == ms);
        return whole_seconds || millis;
    }
    let Ok(number) = recorded.parse::<u64>() else {
        return false;
    };
    number == start / 1_000_000
        || number == start / 1_000
        || number == start
        || number / 10 == start.saturating_add(FILETIME_EPOCH_MICROS)
}

/// Claude Code's macOS `procStart`, `Wed Sep 30 10:00:00 2026` in UTC, as
/// whole seconds since the epoch.
pub fn claude_start_seconds(text: &str) -> Option<u64> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    let [_weekday, month, day, time, year] = parts.as_slice() else {
        return None;
    };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS.iter().position(|m| m == month)? as u32 + 1;
    let day: u32 = day.parse().ok()?;
    let year: i32 = year.parse().ok()?;
    let mut clock = time.split(':').map(|part| part.parse::<u32>().ok());
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    if clock.next().is_some() {
        return None;
    }
    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
    let at = date.and_hms_opt(hour, minute, second)?;
    u64::try_from(at.and_utc().timestamp()).ok()
}

/// The Codex thread a writer-lock path names:
/// `…/thread-writer-locks/<uuid>.lock`, lowercased. Windows file names are
/// case-insensitive, and the handle scan reports each as the volume stores
/// it, so there the folder and extension match in any case.
pub fn codex_thread_of_lock(path: &Path) -> Option<String> {
    let same = |found: &std::ffi::OsStr, expected: &str| {
        if cfg!(windows) {
            found
                .to_str()
                .is_some_and(|found| found.eq_ignore_ascii_case(expected))
        } else {
            found == expected
        }
    };
    if !same(path.extension()?, "lock") || !same(path.parent()?.file_name()?, "thread-writer-locks")
    {
        return None;
    }
    let id = path.file_stem()?.to_str()?.to_lowercase();
    crate::relay::store::is_uuid(&id).then_some(id)
}

/// The threads whose writer locks `pid` holds open.
pub fn codex_locked_threads(
    table: &dyn ProcessTable,
    pid: i32,
) -> std::collections::BTreeSet<String> {
    scan_codex_locked_threads(table, pid).unwrap_or_default()
}

/// The writer locks from a completed open-file scan.
pub(crate) fn scan_codex_locked_threads(
    table: &dyn ProcessTable,
    pid: i32,
) -> Result<BTreeSet<String>, OpenFilesError> {
    let files = table.scan_open_files(pid)?;
    Ok(files
        .iter()
        .filter_map(|path| codex_thread_of_lock(path))
        .collect())
}

/// The thread after the last `resume` in `arguments`.
pub fn resume_argument(arguments: &[String]) -> Option<&str> {
    let index = arguments.iter().rposition(|a| a == "resume")?;
    arguments.get(index + 1).map(String::as_str)
}

/// Whether `path` is a program file this user may trust: owned by root or
/// this user and writable by no one else. Windows answers from the name
/// checks alone (see `platform::fs`).
fn trusted_program_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| {
        metadata.is_file()
            && crate::platform::fs::owned_by_root_or_current_user(&metadata)
            && crate::platform::fs::private_to_owner(&metadata, 0o022)
    })
}

/// Whether `executable` is a Grok CLI this user may trust: the kernel's
/// executable is named `grok`, `grok-…`, or a versioned unified `agent-host`
/// inside `downloads`, and is a trusted program file.
pub fn trusted_grok_executable(executable: &Path) -> bool {
    is_grok_executable(executable) && trusted_program_file(executable)
}

/// The file that makes `pid` Claude Code, from the kernel's executable: the
/// executable itself when it is named `claude` (`claude.exe` on Windows) or
/// is a native-installer build `…/claude/versions/<version>`; npm's native
/// binary, once resolved to `…/@anthropic-ai/claude-code/bin/claude.exe`
/// (the name it has on every platform; a `claude.exe` anywhere else is
/// not Claude Code outside Windows); or, under a
/// JavaScript runtime (`node`, `bun`), the script it runs, once resolved to
/// a file inside Anthropic's `@anthropic-ai/claude-code` package.
pub fn claude_program_file(
    executable: &Path,
    arguments: &[String],
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let name = executable.file_name()?.to_str()?;
    if crate::relay::claude_dirs::is_claude_name(name) {
        return Some(executable.to_path_buf());
    }
    if name == "claude.exe" {
        return std::fs::canonicalize(executable)
            .ok()
            .filter(|program| crate::relay::claude_dirs::is_npm_native_claude(program));
    }
    let parent = executable.parent();
    let versions = parent
        .and_then(Path::file_name)
        .is_some_and(|folder| folder == "versions")
        && parent
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .is_some_and(|folder| folder == "claude");
    if versions {
        return Some(executable.to_path_buf());
    }
    let runtime = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| matches!(stem.to_ascii_lowercase().as_str(), "node" | "bun"));
    if !runtime {
        return None;
    }
    // The script is the first argument after the runtime that is not an
    // option; Claude Code's launchers pass none before it.
    let script = arguments.iter().skip(1).find(|a| !a.starts_with('-'))?;
    let script = Path::new(script);
    let script = if script.is_absolute() {
        script.to_path_buf()
    } else {
        cwd?.join(script)
    };
    let script = std::fs::canonicalize(script).ok()?;
    let components: Vec<_> = script
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    components
        .windows(3)
        .any(|parts| {
            parts[0] == "node_modules" && parts[1] == "@anthropic-ai" && parts[2] == "claude-code"
        })
        .then_some(script)
}

/// Whether `pid` runs Claude Code by the kernel's view of it
/// (`claude_program_file`), and that program is a trusted program file.
///
/// An executable that can no longer be read (removed by an update while it
/// runs) does not count: such a session cannot name a caller until it is
/// restarted.
pub fn trusted_claude_process<T: ProcessTable + ?Sized>(table: &T, pid: i32) -> bool {
    let Some(executable) = table.executable(pid) else {
        return false;
    };
    let arguments = table.arguments(pid);
    let cwd = table.cwd(pid);
    claude_program_file(&executable, &arguments, cwd.as_deref())
        .is_some_and(|program| trusted_program_file(&program) && trusted_program_file(&executable))
}

/// Whether the nearest trusted Codex above `pid` (itself included) is an
/// `app-server` holding more than one thread's writer lock. Such a process
/// runs several chats, and nothing the kernel shows about a tool process it
/// started says which: `CODEX_THREAD_ID` is inherited environment that any
/// process under it can set to any of the others. So a caller there names
/// no session for sending, even though the claimed lock is held.
pub fn codex_selection_is_ambiguous(table: &dyn ProcessTable, pid: i32, uid: u32) -> bool {
    let mut current = pid;
    for _ in 0..MAX_ANCESTRY {
        if current <= 1 {
            return false;
        }
        let Some(process) = table.process(current).filter(|p| p.uid == uid) else {
            return false;
        };
        if table
            .executable(current)
            .is_some_and(|exe| table.is_trusted_codex(&exe))
        {
            return table
                .arguments(current)
                .iter()
                .any(|arg| arg == "app-server")
                && codex_locked_threads(table, current).len() > 1;
        }
        current = process.parent;
    }
    false
}

pub(crate) fn unified_grok_version(executable: &Path) -> Option<(u32, u32, u32)> {
    if executable.parent()?.file_name()? != "downloads" {
        return None;
    }
    let (version, platform) = executable
        .file_name()?
        .to_str()?
        .strip_prefix("agent-host-")?
        .split_once('-')?;
    if !matches!(
        platform,
        "linux-x86_64" | "linux-aarch64" | "macos-x86_64" | "macos-aarch64"
    ) {
        return None;
    }
    let mut parts = version.split('.');
    let found = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(found)
}
pub(crate) fn is_grok_executable(executable: &Path) -> bool {
    executable
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name == "grok" || name.starts_with("grok-"))
        || unified_grok_version(executable).is_some()
}

#[cfg(test)]
#[test]
fn fake_grok_trust_uses_the_executable_predicate_and_keeps_explicit_overrides() {
    let table = super::FakeProcesses::default();
    for path in [
        "/tmp/grok",
        "/tmp/grok-1.0.46",
        "/tmp/downloads/agent-host-2.0.31-linux-x86_64",
        "/tmp/downloads/agent-host-2.0.31-macos-aarch64",
        "/tmp/agent-host-2.0.31-linux-x86_64",
        "/tmp/other",
    ] {
        let path = Path::new(path);
        assert_eq!(table.is_trusted_grok(path), is_grok_executable(path));
    }
    let custom = Path::new("/tmp/explicit-test-executable");
    table.trusted_grok.lock().unwrap().insert(custom.into());
    assert!(table.is_trusted_grok(custom));
}
