use super::*;
use crate::relay::contract::{Availability, Done, Method, MethodSpec, NoParams};
use crate::relay::daemon::lifecycle_probe::joined_within;
use crate::relay::daemon::{Config, MethodExtension, Plugins};
use crate::relay::delivery::DeliveryTiming;
use crate::relay::paths::CorePaths;
use crate::relay::push::PushTiming;
use futures_util::future::BoxFuture;
use serde_json::json;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::Notify;

#[tokio::test]
async fn a_stalled_writer_is_aborted_before_connection_cleanup() {
    let (started, running) = tokio::sync::oneshot::channel();
    let writer = tokio::spawn(async move {
        let _ = started.send(());
        std::future::pending::<()>().await;
    });
    running.await.unwrap();

    tokio::time::timeout(
        Duration::from_secs(1),
        finish_writer(writer, Duration::from_millis(10)),
    )
    .await
    .expect("a client that stopped reading must not hold cleanup open")
    .expect("deliberate bounded writer cancellation is healthy");
}

struct PanicCall;
impl Method for PanicCall {
    const NAME: &'static str = "test.actual-panic";
    type Params = NoParams;
    type Result = Done;
}

struct Ping;

impl Method for Ping {
    const NAME: &'static str = "test.ping";
    type Params = NoParams;
    type Result = Done;
}

/// Stands in for a long poll such as `spawn_callers.inbox.next`.
struct Slow;

impl Method for Slow {
    const NAME: &'static str = "test.slow";
    type Params = NoParams;
    type Result = Done;
}

/// An effect that is admitted, waits, and is then recorded, as a spawn admit
/// or an HTTP send is.
struct Effect;

impl Method for Effect {
    const NAME: &'static str = "test.effect";
    type Params = NoParams;
    type Result = Done;
}

/// Answers `test.ping` at once; `test.slow` when released or when its
/// connection's `connection_closed` wakes it, as a long poll's extension
/// would; and `test.effect` once its gate opens. Keeps when each connection
/// was reported closed.
#[derive(Default)]
struct Probe {
    closed: std::sync::Mutex<Vec<(CallContext, Instant)>>,
    /// Connections reported closed, for calls that wait on the hook.
    closed_ids: std::sync::Mutex<HashSet<Option<u64>>>,
    hook_fired: Notify,
    slow_started: Notify,
    release_slow: Notify,
    slow_finished: AtomicBool,
    /// The slow call ended because its connection's hook woke it.
    slow_woken: AtomicBool,
    /// A pending call's future was dropped before it finished.
    slow_dropped: AtomicBool,
    effect_admitted: Notify,
    effect_gate: Notify,
    effect_finished: AtomicBool,
    admitted: AtomicUsize,
    recorded: AtomicUsize,
    /// Times `test.ping` entered the extension.
    ping_calls: AtomicUsize,
    panic_entered: AtomicBool,
    panic_closed: AtomicBool,
}

/// Marks the probe's `slow_dropped` when a call is dropped before `finished`.
struct Dropped<'a>(&'a Probe, &'a AtomicBool);

impl Drop for Dropped<'_> {
    fn drop(&mut self) {
        if !self.1.load(Ordering::SeqCst) {
            self.0.slow_dropped.store(true, Ordering::SeqCst);
        }
    }
}

impl Probe {
    /// Waits until `connection_closed` fired for `connection`.
    async fn hook_for(&self, connection: Option<u64>) {
        loop {
            let fired = self.hook_fired.notified();
            let mut fired = std::pin::pin!(fired);
            fired.as_mut().enable();
            if self.closed_ids.lock().unwrap().contains(&connection) {
                return;
            }
            fired.await;
        }
    }
}

impl MethodExtension for Probe {
    fn specs(&self) -> Vec<MethodSpec> {
        vec![
            MethodSpec::of::<Ping>(Availability::Always),
            MethodSpec::of::<PanicCall>(Availability::Always),
            MethodSpec::of::<Slow>(Availability::Always),
            MethodSpec::of::<Effect>(Availability::Always),
        ]
    }

    fn call<'a>(
        &'a self,
        _core: &'a Arc<Core>,
        context: &'a CallContext,
        method: &'a str,
        _raw: Value,
    ) -> BoxFuture<'a, Option<Result<Value, RpcError>>> {
        Box::pin(async move {
            match method {
                PanicCall::NAME => {
                    self.panic_entered.store(true, Ordering::SeqCst);
                    panic!("fixed test-only admitted connection panic");
                }
                Ping::NAME => {
                    self.ping_calls.fetch_add(1, Ordering::SeqCst);
                    Some(Ok(json!({})))
                }
                Slow::NAME => {
                    let _dropped = Dropped(self, &self.slow_finished);
                    self.slow_started.notify_one();
                    let woken = tokio::select! {
                        () = self.release_slow.notified() => false,
                        () = self.hook_for(context.connection_id) => true,
                        () = tokio::time::sleep(Duration::from_secs(30)) => false,
                    };
                    self.slow_woken.store(woken, Ordering::SeqCst);
                    self.slow_finished.store(true, Ordering::SeqCst);
                    Some(Ok(json!({})))
                }
                Effect::NAME => {
                    let _dropped = Dropped(self, &self.effect_finished);
                    self.admitted.fetch_add(1, Ordering::SeqCst);
                    self.effect_admitted.notify_one();
                    self.effect_gate.notified().await;
                    self.recorded.fetch_add(1, Ordering::SeqCst);
                    self.effect_finished.store(true, Ordering::SeqCst);
                    Some(Ok(json!({})))
                }
                _ => None,
            }
        })
    }

    fn connection_closed(&self, context: &CallContext) {
        self.closed.lock().unwrap().push((*context, Instant::now()));
        self.closed_ids
            .lock()
            .unwrap()
            .insert(context.connection_id);
        self.hook_fired.notify_waiters();
        if self.panic_closed.load(Ordering::SeqCst) {
            panic!("fixed test-only close-hook panic");
        }
    }
}

impl Probe {
    /// Waits for the slow call to run to completion.
    async fn slow_finishes(&self) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !self.slow_finished.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the slow call finishes");
    }

    fn closed_count(&self) -> usize {
        self.closed.lock().unwrap().len()
    }

    /// When the hook first fired, waiting up to `limit` for it.
    async fn first_closed(&self, limit: Duration) -> Instant {
        tokio::time::timeout(limit, async {
            loop {
                if let Some((_, at)) = self.closed.lock().unwrap().first() {
                    return *at;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("connection_closed fires")
    }
}

struct Served {
    _home: tempfile::TempDir,
    core: Arc<Core>,
    probe: Arc<Probe>,
    socket: std::path::PathBuf,
    stop: watch::Sender<bool>,
    server: tokio::task::JoinHandle<bool>,
}

fn serve() -> Served {
    serve_with_preceding(Vec::new())
}

fn serve_with_preceding(mut extensions: Vec<Arc<dyn MethodExtension>>) -> Served {
    let probe = Arc::new(Probe::default());
    let home = tempfile::tempdir().unwrap();
    let config = Config {
        paths: CorePaths::for_socket(home.path().join("core.sock")).unwrap(),
        home: home.path().into(),
        app_data_dir: home.path().join("app-data"),
        env: Default::default(),
        version: "test".into(),
        host_name: "Test Desk.local".into(),
        rediscover_every: Duration::from_secs(3600),
        push_timing: PushTiming::default(),
        delivery_timing: DeliveryTiming::default(),
    };
    extensions.push(probe.clone());
    let plugins = Plugins {
        extensions,
        ..Plugins::default()
    };
    let core = Core::with_plugins(config, plugins).0;
    let socket = home.path().join("bridge.sock");
    let listener = CoreListener::bind(&socket).unwrap();
    let (stop, stopped) = watch::channel(false);
    let server = tokio::spawn(accept_loop(listener, core.clone(), stopped));
    Served {
        _home: home,
        core,
        probe,
        socket,
        stop,
        server,
    }
}

impl Served {
    /// Settles, then stops the server with every connection's end reported.
    async fn finish(mut self) -> Arc<Probe> {
        use crate::relay::daemon::lifecycle_probe::joined_within;
        tokio::time::sleep(Duration::from_millis(100)).await;
        self.core.request_shutdown();
        let signalled = self.stop.send(true).is_ok();
        let (on_time, first) = joined_within(Duration::from_secs(5), &mut self.server).await;
        // Keep the actual JoinHandle and directory through a second bounded
        // cleanup attempt. Late settlement does not change the first verdict.
        let settled = match first {
            Ok(result) => Some(result),
            Err(_) => joined_within(Duration::from_secs(5), &mut self.server)
                .await
                .1
                .ok(),
        };
        let joined = settled.is_some();
        let healthy = match settled {
            Some(Ok(healthy)) => healthy,
            Some(Err(error)) => {
                if error.is_panic() {
                    discard_panic_payload(error.into_panic());
                }
                false
            }
            None => {
                // An unjoined server may still access its fixture files.
                let _retained = self._home.keep();
                false
            }
        };
        assert!(
            on_time && joined && signalled,
            "the owned server stopped before its original deadline"
        );
        assert!(healthy, "native bridge child tasks settled without failure");
        self.probe
    }
}

type Lines = tokio::io::Lines<BufReader<crate::relay::transport::CoreReadHalf>>;
type Write = crate::relay::transport::CoreWriteHalf;

async fn send(write: &mut Write, id: u64, method: &str, params: Value) {
    let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    write
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
}

async fn reply(lines: &mut Lines) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("a reply")
        .unwrap()
        .expect("an open connection");
    serde_json::from_str(&line).unwrap()
}

/// A client that has said hello.
async fn greeted(socket: &std::path::Path) -> (Lines, Write) {
    let (read, mut write) = CoreStream::connect(socket).await.unwrap().into_split();
    let mut lines = BufReader::new(read).lines();
    send(
        &mut write,
        1,
        "hello",
        json!({"bridge_version": BRIDGE_VERSION}),
    )
    .await;
    let hello = reply(&mut lines).await;
    assert!(hello.get("error").is_none(), "{hello}");
    (lines, write)
}

#[tokio::test]
async fn a_close_with_no_call_pending_fires_connection_closed_once() {
    let served = serve();
    let (mut lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Ping::NAME, json!({})).await;
    assert_eq!(reply(&mut lines).await["id"], 2);
    drop((lines, write));
    served.probe.first_closed(Duration::from_secs(2)).await;
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
    assert_eq!(probe.closed.lock().unwrap()[0].0.connection_id, Some(1));
}

#[tokio::test]
async fn a_drop_during_pending_inbox_next_fires_connection_closed_promptly() {
    let served = serve();
    let (lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Slow::NAME, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), served.probe.slow_started.notified())
        .await
        .expect("the slow call starts");
    let dropped_at = Instant::now();
    drop((lines, write));
    let fired_at = served.probe.first_closed(Duration::from_secs(2)).await;
    let elapsed = fired_at.duration_since(dropped_at);
    eprintln!("connection_closed fired {elapsed:?} after the client dropped");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    served.probe.slow_finishes().await;
    assert!(served.probe.slow_woken.load(Ordering::SeqCst));
    assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
}

#[tokio::test]
async fn a_hang_up_behind_a_queued_request_still_fires_connection_closed_once() {
    let served = serve();
    let (lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Slow::NAME, json!({})).await;
    send(&mut write, 3, Ping::NAME, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), served.probe.slow_started.notified())
        .await
        .expect("the slow call starts");
    drop((lines, write));
    served.probe.first_closed(Duration::from_secs(2)).await;
    served.probe.slow_finishes().await;
    assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
}

#[tokio::test]
async fn requests_read_during_a_call_are_answered_after_it_in_order() {
    let served = serve();
    let (mut lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Slow::NAME, json!({})).await;
    send(&mut write, 3, Ping::NAME, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), served.probe.slow_started.notified())
        .await
        .expect("the slow call starts");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), lines.next_line())
            .await
            .is_err(),
        "the ping waits for the slow call"
    );
    served.probe.release_slow.notify_one();
    assert_eq!(reply(&mut lines).await["id"], 2);
    assert_eq!(reply(&mut lines).await["id"], 3);
    assert_eq!(served.probe.closed_count(), 0);
    drop((lines, write));
    served.probe.first_closed(Duration::from_secs(2)).await;
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
    assert!(!probe.slow_dropped.load(Ordering::SeqCst));
}

/// The client stops reading but keeps writing: the reply to its next request
/// cannot be written, and the connection ends without a read EOF.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_write_failure_fires_connection_closed_once() {
    let served = serve();
    let stream = tokio::net::UnixStream::connect(&served.socket)
        .await
        .unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"bridge_version": BRIDGE_VERSION}});
    write
        .write_all(format!("{hello}\n").as_bytes())
        .await
        .unwrap();
    lines.next_line().await.unwrap().unwrap();
    let stream = lines.into_inner().into_inner().reunite(write).unwrap();
    let stream = stream.into_std().unwrap();
    stream.shutdown(std::net::Shutdown::Read).unwrap();
    let mut stream = tokio::net::UnixStream::from_std(stream).unwrap();
    let ping = json!({"jsonrpc":"2.0","id":2,"method":Ping::NAME,"params":{}});
    stream
        .write_all(format!("{ping}\n").as_bytes())
        .await
        .unwrap();
    served.probe.first_closed(Duration::from_secs(2)).await;
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
    drop(stream);
}

struct StopPublicationWake {
    core: Arc<Core>,
    first: Arc<Mutex<Option<bool>>>,
}
impl futures_util::task::ArcWake for StopPublicationWake {
    fn wake_by_ref(observer: &Arc<Self>) {
        // Runs synchronously from the REAL watch notification. No scheduler
        // turn or pre-send test hook stands in for publication order.
        let queued = observer.core.hub().shutdown_event().is_some();
        let mut first = observer.first.lock().unwrap();
        if first.is_none() {
            *first = Some(queued);
        }
    }
}

#[tokio::test]
async fn server_shutdown_fires_connection_closed_once() {
    let served = serve();
    let (mut lines, write) = greeted(&served.socket).await;
    let mut events = served.core.hub().subscribe();
    let boundary = crate::relay::daemon::lifecycle_probe::SyncProbe::new(&served.core.store.path());
    let first_wake = Arc::new(Mutex::new(None));
    let observer = Arc::new(StopPublicationWake {
        core: served.core.clone(),
        first: first_wake.clone(),
    });
    let wake = futures_util::task::waker_ref(&observer);
    let mut context = std::task::Context::from_waker(&wake);
    let mut receiver = served.core.shutdown_requested();
    let mut changed = std::pin::pin!(receiver.changed());
    let actual_receiver_armed =
        std::future::Future::poll(changed.as_mut(), &mut context).is_pending();
    // No daemon runner publishes for this fixture. Delay its equivalent
    // publication beyond CLOSE_FLUSH: request_shutdown must already queue it.
    served.core.request_shutdown();
    let notice_queued_before_return = events
        .try_recv()
        .ok()
        .is_some_and(|e| e.topic == Topic::Shutdown);
    tokio::time::sleep(CLOSE_FLUSH * 2).await;
    served.core.hub().shutting_down();
    served.core.request_shutdown();
    let duplicate_notice =
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| event.topic == Topic::Shutdown);
    let tail = crate::relay::daemon::lifecycle_probe::within(Duration::from_secs(2), async {
        let mut received = Vec::new();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => received.push(serde_json::from_str::<Value>(&line).ok()),
                Ok(None) => return Some(received),
                Err(_) => return None,
            }
        }
    })
    .await;
    // Settle actual server tasks before reporting the event assertions.
    let probe = served.finish().await;
    drop((lines, write));
    assert!(
        notice_queued_before_return && !duplicate_notice && boundary.shutdown_notice_at_stop()==Some(true)
            && actual_receiver_armed && *first_wake.lock().unwrap()==Some(true),
        "the first actual watch wake sees the notice; synchronous post-send publication must fail this witness"
    );
    let received = tail
        .expect("bounded greeted connection close")
        .expect("clean EOF");
    assert_eq!(received.len(), 1, "no duplicate runner/stop notice");
    assert_eq!(received[0].as_ref().unwrap()["params"]["topic"], "shutdown");
    assert_eq!(probe.closed_count(), 1);
}

#[tokio::test]
async fn server_shutdown_during_a_pending_call_fires_connection_closed_once() {
    let served = serve();
    let (mut lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Slow::NAME, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), served.probe.slow_started.notified())
        .await
        .expect("the slow call starts");
    let stopped_at = Instant::now();
    served.core.request_shutdown();
    let fired_at = served.probe.first_closed(Duration::from_secs(2)).await;
    assert!(fired_at.duration_since(stopped_at) < Duration::from_secs(2));
    served.probe.slow_finishes().await;
    assert!(served.probe.slow_woken.load(Ordering::SeqCst));
    assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
    // The slow call is still answered, then the server closes the connection.
    let rest = rest(&mut lines).await;
    assert_eq!(
        rest.len(),
        2,
        "one shutdown notice plus the retained admitted reply: {rest:?}"
    );
    assert_eq!(
        rest.iter()
            .filter(|line| line["params"]["topic"] == "shutdown")
            .count(),
        1
    );
    assert_eq!(
        rest.iter()
            .filter(|line| line["id"] == 2 && line.get("error").is_none())
            .count(),
        1
    );
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
    drop(write);
}

#[tokio::test]
async fn an_effect_admitted_before_the_client_dropped_is_still_recorded_once() {
    let served = serve();
    let (lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Effect::NAME, json!({})).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        served.probe.effect_admitted.notified(),
    )
    .await
    .expect("the effect is admitted");
    let dropped_at = Instant::now();
    drop((lines, write));
    let fired_at = served.probe.first_closed(Duration::from_secs(2)).await;
    assert!(fired_at.duration_since(dropped_at) < Duration::from_secs(2));
    assert_eq!(served.probe.recorded.load(Ordering::SeqCst), 0);
    served.probe.effect_gate.notify_one();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !served.probe.effect_finished.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the effect is recorded");
    let probe = served.finish().await;
    assert_eq!(probe.admitted.load(Ordering::SeqCst), 1);
    assert_eq!(probe.recorded.load(Ordering::SeqCst), 1);
    assert!(!probe.slow_dropped.load(Ordering::SeqCst));
    assert_eq!(probe.closed_count(), 1);
}

/// Every line until the server closes the connection.
async fn rest(lines: &mut Lines) -> Vec<Value> {
    let mut rest = Vec::new();
    while let Some(line) = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("the server closes the connection")
        .unwrap()
    {
        rest.push(serde_json::from_str(&line).unwrap());
    }
    rest
}

/// A built-in method: it drains normally after the hook.
const BUILT_IN: &str = method::StatusGet::NAME;

/// Starts the slow call and sends `count` built-in requests behind it, ids
/// from 100.
async fn queue_behind_slow(served: &Served, write: &mut Write, count: usize) {
    send(write, 2, Slow::NAME, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), served.probe.slow_started.notified())
        .await
        .expect("the slow call starts");
    for id in 0..count as u64 {
        send(write, 100 + id, BUILT_IN, json!({})).await;
    }
}

const OVERFLOW: &str = "Too many requests were sent before the previous one was answered.";

#[tokio::test]
async fn a_hang_up_behind_a_full_read_ahead_fires_connection_closed_once() {
    let served = serve();
    let (lines, mut write) = greeted(&served.socket).await;
    queue_behind_slow(&served, &mut write, frames::READ_AHEAD_LINES).await;
    let dropped_at = Instant::now();
    drop((lines, write));
    let fired_at = served.probe.first_closed(Duration::from_secs(2)).await;
    assert!(fired_at.duration_since(dropped_at) < Duration::from_secs(2));
    served.probe.slow_finishes().await;
    assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
}

#[tokio::test]
async fn a_client_exceeding_the_line_cap_during_a_call_is_ended_with_an_error() {
    let served = serve();
    let (mut lines, mut write) = greeted(&served.socket).await;
    // One more than the read-ahead keeps; the client stays connected.
    queue_behind_slow(&served, &mut write, frames::READ_AHEAD_LINES + 1).await;
    served.probe.first_closed(Duration::from_secs(2)).await;
    served.probe.slow_finishes().await;
    assert!(served.probe.slow_woken.load(Ordering::SeqCst));
    assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
    // The in-flight answer, the read-ahead answered in order up to its
    // capacity (the request past it is never read), the error, then EOF.
    let rest = rest(&mut lines).await;
    assert_eq!(rest.len(), frames::READ_AHEAD_LINES + 2, "{rest:?}");
    assert_eq!(rest[0]["id"], 2);
    assert!(rest[0].get("error").is_none(), "{}", rest[0]);
    for (at, reply) in rest[1..=frames::READ_AHEAD_LINES].iter().enumerate() {
        assert_eq!(reply["id"], 100 + at as u64);
        assert!(reply.get("error").is_none(), "{reply}");
    }
    let error = rest.last().unwrap();
    assert_eq!(error["id"], Value::Null);
    assert_eq!(error["error"]["message"], OVERFLOW);
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
    drop(write);
}

#[tokio::test]
async fn a_client_exceeding_the_byte_cap_during_a_call_is_ended_with_an_error() {
    let served = serve();
    let (mut lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Slow::NAME, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), served.probe.slow_started.notified())
        .await
        .expect("the slow call starts");
    // Three requests of about 0.4 of the byte limit each, well under the
    // line cap: the third reaches the byte cap.
    let pad = "x".repeat(MAX_FRAME_BYTES * 2 / 5);
    let writing = tokio::spawn(async move {
        for id in 100..103u64 {
            let request = json!({"jsonrpc":"2.0","id":id,"method":BUILT_IN,"params":{},"pad":pad});
            write
                .write_all(format!("{request}\n").as_bytes())
                .await
                .unwrap();
        }
        write
    });
    served.probe.first_closed(Duration::from_secs(2)).await;
    served.probe.slow_finishes().await;
    assert!(served.probe.slow_woken.load(Ordering::SeqCst));
    assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
    let write = tokio::time::timeout(Duration::from_secs(5), writing)
        .await
        .expect("the client's writes are read")
        .unwrap();
    let rest = rest(&mut lines).await;
    assert_eq!(rest.len(), 5, "{rest:?}");
    assert_eq!(rest[0]["id"], 2);
    for (at, reply) in rest[1..4].iter().enumerate() {
        assert_eq!(reply["id"], 100 + at as u64);
    }
    assert_eq!(rest[4]["id"], Value::Null);
    assert_eq!(rest[4]["error"]["message"], OVERFLOW);
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
    drop(write);
}

#[tokio::test]
async fn a_queued_extension_call_fails_closed_after_the_hook_without_running() {
    let served = serve();
    let (mut lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Slow::NAME, json!({})).await;
    send(&mut write, 3, Ping::NAME, json!({})).await;
    send(&mut write, 4, BUILT_IN, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), served.probe.slow_started.notified())
        .await
        .expect("the slow call starts");
    write.shutdown().await.unwrap();
    served.probe.first_closed(Duration::from_secs(2)).await;
    served.probe.release_slow.notify_one();
    let slow = reply(&mut lines).await;
    assert_eq!(slow["id"], 2);
    assert!(slow.get("error").is_none(), "{slow}");
    let ping = reply(&mut lines).await;
    assert_eq!(ping["id"], 3);
    assert_eq!(
        ping["error"]["message"],
        "The connection is closing; this request was not run."
    );
    let built_in = reply(&mut lines).await;
    assert_eq!(built_in["id"], 4);
    assert!(built_in.get("error").is_none(), "{built_in}");
    assert_eq!(rest(&mut lines).await, Vec::<Value>::new());
    let probe = served.finish().await;
    assert_eq!(probe.ping_calls.load(Ordering::SeqCst), 0);
    assert_eq!(probe.closed_count(), 1);
    drop(write);
}

#[tokio::test]
async fn an_oversized_frame_during_a_pending_call_ends_the_connection() {
    let served = serve();
    let (mut lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Slow::NAME, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), served.probe.slow_started.notified())
        .await
        .expect("the slow call starts");
    let sent_at = Instant::now();
    // The server stops reading part-way, so the write finishes (or fails)
    // only once the connection is gone.
    let writing = tokio::spawn(async move {
        let mut huge = vec![b'x'; MAX_FRAME_BYTES + 1];
        huge.push(b'\n');
        let _ = write.write_all(&huge).await;
        write
    });
    let fired_at = served.probe.first_closed(Duration::from_secs(2)).await;
    assert!(fired_at.duration_since(sent_at) < Duration::from_secs(2));
    served.probe.slow_finishes().await;
    assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
    let rest = rest(&mut lines).await;
    assert_eq!(rest.len(), 2, "{rest:?}");
    assert_eq!(rest[0]["id"], 2);
    assert_eq!(rest[1]["error"]["message"], "The request is too large.");
    let write = tokio::time::timeout(Duration::from_secs(5), writing)
        .await
        .expect("the client's write ends")
        .unwrap();
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
    drop(write);
}

#[tokio::test]
async fn a_client_that_half_closes_still_gets_its_pending_answer() {
    let served = serve();
    let (mut lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, Slow::NAME, json!({})).await;
    send(&mut write, 3, BUILT_IN, json!({})).await;
    tokio::time::timeout(Duration::from_secs(5), served.probe.slow_started.notified())
        .await
        .expect("the slow call starts");
    // Closes only the sending side; the client keeps reading.
    let closed_at = Instant::now();
    write.shutdown().await.unwrap();
    let fired_at = served.probe.first_closed(Duration::from_secs(2)).await;
    assert!(fired_at.duration_since(closed_at) < Duration::from_secs(2));
    served.probe.release_slow.notify_one();
    assert_eq!(reply(&mut lines).await["id"], 2);
    let queued = reply(&mut lines).await;
    assert_eq!(queued["id"], 3);
    assert!(queued.get("error").is_none(), "{queued}");
    assert_eq!(rest(&mut lines).await, Vec::<Value>::new());
    assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
    let probe = served.finish().await;
    assert_eq!(probe.closed_count(), 1);
    drop(write);
}

#[tokio::test]
async fn an_actual_nonreading_bridge_client_keeps_io_owned_on_handler_panic_and_normal_flush() {
    use crate::relay::daemon::lifecycle_probe::within;
    for panics in [true, false] {
        let mut served = serve();
        let tasks = super::task_probe::Probe::new(&served.core.store.path());
        let (mut lines, mut write) = greeted(&served.socket).await;
        send(&mut write, 2, "subscribe", json!({"topics":["activity"]})).await;
        assert!(reply(&mut lines).await.get("error").is_none());
        // Actual socket buffers must become full. The probe marks Pending
        // from the real write_all future, clears it on completion, and owns
        // both spawned-task counters before enqueue, including queued tasks.
        let payload = "owned-nonreader-frame-".repeat(8192);
        for _ in 0..128 {
            if tasks.blocked() {
                break;
            }
            served
                .core
                .hub()
                .activity(crate::relay::state::Level::Info, payload.clone());
            tokio::task::yield_now().await;
        }
        let blocked = within(Duration::from_secs(5), async {
            while !tasks.blocked() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let held = tasks.active() == (1, 1) && tasks.blocked();
        let panic_write = if panics {
            fixture_write_call(&mut write, 3, PanicCall::NAME, json!({})).await
        } else {
            Ok(())
        };
        let targeted_panic_entered = if panics && panic_write.is_ok() {
            within(Duration::from_secs(5), async {
                while !served.probe.panic_entered.load(Ordering::SeqCst) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_ok()
                && served.probe.panic_entered.load(Ordering::SeqCst)
        } else {
            false
        };
        served.core.request_shutdown();
        served.stop.send_replace(true);
        let started = Instant::now();
        let (joined_on_time, result) =
            joined_within(Duration::from_secs(5), &mut served.server).await;
        let active_at_return = tasks.returned_tasks();
        let elapsed = started.elapsed();
        // Begin reading only AFTER the owner reported settled; a stuck
        // writer cannot be rescued by this read and satisfy the ownership oracle.
        let eof = within(Duration::from_secs(5), async {
            loop {
                match lines.next_line().await {
                    Ok(Some(_)) => {}
                    Ok(None) => return true,
                    Err(_) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        drop(write);
        drop(lines);
        if result.is_err() {
            let (_, retry) = joined_within(Duration::from_secs(5), &mut served.server).await;
            if retry.is_err() {
                // Pending after the second bounded observation: retain state
                // instead of deleting it around a detached server task.
                let _ = served._home.keep();
            }
        }
        assert!(
            joined_on_time && blocked && held,
            "real write_all was Pending with both tasks owned before failure/shutdown"
        );
        assert!(
            panic_write.is_ok(),
            "panic request write failed after fixture cleanup: {panic_write:?}"
        );
        assert_eq!(targeted_panic_entered,panics,"the requested admitted extension panic, not an unrelated child failure, must be observed before shutdown");
        assert!(
            matches!(result,Ok(Ok(healthy)) if healthy==!panics),
            "native child health retained: {result:?}"
        );
        assert_eq!(
            active_at_return,
            Some((0, 0)),
            "accept-loop return cannot precede actual writer/forwarder future destruction"
        );
        assert!(eof && elapsed < Duration::from_secs(3));
        assert_eq!(served.probe.closed_count(), 1);
    }
}

/// Real event/response children fail while the client remains connected. The
/// handler already admitted stays owned; queued extension work never starts.
#[tokio::test]
async fn actual_io_child_failure_ends_connection_but_retains_admitted_effect() {
    use crate::relay::daemon::lifecycle_probe::within;
    for writer_panics in [false, true] {
        let mut served = serve();
        let tasks = task_probe::Probe::new(&served.core.store.path());
        let (mut lines, mut write) = greeted(&served.socket).await;
        send(&mut write, 2, "subscribe", json!({"topics":["activity"]})).await;
        let subscription = reply(&mut lines).await;
        send(&mut write, 3, Effect::NAME, json!({})).await;
        let admitted = within(
            Duration::from_secs(5),
            served.probe.effect_admitted.notified(),
        )
        .await
        .is_ok();
        // Release on any later test failure, not only the happy assertion path.
        struct Release(Arc<Probe>);
        impl Drop for Release {
            fn drop(&mut self) {
                self.0.effect_gate.notify_one();
            }
        }
        let release = Release(served.probe.clone());
        let ping_write = fixture_write_call(&mut write, 4, Ping::NAME, json!({})).await;
        let ping_queued = within(Duration::from_secs(5), async {
            while !tasks.queued(4) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        if writer_panics {
            tasks.panic_on_next_line();
        } else {
            tasks.arm_forwarder_panic();
        }
        served
            .core
            .hub()
            .activity(crate::relay::state::Level::Info, "actual-child-failure");
        let observed = within(Duration::from_secs(5), async {
            while tasks.forwarder_panics() + tasks.writer_panics() != 1
                || served.probe.closed_count() == 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let retained = !served.probe.effect_finished.load(Ordering::SeqCst)
            && served.probe.admitted.load(Ordering::SeqCst) == 1
            && served.probe.recorded.load(Ordering::SeqCst) == 0;
        // No shutdown/client EOF has been supplied: child failure itself must
        // wake the connection owner and fire the hook before effect release.
        drop(release);
        let mut received = Vec::new();
        let closure = within(Duration::from_secs(5), async {
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) => received.push(serde_json::from_str::<Value>(&line).ok()),
                    Ok(None) => return Ok("eof"),
                    // A failed Unix peer may close with unread queued Ping
                    // bytes. Only a reset is equivalent terminal closure;
                    // timeout, InvalidData and other I/O failures still fail.
                    Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {
                        return Ok("connection-reset")
                    }
                    Err(error) => return Err(error.kind()),
                }
            }
        })
        .await;
        let closed = matches!(&closure, Ok(Ok(_)));
        served.stop.send_replace(true);
        let (joined_on_time, result) =
            joined_within(Duration::from_secs(5), &mut served.server).await;
        let active = tasks.active();
        drop((lines, write));
        if result.is_err() {
            served.core.request_shutdown();
            let (_, settled) = joined_within(Duration::from_secs(5), &mut served.server).await;
            if settled.is_err() {
                let _ = served._home.keep();
                panic!("released child-failure fixture did not settle");
            }
        }
        assert!(
            ping_write.is_ok(),
            "queued Ping write failed after fixture cleanup: {ping_write:?}"
        );
        assert!(subscription.get("error").is_none());
        assert!(
            joined_on_time && admitted && ping_queued && observed && retained && closed,
            "writer_panics={writer_panics} admitted={admitted} ping_queued={ping_queued} observed={observed} retained={retained} closure={closure:?} closed_hooks={} recorded={} active={active:?} forwarder_panics={} writer_panics_observed={}",
            served.probe.closed_count(), served.probe.recorded.load(Ordering::SeqCst),
            tasks.forwarder_panics(), tasks.writer_panics()
        );
        assert!(
            matches!(result, Ok(Ok(false))),
            "actual child panic must fail bridge health: {result:?}"
        );
        assert_eq!(active, (0, 0));
        assert!(
            received.iter().all(Option::is_some),
            "complete reply/event frames"
        );
        let admitted_replies: Vec<_> = received
            .iter()
            .flatten()
            .filter(|line| line["id"] == 3)
            .collect();
        assert_eq!(
            admitted_replies.len(),
            usize::from(!writer_panics),
            "only writer failure loses the admitted reply, never a forwarder-only panic"
        );
        if let Some(response) = admitted_replies.first() {
            assert_eq!(response["result"], json!({}));
            assert!(response.get("error").is_none());
        }
        assert_eq!(tasks.forwarder_panics(), usize::from(!writer_panics));
        assert_eq!(tasks.writer_panics(), usize::from(writer_panics));
        assert_eq!(served.probe.recorded.load(Ordering::SeqCst), 1);
        assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
        assert_eq!(served.probe.ping_calls.load(Ordering::SeqCst), 0);
        assert_eq!(served.probe.closed_count(), 1);
    }
}

#[tokio::test]
async fn close_hook_panic_does_not_cancel_actual_admitted_effect() {
    use crate::relay::daemon::lifecycle_probe::within;
    // Windows retains the existing shutdown case; Unix also proves a client
    // that half-closes can still read the admitted reply after its hook fails.
    for half_close in if cfg!(unix) {
        vec![false, true]
    } else {
        vec![false]
    } {
        let mut served = serve();
        let tasks = task_probe::Probe::new(&served.core.store.path());
        let (mut lines, mut write) = greeted(&served.socket).await;
        send(&mut write, 2, Effect::NAME, json!({})).await;
        let admitted = within(
            Duration::from_secs(5),
            served.probe.effect_admitted.notified(),
        )
        .await
        .is_ok();
        served.probe.panic_closed.store(true, Ordering::SeqCst);
        if half_close {
            write.shutdown().await.unwrap();
        } else {
            served.core.request_shutdown();
            served.stop.send_replace(true);
        }
        let closed = within(Duration::from_secs(5), async {
            while served.probe.closed_count() == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .is_ok();
        let retained = !served.probe.effect_finished.load(Ordering::SeqCst)
            && served.probe.recorded.load(Ordering::SeqCst) == 0
            && !served.server.is_finished();
        served.probe.effect_gate.notify_one();
        let answer = within(Duration::from_secs(5), async {
            let mut observed = Vec::new();
            loop {
                let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? else {
                    return Ok::<_, String>(observed);
                };
                let value: Value = serde_json::from_str(&line).map_err(|e| e.to_string())?;
                observed.push(value);
            }
        })
        .await;
        let delivered = matches!(&answer, Ok(Ok(values)) if values.iter().filter(|v| v.get("id").is_some()).count() == 1
            && values.iter().any(|v| v["id"] == 2 && v.get("error").is_none())
            && (half_close || values.iter().any(|v| v["params"]["topic"] == "shutdown")));
        if half_close {
            // EOF proves the connection ended; the fixture accept loop still
            // needs its own stop before its JoinHandle can complete.
            served.core.request_shutdown();
            served.stop.send_replace(true);
        }
        let (joined_on_time, result) =
            joined_within(Duration::from_secs(5), &mut served.server).await;
        let active = tasks.active();
        drop((lines, write));
        if result.is_err() {
            let (_, settled) = joined_within(Duration::from_secs(5), &mut served.server).await;
            if settled.is_err() {
                let _ = served._home.keep();
                panic!("released close-hook fixture did not settle");
            }
        }
        assert!(joined_on_time && admitted && closed && retained);
        assert!(
            delivered,
            "admitted RPC reply precedes failed-hook health: {answer:?}"
        );
        assert!(
            matches!(result, Ok(Ok(false))),
            "hook panic health retained: {result:?}"
        );
        assert_eq!(active, (0, 0));
        assert_eq!(served.probe.recorded.load(Ordering::SeqCst), 1);
        assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
        assert_eq!(served.probe.closed_count(), 1);
    }
}

#[tokio::test]
async fn healthy_actual_notification_and_expected_child_cancellation_remain_healthy() {
    let served = serve();
    let tasks = task_probe::Probe::new(&served.core.store.path());
    let (mut lines, mut write) = greeted(&served.socket).await;
    send(&mut write, 2, "subscribe", json!({"topics":["activity"]})).await;
    let subscribed = reply(&mut lines).await;
    served
        .core
        .hub()
        .activity(crate::relay::state::Level::Info, "actual-healthy-event");
    let event = reply(&mut lines).await;
    drop((lines, write));
    let probe = served.finish().await;
    assert!(subscribed.get("error").is_none());
    assert_eq!(event["params"]["topic"], "activity");
    assert_eq!(tasks.active(), (0, 0));
    assert_eq!(tasks.forwarder_panics() + tasks.writer_panics(), 0);
    assert_eq!(probe.closed_count(), 1);
}

#[tokio::test]
async fn a_panicking_close_callback_still_wakes_later_admitted_owner_and_joins_io() {
    use crate::relay::daemon::lifecycle_probe::within;
    struct BadPayload(Arc<AtomicUsize>);
    impl Drop for BadPayload {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("fixed test-only panic-payload destructor");
        }
    }
    struct Earlier {
        panic_mode: u8,
        calls: AtomicUsize,
        payload_drops: Arc<AtomicUsize>,
    }
    impl MethodExtension for Earlier {
        fn specs(&self) -> Vec<MethodSpec> {
            Vec::new()
        }
        fn call<'a>(
            &'a self,
            _core: &'a Arc<Core>,
            _context: &'a CallContext,
            _method: &'a str,
            _raw: Value,
        ) -> BoxFuture<'a, Option<Result<Value, RpcError>>> {
            Box::pin(async { None })
        }
        fn connection_closed(&self, _context: &CallContext) {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.panic_mode == 2 {
                std::panic::panic_any(BadPayload(self.payload_drops.clone()));
            } else if self.panic_mode == 1 {
                panic!("fixed earlier close callback panic");
            }
        }
    }
    for (first_mode, second_mode) in [(0, 0), (1, 0), (1, 2)] {
        let panics = first_mode != 0 || second_mode != 0;
        let payload_drops = Arc::new(AtomicUsize::new(0));
        let earlier = Arc::new(Earlier {
            panic_mode: first_mode,
            calls: AtomicUsize::new(0),
            payload_drops: payload_drops.clone(),
        });
        let second = Arc::new(Earlier {
            panic_mode: second_mode,
            calls: AtomicUsize::new(0),
            payload_drops: payload_drops.clone(),
        });
        let mut served = serve_with_preceding(vec![earlier.clone(), second.clone()]);
        let tasks = task_probe::Probe::new(&served.core.store.path());
        let (mut lines, mut write) = greeted(&served.socket).await;
        send(&mut write, 2, Slow::NAME, json!({})).await;
        let admitted = within(Duration::from_secs(5), served.probe.slow_started.notified())
            .await
            .is_ok();
        served.core.request_shutdown();
        served.stop.send_replace(true);
        let (joined_on_time, result) =
            joined_within(Duration::from_secs(5), &mut served.server).await;
        // Always release and drain the actual owner before any assertion,
        // including the old skipped-hook failure path.
        served.probe.release_slow.notify_one();
        drop((lines, write));
        if result.is_err() {
            if joined_within(Duration::from_secs(5), &mut served.server)
                .await
                .1
                .is_err()
            {
                let _ = served._home.keep();
                panic!("released close-chain fixture did not settle");
            }
        }
        assert!(joined_on_time && admitted);
        assert!(
            matches!(result,Ok(Ok(healthy)) if healthy==!panics),
            "close-chain health {result:?}"
        );
        assert_eq!(earlier.calls.load(Ordering::SeqCst), 1);
        assert_eq!(second.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            payload_drops.load(Ordering::SeqCst),
            0,
            "arbitrary exceptional payload is not dropped during close cleanup"
        );
        assert_eq!(
            served.probe.closed_count(),
            1,
            "later extension notified exactly once"
        );
        assert!(
            served.probe.slow_woken.load(Ordering::SeqCst),
            "actual admitted owner woke from its close signal"
        );
        assert!(served.probe.slow_finished.load(Ordering::SeqCst));
        assert!(!served.probe.slow_dropped.load(Ordering::SeqCst));
        assert_eq!(
            tasks.active(),
            (0, 0),
            "I/O tasks settled before reported failure"
        );
    }
}

#[tokio::test]
async fn a_forwarder_failure_preserves_an_admitted_reply_waiting_for_writer_capacity() {
    for (failed_writer, stopping, failed_child) in [
        (false, false, true),
        (false, true, true),
        (true, false, true),
        (true, true, true),
        // A normal shutdown reply must survive a full queue even when
        // neither connection child has failed.
        (false, true, false),
        (true, true, false),
    ] {
        let (lines, mut outgoing) = mpsc::channel(1);
        lines.send("occupied".to_string()).await.unwrap();
        let (_stop, mut stopped) = watch::channel(stopping);
        let (_failure, mut failed) = watch::channel(failed_child);
        let writer = AtomicBool::new(failed_writer);
        let response = Some(Response::err(
            json!(3),
            RpcError::new(ErrorKind::Internal, "fixture"),
        ));
        let queued = answer_line(&lines, &mut stopped, &mut failed, &writer, response);
        tokio::pin!(queued);
        if failed_writer {
            assert!(
                matches!(
                    futures_util::poll!(&mut queued),
                    std::task::Poll::Ready(false)
                ),
                "failed writer must return on its first poll while capacity remains full"
            );
            assert_eq!(outgoing.recv().await.as_deref(), Some("occupied"));
            assert!(outgoing.try_recv().is_err());
        } else {
            assert!(
                futures_util::poll!(&mut queued).is_pending(),
                "real response queue starts full"
            );
            assert_eq!(outgoing.recv().await.as_deref(), Some("occupied"));
            assert!(crate::relay::daemon::lifecycle_probe::within(
                Duration::from_secs(2),
                &mut queued
            )
            .await
            .expect("bounded admitted response queue"));
            let line = crate::relay::daemon::lifecycle_probe::within(
                Duration::from_secs(2),
                outgoing.recv(),
            )
            .await
            .expect("successful queue result must contain the actual reply")
            .expect("response channel remains live");
            let sent: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(sent["id"], 3);
        }
    }
}

#[test]
fn only_known_nonpanicking_payload_types_are_reclaimed() {
    struct Unknown(Arc<AtomicUsize>);
    impl Drop for Unknown {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("must not drop unknown payload");
        }
    }
    assert!(discard_panic_payload(Box::new(String::from("owned panic"))));
    assert!(discard_panic_payload(Box::new("static panic")));
    let dropped = Arc::new(AtomicUsize::new(0));
    assert!(!discard_panic_payload(Box::new(Unknown(dropped.clone()))));
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn lagged_greeted_forwarders_replay_the_original_shutdown_exactly_once() {
    use crate::relay::daemon::lifecycle_probe::{core as fixture, within};
    for lagged in [false, true] {
        for status_topic in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let (core, _signals) = fixture(home.path(), Plugins::default());
            let events = core.hub().subscribe();
            let mut witness = core.hub().subscribe();
            if lagged {
                for _ in 0..300 {
                    core.hub()
                        .activity(crate::relay::state::Level::Info, "before shutdown");
                }
            }
            core.hub().shutting_down();
            let original = core
                .hub()
                .shutdown_event()
                .expect("actual Hub terminal publication");
            if lagged {
                for _ in 0..300 {
                    core.hub()
                        .activity(crate::relay::state::Level::Info, "after shutdown");
                }
            }
            let actual_lag = !lagged
                || matches!(
                    witness.try_recv(),
                    Err(broadcast::error::TryRecvError::Lagged(_))
                );
            let topics = Arc::new(Mutex::new(if status_topic {
                HashSet::from([Topic::Status])
            } else {
                HashSet::new()
            }));
            let (_greeted, greeted) = watch::channel(true);
            let (lines, mut received) = mpsc::channel(4);
            let mut forwarding =
                tokio::spawn(forward_events(core.clone(), events, topics, greeted, lines));
            let line = within(Duration::from_secs(2), received.recv()).await;
            let (joined_on_time, joined) =
                joined_within(Duration::from_secs(2), &mut forwarding).await;
            if joined.is_err() {
                forwarding.abort();
                let _ = joined_within(Duration::from_secs(2), &mut forwarding).await;
            }
            let extra = received.try_recv().ok();
            assert!(actual_lag);
            assert!(
                joined_on_time && matches!(joined, Ok(Ok(()))),
                "terminal forwarder exits normally: {joined:?}"
            );
            let notification: Value =
                serde_json::from_str(&line.expect("bounded notice").expect("notice before EOF"))
                    .unwrap();
            assert_eq!(
                notification["params"],
                serde_json::to_value(original).unwrap()
            );
            assert!(
                extra.is_none(),
                "no status replay or duplicate terminal notice after shutdown"
            );
        }
    }
}

struct PanicPayloadMethod(Arc<AtomicUsize>);
struct PayloadCall;
impl Method for PayloadCall {
    const NAME: &'static str = "test.payload-panic";
    type Params = NoParams;
    type Result = Done;
}
impl MethodExtension for PanicPayloadMethod {
    fn specs(&self) -> Vec<MethodSpec> {
        vec![MethodSpec::of::<PayloadCall>(Availability::Always)]
    }
    fn call<'a>(
        &'a self,
        _: &'a Arc<Core>,
        _: &'a CallContext,
        method: &'a str,
        _: Value,
    ) -> BoxFuture<'a, Option<Result<Value, RpcError>>> {
        Box::pin(async move {
            if method != PayloadCall::NAME {
                return None;
            }
            struct Payload(Arc<AtomicUsize>);
            impl Drop for Payload {
                fn drop(&mut self) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    panic!("dangerous extension payload Drop");
                }
            }
            std::panic::panic_any(Payload(self.0.clone()));
        })
    }
}
// These probes return failures as data so the actual server owner is always
// stopped and joined (or its backing retained) before a predicate can panic.
async fn fixture_write_call(
    write: &mut Write,
    id: u64,
    method: &str,
    params: Value,
) -> Result<(), &'static str> {
    let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    write
        .write_all(format!("{request}\n").as_bytes())
        .await
        .map_err(|_| "fixture request write")
}
async fn fixture_read_value(lines: &mut Lines) -> Result<Value, &'static str> {
    let line = lines
        .next_line()
        .await
        .map_err(|_| "fixture response read")?
        .ok_or("fixture response EOF")?;
    serde_json::from_str(&line).map_err(|_| "fixture response JSON")
}
async fn fixture_greeted(socket: &std::path::Path) -> Result<(Lines, Write), &'static str> {
    let stream = CoreStream::connect(socket)
        .await
        .map_err(|_| "fixture connection")?;
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    fixture_write_call(
        &mut write,
        1,
        "hello",
        json!({"bridge_version":BRIDGE_VERSION}),
    )
    .await?;
    let hello = fixture_read_value(&mut lines).await?;
    if hello["id"] != 1 || hello.get("error").is_some() {
        return Err("fixture hello response");
    }
    Ok((lines, write))
}
async fn fixture_server_settled(mut served: Served) -> (bool, Option<Result<bool, ()>>) {
    served.core.request_shutdown();
    let _ = served.stop.send(true);
    let (on_time, first) = joined_within(Duration::from_secs(5), &mut served.server).await;
    let joined = match first {
        Ok(joined) => Some(joined),
        // Only pending handles can be awaited a second time; a late ready
        // value was consumed and retains its original false timely flag.
        Err(_) => joined_within(Duration::from_secs(5), &mut served.server)
            .await
            .1
            .ok(),
    };
    let outcome = match joined {
        Some(Ok(healthy)) => Some(Ok(healthy)),
        Some(Err(error)) => {
            if error.is_panic() {
                discard_panic_payload(error.into_panic());
            }
            Some(Err(()))
        }
        None => {
            let _ = served._home.keep();
            None
        }
    };
    (on_time, outcome)
}

#[tokio::test]
async fn an_extension_panic_payload_cannot_stop_the_bridge_accept_loop() {
    use crate::relay::daemon::lifecycle_probe::within;
    let Some(containment) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "an_extension_panic_payload_cannot_stop_the_bridge_accept_loop"
        ),
        Duration::from_secs(30),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&containment);
    let dropped = Arc::new(AtomicUsize::new(0));
    let served = serve_with_preceding(vec![Arc::new(PanicPayloadMethod(dropped.clone()))]);
    let first_ended = within(Duration::from_secs(2), async {
        let (mut first, mut write) = fixture_greeted(&served.socket).await?;
        fixture_write_call(&mut write, 2, PayloadCall::NAME, json!({})).await?;
        loop {
            match first.next_line().await {
                Ok(None) => break Ok::<_, &'static str>(true),
                Err(_) => break Err("first connection read"),
                _ => {}
            }
        }
    })
    .await;
    let next = within(Duration::from_secs(2), async {
        let (mut lines, mut write) = fixture_greeted(&served.socket).await?;
        fixture_write_call(&mut write, 3, Ping::NAME, json!({})).await?;
        fixture_read_value(&mut lines).await
    })
    .await;
    let (joined_on_time, settled) = fixture_server_settled(served).await;
    assert!(joined_on_time && matches!(first_ended, Ok(Ok(true))));
    assert_eq!(
        settled,
        Some(Ok(false)),
        "the normal supervisor reports child failure; supervisor JoinError remains distinct"
    );
    let next = next
        .expect("next actual connection observed in time")
        .expect("next actual connection remains served");
    assert_eq!(next["id"], 3);
    assert_eq!(next["result"], json!({}));
    assert!(next.get("error").is_none(), "next Ping actually succeeds");
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        0,
        "arbitrary Drop code never runs in the supervisor or assertion unwind"
    );
    crate::relay::op_sender::fifo_test_child::complete(&containment);
}

#[tokio::test]
async fn n38_closed_response_receiver_never_polls_a_queued_native_workspace_reclaim() {
    use crate::relay::daemon::lifecycle_probe::{core as fixture_core, within};
    struct Reclaim(Arc<AtomicUsize>);
    impl crate::relay::settings_watch::SettingsExtension for Reclaim {
        fn get(&self) -> serde_json::Map<String, Value> {
            serde_json::Map::new()
        }
        fn set(&self, _: &str, _: &Value) -> Option<Result<(), String>> {
            None
        }
        fn reclaim(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    for writer_gone in [false, true] {
        let home = crate::relay::daemon::watcher_write_probe::RetainedHome::new();
        let reclaimed = Arc::new(AtomicUsize::new(0));
        let (core, _signals) = fixture_core(
            home.path(),
            Plugins {
                settings: vec![Arc::new(Reclaim(reclaimed.clone()))],
                ..Plugins::default()
            },
        );
        let (lines, receiver) = mpsc::channel(1);
        let receiver = if writer_gone {
            drop(receiver);
            None
        } else {
            Some(receiver)
        };
        let (_failed, mut child_failed) = watch::channel(false);
        let writer_failed = AtomicBool::new(false);
        let context = CallContext::default();
        let mut closed = Closed::new(core.clone(), context);
        let mut close_hook_failed = false;
        let mut session = Session {
            greeted: true,
            topics: Arc::new(std::sync::Mutex::new(HashSet::new())),
            context,
            closed: true,
        };
        let line = serde_json::to_vec(
            &json!({"jsonrpc":"2.0","id":38,"method":method::WorkspaceVerify::NAME,"params":{}}),
        )
        .unwrap();
        let result = within(
            Duration::from_secs(5),
            queued_response(
                handle_line(&core, &mut session, &line),
                &lines,
                &mut child_failed,
                &writer_failed,
                &mut closed,
                &mut close_hook_failed,
            ),
        )
        .await;
        let observed = reclaimed.load(Ordering::SeqCst);
        core.request_shutdown();
        core.stop().await;
        drop(receiver);
        assert!(result.is_ok() && !close_hook_failed);
        assert_eq!(result.unwrap().is_some(), !writer_gone);
        assert_eq!(
            observed,
            usize::from(!writer_gone),
            "real native reclaim starts only while its actual response receiver remains open"
        );
        home.finish();
    }
}

#[tokio::test]
async fn n38_response_receiver_close_after_first_poll_keeps_the_admitted_handler_owned() {
    use crate::relay::daemon::lifecycle_probe::{core as fixture_core, within};
    let home = crate::relay::daemon::watcher_write_probe::RetainedHome::new();
    let (core, _signals) = fixture_core(home.path(), Plugins::default());
    let (lines, receiver) = mpsc::channel(1);
    let (_failed, mut child_failed) = watch::channel(false);
    let writer_failed = AtomicBool::new(false);
    let mut closed = Closed::new(core.clone(), CallContext::default());
    let mut close_hook_failed = false;
    let entered = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    let (release, released) = tokio::sync::oneshot::channel();
    let outcome = {
        let handling = async {
            entered.store(true, Ordering::SeqCst);
            let _ = released.await;
            finished.store(true, Ordering::SeqCst);
            None
        };
        let response = queued_response(
            handling,
            &lines,
            &mut child_failed,
            &writer_failed,
            &mut closed,
            &mut close_hook_failed,
        );
        tokio::pin!(response);
        let admitted =
            futures_util::poll!(&mut response).is_pending() && entered.load(Ordering::SeqCst);
        drop(receiver);
        let retained =
            futures_util::poll!(&mut response).is_pending() && !finished.load(Ordering::SeqCst);
        let _ = release.send(());
        let result = within(Duration::from_secs(5), &mut response).await;
        (admitted, retained, result)
    };
    core.request_shutdown();
    core.stop().await;
    assert!(outcome.0 && outcome.1 && matches!(outcome.2, Ok(None)));
    assert!(finished.load(Ordering::SeqCst) && !close_hook_failed);
    home.finish();
}

#[tokio::test]
async fn n41_greeted_forwarders_replay_shutdown_without_a_live_event_or_lag() {
    use crate::relay::daemon::lifecycle_probe::{core as fixture, within};
    for late_subscription in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let (core, _signals) = fixture(home.path(), Plugins::default());
        if late_subscription {
            core.hub().shutting_down();
        }
        let events = core.hub().subscribe();
        let (greeted_tx, greeted_rx) = watch::channel(false);
        let (lines, mut received) = mpsc::channel(4);
        let forward = forward_events(
            core.clone(),
            events,
            Arc::new(Mutex::new(HashSet::new())),
            greeted_rx,
            lines,
        );
        tokio::pin!(forward);
        let initially_pending = futures_util::poll!(&mut forward).is_pending();
        if !late_subscription {
            core.hub().shutting_down();
        }
        // Force the real forwarder to consume any available pre-hello event.
        // The late-subscription phase has no event and no Lagged condition.
        let pre_greeting_pending =
            initially_pending && futures_util::poll!(&mut forward).is_pending();
        let none_before_hello = received.try_recv().is_err();
        let original = core.hub().shutdown_event();
        let _ = greeted_tx.send(true);
        let settled = if pre_greeting_pending {
            within(Duration::from_secs(2), &mut forward).await.is_ok()
        } else {
            false // a completed future is already consumed; never poll again
        };
        drop(forward);
        let notice = received
            .try_recv()
            .ok()
            .and_then(|line| serde_json::from_str::<Value>(&line).ok());
        let extra = received.try_recv().ok();
        assert!(initially_pending && pre_greeting_pending && none_before_hello && settled);
        assert_eq!(
            notice.map(|v| v["params"].clone()),
            original.and_then(|event| serde_json::to_value(event).ok())
        );
        assert!(
            extra.is_none(),
            "original terminal event appears once, with no status replay"
        );
    }
}

#[tokio::test]
async fn n41_a_new_actual_connection_gets_retained_shutdown_after_hello() {
    use crate::relay::daemon::lifecycle_probe::within;
    let Some(containment) = crate::relay::op_sender::fifo_test_child::home_with_clean_tls_budget(
        concat!(
            module_path!(),
            "::",
            "n41_a_new_actual_connection_gets_retained_shutdown_after_hello"
        ),
        Duration::from_secs(30),
    ) else {
        return;
    };
    crate::relay::op_sender::fifo_test_child::loading(&containment);
    let served = serve();
    // Keep this fixture's accept loop live across actual terminal Hub
    // publication. This exercises late event subscription and wire ordering,
    // without claiming a composed Core watch-write scheduling witness.
    served.core.hub().shutting_down();
    let original = served.core.hub().shutdown_event();
    let observed = within(Duration::from_secs(3), async {
        let (mut lines, write) = fixture_greeted(&served.socket).await?;
        let notice = fixture_read_value(&mut lines).await?;
        drop((lines, write));
        Ok::<_, &'static str>(notice)
    })
    .await;
    let (timely, outcome) = fixture_server_settled(served).await;
    assert!(
        timely && outcome == Some(Ok(true)),
        "actual connection owner settles normally"
    );
    let notice = observed
        .expect("late connection completes within deadline")
        .expect("real hello then shutdown notice");
    assert_eq!(
        Some(notice["params"].clone()),
        original.and_then(|event| serde_json::to_value(event).ok())
    );
    crate::relay::op_sender::fifo_test_child::complete(&containment);
}
