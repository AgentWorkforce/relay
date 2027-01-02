//! `agent-relay-node observe`: this computer's sessions and what each is
//! doing, as JSON lines, for tools in any language.
//!
//! It holds the logic every such tool would otherwise repeat: which core to
//! read from, starting an observer (`relay::observer`) when none will do,
//! waiting out a first discovery pass, reconnecting, and moving to the core
//! that owns messaging once one runs. The protocol is in `docs/observe.md`.
//!
//! It never starts, stops or changes a core that owns messaging.

mod link;

use crate::relay::contract::agents::SessionNavigation;
use crate::relay::daemon::SafeError;
use crate::relay::harness::surface;
use crate::relay::observer;
use crate::relay::paths::{self, CorePaths};
use crate::relay::protocol::MAX_FRAME_BYTES;
use anyhow::Result;
use link::{
    AbortOnDrop, Asked, Finder, Link, Missing, Source, ANSWER_WITHIN, LOOK_EVERY, LOOK_RARELY,
};
use serde_json::{json, Value};
use std::path::Path;
use std::time::Duration;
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

/// A core whose connection was lost is usually restarting (an update, or
/// the app taking over from `relay init`): it gets this long to come back
/// before an observer is started.
const RESTART_GRACE: Duration = Duration::from_secs(5);
/// The list is re-read on change; this notices a core that stopped answering.
const REREAD_EVERY: Duration = Duration::from_secs(30);
/// Requests a tool may have waiting. More would only pile up.
const REQUESTS_MOST: usize = 256;
/// After stdin closes, a tool still reading gets the last lines.
const FLUSH_WITHIN: Duration = Duration::from_secs(1);
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MOST: Duration = Duration::from_secs(10);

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
            details: Default::default(),
            details_turns: details_turns(),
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
        let line = match Request::parse(request) {
            Ok(request) => unavailable(request.id),
            Err(refusal) => refusal,
        };
        self.write(&line).await
    }
}

struct Observe {
    finder: Finder,
    out: Out,
    /// The sessions last written, so an unchanged list is not repeated.
    last: Option<Value>,
    /// `details` being answered, each on its own connection, a few at a time.
    details: tokio::task::JoinSet<()>,
    details_turns: std::sync::Arc<tokio::sync::Semaphore>,
}

/// Each asks the core to start `git`, or to read a transcript.
fn details_turns() -> std::sync::Arc<tokio::sync::Semaphore> {
    std::sync::Arc::new(tokio::sync::Semaphore::new(4))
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
            let Ok(found) = self
                .find_while_answering(waiting_for_restart, &mut requests)
                .await
            else {
                return Ok(());
            };
            let missing = match found {
                Ok((link, list)) => {
                    retry = RETRY_FIRST;
                    said = None;
                    let Ok((missing, source)) = self.follow(link, list, &mut requests).await else {
                        return Ok(());
                    };
                    grace = (source == Source::Shared).then(|| Instant::now() + RESTART_GRACE);
                    missing
                }
                Err(missing) => missing,
            };
            if !waiting_for_restart && said != Some(missing) {
                said = Some(missing);
                if self.report_unavailable(missing).await.is_err() {
                    return Ok(());
                }
            }
            let delay = if waiting_for_restart {
                RETRY_FIRST
            } else {
                retry
            };
            if self
                .pause_while_answering(delay, &mut requests)
                .await
                .is_err()
            {
                return Ok(());
            }
            if !waiting_for_restart {
                retry = (retry * 2).min(RETRY_MOST);
            }
        }
    }

    async fn find_while_answering(
        &mut self,
        waiting_for_restart: bool,
        requests: &mut mpsc::Receiver<String>,
    ) -> std::result::Result<std::result::Result<(Link, Value), Missing>, Done> {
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
                found = &mut finding => return Ok(found),
                request = requests.recv() => {
                    let Some(request) = request else { return Err(Done) };
                    self.out.refuse(&request).await?;
                }
            }
        }
    }

    async fn pause_while_answering(
        &mut self,
        delay: Duration,
        requests: &mut mpsc::Receiver<String>,
    ) -> std::result::Result<(), Done> {
        let pause = tokio::time::sleep(delay);
        tokio::pin!(pause);
        loop {
            tokio::select! {
                () = &mut pause => return Ok(()),
                request = requests.recv() => {
                    let Some(request) = request else { return Err(Done) };
                    self.out.refuse(&request).await?;
                }
            }
        }
    }

    async fn report_unavailable(&mut self, missing: Missing) -> std::result::Result<(), Done> {
        let line = json!({"event": "core", "state": "unavailable", "reason": missing.reason()});
        self.out.write(&line).await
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
        let looking = self.spawn_shared_watcher(link.source, moved);
        let lost = loop {
            tokio::select! {
                line = link.lines.recv() => {
                    if let Some(missing) = self.handle_link_line(&mut link, &mut stale, line).await? {
                        break missing;
                    }
                }
                request = requests.recv() => {
                    if let Some(missing) = self.handle_client_request(&mut link, request).await? {
                        break missing;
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

    /// Looks for a core on its own task: a slow one holds up nothing here.
    /// Only an observer `auto` settled for is ever left.
    fn spawn_shared_watcher(
        &self,
        source: Source,
        moved: mpsc::Sender<(Link, Value)>,
    ) -> Option<AbortOnDrop> {
        if self.finder.choice != CoreChoice::Auto || source == Source::Shared {
            return None;
        }
        let shared = self.finder.shared.clone();
        Some(AbortOnDrop(tokio::spawn(async move {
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
        })))
    }

    async fn handle_link_line(
        &mut self,
        link: &mut Link,
        stale: &mut bool,
        line: Option<Value>,
    ) -> std::result::Result<Option<Missing>, Done> {
        let Some(line) = line else {
            return Ok(Some(Missing::Lost));
        };
        if line["method"] == "event" {
            let event = &line["params"];
            if event["topic"] == "invalidated" && event["data"]["what"] == "sessions" {
                match link.read_list() {
                    Ok(asked) => *stale |= !asked,
                    Err(missing) => return Ok(Some(missing)),
                }
            }
            return Ok(None);
        }
        let Some(waiting) = line["id"].as_u64().and_then(|id| link.waiting.remove(&id)) else {
            return Ok(None);
        };
        let answer = match waiting.asked {
            Asked::List => None,
            Asked::Navigation(id) => Some(reply(id, &line)),
            Asked::Surfaces { id, target } if needs_focus(&line["result"]) => {
                let surfaces = Some(line["result"].clone());
                let asked = Asked::Focus {
                    id: id.clone(),
                    surfaces,
                };
                if let Err(missing) = link.ask_navigation(&target, asked) {
                    self.out.write(&unavailable(id)).await?;
                    return Ok(Some(missing));
                }
                return Ok(None);
            }
            Asked::Surfaces { id, .. } => Some(reply(id, &line)),
            Asked::Focus { id, .. } if line.get("error").is_some() => Some(reply(id, &line)),
            Asked::Focus { id, surfaces } => {
                Some(json!({"id": id, "result": with_focus(surfaces, &line["result"])}))
            }
        };
        if let Some(answer) = answer {
            self.out.write(&answer).await?;
            return Ok(None);
        }
        let result = &line["result"];
        if !result["sessions"].is_array() {
            return Ok(Some(Missing::Lost));
        }
        if result["discovering"] != true {
            self.sessions(result["sessions"].clone()).await?;
        }
        if std::mem::take(stale) && link.read_list().is_err() {
            return Ok(Some(Missing::Lost));
        }
        Ok(None)
    }

    /// Writes what `asking` answers once it does, without waiting for it.
    fn answer_details(
        &mut self,
        id: Value,
        asking: impl std::future::Future<Output = std::result::Result<Value, Missing>> + Send + 'static,
    ) {
        while self.details.try_join_next().is_some() {}
        let (lines, turns) = (self.out.lines.clone(), self.details_turns.clone());
        self.details.spawn(async move {
            let answer = tokio::time::timeout(ANSWER_WITHIN, async {
                let _turn = turns.acquire().await;
                asking.await
            });
            let answer = match answer.await {
                Ok(Ok(line)) => reply(id, &line),
                _ => unavailable(id),
            };
            let _ = lines.send(format!("{answer}\n")).await;
        });
    }

    async fn handle_client_request(
        &mut self,
        link: &mut Link,
        request: Option<String>,
    ) -> std::result::Result<Option<Missing>, Done> {
        let Some(request) = request else {
            return Err(Done);
        };
        match Request::parse(&request) {
            Ok(Request { id, wants, target }) => {
                let asked = match wants {
                    Wants::Details(include) => {
                        match link.ask_details(target, include) {
                            Some(asking) => self.answer_details(id, asking),
                            // It cannot tell any of them.
                            None => self.out.write(&json!({"id": id, "result": {}})).await?,
                        }
                        return Ok(None);
                    }
                    Wants::Surfaces => link.ask_surfaces(id.clone(), target),
                    Wants::Navigation => {
                        link.ask_navigation(&target, Asked::Navigation(id.clone()))
                    }
                };
                if let Err(missing) = asked {
                    self.out.write(&unavailable(id)).await?;
                    return Ok(Some(missing));
                }
            }
            Err(refusal) => self.out.write(&refusal).await?,
        }
        Ok(None)
    }

    async fn fail_waiting(&mut self, link: &mut Link) -> std::result::Result<(), Done> {
        for (_, waiting) in link.waiting.drain() {
            if let Some(id) = waiting.asked.client() {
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

/// What a tool asks of a session.
struct Request {
    id: Value,
    wants: Wants,
    target: Value,
}

enum Wants {
    Surfaces,
    /// With the parts to read.
    Details(Value),
    /// Superseded by `Surfaces`; kept for tools written before it.
    Navigation,
}

impl Request {
    /// The request on a line, or the refusal to write.
    fn parse(line: &str) -> std::result::Result<Request, Value> {
        let request: Value = serde_json::from_str(line).unwrap_or_default();
        let id = request["id"].clone();
        let wants = match request["method"].as_str() {
            Some("surfaces") => Some(Wants::Surfaces),
            Some("details") if request["include"].is_array() => {
                Some(Wants::Details(request["include"].clone()))
            }
            Some("navigation") => Some(Wants::Navigation),
            _ => None,
        };
        match wants.filter(|_| request["target"].is_object()) {
            Some(wants) => Ok(Request {
                id,
                wants,
                target: request["target"].clone(),
            }),
            None => Err(failure(
                id,
                "invalid_request",
                r#"Send {"id":…,"method":"surfaces","target":{"kind":…,"id":…}}, or method "details" with "include":[…] too."#,
            )),
        }
    }
}

/// Whether `surfaces` offers a focus without saying what to focus: a core
/// before `SessionFocus` leaves that to `sessions.navigation`.
fn needs_focus(surfaces: &Value) -> bool {
    surfaces["surfaces"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|surface| {
            surface["kind"] == "focus"
                && surface["available"] == true
                && !surface["focus"].is_object()
        })
}

/// An older core's answer as a current one gives it: `surfaces` with what
/// `navigation` says to focus, or a focus surface alone without them.
fn with_focus(surfaces: Option<Value>, navigation: &Value) -> Value {
    // An action added later reads as one that cannot be followed.
    let plan: SessionNavigation = serde_json::from_value(navigation.clone())
        .unwrap_or_else(|_| SessionNavigation::unavailable());
    let focus = surface::focus_surface(plan);
    let Some(mut surfaces) = surfaces else {
        // That core cannot say where a session that does not run can be
        // reached, nor that it does not run.
        return json!({"surfaces": [focus], "running": focus.available.then_some(true)});
    };
    for surface in surfaces["surfaces"].as_array_mut().into_iter().flatten() {
        if surface["kind"] == "focus" {
            *surface = json!(focus);
        }
    }
    surfaces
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
    use crate::relay::protocol::BRIDGE_VERSION;
    use crate::relay::transport::CoreListener;
    use link::NEEDS;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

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

    /// What `observe` answers `request` (of id 7) on a core that has
    /// `methods` and answers each with `answer`, and what that core was asked.
    async fn answer_to(
        request: Value,
        methods: &[&str],
        answer: fn(&str) -> Value,
    ) -> (Value, Vec<(String, Value)>) {
        let home = tempfile::tempdir().unwrap();
        let socket = home.path().join("core.sock");
        let mut listener = CoreListener::bind(&socket).unwrap();
        let methods = json!([NEEDS.as_slice(), methods].concat());
        let (asked, mut asks) = mpsc::unbounded_channel();
        let core = tokio::spawn(async move {
            loop {
                let (read, mut write) = listener.accept().await.unwrap().into_split();
                let (methods, asked) = (methods.clone(), asked.clone());
                tokio::spawn(async move {
                    let mut read = BufReader::new(read);
                    let mut line = String::new();
                    while read.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let request: Value = serde_json::from_str(&line).unwrap();
                        line.clear();
                        let result = match request["method"].as_str().unwrap() {
                            "hello" => {
                                json!({"bridge_version": BRIDGE_VERSION, "daemon_version": "1.0.0",
                        "pid": 1, "methods": methods, "topics": []})
                            }
                            "subscribe" => json!({}),
                            "sessions.list" => json!({"sessions": []}),
                            name => {
                                let _ = asked.send((name.to_string(), request["params"].clone()));
                                answer(name)
                            }
                        };
                        let reply = json!({"id": request["id"], "result": result});
                        let _ = write.write_all(format!("{reply}\n").as_bytes()).await;
                    }
                });
            }
        });
        let (requests, receiver) = mpsc::channel(4);
        let (_reading, open) = watch::channel(());
        let (lines, mut written) = mpsc::channel(16);
        let observe = Observe {
            finder: Finder {
                choice: CoreChoice::Existing,
                observer: home.path().join("none.sock"),
                shared: socket,
                private: None,
            },
            out: Out { lines, open },
            last: None,
            details: Default::default(),
            details_turns: details_turns(),
        };
        let observing = tokio::spawn(observe.stream(receiver));
        let answer = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let line: Value = serde_json::from_str(&written.recv().await.unwrap()).unwrap();
                if line["event"] == "sessions" {
                    requests.send(request.to_string()).await.unwrap();
                }
                if line["id"] == 7 {
                    return line;
                }
            }
        })
        .await
        .expect("an answer");
        observing.abort();
        core.abort();
        let mut all = Vec::new();
        while let Ok(ask) = asks.try_recv() {
            all.push(ask);
        }
        (answer, all)
    }

    async fn surfaces_from(
        methods: &[&str],
        answer: fn(&str) -> Value,
        target: Value,
    ) -> (Value, Vec<(String, Value)>) {
        let request = json!({"id": 7, "method": "surfaces", "target": target});
        answer_to(request, methods, answer).await
    }

    #[tokio::test]
    async fn details_are_passed_on_and_an_older_core_knows_none() {
        let request = json!({"id": 7, "method": "details", "include": ["tasks", "later"],
            "target": {"kind": "codex", "id": "a"}});
        let answer = |_: &str| json!({"tasks": [], "later": 1});
        let (said, asked) = answer_to(request.clone(), &["sessions.details"], answer).await;
        assert_eq!(said["result"], json!({"tasks": [], "later": 1}));
        assert_eq!(
            asked,
            [(
                "sessions.details".to_string(),
                json!({"target": {"kind": "codex", "id": "a"}, "include": ["tasks", "later"]})
            )]
        );
        let (said, asked) = answer_to(request, &[], answer).await;
        assert_eq!((said, asked), (json!({"id": 7, "result": {}}), vec![]));
    }

    const PLAN: &str = r#"{"action":"focus_terminal","runtime":"claude-terminal","pid":5,
        "process_start":42,"tty":"/dev/ttys007","url":null}"#;

    fn focus() -> Value {
        json!({"kind": "focus", "label": "Go to session", "available": true,
            "focus": {"runtime": "claude-terminal", "pid": 5, "process_start": 42,
                "tty": "/dev/ttys007"}})
    }

    #[tokio::test]
    async fn surfaces_are_asked_for_by_source_and_passed_on() {
        let (answer, asked) = surfaces_from(
            &["sessions.surfaces"],
            |_| json!({"surfaces": [focus()], "running": true, "added_later": 1}),
            json!({"kind": "claude-terminal", "id": "a"}),
        )
        .await;
        assert_eq!(answer["result"]["surfaces"], json!([focus()]));
        assert_eq!(answer["result"]["added_later"], 1);
        assert_eq!(
            asked,
            [(
                "sessions.surfaces".to_string(),
                json!({"source": "claude", "session_id": "a"})
            )]
        );
    }

    #[tokio::test]
    async fn a_core_that_leaves_out_what_to_focus_is_asked_for_it() {
        let (answer, asked) = surfaces_from(
            &["sessions.surfaces"],
            |name| {
                if name == "sessions.navigation" {
                    return serde_json::from_str(PLAN).unwrap();
                }
                json!({"running": true, "surfaces": [
                    {"kind": "focus", "label": "Go to session", "available": true},
                    {"kind": "app", "label": "Resume in Claude", "available": false,
                        "reason": "in_use"}]})
            },
            json!({"kind": "claude-terminal", "id": "a"}),
        )
        .await;
        assert_eq!(answer["result"]["running"], true);
        assert_eq!(answer["result"]["surfaces"][0], focus());
        assert_eq!(answer["result"]["surfaces"][1]["reason"], "in_use");
        assert_eq!(
            asked[1],
            (
                "sessions.navigation".to_string(),
                json!({"target": {"kind": "claude-terminal", "id": "a"}})
            )
        );
    }

    #[tokio::test]
    async fn a_core_without_surfaces_still_says_what_to_focus() {
        let target = json!({"kind": "codex", "id": "a"});
        let (answer, asked) =
            surfaces_from(&[], |_| serde_json::from_str(PLAN).unwrap(), target.clone()).await;
        assert_eq!(
            answer["result"],
            json!({"surfaces": [focus()], "running": true})
        );
        assert_eq!(asked.len(), 1);
        // Not running, or an action added later: no claim either way.
        for answer_with in [
            (|_: &str| json!({"action": "unavailable"})) as fn(&str) -> Value,
            |_| json!({"action": "teleport", "pid": 5}),
        ] {
            let (answer, _) = surfaces_from(&[], answer_with, target.clone()).await;
            let surface = &answer["result"]["surfaces"][0];
            assert_eq!(surface["available"], false);
            assert_eq!(surface["reason"], "unknown");
            assert_eq!(answer["result"]["running"], Value::Null);
        }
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
