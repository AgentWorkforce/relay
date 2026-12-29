//! `agent-relay-node observe`: this computer's sessions and what each is
//! doing, as JSON lines, for tools in any language.
//!
//! It holds the logic every such tool would otherwise repeat: which core to
//! read from, starting an observer (`relay::observer`) when none will do,
//! waiting out a first discovery pass, reconnecting, and moving to the core
//! that owns messaging once one runs. The protocol is in
//! <https://github.com/AgentWorkforce/relay/blob/53e9e38122da6e99bdbd7f8c9147a7d806079581/crates/relay-node/docs/observe.md>.
//!
//! It never starts, stops or changes a core that owns messaging.

use crate::relay::contract::connection::HelloResult;
use crate::relay::contract::method;
use crate::relay::daemon::SafeError;
use crate::relay::observer;
use crate::relay::paths::{self, CorePaths};
use crate::relay::peer::current_uid;
use crate::relay::protocol::{BRIDGE_VERSION, MAX_FRAME_BYTES, MAX_REPLY_BYTES};
use crate::relay::transport::CoreStream;
use anyhow::Result;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// Which core `observe` may read from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum CoreChoice {
    /// The running core when it reports session states, else the shared
    /// observer, started when needed.
    #[default]
    Auto,
    /// Only a core that is already running.
    Existing,
    /// An observer of this command's own, which stops with it.
    Private,
}

/// What a core must answer to be read from.
const NEEDS: [&str; 2] = [method::SessionsList::NAME, method::SessionsNavigation::NAME];
/// Connecting and `hello`.
const GREET_WITHIN: Duration = Duration::from_secs(5);
/// A started observer gets this long to answer.
const START_WITHIN: Duration = Duration::from_secs(20);
/// A core whose connection was lost is usually restarting (an update, or
/// the app taking over from `relay init`): it gets this long to come back
/// before an observer is started.
const RESTART_GRACE: Duration = Duration::from_secs(5);
/// How often `auto` looks for a core to move to, from an observer.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// And at most how rarely, when the core there is one it cannot use.
const LOOK_RARELY: Duration = Duration::from_secs(60);
/// The list is re-read on change; this notices a core that stopped answering.
const REREAD_EVERY: Duration = Duration::from_secs(30);
const ANSWER_WITHIN: Duration = Duration::from_secs(20);
/// Requests a tool may have waiting. More would only pile up.
const REQUESTS_MOST: usize = 256;
/// After stdin closes, a tool still reading gets the last lines.
const FLUSH_WITHIN: Duration = Duration::from_secs(1);
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MOST: Duration = Duration::from_secs(10);

/// Where the sessions come from, as the `core` event names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Shared,
    Observer,
    Private,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::Shared => "shared",
            Source::Observer => "observer",
            Source::Private => "private",
        }
    }
}

/// Why there is no core to read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Missing {
    /// Nothing answers.
    NotRunning,
    /// It speaks another bridge version or lacks [`NEEDS`].
    Unsupported,
    /// Another user's, or not a core.
    Untrusted,
    /// An observer could not be started.
    NotStarted,
    /// The connection ended or stopped answering.
    Lost,
}

impl Missing {
    fn reason(self) -> &'static str {
        match self {
            Missing::NotRunning => "not_running",
            Missing::Unsupported => "unsupported",
            Missing::Untrusted => "untrusted",
            Missing::NotStarted => "not_started",
            Missing::Lost => "lost",
        }
    }
}

/// Streams until stdin closes.
pub fn run(choice: CoreChoice, socket: Option<&Path>) -> Result<()> {
    let home = paths::home()?;
    let shared = CorePaths::resolve(socket, |key| std::env::var(key).ok(), &home)
        .map_err(|error| SafeError(error.to_string()))?
        .socket;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (requests, open) = stdin_lines();
    let (out, written) = Out::start(std::io::stdout(), open);
    let result = runtime.block_on(async move {
        Observe {
            finder: Finder {
                choice,
                observer: shared.with_file_name(observer::socket_name()),
                shared,
                private: None,
            },
            out,
            last: None,
        }
        .stream(requests)
        .await
    });
    // What is already said still goes out, unless nobody reads it.
    let _ = written.recv_timeout(FLUSH_WITHIN);
    // A read of stdin cannot be cancelled; do not wait for it.
    runtime.shutdown_background();
    result
}

/// Stdin's lines, on a thread of their own; both channels close at EOF or at
/// a line longer than a bridge request may be. More than [`REQUESTS_MOST`]
/// waiting ends them too: waiting for room would hide the EOF.
fn stdin_lines() -> (mpsc::Receiver<String>, watch::Receiver<()>) {
    use std::io::{BufRead, Read};
    let (lines, receiver) = mpsc::channel(REQUESTS_MOST);
    let (reading, open) = watch::channel(());
    std::thread::spawn(move || {
        let _reading = reading;
        let mut input = std::io::stdin().lock();
        loop {
            let mut line = String::new();
            let read = (&mut input)
                .take(MAX_FRAME_BYTES as u64 + 1)
                .read_line(&mut line);
            if !matches!(read, Ok(1..=MAX_FRAME_BYTES)) || lines.try_send(line).is_err() {
                return;
            }
        }
    });
    (receiver, open)
}

/// Lines for the tool, which a thread of their own writes: a tool that stops
/// reading holds up its own events, never the notice that its stdin closed.
struct Out {
    lines: mpsc::Sender<String>,
    /// Closes when stdin does.
    open: watch::Receiver<()>,
}

impl Out {
    /// Writes to `out`; the receiver ends once everything is written.
    fn start(
        mut out: impl std::io::Write + Send + 'static,
        open: watch::Receiver<()>,
    ) -> (Out, std::sync::mpsc::Receiver<()>) {
        let (lines, mut unwritten) = mpsc::channel::<String>(16);
        let (writing, written) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let _writing = writing;
            while let Some(line) = unwritten.blocking_recv() {
                if out
                    .write_all(line.as_bytes())
                    .and_then(|()| out.flush())
                    .is_err()
                {
                    return;
                }
            }
        });
        (Out { lines, open }, written)
    }

    /// Waits for a tool that is slow to read, but not once stdin has closed.
    async fn write(&mut self, line: &Value) -> std::result::Result<(), Done> {
        tokio::select! {
            biased;
            sent = self.lines.send(format!("{line}\n")) => sent.map_err(|_| Done),
            _ = self.open.changed() => Err(Done),
        }
    }

    /// Answers a request made while there is no core.
    async fn refuse(&mut self, request: &str) -> std::result::Result<(), Done> {
        let line = match navigation(request) {
            Ok((id, _)) => unavailable(id),
            Err(refusal) => refusal,
        };
        self.write(&line).await
    }
}

/// A greeted, subscribed connection to a core.
struct Link {
    source: Source,
    hello: HelloResult,
    /// Lines for the core, which a task of their own writes: a core that
    /// stops reading must not hold up this command.
    write: mpsc::Sender<String>,
    /// Lines from the core; closed when the connection ends.
    lines: mpsc::Receiver<Value>,
    /// Hold the connection's halves: a Windows pipe is open while either is.
    _tasks: [AbortOnDrop; 2],
    next_id: u64,
    waiting: HashMap<u64, Waiting>,
}

struct Waiting {
    /// The client's request id, or `None` for this command's own list read.
    client: Option<Value>,
    since: Instant,
}

impl Link {
    async fn connect(socket: &Path, source: Source) -> std::result::Result<Link, Missing> {
        tokio::time::timeout(GREET_WITHIN, Link::greet(socket, source))
            .await
            .unwrap_or(Err(Missing::Lost))
    }

    async fn greet(socket: &Path, source: Source) -> std::result::Result<Link, Missing> {
        let stream = CoreStream::connect(socket)
            .await
            .map_err(|_| Missing::NotRunning)?;
        // The daemon's own trust boundary: only this user's core is read.
        if stream.peer_credentials().map(|peer| peer.uid).ok() != Some(current_uid()) {
            return Err(Missing::Untrusted);
        }
        let (read, mut write_half) = stream.into_split();
        let (write, mut unsent) = mpsc::channel::<String>(64);
        let writer = AbortOnDrop(tokio::spawn(async move {
            while let Some(line) = unsent.recv().await {
                if write_half.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
        }));
        let (sender, lines) = mpsc::channel(64);
        let reader = AbortOnDrop(tokio::spawn(async move {
            let mut read = BufReader::new(read);
            loop {
                let mut line = Vec::new();
                let limit = MAX_REPLY_BYTES as u64 + 1;
                match (&mut read).take(limit).read_until(b'\n', &mut line).await {
                    Ok(1..) if line.last() == Some(&b'\n') => {}
                    _ => return,
                }
                let Ok(value) = serde_json::from_slice(&line) else {
                    return;
                };
                if sender.send(value).await.is_err() {
                    return;
                }
            }
        }));
        let mut link = Link {
            source,
            hello: HelloResult {
                bridge_version: 0,
                daemon_version: String::new(),
                pid: 0,
                methods: Vec::new(),
                topics: Vec::new(),
            },
            write,
            lines,
            _tasks: [reader, writer],
            next_id: 0,
            waiting: HashMap::new(),
        };
        let answer = link
            .ask(
                method::Hello::NAME,
                json!({"bridge_version": BRIDGE_VERSION}),
            )
            .await?;
        if answer["error"]["data"]["kind"] == "bridge_version_mismatch" {
            return Err(Missing::Unsupported);
        }
        link.hello =
            serde_json::from_value(answer["result"].clone()).map_err(|_| Missing::Unsupported)?;
        if !NEEDS
            .iter()
            .all(|need| link.hello.methods.iter().any(|name| name == need))
        {
            return Err(Missing::Unsupported);
        }
        link.ask(method::Subscribe::NAME, json!({"topics": ["invalidated"]}))
            .await?;
        Ok(link)
    }

    fn send(&mut self, method: &str, params: Value) -> std::result::Result<u64, Missing> {
        self.next_id += 1;
        let id = self.next_id;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.write
            .try_send(format!("{line}\n"))
            .map_err(|_| Missing::Lost)?;
        Ok(id)
    }

    /// One request whose answer is awaited here, before the link is streamed
    /// from. Events meanwhile are dropped: the list is read right after.
    async fn ask(&mut self, method: &str, params: Value) -> std::result::Result<Value, Missing> {
        let id = self.send(method, params)?;
        while let Some(line) = self.lines.recv().await {
            if line["id"] == json!(id) {
                return Ok(line);
            }
        }
        Err(Missing::Lost)
    }

    /// Reads the list, unless a read is already waiting: its answer may be
    /// older than the change, so `stale` asks for another after it.
    fn read_list(&mut self) -> std::result::Result<bool, Missing> {
        if self
            .waiting
            .values()
            .any(|waiting| waiting.client.is_none())
        {
            return Ok(false);
        }
        let id = self.send(method::SessionsList::NAME, json!({}))?;
        self.waiting.insert(
            id,
            Waiting {
                client: None,
                since: Instant::now(),
            },
        );
        Ok(true)
    }

    /// The first complete list: a core that just started has not looked
    /// everywhere yet, which would look like sessions having ended.
    async fn first_list(&mut self) -> std::result::Result<Value, Missing> {
        loop {
            let answer = self.ask(method::SessionsList::NAME, json!({})).await?;
            let result = &answer["result"];
            if !result["sessions"].is_array() {
                return Err(Missing::Lost);
            }
            if result["discovering"] != true {
                return Ok(result["sessions"].clone());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// A link ready to stream from, with its first list.
    async fn ready(mut self) -> std::result::Result<(Link, Value), Missing> {
        let list = tokio::time::timeout(ANSWER_WITHIN, self.first_list())
            .await
            .unwrap_or(Err(Missing::Lost))?;
        Ok((self, list))
    }
}

/// Finds or starts the core to read from.
struct Finder {
    choice: CoreChoice,
    shared: PathBuf,
    observer: PathBuf,
    private: Option<PrivateObserver>,
}

/// An observer that stops when this value, or this process, goes: it holds
/// the other end of its stdin.
struct PrivateObserver {
    child: Child,
    /// Removed with this value.
    _directory: tempfile::TempDir,
}

impl Drop for PrivateObserver {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        // It writes in the directory about to be removed until it stops.
        for _ in 0..40 {
            if !matches!(self.child.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Finder {
    async fn find(&mut self) -> std::result::Result<(Link, Value), Missing> {
        if self.choice == CoreChoice::Private {
            return self.private().await?.ready().await;
        }
        let missing = match self.shared().await {
            Ok(found) => return Ok(found),
            Err(missing) => missing,
        };
        if self.choice == CoreChoice::Existing {
            return Err(missing);
        }
        self.observer().await?.ready().await
    }

    async fn shared(&self) -> std::result::Result<(Link, Value), Missing> {
        Link::connect(&self.shared, Source::Shared)
            .await?
            .ready()
            .await
    }

    async fn observer(&self) -> std::result::Result<Link, Missing> {
        match Link::connect(&self.observer, Source::Observer).await {
            Err(Missing::NotRunning | Missing::Lost) => {}
            found => return found,
        }
        let mut command = observer_command(&self.observer)?;
        crate::platform::process::new_session(&mut command)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().map_err(|_| Missing::NotStarted)?;
        // It outlives this command when others use it. Reap it if it does
        // not; one that lost the race for the socket ends at once.
        std::thread::spawn(move || child.wait());
        answered(&self.observer, Source::Observer).await
    }

    async fn private(&mut self) -> std::result::Result<Link, Missing> {
        self.private = None;
        let directory = tempfile::Builder::new()
            .prefix("relay-observe-")
            .tempdir()
            .map_err(|_| Missing::NotStarted)?;
        let socket = directory.path().join("core.sock");
        let child = observer_command(&socket)?
            .arg("--exit-on-stdin-eof")
            .arg("--app-data-dir")
            .arg(directory.path().join(observer::DATA_DIR))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| Missing::NotStarted)?;
        self.private = Some(PrivateObserver {
            child,
            _directory: directory,
        });
        answered(&socket, Source::Private).await
    }
}

fn observer_command(socket: &Path) -> std::result::Result<Command, Missing> {
    let mut command = Command::new(std::env::current_exe().map_err(|_| Missing::NotStarted)?);
    command
        .args(["serve", "--observer", "--socket"])
        .arg(socket);
    crate::platform::process::hide_window(&mut command);
    Ok(command)
}

/// The observer just started at `socket`, once it answers.
async fn answered(socket: &Path, source: Source) -> std::result::Result<Link, Missing> {
    let deadline = Instant::now() + START_WITHIN;
    loop {
        match Link::connect(socket, source).await {
            Err(Missing::NotRunning | Missing::Lost) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(Missing::NotRunning | Missing::Lost) => return Err(Missing::NotStarted),
            found => return found,
        }
    }
}

struct Observe {
    finder: Finder,
    out: Out,
    /// The sessions last written, so an unchanged list is not repeated.
    last: Option<Value>,
}

/// Stdin or stdout is gone: the tool that started this command is done.
struct Done;

impl Observe {
    async fn stream(mut self, mut requests: mpsc::Receiver<String>) -> Result<()> {
        let mut retry = RETRY_FIRST;
        // Until when only the core that was lost is tried again.
        let mut grace: Option<Instant> = None;
        let mut said: Option<Missing> = None;
        loop {
            let waiting_for_restart = grace.is_some_and(|until| Instant::now() < until);
            let found = {
                let finder = &mut self.finder;
                let mut finding = std::pin::pin!(async move {
                    if waiting_for_restart {
                        finder.shared().await
                    } else {
                        finder.find().await
                    }
                });
                // Requests are still answered while a core is looked for.
                loop {
                    tokio::select! {
                        found = &mut finding => break found,
                        request = requests.recv() => {
                            let Some(request) = request else { return Ok(()) };
                            if self.out.refuse(&request).await.is_err() { return Ok(()) }
                        }
                    }
                }
            };
            let missing = match found {
                Ok((link, list)) => {
                    retry = RETRY_FIRST;
                    said = None;
                    match self.follow(link, list, &mut requests).await {
                        Ok((missing, source)) => {
                            grace =
                                (source == Source::Shared).then(|| Instant::now() + RESTART_GRACE);
                            missing
                        }
                        Err(Done) => return Ok(()),
                    }
                }
                Err(missing) => missing,
            };
            if !waiting_for_restart && said != Some(missing) {
                said = Some(missing);
                let line =
                    json!({"event": "core", "state": "unavailable", "reason": missing.reason()});
                if self.out.write(&line).await.is_err() {
                    return Ok(());
                }
            }
            let pause = tokio::time::sleep(if waiting_for_restart {
                RETRY_FIRST
            } else {
                retry
            });
            tokio::pin!(pause);
            loop {
                tokio::select! {
                    () = &mut pause => break,
                    request = requests.recv() => {
                        let Some(request) = request else { return Ok(()) };
                        if self.out.refuse(&request).await.is_err() { return Ok(()) }
                    }
                }
            }
            if !waiting_for_restart {
                retry = (retry * 2).min(RETRY_MOST);
            }
        }
    }

    /// Streams from `link`, and from a better core once there is one, until
    /// the connection is lost: why, and to which kind of core.
    async fn follow(
        &mut self,
        mut link: Link,
        list: Value,
        requests: &mut mpsc::Receiver<String>,
    ) -> std::result::Result<(Missing, Source), Done> {
        self.connected(&link).await?;
        self.sessions(list).await?;
        // A change can land between the first list and here.
        let mut stale = !matches!(link.read_list(), Ok(true));
        let mut reread = tokio::time::interval(REREAD_EVERY);
        reread.reset();
        let (moved, mut better) = mpsc::channel::<(Link, Value)>(1);
        // Looks for a core on its own task: a slow one holds up nothing here.
        // Only an observer `auto` settled for is ever left.
        let looking = (self.finder.choice == CoreChoice::Auto && link.source != Source::Shared)
            .then(|| {
                let shared = self.finder.shared.clone();
                AbortOnDrop(tokio::spawn(async move {
                    let mut pause = LOOK_EVERY;
                    loop {
                        tokio::time::sleep(pause).await;
                        let found = match Link::connect(&shared, Source::Shared).await {
                            Ok(found) => found,
                            Err(missing) => {
                                pause = look_again(pause, missing);
                                continue;
                            }
                        };
                        // Its first list is complete before anything moves,
                        // so sessions do not blink out in between.
                        if let Ok(found) = found.ready().await {
                            let _ = moved.send(found).await;
                            return;
                        }
                    }
                }))
            });
        let lost = loop {
            tokio::select! {
                line = link.lines.recv() => {
                    let Some(line) = line else { break Missing::Lost };
                    if line["method"] == "event" {
                        let event = &line["params"];
                        if event["topic"] == "invalidated" && event["data"]["what"] == "sessions" {
                            match link.read_list() {
                                Ok(asked) => stale |= !asked,
                                Err(missing) => break missing,
                            }
                        }
                        continue;
                    }
                    let Some(waiting) = line["id"].as_u64().and_then(|id| link.waiting.remove(&id))
                    else { continue };
                    match waiting.client {
                        Some(id) => self.out.write(&reply(id, &line)).await?,
                        None => {
                            let result = &line["result"];
                            if !result["sessions"].is_array() { break Missing::Lost }
                            if result["discovering"] != true {
                                self.sessions(result["sessions"].clone()).await?;
                            }
                            if std::mem::take(&mut stale) && link.read_list().is_err() {
                                break Missing::Lost;
                            }
                        }
                    }
                }
                request = requests.recv() => {
                    let Some(request) = request else { return Err(Done) };
                    match navigation(&request) {
                        Ok((id, target)) => {
                            let asked = link
                                .send(method::SessionsNavigation::NAME, json!({"target": target}));
                            let Ok(asked) = asked else {
                                self.out.write(&unavailable(id)).await?;
                                break Missing::Lost;
                            };
                            link.waiting.insert(asked, Waiting { client: Some(id), since: Instant::now() });
                        }
                        Err(refusal) => self.out.write(&refusal).await?,
                    }
                }
                Some((next, list)) = better.recv() => {
                    // What the core being left was asked is not answered twice.
                    self.fail_waiting(&mut link).await?;
                    link = next;
                    self.connected(&link).await?;
                    self.sessions(list).await?;
                    stale = !matches!(link.read_list(), Ok(true));
                }
                _ = reread.tick() => {
                    let overdue = link.waiting.values()
                        .any(|waiting| waiting.since.elapsed() > ANSWER_WITHIN);
                    if overdue || link.read_list().is_err() { break Missing::Lost }
                }
            }
        };
        drop(looking);
        self.fail_waiting(&mut link).await?;
        Ok((lost, link.source))
    }

    async fn fail_waiting(&mut self, link: &mut Link) -> std::result::Result<(), Done> {
        for (_, waiting) in link.waiting.drain() {
            if let Some(id) = waiting.client {
                self.out.write(&unavailable(id)).await?;
            }
        }
        Ok(())
    }

    async fn connected(&mut self, link: &Link) -> std::result::Result<(), Done> {
        self.out
            .write(&json!({
                "event": "core",
                "state": "connected",
                "source": link.source.name(),
                "version": link.hello.daemon_version,
                "pid": link.hello.pid,
            }))
            .await
    }

    async fn sessions(&mut self, list: Value) -> std::result::Result<(), Done> {
        if self.last.as_ref() == Some(&list) {
            return Ok(());
        }
        self.out
            .write(&json!({"event": "sessions", "sessions": list}))
            .await?;
        self.last = Some(list);
        Ok(())
    }
}

/// An older app's core stays unusable until it is replaced, so it is asked
/// less and less; anything else may change at any moment.
fn look_again(pause: Duration, missing: Missing) -> Duration {
    match missing {
        Missing::Unsupported => (pause * 2).min(LOOK_RARELY),
        _ => LOOK_EVERY,
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The id and target of a `navigation` request, or the refusal to write.
fn navigation(request: &str) -> std::result::Result<(Value, Value), Value> {
    let request: Value = serde_json::from_str(request).unwrap_or_default();
    let id = request["id"].clone();
    if request["method"] != "navigation" || !request["target"].is_object() {
        return Err(failure(
            id,
            "invalid_request",
            r#"Send {"id":…,"method":"navigation","target":{"kind":…,"id":…}}."#,
        ));
    }
    Ok((id, request["target"].clone()))
}

fn reply(id: Value, line: &Value) -> Value {
    match line.get("error") {
        Some(error) => failure(
            id,
            error["data"]["kind"].as_str().unwrap_or("internal"),
            error["message"].as_str().unwrap_or_default(),
        ),
        None => json!({"id": id, "result": line["result"]}),
    }
}

fn unavailable(id: Value) -> Value {
    failure(id, "unavailable", "No Agent Relay core is connected.")
}

fn failure(id: Value, kind: &str, message: &str) -> Value {
    json!({"id": id, "error": {"kind": kind, "message": message}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::transport::CoreListener;

    #[test]
    fn a_core_that_cannot_be_used_is_asked_less_and_less() {
        let mut pause = LOOK_EVERY;
        for _ in 0..10 {
            pause = look_again(pause, Missing::Unsupported);
        }
        assert_eq!(pause, LOOK_RARELY);
        assert_eq!(look_again(pause, Missing::NotRunning), LOOK_EVERY);
    }

    /// A core that is refused is asked again and again, so each refusal must
    /// close its connection, both halves, though the core stays silent.
    #[tokio::test]
    async fn a_refused_core_is_disconnected() {
        let home = tempfile::tempdir().unwrap();
        let socket = home.path().join("core.sock");
        let mut listener = CoreListener::bind(&socket).unwrap();
        let core = tokio::spawn(async move {
            let (read, mut write) = listener.accept().await.unwrap().into_split();
            let mut read = BufReader::new(read);
            read.read_line(&mut String::new()).await.unwrap();
            let hello = json!({"id": 1, "result": {"bridge_version": BRIDGE_VERSION,
                "daemon_version": "1.0.0", "pid": 1, "methods": ["hello"], "topics": []}});
            write
                .write_all(format!("{hello}\n").as_bytes())
                .await
                .unwrap();
            // Never a whole line, which would end a reader left behind.
            while write.write_all(b" ").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let refused = Link::connect(&socket, Source::Shared).await.err();
        assert_eq!(refused, Some(Missing::Unsupported));
        tokio::time::timeout(Duration::from_secs(5), core)
            .await
            .expect("the connection closes")
            .unwrap();
    }

    /// Else a core that stops reading would keep `observe` from noticing its
    /// caller has gone.
    #[tokio::test]
    async fn sending_never_waits_for_the_core() {
        let home = tempfile::tempdir().unwrap();
        let socket = home.path().join("core.sock");
        let mut listener = CoreListener::bind(&socket).unwrap();
        let core = tokio::spawn(async move {
            let (read, mut write) = listener.accept().await.unwrap().into_split();
            let mut read = BufReader::new(read);
            for result in [
                json!({"bridge_version": BRIDGE_VERSION, "daemon_version": "1.0.0", "pid": 1,
                    "methods": NEEDS, "topics": []}),
                json!({}),
            ] {
                let mut line = String::new();
                read.read_line(&mut line).await.unwrap();
                let id = serde_json::from_str::<Value>(&line).unwrap()["id"].clone();
                let answer = json!({"id": id, "result": result});
                write
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .unwrap();
            }
            // Reads no more, and stays connected.
            std::future::pending::<()>().await;
            drop((read, write));
        });
        let mut link = Link::connect(&socket, Source::Shared).await.ok().unwrap();
        let target = json!({"target": "x".repeat(64 * 1024)});
        let mut lost = None;
        for _ in 0..200 {
            lost = link.send("sessions.navigation", target.clone()).err();
            if lost.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(lost, Some(Missing::Lost));
        core.abort();
    }
}
