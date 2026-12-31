//! Safe courier lifecycle, private-store utilities, and launch helpers.

use super::adapter::{Courier, Forwarded};
#[cfg(unix)]
use super::terminal::ScreenTail;
use crate::relay::muse::MuseConfig;
#[cfg(unix)]
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

/// How long a courier waits for the session's turn to end before closing.
pub(super) const COURIER_LINGER: Duration = Duration::from_secs(10 * 60);

/// The time one delivery into an open Muse session gets: the courier's
/// startup (up to [`COURIER_READY`]) and its model turn both fall inside it.
/// The shared coordinator accepts up to `MAX_INJECT_TIMEOUT`.
pub const DELIVERY_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a courier has to register its Muse session. A first launch, a
/// Muse self-update or a credential refresh can take well over the 20s this
/// used to be, and a courier reaped before it registers delivers nothing.
#[cfg(unix)]
const COURIER_READY: Duration = Duration::from_secs(60);

pub(super) const BODY_START: &str = "<<<RELAY MESSAGE BODY>>>";
pub(super) const BODY_END: &str = "<<<END RELAY MESSAGE BODY>>>";

/// One launch's private XDG data home. Dropping it removes the entire home, so
/// cleanup does not depend on Muse publishing a session id before a timeout.
pub(super) struct PrivateStore {
    pub(super) root: PathBuf,
    #[cfg(unix)]
    pub(super) parent: std::fs::File,
    #[cfg(unix)]
    pub(super) directory: std::fs::File,
    #[cfg(unix)]
    pub(super) name: std::ffi::CString,
}

#[cfg(unix)]
pub(super) struct InheritedDataHome {
    pub(super) directory: std::fs::File,
    pub(super) path: PathBuf,
    #[cfg(not(target_os = "linux"))]
    pub(super) path_name: std::ffi::CString,
}

/// Removes an empty directory created before its validated handle was ready.
/// It never descends, so a replacement non-empty tree is left untouched.
#[cfg(unix)]
pub(super) struct PendingPrivateDir {
    pub(super) parent: Option<std::fs::File>,
    pub(super) name: std::ffi::CString,
    pub(super) armed: bool,
}

#[cfg(unix)]
pub(super) struct CreatedPrivateDir {
    pub(super) parent: std::fs::File,
    pub(super) directory: std::fs::File,
    pub(super) name: std::ffi::CString,
}

#[cfg(unix)]
pub(super) fn private_store_target_key(data_dir: &Path, target_session: &str) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut key = Sha256::new();
    key.update(target_session.as_bytes());
    key.update([0]);
    key.update(data_dir.as_os_str().as_bytes());
    format!("{:x}", key.finalize())
}

/// A courier process the probe launched for one delivery: an interactive Muse
/// TUI started with the forwarding prompt as its argument, on a PTY the probe
/// owns. Muse runs the prompt on start, so no keystrokes are typed into any
/// session. A reader drains the PTY so the TUI never blocks on output.
#[cfg_attr(windows, allow(dead_code))]
pub(super) struct CourierProc {
    pub(super) pid: i32,
    pub(super) _master: std::fs::File,
    pub(super) _drain: Option<std::thread::JoinHandle<()>>,
    pub(super) session_id_holder: String,
    pub(super) _private_store: Option<PrivateStore>,
}

impl CourierProc {
    /// Ends the courier's process group (it is a session leader), asking
    /// first and forcing after a few seconds, and reaps it.
    pub(super) fn reap(&mut self) {
        // No courier is ever launched on Windows (`launch`), so there is no
        // process group to end there.
        #[cfg(unix)]
        {
            use nix::sys::signal::{killpg, Signal};
            use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
            use nix::unistd::Pid;
            let pid = Pid::from_raw(self.pid);
            let _ = killpg(pid, Signal::SIGTERM);
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
                    Ok(WaitStatus::StillAlive) if Instant::now() >= deadline => {
                        let _ = killpg(pid, Signal::SIGKILL);
                        let _ = waitpid(pid, None);
                        break;
                    }
                    Ok(WaitStatus::StillAlive) => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Ok(_) | Err(_) => break,
                }
            }
        }
        if let Some(handle) = self._drain.take() {
            let _ = handle.join();
        }
    }
}

impl PrivateStore {
    pub(super) fn remove(&self) -> std::io::Result<()> {
        let mut last = None;
        for attempt in 0..3 {
            match self.remove_once() {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => last = Some(error),
            }
            if attempt < 2 {
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        Err(last.unwrap_or_else(|| std::io::Error::other("private-store removal failed")))
    }
}

impl Drop for PrivateStore {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            eprintln!(
                "Agent Relay could not remove private Muse courier store {}: {error}",
                self.root.display()
            );
        }
    }
}

#[cfg(unix)]
pub(super) fn private_name(value: &str) -> std::io::Result<std::ffi::CString> {
    std::ffi::CString::new(value)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in directory name"))
}

#[cfg(unix)]
pub(super) fn open_private_dir(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut options = std::fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
    options.open(path)
}

#[cfg(unix)]
impl PendingPrivateDir {
    pub(super) fn finish(mut self, directory: std::fs::File) -> std::io::Result<CreatedPrivateDir> {
        self.armed = false;
        let parent = self
            .parent
            .take()
            .ok_or_else(|| std::io::Error::other("pending private directory lost its parent"))?;
        Ok(CreatedPrivateDir {
            parent,
            directory,
            name: self.name.clone(),
        })
    }

    pub(super) fn disarm(mut self) {
        self.armed = false;
    }
}

pub struct SystemCourier {
    pub(super) config: MuseConfig,
    pub(super) private_base: Option<PathBuf>,
    model: Option<String>,
    pub(super) in_flight: std::sync::Mutex<Vec<CourierProc>>,
}

impl SystemCourier {
    pub fn new(config: MuseConfig, model: Option<String>) -> Self {
        Self {
            config,
            private_base: None,
            model,
            in_flight: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The courier for an open Muse session: Muse runs on the target's own
    /// data home. Muse registers a session (which delivery waits for) only on
    /// its real data home; on an isolated one it never registers and every
    /// delivery times out. The courier's `AGENT_RELAY_MUSE_COURIER` marker
    /// keeps its session out of Relay's session listing.
    pub fn for_open_session(config: MuseConfig) -> Self {
        // The courier runs in the target's workspace while readiness is polled
        // from here, so a relative data home must resolve the same for both.
        let config = MuseConfig {
            data_dir: std::path::absolute(&config.data_dir).unwrap_or(config.data_dir),
        };
        Self::new(config, None)
    }

    /// Keep the courier's required session log in Relay-owned app data while
    /// linking only Muse's live registry to the target's store. Peer messaging
    /// requires session logging, but Desktop history must not ingest this
    /// implementation-only conversation.
    pub fn isolated(config: MuseConfig, model: Option<String>, private_base: PathBuf) -> Self {
        let config = MuseConfig {
            data_dir: std::path::absolute(&config.data_dir).unwrap_or(config.data_dir),
        };
        let private_base = std::path::absolute(&private_base).unwrap_or(private_base);
        Self {
            config,
            private_base: Some(private_base),
            model,
            in_flight: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Reap any couriers whose process has exited.
    #[cfg(unix)]
    fn reap_exited(in_flight: &mut Vec<CourierProc>) {
        use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
        use nix::unistd::Pid;
        in_flight.retain_mut(|courier| {
            // WNOHANG: non-blocking reap; keep the courier if still running.
            match waitpid(Pid::from_raw(courier.pid), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) | Err(_) => true,
                Ok(_) => {
                    if let Some(handle) = courier._drain.take() {
                        let _ = handle.join();
                    }
                    false
                }
            }
        });
    }

    /// Windows launches no courier (`launch`), so none is ever in flight.
    #[cfg(windows)]
    fn reap_exited(_in_flight: &mut Vec<CourierProc>) {}

    /// The courier session id Muse minted for `pid`: the registry record whose
    /// `process_generation_hint` names that pid.
    fn session_for_pid(&self, pid: i32) -> Option<String> {
        let entries = std::fs::read_dir(self.config.registry_dir()).ok()?;
        for entry in entries.flatten() {
            if entry.path().extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(data) = std::fs::read(entry.path()) {
                if let Some(record) = crate::relay::muse::decode_registry_record(&data) {
                    if record.pid == pid {
                        return Some(record.session_id);
                    }
                }
            }
        }
        None
    }

    /// The courier's one instruction. The message comes last, between
    /// marker lines, so nothing after it can be read as part of the body.
    pub(super) fn forwarding_prompt(target_session: &str, text: &str) -> String {
        format!(
            "Call the send_session_message tool exactly once, with target \
             {target_session} and a body that is exactly the text between the \
             line {BODY_START} and the line {BODY_END} below, without those two \
             lines and with nothing added or removed. Do not call any other \
             tool, do not load skills, and stop after that one call.\n\
             {BODY_START}\n{text}\n{BODY_END}"
        )
    }

    /// Arguments for Relay's one-shot courier. Session logging stays enabled:
    /// Muse requires it for `send_session_message`. [`Self::isolated`] keeps
    /// that log out of the user's normal Muse history instead.
    pub(super) fn launch_args(&self, target_session: &str, text: &str) -> Vec<String> {
        let mut args = vec![
            "--reasoning-effort".into(),
            "low".into(),
            "--trust-workspace".into(),
        ];
        if let Some(full_access) = crate::relay::harness::muse::courier_access(
            &self.config,
            &crate::relay::process::SystemProcesses::default(),
            crate::relay::peer::current_uid(),
            target_session,
        ) {
            args.extend(["--approval-mode".into(), "never".into()]);
            if full_access {
                args.push("--yolo".into());
            }
        }
        if let Some(model) = &self.model {
            args.extend(["--model".into(), model.clone()]);
        }
        args.extend(["--".into(), Self::forwarding_prompt(target_session, text)]);
        args
    }

    #[cfg(unix)]
    pub(super) fn build_courier_command(
        &self,
        launcher: &Path,
        path_var: Option<&std::ffi::OsStr>,
        workspace: &Path,
        target_session: &str,
        text: &str,
        private_store: Option<&PrivateStore>,
    ) -> Option<(std::process::Command, Option<InheritedDataHome>)> {
        let mut command = std::process::Command::new(launcher);
        command.env("PATH", crate::relay::muse::courier_path(launcher, path_var));
        // The isolated store retains the session log but links its registry
        // to the target store. A non-isolated courier keeps the legacy target
        // store behavior for direct callers and tests.
        let (inherited_data_home, data_home) = if let Some(store) = private_store {
            let inherited = store.inherited_data_home().ok()?;
            let path = inherited.path.clone();
            (Some(inherited), Some(path))
        } else {
            (None, self.config.data_home().map(Path::to_path_buf))
        };
        if let Some(data_home) = data_home {
            command.env("XDG_DATA_HOME", data_home);
        }
        command.current_dir(workspace);
        command.env("TERM", "xterm-256color");
        // The forwarding prompt runs on startup; no keystrokes are sent.
        command.args(self.launch_args(target_session, text));
        command.env(crate::relay::muse::COURIER_MARKER, "1");
        command.env_remove(crate::relay::harness::muse::SPAWN_MARKER);
        command.env_remove(crate::relay::harness::muse::SPAWN_ACCESS);
        command.env_remove("RELAY_ATTEST_SESSION_ID");
        command.env_remove("MUSE_TOOL_USE_ID");
        Some((command, inherited_data_home))
    }

    #[cfg(unix)]
    pub(super) fn wait_for_courier_ready(
        &self,
        pid: i32,
        master_file: std::fs::File,
        drain: std::thread::JoinHandle<()>,
        private_store: Option<PrivateStore>,
        screen: Arc<std::sync::Mutex<ScreenTail>>,
    ) -> Option<CourierProc> {
        // Readiness from the registry, not the screen.
        let deadline = Instant::now() + COURIER_READY;
        loop {
            if let Some(session_id) = self.session_for_pid(pid) {
                return Some(CourierProc {
                    pid,
                    _master: master_file,
                    _drain: Some(drain),
                    session_id_holder: session_id,
                    _private_store: private_store,
                });
            }
            if Instant::now() >= deadline {
                // What the courier was showing, as a category only: its screen
                // echoes the message, which never goes into the core log.
                let stuck_on = screen
                    .lock()
                    .map(|tail| tail.stuck_on())
                    .unwrap_or("an unreadable screen");
                crate::relay::diagnostics::write(format_args!(
                    "relay: Muse courier (pid {pid}) did not start a session within {}s, so a message to an open Muse session was not delivered; it was showing {stuck_on}",
                    COURIER_READY.as_secs(),
                ));
                let mut proc = CourierProc {
                    pid,
                    _master: master_file,
                    _drain: Some(drain),
                    session_id_holder: String::new(),
                    _private_store: private_store,
                };
                proc.reap();
                return None;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for SystemCourier {
    fn drop(&mut self) {
        let in_flight = self
            .in_flight
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        for mut courier in in_flight.drain(..) {
            courier.reap();
        }
    }
}

impl Courier for SystemCourier {
    fn release(&self, courier_session: &str) {
        let courier = {
            let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            let index = in_flight
                .iter()
                .position(|courier| courier.session_id_holder == courier_session);
            index.map(|index| in_flight.remove(index))
        };
        if let Some(mut courier) = courier {
            courier.reap();
        }
    }

    fn forward(&self, workspace: &Path, target_session: &str, text: &str) -> Forwarded {
        let key = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        Self::reap_exited(&mut in_flight);
        match self.launch(&key, target_session, text) {
            Some(courier) => {
                let courier_session = courier.session_id_holder.clone();
                in_flight.push(courier);
                Forwarded::Sent { courier_session }
            }
            None => Forwarded::Unavailable,
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn path_from_c_buffer(bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let end = bytes.iter().position(|byte| *byte == 0).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "private Muse courier path was not terminated",
        )
    })?;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..end])))
}
