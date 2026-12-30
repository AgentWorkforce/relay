//! Core process table trait, open-file metadata types, and start-time epoch
//! conversion.

use super::{file_birth_ns, trusted_claude_process, trusted_grok_executable};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// One process as the kernel reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    pub pid: i32,
    pub parent: i32,
    pub uid: u32,
    /// The kernel's start time: clock ticks since boot on Linux (field 22 of
    /// `/proc/<pid>/stat`), microseconds since the Unix epoch on macOS. Two
    /// reads of one pid with the same value are the same process.
    pub start: u64,
}

/// What a process start time counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartClock {
    /// Linux: clock ticks since boot. Claude Code records the same number.
    Ticks,
    /// macOS: microseconds since the epoch. Claude Code records a UTC
    /// `ctime`-style string with whole seconds.
    Micros,
    /// Windows: microseconds since the epoch, from the process's creation
    /// time. What Claude Code records there is matched in each form it
    /// could take (see `windows_start_matches`).
    Windows,
}

/// When `process` started, in milliseconds since the epoch. Linux counts
/// clock ticks since boot, read against the boot time in `/proc/stat`;
/// `None` where that cannot be read.
pub(crate) fn start_epoch_ms(clock: StartClock, process: &ProcessInfo) -> Option<i64> {
    match clock {
        StartClock::Micros | StartClock::Windows => i64::try_from(process.start / 1_000).ok(),
        StartClock::Ticks => linux_boot_ms_and_tick_rate().and_then(|(boot_ms, ticks)| {
            let since_boot = i64::try_from(process.start.checked_mul(1_000)? / ticks).ok()?;
            boot_ms.checked_add(since_boot)
        }),
    }
}

/// The boot time in milliseconds since the epoch, on Linux. Its process
/// start times count `USER_HZ` ticks, which Linux fixes at 100 a second.
#[cfg(target_os = "linux")]
fn linux_boot_ms_and_tick_rate() -> Option<(i64, u64)> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let boot: i64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    Some((boot.saturating_mul(1_000), 100))
}

#[cfg(not(target_os = "linux"))]
fn linux_boot_ms_and_tick_rate() -> Option<(i64, u64)> {
    None
}

pub trait ProcessTable: Send + Sync {
    /// An authoritative view for caller authentication. Discovery snapshots
    /// may retain facts from before a native session opened its descriptor.
    /// Tables that already read current facts need no alternate view.
    fn uncached(&self) -> Option<&dyn ProcessTable> {
        None
    }
    fn process(&self, pid: i32) -> Option<ProcessInfo>;
    #[cfg(test)]
    fn after_first_caller_read(&self) {}
    /// Whether the kernel positively reports that `pid` no longer exists.
    /// A failed or incomplete process lookup is not evidence of death.
    fn process_gone(&self, _pid: i32) -> bool {
        false
    }
    /// Whether `pid` has exited but not been reaped (a zombie). It keeps its
    /// pid and start time until its parent collects it, which a container
    /// whose init never reaps may never do, so it must not read as running.
    fn zombie(&self, _pid: i32) -> bool {
        false
    }
    fn all_pids(&self) -> Vec<i32>;
    /// The kernel's executable for `pid` (not argv[0], which is forgeable).
    fn executable(&self, pid: i32) -> Option<PathBuf>;
    /// Whether `executable` is a Codex this user may trust: named `codex`,
    /// and on macOS validly signed by OpenAI; on Linux in a folder Codex's
    /// installers put it (`process::linux::in_codex_install`), owned by root
    /// or this user and writable by no one else.
    fn is_trusted_codex(&self, executable: &Path) -> bool;
    /// Whether `executable` is a Grok CLI this user may trust: named `grok`
    /// or `grok-…`, owned by root or this user and writable by no one else
    /// (`trusted_grok_executable`). A `grok agent leader` is recognised by
    /// this, never by its argv alone.
    fn is_trusted_grok(&self, executable: &Path) -> bool {
        trusted_grok_executable(executable)
    }
    /// Whether the kernel's executable for `pid` is Claude Code
    /// (`trusted_claude_process`): a session record naming a process that is
    /// not Claude Code never names a caller.
    fn is_trusted_claude(&self, pid: i32) -> bool {
        trusted_claude_process(self, pid)
    }
    /// Whether `executable` is Cursor's own: on macOS validly signed by
    /// Cursor's developer (team `VDXQ22DGB9`) in an installed app; on Linux in a folder Cursor's
    /// packages install to (`process::linux::in_cursor_install`), owned by
    /// root or this user and writable by no one else. Nowhere else, unless
    /// a table says.
    fn is_trusted_cursor(&self, _executable: &Path) -> bool {
        false
    }
    /// An installed VS Code executable, including its bundled Copilot runtime.
    /// Unsupported process tables deny this proof.
    fn is_trusted_vscode(&self, _pid: i32, _executable: &Path) -> bool {
        false
    }
    fn is_trusted_vscode_bundle(&self, _bundle: &Path) -> bool {
        false
    }
    /// GitHub-signed Copilot desktop code, checked against its live process.
    fn is_trusted_copilot(&self, _pid: i32, _executable: &Path) -> bool {
        false
    }
    fn is_trusted_copilot_bundle(&self, _bundle: &Path) -> bool {
        false
    }
    /// Google's installed Antigravity desktop code, checked against its live
    /// process: on macOS validly signed by Google; on Linux in the folder
    /// Google's `.deb` installs to (`process::linux::in_antigravity_install`),
    /// owned by root or this user and writable by no one else; on Windows in
    /// Antigravity's install folder and Authenticode-signed by Google LLC.
    fn is_trusted_antigravity(&self, _pid: i32, _executable: &Path) -> bool {
        false
    }
    /// The install folder (`Antigravity.app`, `/opt/Antigravity`,
    /// `…\Programs\antigravity`) as a whole.
    fn is_trusted_antigravity_bundle(&self, _bundle: &Path) -> bool {
        false
    }
    /// Google's `agy` CLI, the running image of `pid`: on macOS validly
    /// signed by Google (team `EQHXZ8M8AV`, identifier `cli`), on the file
    /// and on the live process; on Linux where Google's installer puts it
    /// (`process::linux::in_agy_install`), owned by root or this user and
    /// writable by no one else; on Windows Authenticode-signed by Google LLC.
    fn is_trusted_antigravity_cli(&self, _pid: i32, _executable: &Path) -> bool {
        false
    }
    /// The managed Antigravity hook helper, the running image of `pid`.
    /// macOS proves it with the helper's signature and Windows as this
    /// program's own file or an identical copy (`is_trusted_relay_helper`);
    /// Linux compares the running image with this core's. Kept apart from
    /// `is_trusted_relay_helper` so the Linux proof enables no other hook.
    fn is_trusted_antigravity_helper(&self, pid: i32, executable: &Path) -> bool {
        self.is_trusted_relay_helper(pid, executable)
    }
    /// The running host must still name the bundle whose seal was checked.
    fn is_trusted_copilot_host(&self, pid: i32, executable: &Path, bundle: &Path) -> bool {
        self.executable(pid).as_deref() == Some(executable)
            && self.is_trusted_copilot(pid, executable)
            && self.is_trusted_copilot_bundle(bundle)
            && self.executable(pid).as_deref() == Some(executable)
    }
    fn is_trusted_relay_helper(&self, _pid: i32, _executable: &Path) -> bool {
        false
    }
    /// The shell a hook runner starts a hook command with, where the runner
    /// cannot start the command itself: Copilot on Windows runs each hook as
    /// `powershell.exe -nop -nol -c <command>`. Unix runners `exec` the
    /// command, so no Unix table trusts a shell in between.
    fn is_trusted_hook_shell(&self, _pid: i32, _executable: &Path) -> bool {
        false
    }
    /// Trusted built-in explicit-read helper. Kept separate so adding a
    /// platform proof here cannot enable unrelated native hook authorities.
    fn is_trusted_native_read_helper(&self, _pid: i32, _executable: &Path) -> bool {
        false
    }
    /// The process's arguments and environment, from one read of it.
    fn command_line(&self, pid: i32) -> super::CommandLine;
    fn arguments(&self, pid: i32) -> Vec<String> {
        self.command_line(pid).arguments
    }
    /// One variable of the process's environment.
    fn environment_var(&self, pid: i32, key: &str) -> Option<String> {
        self.command_line(pid).var(key)
    }
    /// Whether the kernel let this user read the process's environment, so
    /// an absent `environment_var` means absent rather than unreadable.
    fn environment_readable(&self, pid: i32) -> bool {
        self.command_line(pid).environment.is_some()
    }
    /// The paths of the files the process has open.
    fn open_files(&self, pid: i32) -> Vec<PathBuf>;
    /// Use this when a completed empty scan has a different meaning from an
    /// incomplete one.
    fn scan_open_files(&self, pid: i32) -> Result<Vec<PathBuf>, OpenFilesError> {
        Ok(self.open_files(pid))
    }
    /// Each open file with the birth time of the inode the process holds.
    /// The default stats `open_files` paths. System tables override it so a
    /// path replaced after the descriptor was opened cannot change the age.
    fn opened_files(&self, pid: i32) -> Vec<OpenedFile> {
        self.open_files(pid)
            .into_iter()
            .map(|path| OpenedFile {
                birth_ns: file_birth_ns(&path),
                path,
            })
            .collect()
    }
    /// The scan outcome together with the held files' inode information.
    fn scan_opened_files(&self, pid: i32) -> Result<Vec<OpenedFile>, OpenFilesError> {
        Ok(self.opened_files(pid))
    }
    /// Scan within the caller's deadline. Windows can stop waiting for
    /// the kernel walk when it expires. Synchronous tables check on return.
    fn scan_opened_files_before(
        &self,
        pid: i32,
        deadline: Instant,
    ) -> Result<Vec<OpenedFile>, OpenFilesError> {
        if Instant::now() >= deadline {
            return Err(OpenFilesError::TimedOut);
        }
        let files = self.scan_opened_files(pid)?;
        if Instant::now() >= deadline {
            return Err(OpenFilesError::TimedOut);
        }
        Ok(files)
    }
    fn cwd(&self, pid: i32) -> Option<PathBuf>;
    /// Whether the kernel reports a listening TCP socket on this exact
    /// process. Provider adapters use this in addition to argv and
    /// authentication so a stale or port-stealing process cannot inherit a
    /// credentialed loopback route.
    fn owns_tcp_listener(&self, _pid: i32, _host: &str, _port: u16) -> bool {
        false
    }
    /// Whether the process is attached to a terminal. Pipe-driven agent
    /// commands also publish session records, but they are not interactive
    /// sessions a person can keep working in.
    fn has_terminal(&self, _pid: i32) -> bool {
        false
    }
    /// Kernel path of stdin when attached to a terminal; never inferred from cwd or title.
    fn terminal_path(&self, _pid: i32) -> Option<PathBuf> {
        None
    }
    fn start_clock(&self) -> StartClock;
}

/// One file a process has open. `birth_ns` belongs to that open inode.
#[derive(Clone, Debug)]
pub struct OpenedFile {
    pub path: PathBuf,
    pub birth_ns: Option<i128>,
}

/// Why the process table could not finish an open-file scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenFilesError {
    TimedOut,
    Saturated,
    Unavailable,
}
