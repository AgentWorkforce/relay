//! A process table tests write, so no test starts a real session.

use super::{file_birth_ns, CommandLine, OpenedFile, ProcessInfo, ProcessTable, StartClock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A process in a `FakeProcesses` table.
#[derive(Clone, Debug, Default)]
pub struct FakeProcess {
    pub parent: i32,
    pub uid: u32,
    pub start: u64,
    pub executable: Option<PathBuf>,
    pub arguments: Vec<String>,
    pub environment: HashMap<String, String>,
    pub open_files: Vec<PathBuf>,
    /// When set, the held-inode data `opened_files` reports for those paths
    /// instead of statting them — a descriptor whose inode a later replace
    /// swapped still lists its old birth here.
    pub opened_files: Option<Vec<OpenedFile>>,
    pub cwd: Option<PathBuf>,
    pub unix_sockets: super::UnixSocketPaths,
    pub tcp_listeners: Vec<(String, u16)>,
    pub has_terminal: bool,
    pub terminal_path: Option<PathBuf>,
    /// Exited but not reaped.
    pub zombie: bool,
}

/// A change a test makes to the fake computer at a chosen moment.
pub type AfterCheck = Box<dyn FnOnce(&FakeProcesses) + Send>;

/// A process table the tests write, so no test starts a real session.
/// Executables in `trusted_codex` count as trusted Codex, those in
/// `trusted_cursor` as Cursor's own; processes outside `untrusted_claude` as
/// Claude Code.
#[derive(Default)]
pub struct FakeProcesses {
    pub processes: std::sync::Mutex<HashMap<i32, FakeProcess>>,
    #[cfg(test)]
    pub open_files_errors: std::sync::Mutex<HashMap<i32, super::OpenFilesError>>,
    pub trusted_codex: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub trusted_relay_helpers: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub trusted_hook_shells: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub trusted_native_read_helpers: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub executable_sequence: std::sync::Mutex<HashMap<i32, Vec<PathBuf>>>,
    /// One-shot replacements after a read, to model PID reuse during a probe.
    #[cfg(test)]
    pub replace_after_executable: std::sync::Mutex<HashMap<i32, FakeProcess>>,
    #[cfg(test)]
    pub replace_after_listener: std::sync::Mutex<HashMap<i32, FakeProcess>>,
    /// Native open-file observations that change while identity is checked.
    pub opened_files_sequence: std::sync::Mutex<HashMap<i32, Vec<Vec<OpenedFile>>>>,
    /// Replaces the caller after an ancestry walk first reads it.
    pub replace_after_first_caller_read: std::sync::Mutex<Option<(i32, FakeProcess)>>,
    pub trusted_vscode_bundles: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub trusted_vscode: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub trusted_copilot: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub trusted_copilot_bundles: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub trusted_antigravity: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    pub trusted_antigravity_bundles: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    /// How often an Antigravity bundle was verified.
    pub antigravity_bundle_checks: std::sync::atomic::AtomicUsize,
    /// Executables that count as Google's `agy` CLI.
    pub trusted_antigravity_cli: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    /// Executables that count as Aside's daemon.
    pub trusted_aside: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    /// How often a process was checked to be Aside's daemon.
    pub aside_checks: std::sync::atomic::AtomicUsize,
    /// Runs once, right after the next such check: what happens on the
    /// computer between two looks at the daemon.
    pub after_aside_check: std::sync::Mutex<Option<AfterCheck>>,
    pub trusted_cursor: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    /// Executables that count as a trusted Grok CLI whatever their name.
    pub trusted_grok: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
    /// Processes whose kernel executable is not Claude Code, though a
    /// Claude Code session record may name them. Every other process counts
    /// as Claude Code wherever a record names it.
    pub untrusted_claude: std::sync::Mutex<std::collections::HashSet<i32>>,
    /// Judge Claude Code as the real tables do, by the kernel executable a
    /// process reports and its file (`trusted_claude_process`), instead of
    /// by `untrusted_claude`.
    pub kernel_claude: std::sync::atomic::AtomicBool,
    pub clock: Option<StartClock>,
    /// Processes whose environment the kernel would not let this user read.
    pub unreadable_environment: std::sync::Mutex<std::collections::HashSet<i32>>,
    /// Pids the kernel positively reports gone (`process_gone`).
    pub gone: std::sync::Mutex<std::collections::HashSet<i32>>,
}

impl FakeProcesses {
    pub fn insert(&self, pid: i32, process: FakeProcess) {
        self.processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pid, process);
    }

    /// A copy of the fake process `pid`, to change and insert again.
    pub fn process_record(&self, pid: i32) -> Option<FakeProcess> {
        self.processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pid)
            .cloned()
    }

    pub fn remove(&self, pid: i32) {
        self.processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&pid);
    }

    pub fn trust(&self, executable: impl Into<PathBuf>) {
        self.trusted_codex
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(executable.into());
    }

    pub fn trust_cursor(&self, executable: impl Into<PathBuf>) {
        self.trusted_cursor
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(executable.into());
    }

    #[cfg(test)]
    fn replace_after_read(
        &self,
        pid: i32,
        replacements: &std::sync::Mutex<HashMap<i32, FakeProcess>>,
    ) {
        let next = replacements
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&pid);
        if let Some(next) = next {
            self.insert(pid, next);
        }
    }

    fn with<T>(&self, pid: i32, read: impl FnOnce(&FakeProcess) -> T) -> Option<T> {
        self.processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pid)
            .map(read)
    }
}

impl ProcessTable for FakeProcesses {
    fn process_gone(&self, pid: i32) -> bool {
        self.gone
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&pid)
    }

    fn zombie(&self, pid: i32) -> bool {
        self.with(pid, |p| p.zombie).unwrap_or(false)
    }

    fn process(&self, pid: i32) -> Option<ProcessInfo> {
        self.with(pid, |p| ProcessInfo {
            pid,
            parent: p.parent,
            uid: p.uid,
            start: p.start,
        })
    }
    #[cfg(test)]
    fn after_first_caller_read(&self) {
        if let Some((pid, process)) = self.replace_after_first_caller_read.lock().unwrap().take() {
            self.insert(pid, process);
        }
    }
    fn all_pids(&self) -> Vec<i32> {
        let mut pids: Vec<i32> = self
            .processes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect();
        pids.sort_unstable();
        pids
    }
    fn executable(&self, pid: i32) -> Option<PathBuf> {
        let scripted = self
            .executable_sequence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&pid)
            .and_then(|sequence| {
                if sequence.len() > 1 {
                    Some(sequence.remove(0))
                } else {
                    sequence.first().cloned()
                }
            });
        let executable = scripted.or_else(|| self.with(pid, |p| p.executable.clone()).flatten());
        #[cfg(test)]
        self.replace_after_read(pid, &self.replace_after_executable);
        executable
    }
    fn is_trusted_codex(&self, executable: &Path) -> bool {
        // `codex`, or `codex.exe` on Windows.
        executable.file_stem().is_some_and(|name| name == "codex")
            && self
                .trusted_codex
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(executable)
    }
    fn is_trusted_vscode(&self, _pid: i32, executable: &Path) -> bool {
        self.trusted_vscode
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(executable)
    }
    fn is_trusted_copilot(&self, _pid: i32, executable: &Path) -> bool {
        self.trusted_copilot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(executable)
    }
    fn is_trusted_copilot_bundle(&self, bundle: &Path) -> bool {
        self.trusted_copilot_bundles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(bundle)
    }
    fn is_trusted_antigravity(&self, _pid: i32, executable: &Path) -> bool {
        self.trusted_antigravity
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(executable)
    }
    fn is_trusted_antigravity_cli(&self, _pid: i32, executable: &Path) -> bool {
        self.trusted_antigravity_cli
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(executable)
    }
    fn is_trusted_aside_daemon(&self, _pid: i32, executable: &Path) -> bool {
        self.aside_checks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let trusted = self
            .trusted_aside
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(executable);
        let after = self
            .after_aside_check
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(after) = after {
            after(self);
        }
        trusted
    }
    fn is_trusted_antigravity_bundle(&self, bundle: &Path) -> bool {
        self.antigravity_bundle_checks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.trusted_antigravity_bundles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(bundle)
    }

    fn is_trusted_vscode_bundle(&self, bundle: &Path) -> bool {
        self.trusted_vscode_bundles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(bundle)
    }
    fn is_trusted_relay_helper(&self, _pid: i32, executable: &Path) -> bool {
        self.trusted_relay_helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(executable)
    }
    fn is_trusted_hook_shell(&self, _pid: i32, executable: &Path) -> bool {
        self.trusted_hook_shells
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(executable)
    }
    fn is_trusted_native_read_helper(&self, _pid: i32, executable: &Path) -> bool {
        self.trusted_native_read_helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(executable)
    }
    /// A Grok CLI by its executable's name, or listed in `trusted_grok`:
    /// the file checks of `trusted_grok_executable` are tested against real
    /// files.
    fn is_trusted_grok(&self, executable: &Path) -> bool {
        executable
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name == "grok" || name.starts_with("grok-"))
            || self
                .trusted_grok
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .contains(executable)
    }
    fn is_trusted_claude(&self, pid: i32) -> bool {
        if self
            .kernel_claude
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return super::trusted_claude_process(self, pid);
        }
        !self
            .untrusted_claude
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&pid)
    }
    fn is_trusted_cursor(&self, executable: &Path) -> bool {
        self.trusted_cursor
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(executable)
    }
    fn command_line(&self, pid: i32) -> CommandLine {
        let unreadable = self
            .unreadable_environment
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&pid);
        self.with(pid, |p| CommandLine {
            arguments: p.arguments.clone(),
            environment: (!unreadable).then(|| {
                p.environment
                    .iter()
                    .map(|(name, value)| format!("{name}={value}"))
                    .collect()
            }),
        })
        .unwrap_or_default()
    }
    fn open_files(&self, pid: i32) -> Vec<PathBuf> {
        self.with(pid, |p| p.open_files.clone()).unwrap_or_default()
    }
    #[cfg(test)]
    fn scan_open_files(&self, pid: i32) -> Result<Vec<PathBuf>, super::OpenFilesError> {
        match self.open_files_errors.lock().unwrap().get(&pid) {
            Some(error) => Err(*error),
            None => Ok(self.open_files(pid)),
        }
    }
    #[cfg(test)]
    fn scan_opened_files(&self, pid: i32) -> Result<Vec<OpenedFile>, super::OpenFilesError> {
        match self.open_files_errors.lock().unwrap().get(&pid) {
            Some(error) => Err(*error),
            None => Ok(self.opened_files(pid)),
        }
    }
    fn opened_files(&self, pid: i32) -> Vec<OpenedFile> {
        if let Some(sequence) = self
            .opened_files_sequence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&pid)
        {
            if sequence.len() > 1 {
                return sequence.remove(0);
            }
            if let Some(last) = sequence.first() {
                return last.clone();
            }
        }
        self.with(pid, |p| p.opened_files.clone())
            .flatten()
            .unwrap_or_else(|| {
                self.open_files(pid)
                    .into_iter()
                    .map(|path| OpenedFile {
                        birth_ns: file_birth_ns(&path),
                        path,
                    })
                    .collect()
            })
    }
    fn cwd(&self, pid: i32) -> Option<PathBuf> {
        self.with(pid, |p| p.cwd.clone()).flatten()
    }
    fn unix_socket_paths(&self, pid: i32) -> super::UnixSocketPaths {
        self.processes
            .lock()
            .unwrap()
            .get(&pid)
            .map(|process| process.unix_sockets.clone())
            .unwrap_or_default()
    }

    fn owns_tcp_listener(&self, pid: i32, host: &str, port: u16) -> bool {
        let owns = self
            .with(pid, |process| {
                process
                    .tcp_listeners
                    .iter()
                    .any(|listener| listener == &(host.to_string(), port))
            })
            .unwrap_or(false);
        #[cfg(test)]
        self.replace_after_read(pid, &self.replace_after_listener);
        owns
    }
    fn terminal_path(&self, pid: i32) -> Option<PathBuf> {
        self.with(pid, |p| p.terminal_path.clone()).flatten()
    }

    fn has_terminal(&self, pid: i32) -> bool {
        self.with(pid, |p| p.has_terminal).unwrap_or(false)
    }
    fn start_clock(&self) -> StartClock {
        self.clock.unwrap_or(StartClock::Ticks)
    }
}
