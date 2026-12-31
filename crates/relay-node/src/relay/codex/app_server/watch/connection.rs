//! The watcher's proxy connection loop and reconnect backoff.

use super::super::Client;
use super::{current_target, Shared, Target, Watch};
use crate::relay::codex::runner::{CodexRunner, ProxyStream};
use serde_json::Value;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::time::{Duration, Instant};

/// How long the handshake and the first listing may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long one read waits before the loop checks its retries and target.
const READ_SLICE: Duration = Duration::from_millis(250);
/// The waits before reconnecting after the proxy failed, longest last.
const RECONNECT: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];

pub(super) fn run(shared: &Shared, runner: &dyn CodexRunner, trusted: &dyn Fn(&Path) -> bool) {
    let mut failures = 0usize;
    loop {
        let outcome = connect(shared, runner, trusted, &mut failures);
        *shared.watch.lock().unwrap_or_else(|e| e.into_inner()) = None;
        shared
            .answers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .disconnect();
        shared.changed.notify_all();
        let retarget = matches!(&outcome, Err(error) if error.kind() == ErrorKind::Interrupted);
        if let Err(error) = outcome {
            if failures == 0 && !retarget {
                crate::relay::diagnostics::write(format_args!(
                    "codex command watch disconnected: {:?}",
                    error.kind()
                ));
            }
        }
        if retarget {
            failures = 0;
            continue;
        }
        std::thread::sleep(RECONNECT[failures.min(RECONNECT.len() - 1)]);
        failures += 1;
    }
}

/// Launches the proxy for the current target and watches over it. A target
/// whose executable is no longer a trusted Codex is cleared, not launched:
/// discovery sets it again once a trusted app-server is found.
pub(super) fn connect(
    shared: &Shared,
    runner: &dyn CodexRunner,
    trusted: &dyn Fn(&Path) -> bool,
    failures: &mut usize,
) -> io::Result<()> {
    let Some(target) = current_target(shared) else {
        return Err(io::Error::new(ErrorKind::NotFound, "no Codex to ask"));
    };
    if !trusted(&target.executable) {
        let mut current = shared.target.lock().unwrap_or_else(|e| e.into_inner());
        if current.as_ref() == Some(&target) {
            *current = None;
        }
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "the shared app-server's Codex is no longer trusted",
        ));
    }
    runner
        .proxy_in_home(&target.executable, &target.home, &target.sqlite_home)
        .and_then(|mut stream| watch_until_closed(shared, stream.as_mut(), &target, failures))
}

/// Watches over one proxy connection until it fails, or until the target
/// changes (`Interrupted`, so the caller reconnects at once).
fn watch_until_closed(
    shared: &Shared,
    stream: &mut dyn ProxyStream,
    target: &Target,
    failures: &mut usize,
) -> io::Result<()> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut client = Client::open(stream, deadline)?;
    let loaded: Vec<String> = client.loaded(deadline)?.into_iter().collect();
    let mut watch = Watch::new();
    for request in watch.on_loaded(&loaded) {
        client.send(&request, deadline)?;
    }
    *shared.watch.lock().unwrap_or_else(|e| e.into_inner()) = Some(watch);
    *failures = 0;
    crate::relay::diagnostics::write(format_args!(
        "codex command watch connected: {} loaded chats",
        loaded.len()
    ));
    loop {
        if current_target(shared).as_ref() != Some(target) {
            return Err(io::Error::new(
                ErrorKind::Interrupted,
                "the shared app-server changed",
            ));
        }
        match client.read(Instant::now() + READ_SLICE) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::TimedOut => {}
            Err(error) => return Err(error),
        }
        let messages: Vec<Value> = client
            .responses
            .drain(..)
            .chain(client.notifications.drain(..))
            .collect();
        {
            let mut answers = shared.answers.lock().unwrap_or_else(|e| e.into_inner());
            for message in &messages {
                answers.observe(message);
            }
        }
        // Server requests (approvals) are never this watcher's to answer.
        client.requests.clear();
        let now = Instant::now();
        let outgoing = {
            let mut guard = shared.watch.lock().unwrap_or_else(|e| e.into_inner());
            let Some(watch) = guard.as_mut() else {
                return Err(io::Error::other("the watch was reset"));
            };
            let mut outgoing: Vec<Value> = messages
                .iter()
                .flat_map(|message| watch.on_message(message, now))
                .collect();
            outgoing.extend(watch.due(now));
            outgoing
        };
        if !messages.is_empty() {
            shared.changed.notify_all();
        }
        let send_by = Instant::now() + Duration::from_secs(5);
        for request in outgoing {
            client.send(&request, send_by)?;
        }
    }
}
