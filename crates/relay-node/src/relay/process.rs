//! The kernel's view of this computer's processes: parent, owner and start
//! time, executable, arguments, environment, open files and working
//! directory.
//!
//! Session discovery and relay-send caller identification read processes
//! through a `ProcessTable`, so the rules are tested against a fake table
//! and no test starts a session. `SystemProcesses` reads `/proc` on Linux,
//! `libproc` / `sysctl(KERN_PROCARGS2)` on macOS, where a Codex
//! executable is trusted only with OpenAI's valid code signature, and the
//! kernel's process and handle tables plus each process's PEB on Windows
//! (`process/windows.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

mod codex_caller;
mod codex_hook;
mod codex_runtime;
mod command_line;
mod fake;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod fallback;
#[cfg(any(target_os = "macos", test))]
mod macos_args;
#[cfg(all(target_os = "macos", test))]
mod macos_args_bench;
#[cfg(target_os = "macos")]
mod macos_listener;
#[cfg(target_os = "macos")]
mod macos_signing;
mod matching;
mod rollout;
mod snapshot;
mod start_clock;
mod table;
mod watch;

#[cfg(test)]
use codex_caller::codex_tagged_caller_diagnostic;
pub use codex_caller::{
    codex_caller_thread, codex_tagged_caller, has_codex_writer_for_caller,
    has_trusted_codex_ancestor, is_codex_tui, CodexTag,
};
pub(crate) use codex_hook::{has_unambiguous_codex_hook_writer, with_codex_hook_rollout};
pub(crate) use codex_runtime::{
    codex_runtime_proofs, lock_in_home, trusted_codex_host, CodexRuntimeProof,
};
pub use command_line::CommandLine;
pub use fake::{FakeProcess, FakeProcesses};
#[cfg(target_os = "macos")]
use matching::terminal_device;
pub use matching::{
    claude_program_file, claude_start_matches, claude_start_seconds, codex_locked_threads,
    codex_selection_is_ambiguous, codex_thread_of_lock, resume_argument, trusted_claude_process,
    trusted_grok_executable, windows_start_matches,
};
pub(crate) use matching::{is_grok_executable, scan_codex_locked_threads, unified_grok_version};
#[cfg(target_os = "linux")]
use matching::{linux_has_terminal, split_nul};
#[cfg(test)]
use rollout::oldest_held_rollout;
pub(crate) use rollout::{
    codex_process_vouches_for_reader, codex_process_vouches_for_thread, file_birth_ns,
    rollout_thread_of_path,
};
use rollout::{
    codex_writer_locks, open_rollout_proofs, rollout_proof, subagent_chain_reaches, vouches_from,
    RolloutProof,
};
pub use snapshot::ProcessSnapshot;
pub(crate) use start_clock::start_epoch_ms;
pub use start_clock::StartClock;
pub use table::{OpenFilesError, OpenedFile, ProcessInfo, ProcessTable};
pub(crate) use watch::ProcessWatch;
#[cfg(any(target_os = "macos", windows, test))]
mod signature_cache;
#[cfg(windows)]
mod windows_signing;

/// How far up a process tree a caller is followed.
pub const MAX_ANCESTRY: usize = 64;

/// Filesystem paths from Unix stream descriptors of one process.
#[derive(Clone, Debug, Default)]
pub struct UnixSocketPaths {
    pub listening: Vec<PathBuf>,
    pub connected_to: Vec<PathBuf>,
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[test]
fn unix_socket_paths_report_the_listener_and_the_connected_peer() {
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let client = UnixStream::connect(&path).unwrap();
    let _server = listener.accept().unwrap();
    let table = SystemProcesses::default();
    let pid = std::process::id() as i32;
    let paths = table.unix_socket_paths(pid);
    assert!(paths.listening.contains(&path), "{paths:?}");
    assert!(paths.connected_to.contains(&path), "{paths:?}");
    drop(client);
    assert!(!table.unix_socket_paths(pid).connected_to.contains(&path));
}

#[cfg(target_os = "linux")]
fn linux_rollout_birth_ns(path: &Path) -> Option<i128> {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = path.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    let mut stat = unsafe { std::mem::zeroed::<libc::statx>() };
    let rc = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            bytes.as_ptr().cast::<libc::c_char>(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_BTIME,
            &mut stat,
        )
    };
    if rc != 0 || stat.stx_mask & libc::STATX_BTIME == 0 {
        return None;
    }
    Some(stat.stx_btime.tv_sec as i128 * 1_000_000_000 + stat.stx_btime.tv_nsec as i128)
}

/// Birth time of the inode `/proc/pid/fd/N` still refers to.
#[cfg(target_os = "linux")]
fn birth_of_proc_fd(proc_fd: &Path) -> Option<i128> {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = proc_fd.as_os_str().as_bytes().to_vec();
    bytes.push(0);
    let mut stat = unsafe { std::mem::zeroed::<libc::statx>() };
    let rc = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            bytes.as_ptr().cast::<libc::c_char>(),
            0,
            libc::STATX_BTIME,
            &mut stat,
        )
    };
    if rc != 0 || stat.stx_mask & libc::STATX_BTIME == 0 {
        return None;
    }
    Some(stat.stx_btime.tv_sec as i128 * 1_000_000_000 + stat.stx_btime.tv_nsec as i128)
}

/// This computer's processes.
#[derive(Default)]
pub struct SystemProcesses {
    #[cfg(target_os = "macos")]
    signatures: macos_signing::SignatureCache,
    #[cfg(target_os = "macos")]
    cursor_signatures: macos_signing::SignatureCache,
    #[cfg(target_os = "macos")]
    vscode_signatures: macos_signing::SignatureCache,
    #[cfg(target_os = "macos")]
    copilot_signatures: macos_signing::SignatureCache,
    #[cfg(target_os = "macos")]
    antigravity_signatures: macos_signing::SignatureCache,
    #[cfg(target_os = "macos")]
    antigravity_cli_signatures: macos_signing::SignatureCache,
    #[cfg(target_os = "macos")]
    aside_signatures: macos_signing::SignatureCache,
    #[cfg(windows)]
    windows: windows::Cache,
    #[cfg(windows)]
    windows_signatures: windows_signing::SignatureCache,
}

#[cfg(target_os = "linux")]
mod linux;

#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
mod macos {
    mod terminal;
    use super::macos_listener::{
        fd_list_count, i32_at, macos_listener, unix_address, VnodeFdInfoWithPath, PROC_ALL_PIDS,
        PROC_PIDFDSOCKETINFO, PROC_PIDFDVNODEPATHINFO, PROC_PIDVNODEPATHINFO, SOCKET_INFO_SIZE,
        SOCKINFO_UN, SOI_KIND, SOI_OPTIONS, TCP_STATE, UNIX_LOCAL_ADDRESS, UNIX_PEER_ADDRESS,
    };
    use super::*;
    use std::ffi::{c_int, c_void};
    use std::mem::{size_of, zeroed};

    fn visit_socket_fds(pid: i32, mut visit: impl FnMut(&[u8]) -> bool) -> bool {
        let bytes =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return false;
        }
        let count = bytes as usize / size_of::<libc::proc_fdinfo>() + 16;
        let mut descriptors: Vec<libc::proc_fdinfo> =
            (0..count).map(|_| unsafe { zeroed() }).collect();
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                descriptors.as_mut_ptr().cast(),
                (count * size_of::<libc::proc_fdinfo>()) as c_int,
            )
        };
        if read <= 0 {
            return false;
        }
        descriptors.truncate(read as usize / size_of::<libc::proc_fdinfo>());
        descriptors
            .iter()
            .filter(|descriptor| descriptor.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
            .any(|descriptor| {
                let mut info = [0u8; SOCKET_INFO_SIZE];
                let read = unsafe {
                    libc::proc_pidfdinfo(
                        pid,
                        descriptor.proc_fd,
                        PROC_PIDFDSOCKETINFO,
                        info.as_mut_ptr().cast(),
                        info.len() as c_int,
                    )
                };
                read > 0 && visit(&info[..read as usize])
            })
    }

    fn path_of(info: &libc::vnode_info_path) -> Option<PathBuf> {
        // SAFETY: `vip_path` is MAXPATHLEN bytes laid out contiguously.
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                info.vip_path.as_ptr().cast::<u8>(),
                size_of::<[[libc::c_char; 32]; 32]>(),
            )
        };
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        (end > 0).then(|| PathBuf::from(String::from_utf8_lossy(&bytes[..end]).into_owned()))
    }

    fn open_vnodes(pid: i32, complete: bool) -> Result<Vec<OpenedFile>, OpenFilesError> {
        // SAFETY: a size query with a null buffer.
        let bytes =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return Err(OpenFilesError::Unavailable);
        }
        let count = bytes as usize / size_of::<libc::proc_fdinfo>() + 16;
        let capacity = c_int::try_from(count * size_of::<libc::proc_fdinfo>())
            .map_err(|_| OpenFilesError::Unavailable)?;
        // SAFETY: the descriptor structs are plain data and the buffer
        // holds capacity bytes. libproc returns zero both for an error
        // and for no descriptors, so read this thread's errno immediately.
        let mut descriptors: Vec<libc::proc_fdinfo> =
            (0..count).map(|_| unsafe { zeroed() }).collect();
        let (read, errno) = unsafe {
            let errno = libc::__error();
            *errno = 0;
            let read = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                descriptors.as_mut_ptr().cast(),
                capacity,
            );
            (read, *errno)
        };
        let read_count = fd_list_count(read, errno, count)?;
        // A full buffer may omit descriptors opened since the size query.
        if complete && read_count == count {
            return Err(OpenFilesError::Unavailable);
        }
        descriptors.truncate(read_count);
        let mut files = Vec::new();
        for descriptor in descriptors {
            if descriptor.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                continue;
            }
            match open_vnode(pid, descriptor.proc_fd) {
                Ok(file) => files.push(file),
                Err(error) if complete => return Err(error),
                Err(_) => {}
            }
        }
        Ok(files)
    }

    fn open_vnode(pid: i32, fd: i32) -> Result<OpenedFile, OpenFilesError> {
        // SAFETY: the zeroed plain-data struct is sized for the call.
        let mut info: VnodeFdInfoWithPath = unsafe { zeroed() };
        let expected = size_of::<VnodeFdInfoWithPath>() as c_int;
        let read = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd,
                PROC_PIDFDVNODEPATHINFO,
                (&mut info as *mut VnodeFdInfoWithPath).cast(),
                expected,
            )
        };
        if read != expected {
            return Err(OpenFilesError::Unavailable);
        }
        let path = path_of(&info.pvip).ok_or(OpenFilesError::Unavailable)?;
        let stat = &info.pvip.vip_vi.vi_stat;
        let birth_ns = (stat.vst_birthtime > 0)
            .then_some(stat.vst_birthtime as i128 * 1_000_000_000 + stat.vst_birthtimensec as i128);
        Ok(OpenedFile { path, birth_ns })
    }

    /// `KERN_PROCARGS2`: argc, the executable path, argv, then the
    /// environment, in one kernel-owned buffer.
    pub(super) fn procargs(pid: i32) -> Option<Vec<u8>> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size: libc::size_t = 0;
        // SAFETY: a size query with a null buffer.
        let sized = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if sized != 0 || size <= size_of::<c_int>() {
            return None;
        }
        let mut buffer = vec![0u8; size];
        // SAFETY: `buffer` holds `size` bytes.
        let read = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if read != 0 || size < size_of::<c_int>() {
            return None;
        }
        buffer.truncate(size);
        Some(buffer)
    }

    /// The kernel's BSD record of `pid`: its parent, owner, start time and
    /// status. A zombie still has one until it is reaped.
    fn bsd_info(pid: i32) -> Option<libc::proc_bsdinfo> {
        if pid <= 0 {
            return None;
        }
        // SAFETY: a zeroed plain-data struct, sized for the call.
        let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
        let expected = size_of::<libc::proc_bsdinfo>() as c_int;
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast::<c_void>(),
                expected,
            )
        };
        (read == expected).then_some(info)
    }

    impl ProcessTable for SystemProcesses {
        fn process(&self, pid: i32) -> Option<ProcessInfo> {
            let info = bsd_info(pid)?;
            (info.pbi_start_tvsec > 0).then(|| ProcessInfo {
                pid,
                parent: info.pbi_ppid as i32,
                uid: info.pbi_uid,
                start: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            })
        }

        fn zombie(&self, pid: i32) -> bool {
            // SZOMB, from <sys/proc.h>.
            bsd_info(pid).is_some_and(|info| info.pbi_status == 5)
        }

        fn process_gone(&self, pid: i32) -> bool {
            if pid <= 0 {
                return true;
            }
            // SAFETY: signal 0 performs an existence/permission check only.
            (unsafe { libc::kill(pid, 0) == -1 })
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }

        fn all_pids(&self) -> Vec<i32> {
            // SAFETY: a size query with a null buffer.
            let needed = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
            let capacity = (needed.max(0) as usize / size_of::<i32>()).max(1024) + 256;
            let mut pids = vec![0i32; capacity];
            let bytes = unsafe {
                libc::proc_listpids(
                    PROC_ALL_PIDS,
                    0,
                    pids.as_mut_ptr().cast(),
                    (capacity * size_of::<i32>()) as c_int,
                )
            };
            if bytes <= 0 {
                return Vec::new();
            }
            pids.truncate(bytes as usize / size_of::<i32>());
            pids.retain(|pid| *pid > 0);
            pids
        }

        fn executable(&self, pid: i32) -> Option<PathBuf> {
            let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            // SAFETY: `buffer` is PROC_PIDPATHINFO_MAXSIZE bytes.
            let count =
                unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
            (count > 0).then(|| {
                buffer.truncate(count as usize);
                PathBuf::from(String::from_utf8_lossy(&buffer).into_owned())
            })
        }

        fn is_trusted_codex(&self, executable: &Path) -> bool {
            executable.file_name().is_some_and(|name| name == "codex")
                && self.signatures.trusted(executable)
        }

        fn is_trusted_cursor(&self, executable: &Path) -> bool {
            self.cursor_signatures.trusted_cursor(executable)
        }

        fn is_trusted_vscode(&self, pid: i32, executable: &Path) -> bool {
            self.vscode_signatures.trusted_vscode(executable)
                && macos_signing::trusted_vscode_process(pid)
        }
        fn is_trusted_vscode_bundle(&self, bundle: &Path) -> bool {
            macos_signing::trusted_vscode_bundle(bundle)
        }
        fn is_trusted_copilot(&self, pid: i32, executable: &Path) -> bool {
            self.copilot_signatures.trusted_copilot(executable)
                && macos_signing::trusted_copilot_process(pid)
        }
        fn is_trusted_antigravity(&self, pid: i32, executable: &Path) -> bool {
            self.antigravity_signatures.trusted_antigravity(executable)
                && macos_signing::trusted_antigravity_process(pid)
        }
        fn is_trusted_antigravity_bundle(&self, bundle: &Path) -> bool {
            self.antigravity_signatures
                .trusted_antigravity_bundle(bundle)
        }
        fn is_trusted_antigravity_cli(&self, pid: i32, executable: &Path) -> bool {
            self.antigravity_cli_signatures
                .trusted_antigravity_cli(executable)
                && macos_signing::trusted_antigravity_cli_process(pid)
        }
        fn is_trusted_aside_daemon(&self, pid: i32, executable: &Path) -> bool {
            self.aside_signatures.trusted_aside(executable)
                && macos_signing::trusted_aside_process(pid)
        }
        fn is_trusted_copilot_bundle(&self, bundle: &Path) -> bool {
            macos_signing::trusted_copilot_bundle(bundle)
        }
        fn is_trusted_copilot_host(&self, pid: i32, executable: &Path, bundle: &Path) -> bool {
            macos_signing::stable_copilot_bundle(bundle, executable, || {
                self.executable(pid).as_deref() == Some(executable)
                    && self.is_trusted_copilot(pid, executable)
                    && self.is_trusted_copilot_bundle(bundle)
                    && self.executable(pid).as_deref() == Some(executable)
            })
        }
        fn is_trusted_relay_helper(&self, pid: i32, _executable: &Path) -> bool {
            macos_signing::trusted_relay_helper(pid)
        }
        fn is_trusted_native_read_helper(&self, pid: i32, _executable: &Path) -> bool {
            // Explicit read proof uses this build's signed Relay helper;
            // unknown process tables do not inherit this platform proof.
            macos_signing::trusted_relay_helper(pid)
        }

        fn command_line(&self, pid: i32) -> CommandLine {
            let Some(buffer) = procargs(pid) else {
                return CommandLine::default();
            };
            let (arguments, environment) = super::macos_args::decode(&buffer, true);
            // A failed `KERN_PROCARGS2` read yields no arguments at all; a
            // successful one always has argv[0].
            let readable = !arguments.is_empty();
            CommandLine {
                arguments,
                environment: readable.then_some(environment),
            }
        }

        fn arguments(&self, pid: i32) -> Vec<String> {
            procargs(pid)
                .map(|buffer| super::macos_args::decode(&buffer, false).0)
                .unwrap_or_default()
        }

        fn environment_readable(&self, pid: i32) -> bool {
            !self.arguments(pid).is_empty()
        }

        fn environment_var(&self, pid: i32, key: &str) -> Option<String> {
            let buffer = procargs(pid)?;
            super::macos_args::decode(&buffer, true)
                .1
                .into_iter()
                .find_map(|entry| {
                    let (name, value) = entry.split_once('=')?;
                    (name == key).then(|| value.to_string())
                })
        }

        fn opened_files(&self, pid: i32) -> Vec<OpenedFile> {
            open_vnodes(pid, false).unwrap_or_default()
        }

        fn open_files(&self, pid: i32) -> Vec<PathBuf> {
            self.opened_files(pid)
                .into_iter()
                .map(|file| file.path)
                .collect()
        }

        fn scan_open_files(&self, pid: i32) -> Result<Vec<PathBuf>, OpenFilesError> {
            Ok(self
                .scan_opened_files(pid)?
                .into_iter()
                .map(|file| file.path)
                .collect())
        }

        fn scan_opened_files(&self, pid: i32) -> Result<Vec<OpenedFile>, OpenFilesError> {
            open_vnodes(pid, true)
        }

        fn cwd(&self, pid: i32) -> Option<PathBuf> {
            // SAFETY: a zeroed plain-data struct, sized for the call.
            let mut info: libc::proc_vnodepathinfo = unsafe { zeroed() };
            let expected = size_of::<libc::proc_vnodepathinfo>() as c_int;
            let read = unsafe {
                libc::proc_pidinfo(
                    pid,
                    PROC_PIDVNODEPATHINFO,
                    0,
                    (&mut info as *mut libc::proc_vnodepathinfo).cast(),
                    expected,
                )
            };
            (read == expected)
                .then(|| path_of(&info.pvi_cdir))
                .flatten()
        }

        fn unix_socket_paths(&self, pid: i32) -> UnixSocketPaths {
            let Some(process) = self.process(pid) else {
                return UnixSocketPaths::default();
            };
            let mut paths = UnixSocketPaths::default();
            visit_socket_fds(pid, |info| {
                if i32_at(info, SOI_KIND) == Some(SOCKINFO_UN) {
                    if info.get(SOI_OPTIONS..SOI_OPTIONS + 2).is_some_and(|bytes| {
                        i16::from_ne_bytes([bytes[0], bytes[1]]) & libc::SO_ACCEPTCONN as i16 != 0
                    }) {
                        paths
                            .listening
                            .extend(unix_address(info, UNIX_LOCAL_ADDRESS));
                    }
                    paths
                        .connected_to
                        .extend(unix_address(info, UNIX_PEER_ADDRESS));
                }
                false
            });
            if self.process(pid) != Some(process) {
                return UnixSocketPaths::default();
            }
            paths
        }

        fn owns_tcp_listener(&self, pid: i32, host: &str, port: u16) -> bool {
            visit_socket_fds(pid, |info| macos_listener(info, host, port))
        }

        fn has_terminal(&self, pid: i32) -> bool {
            self.terminal_path(pid).is_some()
        }

        fn terminal_path(&self, pid: i32) -> Option<PathBuf> {
            terminal::path(pid)
        }

        fn start_clock(&self) -> StartClock {
            StartClock::Micros
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn an_empty_descriptor_list_distinguishes_success_from_error() {
            assert_eq!(fd_list_count(0, 0, 16), Ok(0));
            assert_eq!(
                fd_list_count(0, libc::EPERM, 16),
                Err(OpenFilesError::Unavailable)
            );
            assert_eq!(fd_list_count(1, 0, 16), Err(OpenFilesError::Unavailable));
        }

        #[test]
        fn an_unreadable_descriptor_is_unavailable() {
            let pid = std::process::id() as i32;
            assert!(matches!(
                open_vnode(pid, -1),
                Err(OpenFilesError::Unavailable)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UID: u32 = 501;
    const THREAD: &str = "019a0000-0000-7000-8000-000000000001";
    const OTHER: &str = "019a0000-0000-7000-8000-000000000002";

    #[test]
    fn the_current_process_owns_its_exact_loopback_listener_only() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let table = SystemProcesses::default();
        let pid = std::process::id() as i32;
        assert!(table.owns_tcp_listener(pid, "127.0.0.1", port));
        assert!(!table.owns_tcp_listener(pid, "127.0.0.1", port.saturating_add(1)));
        assert!(!table.owns_tcp_listener(pid, "localhost", port));
    }

    fn codex() -> PathBuf {
        PathBuf::from("/opt/codex/bin/codex")
    }

    fn lock(thread: &str) -> PathBuf {
        PathBuf::from(format!("/Users/a/.codex/thread-writer-locks/{thread}.lock"))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_inspectable_pipe_on_stdin_overrides_a_controlling_terminal() {
        assert!(!linux_has_terminal(
            Some(Path::new("pipe:[1234]")),
            Some("34817")
        ));
        assert!(linux_has_terminal(Some(Path::new("/dev/pts/7")), Some("0")));
        assert!(linux_has_terminal(None, Some("34817")));
        assert!(!linux_has_terminal(None, Some("0")));
    }

    fn table() -> FakeProcesses {
        let table = FakeProcesses::default();
        table.trust(codex());
        table.insert(
            100,
            FakeProcess {
                parent: 1,
                uid: UID,
                start: 10,
                executable: Some(codex()),
                arguments: vec!["codex".into()],
                open_files: vec![lock(THREAD)],
                ..FakeProcess::default()
            },
        );
        table.insert(
            200,
            FakeProcess {
                parent: 100,
                uid: UID,
                start: 20,
                executable: Some("/bin/zsh".into()),
                environment: [("CODEX_THREAD_ID".to_string(), THREAD.to_string())].into(),
                ..FakeProcess::default()
            },
        );
        table
    }

    #[test]
    fn codex_tag_refusals_identify_checks_before_the_transcript_witness() {
        let table = table();
        assert_eq!(codex_tagged_caller_diagnostic(&table, 200, UID).1, None);
        assert_eq!(
            codex_tagged_caller_diagnostic(&table, 999, UID).1,
            Some("codex_tag_caller_unreadable")
        );
        assert_eq!(
            codex_tagged_caller_diagnostic(&table, 200, UID + 1).1,
            Some("codex_tag_caller_wrong_user")
        );
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .environment
            .clear();
        assert_eq!(
            codex_tagged_caller_diagnostic(&table, 200, UID).1,
            Some("codex_tag_thread_id_unreadable")
        );
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .environment
            .insert("CODEX_THREAD_ID".into(), "invalid".into());
        assert_eq!(
            codex_tagged_caller_diagnostic(&table, 200, UID).1,
            Some("codex_tag_thread_id_invalid")
        );
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .environment
            .insert("CODEX_THREAD_ID".into(), OTHER.into());
        assert_eq!(
            codex_tagged_caller_diagnostic(&table, 200, UID).1,
            Some("codex_tag_thread_not_vouched")
        );
        {
            let mut all = table.processes.lock().unwrap();
            let host = all.get_mut(&100).unwrap();
            host.arguments = vec!["codex".into(), "app-server".into()];
            host.open_files = vec![lock(THREAD), lock("019a0000-0000-7000-8000-000000000003")];
        }
        let (tag, reason) = codex_tagged_caller_diagnostic(&table, 200, UID);
        assert_eq!(tag, CodexTag::Ambiguous);
        assert_eq!(reason, Some("codex_tag_thread_lock_missing"));
        table.trusted_codex.lock().unwrap().clear();
        assert_eq!(
            codex_tagged_caller_diagnostic(&table, 200, UID).1,
            Some("codex_tag_executable_untrusted")
        );
    }

    // OutboundTests.testDirectCodexResolutionUsesThePeerThreadEnvironment,
    // testCodexDiscoveryRefusesUnknownOrMismatchedThreadEnvironment and
    // test_codex_environment_requires_a_trusted_ancestor.
    #[test]
    fn a_codex_thread_id_is_accepted_only_under_its_sole_writer() {
        let table = table();
        assert_eq!(
            codex_caller_thread(&table, 200, UID).as_deref(),
            Some(THREAD)
        );
        // Another user's caller.
        assert_eq!(codex_caller_thread(&table, 200, UID + 1), None);
        // A child naming another thread.
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .environment = [("CODEX_THREAD_ID".to_string(), OTHER.to_string())].into();
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        // A Codex that holds several locks (a shared app-server).
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .environment = [("CODEX_THREAD_ID".to_string(), THREAD.to_string())].into();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files = vec![lock(THREAD), lock(OTHER)];
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
    }

    #[test]
    fn a_separate_codex_host_cannot_borrow_a_running_threads_writer_lock() {
        let table = table();
        assert_eq!(
            codex_tagged_caller(&table, 200, UID),
            CodexTag::Named(THREAD.into())
        );

        // An independent host can use its own writer lock. It does not
        // inherit the other live host's proof even with the same binary.
        table.insert(
            300,
            FakeProcess {
                parent: 1,
                uid: UID,
                start: 30,
                executable: Some(codex()),
                arguments: vec!["codex".into(), "app-server".into()],
                open_files: vec![lock(OTHER)],
                ..FakeProcess::default()
            },
        );
        let tool = |thread: &str| FakeProcess {
            parent: 300,
            uid: UID,
            start: 40,
            executable: Some("/bin/zsh".into()),
            environment: [("CODEX_THREAD_ID".to_string(), thread.to_string())].into(),
            ..FakeProcess::default()
        };
        table.insert(400, tool(THREAD));
        assert_eq!(codex_tagged_caller(&table, 400, UID), CodexTag::Nobody);
        table.insert(400, tool(OTHER));
        assert_eq!(
            codex_tagged_caller(&table, 400, UID),
            CodexTag::Named(OTHER.into())
        );
    }

    #[test]
    fn a_resume_argument_names_its_thread_only_with_that_threads_lock() {
        let table = table();
        let resumed = |open_files: Vec<PathBuf>| FakeProcess {
            parent: 1,
            uid: UID,
            start: 10,
            executable: Some(codex()),
            arguments: vec!["codex".into(), "resume".into(), THREAD.into()],
            open_files,
            ..FakeProcess::default()
        };
        // The tool below carries no thread environment of its own.
        table.insert(
            200,
            FakeProcess {
                parent: 100,
                uid: UID,
                start: 20,
                executable: Some("/bin/zsh".into()),
                ..FakeProcess::default()
            },
        );
        table.insert(100, resumed(vec![lock(THREAD)]));
        assert_eq!(
            codex_caller_thread(&table, 200, UID).as_deref(),
            Some(THREAD)
        );
        // argv alone, or argv naming a thread whose lock another holds.
        table.insert(100, resumed(Vec::new()));
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        table.insert(100, resumed(vec![lock(OTHER)]));
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
    }

    /// A table whose Codex lock list grows after its first read, as when a
    /// chat opens while a caller is being identified.
    struct GrowingLocks {
        inner: FakeProcesses,
        reads: std::sync::atomic::AtomicUsize,
        first: Vec<PathBuf>,
        later: Vec<PathBuf>,
    }

    impl ProcessTable for GrowingLocks {
        fn process(&self, pid: i32) -> Option<ProcessInfo> {
            self.inner.process(pid)
        }
        fn all_pids(&self) -> Vec<i32> {
            self.inner.all_pids()
        }
        fn executable(&self, pid: i32) -> Option<PathBuf> {
            self.inner.executable(pid)
        }
        fn is_trusted_codex(&self, executable: &Path) -> bool {
            self.inner.is_trusted_codex(executable)
        }
        fn command_line(&self, pid: i32) -> CommandLine {
            self.inner.command_line(pid)
        }
        fn open_files(&self, pid: i32) -> Vec<PathBuf> {
            if pid != 100 {
                return self.inner.open_files(pid);
            }
            let read = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if read == 0 {
                self.first.clone()
            } else {
                self.later.clone()
            }
        }
        fn opened_files(&self, pid: i32) -> Vec<OpenedFile> {
            self.open_files(pid)
                .into_iter()
                .map(|path| OpenedFile {
                    path,
                    birth_ns: None,
                })
                .collect()
        }
        fn cwd(&self, pid: i32) -> Option<PathBuf> {
            self.inner.cwd(pid)
        }
        fn start_clock(&self) -> StartClock {
            self.inner.start_clock()
        }
    }

    #[test]
    fn the_ambiguity_gate_and_the_voucher_read_one_lock_observation() {
        let inner = table();
        inner.insert(
            100,
            FakeProcess {
                parent: 1,
                uid: UID,
                start: 10,
                executable: Some(codex()),
                arguments: vec!["codex".into(), "app-server".into()],
                ..FakeProcess::default()
            },
        );
        // The tool names the chat that opens only after the first read.
        inner.insert(
            200,
            FakeProcess {
                parent: 100,
                uid: UID,
                start: 20,
                executable: Some("/bin/zsh".into()),
                environment: [("CODEX_THREAD_ID".to_string(), OTHER.to_string())].into(),
                ..FakeProcess::default()
            },
        );
        let growing = GrowingLocks {
            inner,
            reads: Default::default(),
            first: vec![lock(THREAD)],
            later: vec![lock(THREAD), lock(OTHER)],
        };
        assert_eq!(codex_tagged_caller(&growing, 200, UID), CodexTag::Nobody);
        assert_eq!(growing.reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Read again, both chats are held: never named from the tag alone;
        // the app-server must vouch for the command (`Shared`).
        assert_eq!(
            codex_tagged_caller(&growing, 200, UID),
            CodexTag::Shared {
                thread: OTHER.to_string(),
                executable: codex(),
                app_server: growing.process(100).unwrap(),
                caller: growing.process(200).unwrap(),
            }
        );
        // A single chat named by its own tag.
        let one = table();
        assert_eq!(
            codex_tagged_caller(&one, 200, UID),
            CodexTag::Named(THREAD.to_string())
        );
    }

    #[test]
    fn an_app_server_holding_several_chats_leaves_its_tools_ambiguous() {
        let table = table();
        assert!(!codex_selection_is_ambiguous(&table, 200, UID));
        let app_server = |open_files: Vec<PathBuf>| FakeProcess {
            parent: 1,
            uid: UID,
            start: 10,
            executable: Some(codex()),
            arguments: vec!["codex".into(), "app-server".into()],
            open_files,
            ..FakeProcess::default()
        };
        table.insert(100, app_server(vec![lock(THREAD)]));
        assert!(!codex_selection_is_ambiguous(&table, 200, UID));
        assert_eq!(
            codex_caller_thread(&table, 200, UID).as_deref(),
            Some(THREAD)
        );
        table.insert(100, app_server(vec![lock(THREAD), lock(OTHER)]));
        assert!(codex_selection_is_ambiguous(&table, 200, UID));
        // A CLI is judged by its own root/subagent proof instead.
        table.insert(
            100,
            FakeProcess {
                arguments: vec!["codex".into()],
                ..app_server(vec![lock(THREAD), lock(OTHER)])
            },
        );
        assert!(!codex_selection_is_ambiguous(&table, 200, UID));
        // Outside any trusted Codex there is nothing to choose among.
        table.trusted_codex.lock().unwrap().clear();
        assert!(!codex_selection_is_ambiguous(&table, 200, UID));
    }

    #[cfg(unix)]
    #[test]
    fn claude_code_is_known_by_its_executable_or_anthropics_package() {
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        for executable in [
            "/home/me/.local/share/mise/installs/claude/2.1.319/claude",
            "/home/me/.local/share/claude/versions/2.1.319",
            "/opt/homebrew/bin/claude",
        ] {
            assert_eq!(
                claude_program_file(Path::new(executable), &[], None).as_deref(),
                Some(Path::new(executable)),
                "{executable}"
            );
        }
        for executable in [
            "/bin/bash",
            "/usr/bin/python3",
            "/home/me/versions/2.1.319",
            "/home/me/claude/other/2.1.319",
            "/usr/bin/claude.exe",
            "/nonexistent/@anthropic-ai/claude-code/bin/claude.exe",
        ] {
            assert_eq!(
                claude_program_file(Path::new(executable), &args(&["claude"]), None),
                None,
                "{executable}"
            );
        }
        // Under Node, the script it runs must resolve into the package.
        let root = tempfile::tempdir().unwrap();
        let package = root
            .path()
            .join("lib/node_modules/@anthropic-ai/claude-code");
        std::fs::create_dir_all(&package).unwrap();
        let cli = package.join("cli.js");
        std::fs::write(&cli, "").unwrap();
        let shim = root.path().join("claude");
        std::os::unix::fs::symlink(&cli, &shim).unwrap();
        let fake = root.path().join("node_modules/@anthropic-ai/other");
        std::fs::create_dir_all(&fake).unwrap();
        std::fs::write(fake.join("cli.js"), "").unwrap();
        let node = Path::new("/usr/bin/node");
        let cli = std::fs::canonicalize(&cli).unwrap();
        assert_eq!(
            claude_program_file(node, &args(&["node", shim.to_str().unwrap()]), None),
            Some(cli.clone())
        );
        assert_eq!(
            claude_program_file(
                node,
                &args(&["node", "lib/node_modules/@anthropic-ai/claude-code/cli.js"]),
                Some(root.path())
            ),
            Some(cli)
        );
        assert_eq!(
            claude_program_file(
                node,
                &args(&["node", fake.join("cli.js").to_str().unwrap()]),
                None
            ),
            None
        );
        assert_eq!(
            claude_program_file(node, &args(&["node", "/nonexistent/claude"]), None),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_trusted_program_file_is_writable_by_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let grok = root.path().join("grok");
        std::fs::write(&grok, "").unwrap();
        std::fs::set_permissions(&grok, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(trusted_grok_executable(&grok));
        let versioned = root.path().join("grok-1.0.46");
        std::fs::write(&versioned, "").unwrap();
        std::fs::set_permissions(&versioned, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(trusted_grok_executable(&versioned));
        // Writable by others, misnamed, or missing.
        std::fs::set_permissions(&grok, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(!trusted_grok_executable(&grok));
        std::fs::set_permissions(&grok, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert!(!trusted_grok_executable(&grok));
        let other = root.path().join("python3");
        std::fs::write(&other, "").unwrap();
        std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!trusted_grok_executable(&other));
        assert!(!trusted_grok_executable(&root.path().join("missing/grok")));

        // The same file rules hold for Claude Code, by the kernel's
        // executable a table reports.
        let claude = root.path().join("claude");
        std::fs::write(&claude, "").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let table = FakeProcesses::default();
        let at = |executable: &Path| FakeProcess {
            parent: 1,
            uid: UID,
            start: 1,
            executable: Some(executable.to_path_buf()),
            ..FakeProcess::default()
        };
        table.insert(300, at(&claude));
        assert!(trusted_claude_process(&table, 300));
        table.insert(300, at(&other));
        assert!(!trusted_claude_process(&table, 300));
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o777)).unwrap();
        table.insert(300, at(&claude));
        assert!(!trusted_claude_process(&table, 300));
        table.insert(
            300,
            FakeProcess {
                executable: None,
                ..at(&claude)
            },
        );
        assert!(!trusted_claude_process(&table, 300));
    }

    #[cfg(unix)]
    #[test]
    fn npm_native_claude_is_trusted_only_inside_anthropics_package() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let executable = |path: &Path, mode: u32| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            std::fs::canonicalize(path).unwrap()
        };
        // `npm i -g @anthropic-ai/claude-code` links its platform binary to
        // `bin/claude.exe`, which the kernel reports as the executable.
        let native = executable(
            &root
                .path()
                .join("lib/node_modules/@anthropic-ai/claude-code/bin/claude.exe"),
            0o755,
        );
        assert_eq!(
            claude_program_file(&native, &[], None),
            Some(native.clone())
        );
        // A path that reaches it through a link resolves to the package.
        let link = root.path().join("claude.exe");
        std::os::unix::fs::symlink(&native, &link).unwrap();
        assert_eq!(claude_program_file(&link, &[], None), Some(native.clone()));
        let table = FakeProcesses::default();
        let at = |executable: &Path| FakeProcess {
            parent: 1,
            uid: UID,
            start: 1,
            executable: Some(executable.to_path_buf()),
            ..FakeProcess::default()
        };
        table.insert(300, at(&native));
        assert!(trusted_claude_process(&table, 300));
        // Writable by its group or others: not trusted.
        for mode in [0o775, 0o757] {
            std::fs::set_permissions(&native, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(!trusted_claude_process(&table, 300), "{mode:o}");
        }
        // A `claude.exe` anywhere but the package's `bin` is not Claude
        // Code, however safe its permissions.
        for elsewhere in [
            "bin/claude.exe",
            "lib/node_modules/@anthropic-ai/claude-code/claude.exe",
            "lib/node_modules/@anthropic-ai/other/bin/claude.exe",
            "lib/node_modules/claude-code/bin/claude.exe",
            "lib/node_modules/@anthropic-ai/claude-code/bin/x/claude.exe",
        ] {
            let path = executable(&root.path().join(elsewhere), 0o755);
            assert_eq!(claude_program_file(&path, &[], None), None, "{elsewhere}");
            table.insert(300, at(&path));
            assert!(!trusted_claude_process(&table, 300), "{elsewhere}");
        }
        // A link named for the package that leads elsewhere is judged by
        // its target.
        let decoy = root
            .path()
            .join("decoy/@anthropic-ai/claude-code/bin/claude.exe");
        std::fs::create_dir_all(decoy.parent().unwrap()).unwrap();
        let outside = executable(&root.path().join("outside/claude.exe"), 0o755);
        std::os::unix::fs::symlink(&outside, &decoy).unwrap();
        assert_eq!(claude_program_file(&decoy, &[], None), None);
        // Missing: nothing to resolve.
        assert_eq!(
            claude_program_file(
                &root
                    .path()
                    .join("gone/@anthropic-ai/claude-code/bin/claude.exe"),
                &[],
                None
            ),
            None
        );
    }

    const CHILD: &str = "019a0000-0000-7000-8000-000000000003";

    fn rollout_path(dir: &Path, thread: &str) -> PathBuf {
        dir.join(format!("rollout-2026-10-11T00-00-00-{thread}.jsonl"))
    }

    fn write_rollout(dir: &Path, thread: &str, body: &str) -> PathBuf {
        let path = rollout_path(dir, thread);
        std::fs::write(&path, body).unwrap();
        path
    }

    /// Birth time on the temp filesystem is whole seconds, so a later
    /// rollout has to be created in a later second.
    fn born_after(earlier: &Path) {
        let first = file_birth_ns(earlier).expect("birth time");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            std::thread::sleep(std::time::Duration::from_millis(1100));
            if file_birth_ns(earlier).expect("birth time") == first
                && std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos() as i128
                    > first + 1_000_000_000
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "birth time did not advance"
            );
        }
    }

    fn root_header(thread: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({
                "type": "session_meta",
                "payload": { "id": thread, "thread_source": "" }
            })
        )
    }

    fn subagent_header(thread: &str, parent: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({
                "type": "session_meta",
                "payload": {
                    "id": thread,
                    "parent_thread_id": parent,
                    "thread_source": "subagent",
                    "source": {
                        "subagent": {
                            "thread_spawn": { "parent_thread_id": parent }
                        }
                    }
                }
            })
        )
    }

    fn set_env(table: &FakeProcesses, pid: i32, thread: &str) {
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&pid)
            .unwrap()
            .environment = [("CODEX_THREAD_ID".to_string(), thread.to_string())].into();
    }

    // A root Codex tool child keeps its own thread when that Codex also holds
    // the team/subagent locks. The same child cannot name the subagent thread:
    // that lock is not a second root, and nothing nearer vouches for it.
    #[test]
    fn a_root_tool_child_keeps_its_thread_when_the_cli_also_holds_subagent_locks() {
        let dir = tempfile::tempdir().unwrap();
        let root_rollout = write_rollout(dir.path(), THREAD, &root_header(THREAD));
        born_after(&root_rollout);
        let child_rollout = write_rollout(dir.path(), OTHER, &subagent_header(OTHER, THREAD));
        let nested_rollout = write_rollout(dir.path(), CHILD, &subagent_header(CHILD, OTHER));
        let table = table();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files = vec![
            lock(THREAD),
            lock(OTHER),
            lock(CHILD),
            root_rollout,
            child_rollout,
            nested_rollout,
        ];
        assert_eq!(
            codex_caller_thread(&table, 200, UID).as_deref(),
            Some(THREAD)
        );
        // Reply and attachment hints use this same voucher.
        assert!(crate::relay::codex::processes::reply_capable(
            &table, UID, THREAD
        ));
        assert!(!crate::relay::codex::processes::reply_capable(
            &table, UID, OTHER
        ));
        assert!(!crate::relay::codex::processes::reply_capable(
            &table, UID, CHILD
        ));

        set_env(&table, 200, OTHER);
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        set_env(&table, 200, CHILD);
        assert_eq!(codex_caller_thread(&table, 200, UID), None);

        // A nearer Codex that holds only the subagent lock is the independent
        // evidence that lets that subagent's own tool child authenticate.
        table.insert(
            150,
            FakeProcess {
                parent: 100,
                uid: UID,
                start: 15,
                executable: Some(codex()),
                arguments: vec!["codex".into()],
                open_files: vec![lock(OTHER)],
                ..FakeProcess::default()
            },
        );
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .parent = 150;
        set_env(&table, 200, OTHER);
        assert_eq!(
            codex_caller_thread(&table, 200, UID).as_deref(),
            Some(OTHER)
        );
    }

    #[test]
    fn a_root_tool_child_keeps_its_thread_with_guardian_review_locks() {
        let dir = tempfile::tempdir().unwrap();
        let root_rollout = write_rollout(dir.path(), THREAD, &root_header(THREAD));
        born_after(&root_rollout);
        let child_rollout = write_rollout(dir.path(), OTHER, &subagent_header(OTHER, THREAD));
        let guardian_rollout = rollout_path(dir.path(), CHILD);
        let table = table();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files = vec![
            lock(THREAD),
            lock(OTHER),
            lock(CHILD),
            root_rollout,
            child_rollout,
            guardian_rollout.clone(),
        ];
        let guardian_source = serde_json::json!({"subagent": {"other": "guardian"}});
        for (thread_source, parent, source, expected) in [
            (
                "guardian_review",
                Some(THREAD),
                guardian_source.clone(),
                CodexTag::Named(THREAD.into()),
            ),
            (
                "guardian_review",
                Some(OTHER),
                guardian_source.clone(),
                CodexTag::Named(THREAD.into()),
            ),
            (
                "guardian_review",
                None,
                guardian_source.clone(),
                CodexTag::Nobody,
            ),
            (
                "guardian_review",
                Some(CHILD),
                guardian_source.clone(),
                CodexTag::Nobody,
            ),
            (
                "subagent",
                Some(THREAD),
                guardian_source.clone(),
                CodexTag::Nobody,
            ),
            (
                "user",
                Some(THREAD),
                guardian_source.clone(),
                CodexTag::Nobody,
            ),
            (
                "guardian_review",
                Some(THREAD),
                serde_json::json!({"subagent": {"other": "unrelated"}}),
                CodexTag::Nobody,
            ),
            (
                "guardian_review",
                Some(THREAD),
                serde_json::json!({"subagent": {"other": "guardian", "thread_spawn": {"parent_thread_id": THREAD}}}),
                CodexTag::Nobody,
            ),
        ] {
            let header = serde_json::json!({
                "type": "session_meta",
                "payload": {
                    "id": CHILD,
                    "parent_thread_id": parent,
                    "thread_source": thread_source,
                    "source": source,
                }
            });
            std::fs::write(&guardian_rollout, format!("{header}\n")).unwrap();
            set_env(&table, 200, THREAD);
            assert_eq!(codex_tagged_caller(&table, 200, UID), expected, "{header}");
            for claimed in [OTHER, CHILD] {
                set_env(&table, 200, claimed);
                assert_eq!(
                    codex_tagged_caller(&table, 200, UID),
                    CodexTag::Nobody,
                    "{header}"
                );
            }
        }
    }

    #[test]
    fn an_unproven_extra_lock_does_not_let_a_child_pick_either_thread() {
        let dir = tempfile::tempdir().unwrap();
        let root_rollout = write_rollout(dir.path(), THREAD, &root_header(THREAD));
        let table = table();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files = vec![lock(THREAD), lock(OTHER), root_rollout];
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        set_env(&table, 200, OTHER);
        assert_eq!(codex_caller_thread(&table, 200, UID), None);

        // The extra file is a subagent header, but its spawn parent does not
        // match the recorded parent, so it explains nothing.
        let mismatched = write_rollout(
            dir.path(),
            OTHER,
            &format!(
                "{}\n",
                serde_json::json!({
                    "type": "session_meta",
                    "payload": {
                        "id": OTHER,
                        "parent_thread_id": THREAD,
                        "thread_source": "subagent",
                        "source": {
                            "subagent": {
                                "thread_spawn": { "parent_thread_id": CHILD }
                            }
                        }
                    }
                })
            ),
        );
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files
            .push(mismatched);
        set_env(&table, 200, THREAD);
        assert_eq!(codex_caller_thread(&table, 200, UID), None);

        // A header that names a different thread than its filename is ignored.
        let swapped = write_rollout(dir.path(), OTHER, &subagent_header(THREAD, THREAD));
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files
            .push(swapped);
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
    }

    #[test]
    fn rewriting_rollout_headers_cannot_promote_a_newer_subagent() {
        let dir = tempfile::tempdir().unwrap();
        let root_rollout = write_rollout(dir.path(), THREAD, &root_header(THREAD));
        born_after(&root_rollout);
        let child_rollout = write_rollout(dir.path(), OTHER, &subagent_header(OTHER, THREAD));
        // The tool child swaps the headers. The newer file now claims to be
        // the root, and the older file claims to be its subagent.
        std::fs::write(&root_rollout, subagent_header(THREAD, OTHER)).unwrap();
        std::fs::write(&child_rollout, root_header(OTHER)).unwrap();
        let table = table();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files = vec![lock(THREAD), lock(OTHER), root_rollout, child_rollout];
        set_env(&table, 200, OTHER);
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        assert!(!crate::relay::codex::processes::reply_capable(
            &table, UID, OTHER
        ));
        set_env(&table, 200, THREAD);
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        assert!(!crate::relay::codex::processes::reply_capable(
            &table, UID, THREAD
        ));
    }

    #[test]
    fn recorded_inode_birth_is_not_a_fresh_path_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let root = write_rollout(dir.path(), THREAD, &root_header(THREAD));
        born_after(&root);
        let child = write_rollout(dir.path(), OTHER, &subagent_header(OTHER, THREAD));
        let root_birth = file_birth_ns(&root).unwrap();
        let child_birth = file_birth_ns(&child).unwrap();
        assert!(root_birth < child_birth);
        let locked = BTreeSet::from([THREAD.to_string(), OTHER.to_string()]);
        // The child path is still the newer file on disk. Recording the
        // root's birth on that path must not be corrected by stating it again.
        let swapped = [
            OpenedFile {
                path: root,
                birth_ns: Some(child_birth),
            },
            OpenedFile {
                path: child,
                birth_ns: Some(root_birth),
            },
        ];
        assert_eq!(
            oldest_held_rollout(&locked, &swapped).as_deref(),
            Some(OTHER)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replacing_a_rollout_path_keeps_the_open_inodes_birth() {
        let dir = tempfile::tempdir().unwrap();
        let older = dir.path().join("older-inode");
        let live = dir
            .path()
            .join(format!("rollout-2026-10-11T00-00-00-{THREAD}.jsonl"));
        std::fs::write(&older, "old\n").unwrap();
        born_after(&older);
        std::fs::write(&live, root_header(THREAD)).unwrap();
        let live_birth = file_birth_ns(&live).unwrap();
        let older_birth = file_birth_ns(&older).unwrap();
        assert!(older_birth < live_birth);
        let held = std::fs::File::open(&live).unwrap();
        std::fs::rename(&older, &live).unwrap();
        assert_eq!(file_birth_ns(&live).unwrap(), older_birth);
        let opened = SystemProcesses::default().opened_files(std::process::id() as i32);
        assert!(
            opened.iter().any(|file| file.birth_ns == Some(live_birth)),
            "open inode birth changed to the replaced path"
        );
        drop(held);
    }

    #[test]
    fn a_shared_app_server_vouches_only_for_a_held_thread() {
        let table = table();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .arguments = vec!["codex".into(), "app-server".into(), "daemon".into()];
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files = vec![lock(THREAD), lock(OTHER)];
        assert_eq!(
            codex_caller_thread(&table, 200, UID).as_deref(),
            Some(THREAD)
        );

        // The environment cannot claim a thread whose lock this daemon
        // does not hold, even though the ancestor has a valid signature.
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files = vec![lock(OTHER)];
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .open_files = vec![lock(THREAD), lock(OTHER)];

        // Missing and malformed IDs cannot select one of the daemon's locks.
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .environment
            .clear();
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .environment = [("CODEX_THREAD_ID".to_string(), "not-a-thread".to_string())].into();
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .environment = [("CODEX_THREAD_ID".to_string(), THREAD.to_string())].into();
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .parent = 1;
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
    }

    // testCodexDiscoveryAcceptsThreadEnvironmentOnlyBelowTrustedAncestor.
    #[test]
    fn an_untrusted_ancestor_never_vouches() {
        let table = table();
        table.trusted_codex.lock().unwrap().clear();
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
        // A trusted path not named codex does not count either.
        table.trust("/opt/codex/bin/not-codex");
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .executable = Some("/opt/codex/bin/not-codex".into());
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
    }

    // testCodexPeerResolutionFindsOnlyATrustedResumeAncestor and
    // test_codex_environment_refuses_unknown_thread_and_keeps_resume_fallback.
    #[test]
    fn older_codex_is_matched_by_resume() {
        let table = table();
        {
            let mut processes = table.processes.lock().unwrap();
            processes.get_mut(&200).unwrap().environment.clear();
            processes.get_mut(&100).unwrap().arguments =
                vec!["codex".into(), "resume".into(), THREAD.to_uppercase()];
        }
        assert_eq!(
            codex_caller_thread(&table, 200, UID).as_deref(),
            Some(THREAD)
        );
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&100)
            .unwrap()
            .arguments = vec!["codex".into(), "resume".into(), "not-a-uuid".into()];
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
    }

    // Review: the resume walk ends at the first trusted Codex, so a Codex
    // nested inside a resumed one never takes the outer thread.
    #[test]
    fn the_resume_walk_ends_at_the_first_codex() {
        let table = table();
        {
            let mut processes = table.processes.lock().unwrap();
            processes.get_mut(&200).unwrap().environment.clear();
            processes.get_mut(&100).unwrap().arguments =
                vec!["codex".into(), "resume".into(), THREAD.into()];
        }
        table.insert(
            150,
            FakeProcess {
                parent: 100,
                uid: UID,
                start: 15,
                executable: Some(codex()),
                arguments: vec!["codex".into()],
                ..FakeProcess::default()
            },
        );
        table
            .processes
            .lock()
            .unwrap()
            .get_mut(&200)
            .unwrap()
            .parent = 150;
        assert_eq!(codex_caller_thread(&table, 200, UID), None);
    }

    #[test]
    fn writer_lock_paths_name_their_thread() {
        assert_eq!(codex_thread_of_lock(&lock(THREAD)).as_deref(), Some(THREAD));
        assert_eq!(
            codex_thread_of_lock(&lock(&THREAD.to_uppercase())).as_deref(),
            Some(THREAD)
        );
        assert_eq!(codex_thread_of_lock(Path::new("/x/other/abc.lock")), None);
        assert_eq!(
            codex_thread_of_lock(Path::new("/x/thread-writer-locks/not-a-uuid.lock")),
            None
        );
    }

    // relay#2239: Windows names are case-insensitive, and the handle scan
    // reports them as the volume stores them.
    #[test]
    fn writer_lock_names_match_case_as_their_platform_does() {
        let shouted = format!("/x/Thread-Writer-Locks/{}.LOCK", THREAD.to_uppercase());
        let expected = cfg!(windows).then(|| THREAD.to_string());
        assert_eq!(codex_thread_of_lock(Path::new(&shouted)), expected);
        #[cfg(windows)]
        assert_eq!(
            codex_thread_of_lock(Path::new(&format!(
                r"C:\Users\a\.codex\thread-writer-locks\{THREAD}.lock"
            )))
            .as_deref(),
            Some(THREAD)
        );
    }

    // testClaudeDiscoveryRequiresRegistryAndKernelStartTimesToMatch (the
    // time format) and test_a_recycled_pid_is_not_the_session.
    #[test]
    fn claude_start_times_match_by_platform() {
        assert_eq!(
            claude_start_seconds("Wed Sep 30 10:00:00 2026"),
            Some(1_790_762_400)
        );
        assert_eq!(
            claude_start_seconds("Wed Sep  3 10:00:00 2026"),
            claude_start_seconds("Wed Sep 3 10:00:00 2026")
        );
        assert_eq!(claude_start_seconds("yesterday"), None);
        let process = ProcessInfo {
            pid: 5,
            parent: 1,
            uid: UID,
            start: 1_790_762_400_123_456,
        };
        assert!(claude_start_matches(
            StartClock::Micros,
            "Wed Sep 30 10:00:00 2026",
            &process
        ));
        assert!(!claude_start_matches(
            StartClock::Micros,
            "Wed Sep 30 10:00:01 2026",
            &process
        ));
        let linux = ProcessInfo {
            start: 4242,
            ..process
        };
        assert!(claude_start_matches(StartClock::Ticks, "4242", &linux));
        assert!(!claude_start_matches(StartClock::Ticks, "4243", &linux));
    }

    #[test]
    fn windows_start_times_match_in_every_recorded_form() {
        // 2026-09-30T10:00:00.123456Z.
        let start = 1_790_762_400_123_456;
        for recorded in [
            "Wed Sep 30 10:00:00 2026",
            "2026-09-30T10:00:00Z",
            "2026-09-30T10:00:00.123Z",
            "1790762400",
            "1790762400123",
            "1790762400123456",
            // FILETIME: 100 ns intervals since 1601.
            "134352360001234567",
        ] {
            assert!(windows_start_matches(recorded, start), "{recorded}");
        }
        for recorded in [
            "Wed Sep 30 10:00:01 2026",
            "2026-09-30T10:00:00.124Z",
            "1790762401",
            "yesterday",
            "",
        ] {
            assert!(!windows_start_matches(recorded, start), "{recorded}");
        }
        let process = ProcessInfo {
            pid: 5,
            parent: 1,
            uid: UID,
            start,
        };
        assert!(claude_start_matches(
            StartClock::Windows,
            "1790762400123",
            &process
        ));
    }

    #[test]
    fn this_process_is_visible_to_the_system_table() {
        let table = SystemProcesses::default();
        let me = std::process::id() as i32;
        let info = table.process(me).expect("this process");
        assert_eq!(info.uid, crate::relay::peer::current_uid());
        assert_eq!(table.process(me), Some(info));
        assert!(table.all_pids().contains(&me));
        assert!(table.executable(me).is_some());
        assert!(!table.arguments(me).is_empty());
        assert_eq!(
            table.cwd(me).map(|p| p.canonicalize().unwrap()),
            Some(std::env::current_dir().unwrap().canonicalize().unwrap())
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn open_files_include_a_file_this_process_holds() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("held.lock");
        let _file = std::fs::File::create(&path).unwrap();
        let open = SystemProcesses::default().open_files(std::process::id() as i32);
        let canonical = path.canonicalize().unwrap();
        assert!(
            open.iter()
                .any(|p| p.canonicalize().ok().as_ref() == Some(&canonical)),
            "{open:?}"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn absent_process_is_unavailable_to_both_open_file_scan_methods() {
        let table = SystemProcesses::default();
        assert_eq!(table.scan_open_files(-1), Err(OpenFilesError::Unavailable));
        assert!(matches!(
            table.scan_opened_files(-1),
            Err(OpenFilesError::Unavailable)
        ));
        assert!(table.open_files(-1).is_empty());
    }
}
