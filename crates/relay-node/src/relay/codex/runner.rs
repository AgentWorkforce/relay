//! Running the Codex command line: `codex queue` to completion, and
//! `codex app-server proxy` as a byte stream. Behind `CodexRunner` so the
//! routes are tested with fakes and no test starts a Codex.

use crate::platform::process::Group;
use std::io::{self, ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How one command run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Exited {
        code: i32,
        stdout: String,
        stderr: String,
    },
    /// It did not finish in time and was stopped; what it did is unknown.
    TimedOut,
    /// The command started, but writing the complete input could not be confirmed.
    InputIncomplete,
    /// It could not be started.
    NotStarted(String),
}

/// The proxy's stdio as one stream.
pub trait ProxyStream: Send {
    /// Writes all of `bytes`, or fails with `TimedOut` once `deadline`
    /// passes with some unwritten (the proxy stopped reading).
    fn write_all(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<()>;
    /// The next bytes, empty at end of stream; a `TimedOut` error once
    /// `deadline` passes with nothing read.
    fn read(&mut self, deadline: Instant) -> io::Result<Vec<u8>>;
    /// Why the proxy ended its output, once it has: its exit status and
    /// the end of what it wrote to stderr (for example that no app-server
    /// control socket exists). `None` when this stream cannot say. It waits
    /// for the proxy to exit no later than `deadline`, though at least
    /// `PROXY_EXIT_GRACE`, so a proxy still exiting can read "still running".
    fn closed_reason(&mut self, _deadline: Instant) -> Option<String> {
        None
    }
}

/// How much of the proxy's stderr is kept: its end, where the error is.
const PROXY_STDERR_KEPT: usize = 4096;
/// How many characters of a stderr tail a reason carries.
const REASON_TAIL_CHARS: usize = 320;
/// How long a proxy that ended its output gets to exit and finish stderr,
/// at most: never past the caller's deadline beyond `PROXY_EXIT_GRACE`.
const PROXY_EXIT_WAIT: Duration = Duration::from_secs(1);
/// How long a closed proxy is waited for even at its caller's deadline:
/// one that closed its output is usually a moment from exiting.
const PROXY_EXIT_GRACE: Duration = Duration::from_millis(100);

/// The end of `stderr` as one redacted line, at most `REASON_TAIL_CHARS`
/// characters: whitespace and colour codes collapse, and a credential in
/// it is replaced before it is cut.
pub(crate) fn stderr_tail(stderr: &str) -> String {
    tail_redacted_by(stderr, crate::relay::harness::diagnostics::redact_uncapped)
}

fn tail_redacted_by(stderr: &str, redact: impl Fn(&str) -> String) -> String {
    let plain = strip_ansi(stderr);
    // Redacted as written, before its whitespace changes: a credential
    // taken from the environment matches only exactly. The whole text is
    // redacted before its end is kept: the capped `redact` keeps the start
    // and would drop the final error.
    let redacted = redact(&plain);
    let line = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = line.chars().count();
    line.chars()
        .skip(count.saturating_sub(REASON_TAIL_CHARS))
        .collect()
}

fn strip_ansi(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                // Parameters and intermediates, up to the final byte.
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        plain.push(c);
    }
    plain
}

/// A proxy's end in words: `exit status 1; stderr: Error: …`.
pub(crate) fn describe_proxy_exit(code: Option<i32>, stderr: &str) -> String {
    let status = match code {
        Some(code) => format!("exit status {code}"),
        None => "still running".to_string(),
    };
    let tail = stderr_tail(stderr);
    if tail.is_empty() {
        format!("{status}; stderr empty")
    } else {
        format!("{status}; stderr: {tail}")
    }
}

pub trait CodexRunner: Send + Sync {
    /// Runs `executable arguments` from the temporary directory with no
    /// input, stopping it at `timeout`.
    fn run(&self, executable: &Path, arguments: &[String], timeout: Duration) -> RunOutcome;
    /// Runs with Codex's file state rooted at `home` and its databases at
    /// `sqlite_home`. Fakes and older callers inherit `run`; the system
    /// runner binds both variables explicitly so an isolated queue cannot be
    /// confused with the desktop user's default queue.
    fn run_in_home(
        &self,
        executable: &Path,
        arguments: &[String],
        timeout: Duration,
        _home: &Path,
        _sqlite_home: &Path,
    ) -> RunOutcome {
        self.run(executable, arguments, timeout)
    }
    /// Starts `executable app-server proxy`; dropping the stream stops it.
    fn proxy(&self, executable: &Path) -> io::Result<Box<dyn ProxyStream>>;
    /// Starts the proxy against the exact Codex home that owns the thread.
    fn proxy_in_home(
        &self,
        executable: &Path,
        _home: &Path,
        _sqlite_home: &Path,
    ) -> io::Result<Box<dyn ProxyStream>> {
        self.proxy(executable)
    }
    /// [`Self::run_in_home`] for a spawn that chose its Codex login
    /// (`spawn::account`): what it starts never inherits a variable that
    /// would sign Codex in without that home's own login
    /// ([`LOGIN_OVERRIDES`]). Fakes inherit `run_in_home`.
    fn run_in_account(
        &self,
        executable: &Path,
        arguments: &[String],
        timeout: Duration,
        home: &Path,
        sqlite_home: &Path,
    ) -> RunOutcome {
        self.run_in_home(executable, arguments, timeout, home, sqlite_home)
    }
    /// [`Self::proxy_in_home`] without [`LOGIN_OVERRIDES`], as
    /// [`Self::run_in_account`].
    fn proxy_in_account(
        &self,
        executable: &Path,
        home: &Path,
        sqlite_home: &Path,
    ) -> io::Result<Box<dyn ProxyStream>> {
        self.proxy_in_home(executable, home, sqlite_home)
    }
}

/// What signs Codex in without its home's `auth.json`: an API key or
/// access token in the environment (the Codex CLI reads each of these).
pub const LOGIN_OVERRIDES: &[&str] = &["OPENAI_API_KEY", "CODEX_API_KEY", "CODEX_ACCESS_TOKEN"];

fn without_login_overrides(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if LOGIN_OVERRIDES
            .iter()
            .any(|key| name.eq_ignore_ascii_case(key))
        {
            command.env_remove(name);
        }
    }
}

/// The real command line.
pub struct SystemRunner;

/// Output a command may print before the rest is dropped; `codex queue`
/// prints a line or two.
const OUTPUT_LIMIT: u64 = 64 * 1024;

fn command(executable: &Path, arguments: &[String]) -> Command {
    let mut command = Command::new(executable);
    command
        .args(arguments)
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null());
    // The app server it may start is shared by every spawned Codex agent:
    // it never inherits the core's Cloud tokens, nor a launch credential
    // (`workspace::AGENT_SECRET_ENV`), in any spelling.
    crate::relay::workspace::remove_agent_secret_env(
        &mut command,
        std::env::vars_os().map(|(name, _)| name),
    );
    // Its own process group (a job object on Windows), so stopping it stops
    // whatever it started (an npm launcher's child would otherwise hold the
    // pipes).
    crate::platform::process::own_group(&mut command);
    command
}

/// The first `OUTPUT_LIMIT` bytes of `stream`, read to its end: the rest
/// is drained, never left to fill the pipe or break it under the writer.
fn read_limited(mut stream: impl Read) -> String {
    let mut bytes = Vec::new();
    let _ = stream.by_ref().take(OUTPUT_LIMIT).read_to_end(&mut bytes);
    let _ = io::copy(&mut stream, &mut io::sink());
    String::from_utf8_lossy(&bytes).into_owned()
}

fn collect(stream: Option<impl Read + Send + 'static>) -> Receiver<String> {
    let (sender, text) = mpsc::channel();
    std::thread::spawn(move || {
        let text = stream.map(read_limited).unwrap_or_default();
        let _ = sender.send(text);
    });
    text
}

/// The output of a command whose leader exited. A process it left behind
/// still holding the pipe is stopped; while it lives, the group id cannot
/// name another process (on Windows the job holds its members).
fn output(text: &Receiver<String>, group: &Group) -> String {
    if let Ok(text) = text.recv_timeout(Duration::from_secs(2)) {
        return text;
    }
    group.kill();
    text.recv_timeout(Duration::from_secs(2))
        .unwrap_or_default()
}

fn wait_until(child: &mut Child, deadline: Instant) -> Option<i32> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(-1)),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => return None,
        }
    }
}

/// The exit code of `child` once it exits, by `deadline` (`-1` when a
/// signal ended it). On Unix it is left unreaped: the zombie keeps its
/// process group id from naming another group until `stop` signals it.
#[cfg(unix)]
fn exited_by(child: &mut Child, deadline: Instant) -> Option<i32> {
    /// `si_code` of a child that exited (rather than was killed).
    const CLD_EXITED: libc::c_int = 1;
    let pid = child.id() as libc::id_t;
    loop {
        // SAFETY: an all-zero siginfo_t is valid; `waitid` fills it in.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waiting, without reaping, on a child this core started.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            // Already reaped, or not waitable: ask the child itself.
            return child
                .try_wait()
                .ok()
                .flatten()
                .map(|s| s.code().unwrap_or(-1));
        }
        // SAFETY: `waitid` filled a SIGCHLD siginfo_t (or left it zeroed).
        let (exited, code, status) = unsafe { (info.si_pid(), info.si_code, info.si_status()) };
        if exited != 0 {
            return Some(if code == CLD_EXITED { status } else { -1 });
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The exit code of `child` once it exits, by `deadline`. Windows stops
/// a job object, not a reusable group id, so reaping here is safe.
#[cfg(not(unix))]
fn exited_by(child: &mut Child, deadline: Instant) -> Option<i32> {
    wait_until(child, deadline)
}

/// Stops the process group and waits until its leader is really gone, so
/// whatever it was writing is either finished or never will be. Whatever
/// the leader started is killed too, even when the leader exits on the
/// first signal, so nothing it left behind keeps running or holds a pipe.
/// Windows has no polite stop, so there the first step already terminates.
fn stop(child: &mut Child, group: &Group) {
    group.terminate();
    let _ = wait_until(child, Instant::now() + Duration::from_secs(5));
    // Members left behind keep the group id reserved.
    group.kill();
    let _ = child.wait();
}

/// Writes all of `bytes` to a non-blocking descriptor by `deadline`.
#[cfg(unix)]
pub fn write_by<W: Write + AsRawFd>(
    target: &mut W,
    bytes: &[u8],
    deadline: Instant,
) -> io::Result<()> {
    let fd = target.as_raw_fd();
    // SAFETY: reading and setting the status flags of a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let mut written = 0;
    while written < bytes.len() {
        match target.write(&bytes[written..]) {
            Ok(0) => return Err(io::Error::new(ErrorKind::WriteZero, "proxy input closed")),
            Ok(count) => written += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "the proxy stopped reading",
                    ));
                }
                let mut ready = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
                // SAFETY: one pollfd for a descriptor we own.
                if unsafe { libc::poll(&mut ready, 1, millis) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// A writer with deadlines for Windows (`platform::pipe`).
#[cfg(windows)]
pub use crate::platform::pipe::DeadlineWriter;

/// The proxy's input as this platform writes it with a deadline.
#[cfg(unix)]
type ProxyInput = ChildStdin;
#[cfg(windows)]
type ProxyInput = DeadlineWriter;

#[cfg(unix)]
fn proxy_input(stdin: ChildStdin) -> ProxyInput {
    stdin
}

#[cfg(windows)]
fn proxy_input(stdin: ChildStdin) -> ProxyInput {
    DeadlineWriter::new(stdin)
}

#[cfg(unix)]
fn write_input(input: &mut ProxyInput, bytes: &[u8], deadline: Instant) -> io::Result<()> {
    write_by(input, bytes, deadline)
}

#[cfg(windows)]
fn write_input(input: &mut ProxyInput, bytes: &[u8], deadline: Instant) -> io::Result<()> {
    input.write_all(bytes, deadline)
}

impl CodexRunner for SystemRunner {
    fn run(&self, executable: &Path, arguments: &[String], timeout: Duration) -> RunOutcome {
        self.run_command(command(executable, arguments), timeout, None)
    }

    fn run_in_home(
        &self,
        executable: &Path,
        arguments: &[String],
        timeout: Duration,
        home: &Path,
        sqlite_home: &Path,
    ) -> RunOutcome {
        let mut command = command(executable, arguments);
        command
            .env("CODEX_HOME", home)
            .env("CODEX_SQLITE_HOME", sqlite_home);
        // The daemon this may start outlives the core (on Linux, a
        // systemd-run scope does the same).
        crate::platform::process::leave_job(&mut command);
        self.run_command(command, timeout, None)
    }

    fn proxy(&self, executable: &Path) -> io::Result<Box<dyn ProxyStream>> {
        self.proxy_command(command(executable, &["app-server".into(), "proxy".into()]))
    }

    fn proxy_in_home(
        &self,
        executable: &Path,
        home: &Path,
        sqlite_home: &Path,
    ) -> io::Result<Box<dyn ProxyStream>> {
        let mut command = command(executable, &["app-server".into(), "proxy".into()]);
        command
            .env("CODEX_HOME", home)
            .env("CODEX_SQLITE_HOME", sqlite_home);
        self.proxy_command(command)
    }

    fn run_in_account(
        &self,
        executable: &Path,
        arguments: &[String],
        timeout: Duration,
        home: &Path,
        sqlite_home: &Path,
    ) -> RunOutcome {
        let mut command = command(executable, arguments);
        command
            .env("CODEX_HOME", home)
            .env("CODEX_SQLITE_HOME", sqlite_home);
        without_login_overrides(&mut command);
        crate::platform::process::leave_job(&mut command);
        self.run_command(command, timeout, None)
    }

    fn proxy_in_account(
        &self,
        executable: &Path,
        home: &Path,
        sqlite_home: &Path,
    ) -> io::Result<Box<dyn ProxyStream>> {
        let mut command = command(executable, &["app-server".into(), "proxy".into()]);
        command
            .env("CODEX_HOME", home)
            .env("CODEX_SQLITE_HOME", sqlite_home);
        without_login_overrides(&mut command);
        self.proxy_command(command)
    }
}

impl SystemRunner {
    /// [`CodexRunner::run`] with `env` added to the inherited environment.
    pub(crate) fn run_with_env(
        &self,
        executable: &Path,
        arguments: &[String],
        timeout: Duration,
        env: &[(&str, PathBuf)],
    ) -> RunOutcome {
        let mut command = command(executable, arguments);
        command.envs(env.iter().map(|(key, value)| (*key, value)));
        self.run_command(command, timeout, None)
    }

    pub(super) fn run_t3_thread(
        &self,
        executable: &Path,
        arguments: &[String],
        timeout: Duration,
        input: &str,
    ) -> RunOutcome {
        let mut command = command(executable, arguments);
        command
            .env("ELECTRON_RUN_AS_NODE", "1")
            .stdin(Stdio::piped());
        self.run_command(command, timeout, Some(input))
    }

    fn run_command(
        &self,
        mut command: Command,
        timeout: Duration,
        input: Option<&str>,
    ) -> RunOutcome {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            // A job the core runs in that forbids leaving it (not the
            // app's own) refuses with access denied: start inside it then.
            #[cfg(windows)]
            Err(error) if error.raw_os_error() == Some(5) => {
                match crate::platform::process::own_group(&mut command).spawn() {
                    Ok(child) => child,
                    Err(error) => return RunOutcome::NotStarted(error.to_string()),
                }
            }
            Err(error) => return RunOutcome::NotStarted(error.to_string()),
        };
        let group = Group::of(&child);
        let input_written = input.map(|input| {
            let (sender, receiver) = mpsc::channel();
            if let Some(mut stdin) = child.stdin.take() {
                let input = input.as_bytes().to_owned();
                std::thread::spawn(move || {
                    let written = stdin.write_all(&input).is_ok();
                    drop(stdin);
                    let _ = sender.send(written);
                });
            }
            receiver
        });
        let stdout = collect(child.stdout.take());
        let stderr = collect(child.stderr.take());
        let Some(code) = wait_until(&mut child, Instant::now() + timeout) else {
            stop(&mut child, &group);
            return RunOutcome::TimedOut;
        };
        if input_written
            .is_some_and(|result| result.recv_timeout(Duration::from_secs(2)) != Ok(true))
        {
            group.kill();
            return RunOutcome::InputIncomplete;
        }
        RunOutcome::Exited {
            code,
            stdout: output(&stdout, &group),
            stderr: output(&stderr, &group),
        }
    }

    fn proxy_command(&self, mut command: Command) -> io::Result<Box<dyn ProxyStream>> {
        // Its stderr is kept (its end only) so a proxy that exits says why:
        // no control socket, no daemon, a Codex that cannot run.
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let group = Group::of(&child);
        let input = child.stdin.take().map(proxy_input);
        let output = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("no proxy output"))?;
        let stderr = child.stderr.take().map(StderrTail::new);
        Ok(Box::new(ChildProxy {
            child,
            group,
            input,
            output: ChannelReader::new(output),
            stderr,
            reason: None,
        }))
    }
}

/// A reader with deadlines: a thread reads the source and hands chunks
/// over a channel, so a partial frame can never block the caller.
pub struct ChannelReader {
    chunks: Receiver<Vec<u8>>,
}

impl ChannelReader {
    pub fn new(mut source: impl Read + Send + 'static) -> ChannelReader {
        let (sender, chunks) = mpsc::channel();
        std::thread::spawn(move || {
            let mut chunk = vec![0u8; 65_536];
            loop {
                match source.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        if sender.send(chunk[..count].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        });
        ChannelReader { chunks }
    }

    pub fn read(&mut self, deadline: Instant) -> io::Result<Vec<u8>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match self.chunks.recv_timeout(remaining) {
            Ok(chunk) => Ok(chunk),
            Err(RecvTimeoutError::Timeout) => {
                Err(io::Error::new(ErrorKind::TimedOut, "no answer in time"))
            }
            Err(RecvTimeoutError::Disconnected) => Ok(Vec::new()),
        }
    }
}

/// The end of a stream, drained by a thread so the writer never blocks
/// on a full pipe; only the last `PROXY_STDERR_KEPT` bytes are kept.
struct StderrTail {
    kept: Arc<Mutex<Kept>>,
    done: Receiver<()>,
    finished: bool,
}

/// The bytes kept, and whether older ones were dropped to keep them.
#[derive(Default)]
struct Kept {
    bytes: Vec<u8>,
    cut: bool,
}

impl StderrTail {
    fn new(mut source: impl Read + Send + 'static) -> StderrTail {
        let kept = Arc::new(Mutex::new(Kept::default()));
        let (sender, done) = mpsc::channel();
        let shared = kept.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match source.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(count) => {
                        let mut kept = shared.lock().unwrap_or_else(|e| e.into_inner());
                        kept.bytes.extend_from_slice(&chunk[..count]);
                        let over = kept.bytes.len().saturating_sub(PROXY_STDERR_KEPT);
                        if over > 0 {
                            kept.bytes.drain(..over);
                            kept.cut = true;
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = sender.send(());
        });
        StderrTail {
            kept,
            done,
            finished: false,
        }
    }

    /// What was kept, once the stream ended or `deadline` passed. A cut
    /// first line is left out rather than leak the end of a credential
    /// whose start (`Bearer`, `api_key=`) was dropped, as `launch_failure`
    /// does.
    fn text(&mut self, deadline: Instant) -> String {
        if !self.finished {
            let remaining = deadline.saturating_duration_since(Instant::now());
            self.finished = self.done.recv_timeout(remaining).is_ok();
        }
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        let bytes = if kept.cut {
            kept.bytes
                .splitn(2, |byte| *byte == b'\n')
                .nth(1)
                .unwrap_or(&[])
        } else {
            &kept.bytes
        };
        String::from_utf8_lossy(bytes).into_owned()
    }
}

struct ChildProxy {
    child: Child,
    group: Group,
    input: Option<ProxyInput>,
    output: ChannelReader,
    stderr: Option<StderrTail>,
    /// The reason once read: a closed proxy is asked once.
    reason: Option<String>,
}

impl ProxyStream for ChildProxy {
    fn write_all(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<()> {
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| io::Error::new(ErrorKind::BrokenPipe, "proxy input closed"))?;
        write_input(input, bytes, deadline)
    }

    fn read(&mut self, deadline: Instant) -> io::Result<Vec<u8>> {
        self.output.read(deadline)
    }

    fn closed_reason(&mut self, deadline: Instant) -> Option<String> {
        if let Some(reason) = &self.reason {
            return Some(reason.clone());
        }
        let now = Instant::now();
        let deadline = deadline
            .max(now + PROXY_EXIT_GRACE)
            .min(now + PROXY_EXIT_WAIT);
        let code = exited_by(&mut self.child, deadline);
        let stderr = self
            .stderr
            .as_mut()
            .map(|tail| tail.text(deadline))
            .unwrap_or_default();
        let reason = describe_proxy_exit(code, &stderr);
        self.reason = Some(reason.clone());
        Some(reason)
    }
}

impl Drop for ChildProxy {
    fn drop(&mut self) {
        self.input = None;
        stop(&mut self.child, &self.group);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// A runner that records what it was asked to run and answers from a
    /// script; it never starts a process.
    #[derive(Default)]
    pub struct FakeRunner {
        pub runs: Mutex<Vec<(PathBuf, Vec<String>, Duration)>>,
        pub run_homes: Mutex<Vec<PathBuf>>,
        pub run_sqlite_homes: Mutex<Vec<PathBuf>>,
        pub outcomes: Mutex<VecDeque<RunOutcome>>,
        pub proxies: Mutex<Vec<PathBuf>>,
        pub proxy_homes: Mutex<Vec<PathBuf>>,
        pub proxy_sqlite_homes: Mutex<Vec<PathBuf>>,
        pub streams: Mutex<VecDeque<Box<dyn ProxyStream>>>,
        /// The homes of runs and proxies started for a chosen login
        /// (`run_in_account`, `proxy_in_account`), which drop the login
        /// overrides.
        pub account_homes: Mutex<Vec<PathBuf>>,
    }

    impl FakeRunner {
        pub fn answering(outcomes: impl IntoIterator<Item = RunOutcome>) -> FakeRunner {
            FakeRunner {
                outcomes: Mutex::new(outcomes.into_iter().collect()),
                ..FakeRunner::default()
            }
        }
    }

    impl CodexRunner for FakeRunner {
        fn run(&self, executable: &Path, arguments: &[String], timeout: Duration) -> RunOutcome {
            self.runs
                .lock()
                .unwrap()
                .push((executable.to_path_buf(), arguments.to_vec(), timeout));
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(RunOutcome::NotStarted("no scripted outcome".into()))
        }

        fn run_in_home(
            &self,
            executable: &Path,
            arguments: &[String],
            timeout: Duration,
            home: &Path,
            sqlite_home: &Path,
        ) -> RunOutcome {
            self.run_homes.lock().unwrap().push(home.to_path_buf());
            self.run_sqlite_homes
                .lock()
                .unwrap()
                .push(sqlite_home.to_path_buf());
            self.run(executable, arguments, timeout)
        }

        fn proxy(&self, executable: &Path) -> io::Result<Box<dyn ProxyStream>> {
            self.proxies.lock().unwrap().push(executable.to_path_buf());
            self.streams
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "no proxy"))
        }

        fn proxy_in_home(
            &self,
            executable: &Path,
            home: &Path,
            sqlite_home: &Path,
        ) -> io::Result<Box<dyn ProxyStream>> {
            self.proxy_homes.lock().unwrap().push(home.to_path_buf());
            self.proxy_sqlite_homes
                .lock()
                .unwrap()
                .push(sqlite_home.to_path_buf());
            self.proxy(executable)
        }

        fn run_in_account(
            &self,
            executable: &Path,
            arguments: &[String],
            timeout: Duration,
            home: &Path,
            sqlite_home: &Path,
        ) -> RunOutcome {
            self.account_homes.lock().unwrap().push(home.to_path_buf());
            self.run_in_home(executable, arguments, timeout, home, sqlite_home)
        }

        fn proxy_in_account(
            &self,
            executable: &Path,
            home: &Path,
            sqlite_home: &Path,
        ) -> io::Result<Box<dyn ProxyStream>> {
            self.account_homes.lock().unwrap().push(home.to_path_buf());
            self.proxy_in_home(executable, home, sqlite_home)
        }
    }

    /// linuyc (#2567): with no app-server daemon, `codex app-server proxy`
    /// prints why on stderr and exits 1. The closed proxy carries that.
    #[cfg(unix)]
    #[test]
    fn a_proxy_that_exits_says_why_with_its_status_and_stderr() {
        let mut command = command(
            Path::new("/bin/sh"),
            &[
                "-c".into(),
                "printf 'Error: failed to connect to socket at /h/.codex/app-server-control/app-server-control.sock\\n\\nCaused by:\\n    No such file or directory (os error 2)\\n' >&2; exit 1".into(),
            ],
        );
        command.stdin(Stdio::null());
        let mut stream = SystemRunner.proxy_command(command).unwrap();
        let error = crate::relay::codex::app_server::try_loaded_threads(
            stream.as_mut(),
            Duration::from_secs(5),
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.starts_with("Codex app-server closed the proxy (proxy exit status 1; stderr: Error: failed to connect to socket at"),
            "{message}"
        );
        assert!(
            message.ends_with("Caused by: No such file or directory (os error 2))"),
            "{message}"
        );
        // Asked again, the same answer at once.
        assert_eq!(
            stream.closed_reason(Instant::now()).as_deref(),
            Some(
                message
                    .strip_prefix("Codex app-server closed the proxy (proxy ")
                    .unwrap()
                    .strip_suffix(')')
                    .unwrap()
            )
        );
    }

    #[test]
    fn a_proxy_exit_is_one_short_redacted_line() {
        assert_eq!(
            describe_proxy_exit(Some(1), ""),
            "exit status 1; stderr empty"
        );
        assert_eq!(
            describe_proxy_exit(None, "\u{1b}[31mERROR\u{1b}[0m  no\n daemon\n"),
            "still running; stderr: ERROR no daemon"
        );
        let long = format!("{}THE END", "x ".repeat(1000));
        let tail = stderr_tail(&long);
        assert!(tail.ends_with("THE END"));
        assert_eq!(tail.chars().count(), REASON_TAIL_CHARS);
        assert!(
            !stderr_tail("Authorization: Bearer sk-live-abcdefghijklmnop")
                .contains("sk-live-abcdefghijklmnop")
        );
    }

    // Greptile and CodeRabbit on #2569: once older bytes are dropped, the
    // cut first line is left out, so a credential whose start was dropped
    // cannot reach the reason.
    #[test]
    fn a_cut_stderr_tail_leaves_out_its_partial_first_line() {
        let mut stderr = b"password=0123456789abcdef0123456789abcdef\n".to_vec();
        stderr.extend(std::iter::repeat_n(b' ', PROXY_STDERR_KEPT - 32));
        stderr.extend(b"\nError: no control socket\n");
        let mut tail = StderrTail::new(io::Cursor::new(stderr));
        let text = tail.text(Instant::now() + Duration::from_secs(5));
        assert!(!text.contains("abcdef"), "{text:?}");
        assert_eq!(stderr_tail(&text), "Error: no control socket");
        // One not cut keeps its first line.
        let mut whole = StderrTail::new(io::Cursor::new(b"first\nsecond\n".to_vec()));
        assert_eq!(
            whole.text(Instant::now() + Duration::from_secs(5)),
            "first\nsecond\n"
        );
    }

    // CodeRabbit on #2569: a credential from the environment matches only
    // as written, so it is redacted before whitespace collapses.
    #[test]
    fn a_stderr_tail_is_redacted_before_its_whitespace_collapses() {
        let exact = |text: &str| text.replace("violet  meadow\nfield", "[redacted]");
        assert_eq!(
            tail_redacted_by("ERROR: violet  meadow\nfield rejected", exact),
            "ERROR: [redacted] rejected"
        );
    }

    // CodeRabbit on #2569: a proxy that closed its output but has not
    // exited is waited for no later than the caller's deadline (plus a
    // short grace), not a fresh second.
    #[cfg(unix)]
    #[test]
    fn a_closed_proxy_reason_keeps_to_its_deadline() {
        let mut command = command(
            Path::new("/bin/sh"),
            &["-c".into(), "exec 1>&- 2>&-; sleep 5".into()],
        );
        command.stdin(Stdio::null());
        let mut stream = SystemRunner.proxy_command(command).unwrap();
        let start = Instant::now();
        assert_eq!(
            stream.closed_reason(start).as_deref(),
            Some("still running; stderr empty")
        );
        assert!(
            start.elapsed() < Duration::from_millis(700),
            "{:?}",
            start.elapsed()
        );
    }

    // CodeRabbit on #2569: the reason does not reap the proxy, so its
    // process group id stays reserved until the proxy is stopped.
    #[cfg(unix)]
    #[test]
    fn a_closed_proxy_reason_leaves_the_proxy_unreaped() {
        let mut command = command(Path::new("/bin/sh"), &["-c".into(), "exit 3".into()]);
        command.stdin(Stdio::null());
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let group = Group::of(&child);
        let output = ChannelReader::new(child.stdout.take().unwrap());
        let stderr = child.stderr.take().map(StderrTail::new);
        let pid = child.id() as i32;
        let mut proxy = ChildProxy {
            child,
            group,
            input: None,
            output,
            stderr,
            reason: None,
        };
        assert_eq!(
            proxy
                .closed_reason(Instant::now() + Duration::from_secs(5))
                .as_deref(),
            Some("exit status 3; stderr empty")
        );
        // SAFETY: signal 0 only asks whether the process still exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the zombie was reaped");
        drop(proxy);
        // SAFETY: as above.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "stop reaps it");
    }

    #[cfg(unix)]
    #[test]
    fn system_runs_the_codex_command_in_the_requested_home() {
        let home = tempfile::tempdir().unwrap();
        let sqlite_home = tempfile::tempdir().unwrap();
        let arguments = vec![
            "-c".into(),
            "printf '%s|%s' \"$CODEX_HOME\" \"$CODEX_SQLITE_HOME\"".into(),
        ];
        let outcome = SystemRunner.run_in_home(
            Path::new("/bin/sh"),
            &arguments,
            Duration::from_secs(2),
            home.path(),
            sqlite_home.path(),
        );
        assert_eq!(
            outcome,
            RunOutcome::Exited {
                code: 0,
                stdout: format!(
                    "{}|{}",
                    home.path().to_string_lossy(),
                    sqlite_home.path().to_string_lossy()
                ),
                stderr: String::new(),
            }
        );
    }

    #[cfg(windows)]
    #[test]
    fn system_runs_a_command_to_its_exit_code() {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let cmd = Path::new(&root).join(r"System32\cmd.exe");
        let outcome = SystemRunner.run(
            &cmd,
            &["/D".into(), "/C".into(), "exit 3".into()],
            Duration::from_secs(10),
        );
        assert!(
            matches!(outcome, RunOutcome::Exited { code: 3, .. }),
            "{outcome:?}"
        );
    }

    const ECHO_CHILD: &str = "relay::codex::runner::tests::t3_runner_echo_child";
    // A nonmatching skip filter is accepted by libtest and marks only the
    // parent-spawned fixture. Ordinary exact/nocapture runs must not read stdin.
    const ECHO_CHILD_MARKER: &str = "--skip=relay-t3-echo-child-only";
    const ECHO_START: &str = "\0relay-t3-echo-start\0";
    const ECHO_END: &str = "\0relay-t3-echo-end\0";

    #[test]
    fn t3_runner_echo_child() {
        let args: Vec<_> = std::env::args().collect();
        if !["--exact", "--nocapture", ECHO_CHILD, ECHO_CHILD_MARKER]
            .iter()
            .all(|required| args.iter().any(|arg| arg == required))
        {
            return;
        }
        // A native fixture, not a shell/PowerShell startup measurement.
        // Framing separates exact echoed bytes from libtest's own output.
        let mut input = Vec::new();
        io::stdin().read_to_end(&mut input).unwrap();
        let mut output = io::stdout().lock();
        output.write_all(ECHO_START.as_bytes()).unwrap();
        output.write_all(&input).unwrap();
        output.write_all(ECHO_END.as_bytes()).unwrap();
        output.flush().unwrap();
    }

    #[test]
    fn t3_runner_writes_the_entire_message_and_closes_stdin() {
        let program = std::env::current_exe().unwrap();
        let args = [
            "--exact",
            ECHO_CHILD,
            "--nocapture",
            "--test-threads=1",
            ECHO_CHILD_MARKER,
        ]
        .map(String::from);
        let message = "relay message\nsecond line\n".repeat(500);
        let outcome =
            SystemRunner.run_t3_thread(&program, &args, Duration::from_secs(15), &message);
        let RunOutcome::Exited {
            code,
            stdout,
            stderr,
        } = outcome
        else {
            panic!("native echo child did not complete: {outcome:?}");
        };
        assert_eq!(code, 0, "{stderr}");
        assert!(stderr.is_empty(), "{stderr}");
        assert_eq!(stdout.matches(ECHO_START).count(), 1);
        assert_eq!(stdout.matches(ECHO_END).count(), 1);
        let echoed = stdout
            .split_once(ECHO_START)
            .unwrap()
            .1
            .split_once(ECHO_END)
            .unwrap()
            .0;
        assert_eq!(echoed, message);
    }

    /// Two connected byte streams: a Unix socket pair, or a loopback TCP
    /// connection on Windows.
    #[cfg(unix)]
    fn pair() -> (
        std::os::unix::net::UnixStream,
        std::os::unix::net::UnixStream,
    ) {
        std::os::unix::net::UnixStream::pair().unwrap()
    }

    #[cfg(windows)]
    fn pair() -> (std::net::TcpStream, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let writer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (reader, _) = listener.accept().unwrap();
        (writer, reader)
    }

    // test_incomplete_loaded_thread_response_obeys_deadline.
    #[test]
    fn a_partial_answer_obeys_the_deadline() {
        let (mut writer, reader) = pair();
        writer
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n\x81\x7e\x00",
            )
            .unwrap();
        let mut reader = ChannelReader::new(reader);
        let started = Instant::now();
        let first = reader.read(started + Duration::from_millis(500)).unwrap();
        assert!(first.ends_with(b"\x81\x7e\x00"));
        let error = reader
            .read(Instant::now() + Duration::from_millis(50))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_millis(900));
        drop(writer);
        assert_eq!(
            reader
                .read(Instant::now() + Duration::from_secs(2))
                .unwrap(),
            b""
        );
    }

    // Review: output past the limit is drained, not cut off under the writer.
    #[test]
    fn output_past_the_limit_is_drained() {
        struct Counted(usize, std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Read for Counted {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let count = buffer.len().min(self.0);
                buffer[..count].fill(b'x');
                self.0 -= count;
                self.1.fetch_add(count, std::sync::atomic::Ordering::SeqCst);
                Ok(count)
            }
        }
        let read = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let text = read_limited(Counted(200_000, read.clone()));
        assert_eq!(text.len(), OUTPUT_LIMIT as usize);
        assert_eq!(read.load(std::sync::atomic::Ordering::SeqCst), 200_000);
    }

    // Review: a write to a proxy that stopped reading ends at the deadline.
    #[cfg(windows)]
    #[test]
    fn a_write_the_reader_never_takes_ends_at_the_deadline() {
        // A proxy that never takes its input: loopback buffers vary by
        // machine (one took 64 MB at once), so the block is explicit.
        struct Stuck(std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
        impl Write for Stuck {
            fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
                let (released, changed) = &*self.0;
                let mut released = released.lock().unwrap();
                while !*released {
                    released = changed.wait(released).unwrap();
                }
                Ok(buffer.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let gate = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let mut writer = DeadlineWriter::new(Stuck(gate.clone()));
        let started = Instant::now();
        let error = writer
            .write_all(&[0u8; 16], started + Duration::from_millis(100))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
        // Releasing the proxy lets the writer thread finish and exit.
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        drop(writer);
        // A reader that takes everything lets the write finish.
        let (writer, mut reader) = pair();
        let mut writer = DeadlineWriter::new(writer);
        let drain = std::thread::spawn(move || {
            let mut all = Vec::new();
            reader.read_to_end(&mut all).unwrap();
            all.len()
        });
        writer
            .write_all(
                &vec![1u8; 1 << 20],
                Instant::now() + Duration::from_secs(10),
            )
            .unwrap();
        drop(writer);
        assert_eq!(drain.join().unwrap(), 1 << 20);
    }

    // Review: a write to a proxy that stopped reading ends at the deadline.
    #[cfg(unix)]
    #[test]
    fn a_write_the_reader_never_takes_ends_at_the_deadline() {
        let (mut writer, reader) = pair();
        let started = Instant::now();
        let error = write_by(
            &mut writer,
            &vec![0u8; 8 << 20],
            started + Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(reader);
        // A reader that takes everything lets the write finish.
        let (mut writer, mut reader) = pair();
        let drain = std::thread::spawn(move || {
            let mut all = Vec::new();
            reader.read_to_end(&mut all).unwrap();
            all.len()
        });
        write_by(
            &mut writer,
            &vec![1u8; 1 << 20],
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap();
        drop(writer);
        assert_eq!(drain.join().unwrap(), 1 << 20);
    }
}
