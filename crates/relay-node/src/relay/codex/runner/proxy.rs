//! Proxy stream implementation and stderr tail redaction for `codex app-server proxy`.

use super::{exited_by, stop, write_input, Group, ProxyInput, ProxyStream};
use std::io::{self, ErrorKind, Read};
use std::process::Child;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How much of the proxy's stderr is kept: its end, where the error is.
pub(super) const PROXY_STDERR_KEPT: usize = 4096;
/// How many characters of a stderr tail a reason carries.
pub(super) const REASON_TAIL_CHARS: usize = 320;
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

pub(super) fn tail_redacted_by(stderr: &str, redact: impl Fn(&str) -> String) -> String {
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
pub(super) struct StderrTail {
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
    pub(super) fn new(mut source: impl Read + Send + 'static) -> StderrTail {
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
    pub(super) fn text(&mut self, deadline: Instant) -> String {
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

pub(super) struct ChildProxy {
    pub(super) child: Child,
    pub(super) group: Group,
    pub(super) input: Option<ProxyInput>,
    pub(super) output: ChannelReader,
    pub(super) stderr: Option<StderrTail>,
    /// The reason once read: a closed proxy is asked once.
    pub(super) reason: Option<String>,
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
