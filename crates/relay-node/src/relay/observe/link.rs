//! Connection, discovery, and private observer process management for
//! `agent-relay-node observe`.

use super::CoreChoice;
use crate::relay::contract::connection::HelloResult;
use crate::relay::contract::method;
use crate::relay::observer;
use crate::relay::peer::current_uid;
use crate::relay::protocol::{BRIDGE_VERSION, MAX_REPLY_BYTES};
use crate::relay::store::SessionKind;
use crate::relay::transport::CoreStream;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::time::Instant;

/// What a core must answer to be read from.
pub(super) const NEEDS: [&str; 2] = [method::SessionsList::NAME, method::SessionsNavigation::NAME];
/// Connecting and `hello`.
const GREET_WITHIN: Duration = Duration::from_secs(5);
/// A started observer gets this long to answer.
const START_WITHIN: Duration = Duration::from_secs(20);
/// How often `auto` looks for a core to move to, from an observer.
pub(super) const LOOK_EVERY: Duration = Duration::from_secs(5);
/// And at most how rarely, when the core there is one it cannot use.
pub(super) const LOOK_RARELY: Duration = Duration::from_secs(60);
pub(super) const ANSWER_WITHIN: Duration = Duration::from_secs(20);

/// Where the sessions come from, as the `core` event names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Shared,
    Observer,
    Private,
}

impl Source {
    pub(super) fn name(self) -> &'static str {
        match self {
            Source::Shared => "shared",
            Source::Observer => "observer",
            Source::Private => "private",
        }
    }
}

/// Why there is no core to read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Missing {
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
    pub(super) fn reason(self) -> &'static str {
        match self {
            Missing::NotRunning => "not_running",
            Missing::Unsupported => "unsupported",
            Missing::Untrusted => "untrusted",
            Missing::NotStarted => "not_started",
            Missing::Lost => "lost",
        }
    }
}

/// What a core was asked, and the client's request id it answers.
pub(super) enum Asked {
    /// This command's own list read.
    List,
    Navigation(Value),
    Surfaces {
        id: Value,
        target: Value,
    },
    /// The focus plan `surfaces` lacks, from a core before `SessionFocus`;
    /// without them, from one before `sessions.surfaces`.
    Focus {
        id: Value,
        surfaces: Option<Value>,
    },
}

impl Asked {
    pub(super) fn client(self) -> Option<Value> {
        match self {
            Asked::List => None,
            Asked::Navigation(id) | Asked::Surfaces { id, .. } | Asked::Focus { id, .. } => {
                Some(id)
            }
        }
    }
}

pub(super) struct Waiting {
    pub(super) asked: Asked,
    pub(super) since: Instant,
}

/// A greeted, subscribed connection to a core.
pub(super) struct Link {
    pub(super) source: Source,
    socket: PathBuf,
    pub(super) hello: HelloResult,
    /// Lines for the core, which a task of their own writes: a core that
    /// stops reading must not hold up this command.
    write: mpsc::Sender<String>,
    /// Lines from the core; closed when the connection ends.
    pub(super) lines: mpsc::Receiver<Value>,
    /// Hold the connection's halves: a Windows pipe is open while either is.
    _tasks: [AbortOnDrop; 2],
    next_id: u64,
    pub(super) waiting: HashMap<u64, Waiting>,
}

impl Link {
    pub(super) async fn connect(socket: &Path, source: Source) -> Result<Link, Missing> {
        tokio::time::timeout(GREET_WITHIN, Link::greet(socket, source))
            .await
            .unwrap_or(Err(Missing::Lost))
    }

    async fn greet(socket: &Path, source: Source) -> Result<Link, Missing> {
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
            socket: socket.to_path_buf(),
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
        link.handshake().await?;
        Ok(link)
    }

    async fn handshake(&mut self) -> Result<(), Missing> {
        let answer = self
            .ask(
                method::Hello::NAME,
                json!({"bridge_version": BRIDGE_VERSION}),
            )
            .await?;
        if answer["error"]["data"]["kind"] == "bridge_version_mismatch" {
            return Err(Missing::Unsupported);
        }
        self.hello =
            serde_json::from_value(answer["result"].clone()).map_err(|_| Missing::Unsupported)?;
        if !NEEDS.iter().all(|need| self.knows(need)) {
            return Err(Missing::Unsupported);
        }
        self.ask(method::Subscribe::NAME, json!({"topics": ["invalidated"]}))
            .await?;
        Ok(())
    }

    pub(super) fn send(&mut self, method: &str, params: Value) -> Result<u64, Missing> {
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
    async fn ask(&mut self, method: &str, params: Value) -> Result<Value, Missing> {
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
    pub(super) fn read_list(&mut self) -> Result<bool, Missing> {
        if self
            .waiting
            .values()
            .any(|waiting| matches!(waiting.asked, Asked::List))
        {
            return Ok(false);
        }
        self.request(method::SessionsList::NAME, json!({}), Asked::List)?;
        Ok(true)
    }

    /// Sends a request whose answer `waiting` is kept for.
    fn request(&mut self, method: &str, params: Value, asked: Asked) -> Result<(), Missing> {
        let id = self.send(method, params)?;
        let since = Instant::now();
        self.waiting.insert(id, Waiting { asked, since });
        Ok(())
    }

    pub(super) fn ask_navigation(&mut self, target: &Value, asked: Asked) -> Result<(), Missing> {
        let params = json!({"target": target});
        self.request(method::SessionsNavigation::NAME, params, asked)
    }

    fn knows(&self, method: &str) -> bool {
        self.hello.methods.iter().any(|known| known == method)
    }

    /// Asks this core for the parts `include` of what is known about
    /// `target`: on a connection of its own, as the core answers one request
    /// at a time and a slow one must not hold up the list. `None` when this
    /// core is too old to say.
    pub(super) fn ask_details(
        &self,
        target: Value,
        include: Value,
    ) -> Option<impl std::future::Future<Output = Result<Value, Missing>> + Send + 'static> {
        let name = method::SessionsDetails::NAME;
        if !self.knows(name) {
            return None;
        }
        let (socket, source) = (self.socket.clone(), self.source);
        Some(async move {
            let mut link = Link::connect(&socket, source).await?;
            let params = json!({"target": target, "include": include});
            link.ask(name, params).await
        })
    }

    /// Where `target` can be reached, from a core of any age.
    pub(super) fn ask_surfaces(&mut self, id: Value, target: Value) -> Result<(), Missing> {
        let name = method::SessionsSurfaces::NAME;
        if !self.knows(name) {
            let asked = Asked::Focus { id, surfaces: None };
            return self.ask_navigation(&target, asked);
        }
        let params = json!({"source": source(&target["kind"]), "session_id": target["id"]});
        self.request(name, params, Asked::Surfaces { id, target })
    }

    /// The first complete list: a core that just started has not looked
    /// everywhere yet, which would look like sessions having ended.
    async fn first_list(&mut self) -> Result<Value, Missing> {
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
    pub(super) async fn ready(mut self) -> Result<(Link, Value), Missing> {
        let list = tokio::time::timeout(ANSWER_WITHIN, self.first_list())
            .await
            .unwrap_or(Err(Missing::Lost))?;
        Ok((self, list))
    }
}

/// Finds or starts the core to read from.
pub(super) struct Finder {
    pub(super) choice: CoreChoice,
    pub(super) shared: PathBuf,
    pub(super) observer: PathBuf,
    pub(super) private: Option<PrivateObserver>,
}

/// An observer that stops when this value, or this process, goes: it holds
/// the other end of its stdin.
pub(super) struct PrivateObserver {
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
    pub(super) async fn find(&mut self) -> Result<(Link, Value), Missing> {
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

    pub(super) async fn shared(&self) -> Result<(Link, Value), Missing> {
        Link::connect(&self.shared, Source::Shared)
            .await?
            .ready()
            .await
    }

    async fn observer(&self) -> Result<Link, Missing> {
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

    async fn private(&mut self) -> Result<Link, Missing> {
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

fn observer_command(socket: &Path) -> Result<Command, Missing> {
    let mut command = Command::new(std::env::current_exe().map_err(|_| Missing::NotStarted)?);
    command
        .args(["serve", "--observer", "--socket"])
        .arg(socket);
    crate::platform::process::hide_window(&mut command);
    Ok(command)
}

/// The observer just started at `socket`, once it answers.
async fn answered(socket: &Path, source: Source) -> Result<Link, Missing> {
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

/// The source `sessions.surfaces` knows a session of `kind` by. A kind this
/// version does not know is passed on: a newer core may.
fn source(kind: &Value) -> Value {
    serde_json::from_value::<SessionKind>(kind.clone())
        .map_or_else(|_| kind.clone(), |kind| json!(kind.source()))
}

pub(super) struct AbortOnDrop(pub(super) tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}
