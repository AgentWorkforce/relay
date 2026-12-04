//! An in-process fake of the Relaycast surface the core uses: HTTP routes and
//! the direct node socket on one loopback port, as the real origin serves
//! both, plus the relayfile-cloud routes integrations use. Nothing leaves the
//! machine.
//!
//! It keeps a small world: agents (registered with the workspace key), each
//! agent's delivery queue, channels, webhooks, subscriptions, and DMs with
//! their conversations. Answers have the shapes the SDK decodes.

#![allow(dead_code)]

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

pub const WORKSPACE_KEY: &str = "rk_live_node0000";

/// Records `key` at `base_url` as the signed-in account's workspace in the
/// agent store under `data_dir`, keeping whatever else the store holds.
pub fn sign_in_store(data_dir: &std::path::Path, key: &str, base_url: &str) {
    std::fs::create_dir_all(data_dir).unwrap();
    let path = data_dir.join("injectable-agents.json");
    let mut store: Value = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({}));
    if store.get("cloud").is_none_or(Value::is_null) {
        store["cloud"] = json!({"key": key, "baseURL": base_url, "workspaceID": "rw_fake"});
    }
    std::fs::write(path, store.to_string()).unwrap();
}
pub const CREATED_AT: &str = "2026-09-29T12:00:00Z";

#[derive(Clone, Debug)]
pub struct Recorded {
    pub received_at: std::time::Instant,
    pub method: String,
    pub path: String,
    pub query: String,
    pub authorization: Option<String>,
    pub idempotency_key: Option<String>,
    /// `X-Relaycast-Origin-Client` and `X-Relaycast-Origin-Version`.
    pub origin: (Option<String>, Option<String>),
    pub body: Value,
}

pub struct Behaviour {
    /// Status for `GET /v1/workspace` (200 answers with a workspace).
    pub workspace_status: u16,
    /// Status for `POST /v1/agent/node-token`.
    pub node_token_status: u16,
    /// Whether `node.register` gets an accepting reply.
    pub reply_to_register: bool,
    pub acknowledge_presence: bool,
    /// The minted node's name, which every register and heartbeat frame
    /// carries.
    pub node_name: String,
    /// After replying to `node.register`, the socket stays open but is never
    /// read again: a wedged peer.
    pub stall_after_register: bool,
    /// Status for the node socket's upgrade: 101 accepts it, anything else
    /// refuses it with that status (401: the node token is not current).
    pub socket_status: u16,
    /// The `Retry-After` a refused upgrade carries.
    pub socket_retry_after: Option<String>,
    /// Closes every socket right after replying to `node.register`, with
    /// this close code: a gateway shedding sockets.
    pub close_after_register: Option<u16>,
    /// The reason that close carries.
    pub close_reason: String,
    /// How long the socket is held, unread, before that close: a refused
    /// register is held about 30 s.
    pub close_delay: Duration,
    /// Refuses `node.register` with an `ok: false` reply carrying this
    /// error code (`provider_instance_conflict` is a 409).
    pub refuse_register: Option<String>,
    /// The `retry_after_ms` that refusal carries.
    pub refuse_retry_after_ms: Option<u64>,
}

impl Default for Behaviour {
    fn default() -> Behaviour {
        Behaviour {
            workspace_status: 200,
            node_token_status: 200,
            reply_to_register: true,
            acknowledge_presence: false,
            node_name: "desk".into(),
            stall_after_register: false,
            socket_status: 101,
            socket_retry_after: None,
            close_after_register: None,
            close_reason: String::new(),
            close_delay: Duration::ZERO,
            refuse_register: None,
            refuse_retry_after_ms: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub token: String,
    pub address: String,
    pub metadata: Value,
    pub kind: String,
    /// Relaycast's derived status: `active` unless a test sets it.
    pub status: String,
    pub last_seen: String,
    /// Whether `address` names a node; `false` is an agent registered
    /// without one (SDK, MCP), listed with a null address.
    pub hosted: bool,
}

impl Agent {
    /// The agent as `GET /v1/agents` lists it.
    fn record(&self) -> Value {
        json!({"id": self.id, "name": self.name, "type": self.kind, "status": self.status,
            "address": if self.hosted { json!(self.address) } else { Value::Null },
            "metadata": self.metadata, "last_seen": self.last_seen})
    }

    /// The agent as `GET /v1/agents/{name}` details it: with the deliveries
    /// Relaycast still holds for it.
    fn detail(&self, world: &World) -> Value {
        let mut record = self.record();
        record["pending_deliveries"] = world
            .deliveries
            .get(&self.name)
            .into_iter()
            .flatten()
            .filter(|d| d.state == "queued" || d.state == "delivered")
            .map(|d| json!({"id": d.item["id"], "message_id": d.item["message_id"], "status": d.state}))
            .collect();
        record
    }
}

#[derive(Clone, Debug)]
pub struct QueuedDelivery {
    pub item: Value,
    /// `queued`, `acked` or `failed`.
    pub state: String,
    pub retryable: Option<bool>,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct StoredMessage {
    pub id: String,
    pub conversation: String,
    /// Canonical channel retained from the send/first queued delivery, so
    /// replies do not infer a private DM from their new sender/recipient pair.
    pub channel_id: Option<String>,
    /// An explicit null-channel fixture override, distinct from an as-yet
    /// unqueued message whose default conversation channel is not known.
    pub null_channel: bool,
    /// Recorded when the fixture creates a channel post; retained after channel deletion.
    pub is_channel_message: bool,
    pub sender: String,
    pub recipient: String,
    pub text: String,
    pub thread_id: Option<String>,
    pub created_at: String,
    /// `{file_id, filename, content_type, size_bytes}` for each file sent.
    pub attachments: Vec<Value>,
}

/// A file uploaded to (or seeded in) the fake.
#[derive(Clone, Debug)]
pub struct FakeFile {
    pub id: String,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: u64,
    /// `pending` until completed.
    pub status: String,
    pub bytes: Option<Vec<u8>>,
    /// The `Content-Type` the bytes were `PUT` with.
    pub put_content_type: Option<String>,
}

#[derive(Default)]
struct World {
    agents: BTreeMap<String, Agent>,
    next: u32,
    native_settlement: bool,
    /// Queue items by agent name.
    deliveries: BTreeMap<String, Vec<QueuedDelivery>>,
    /// Channel name → (id, member names).
    channels: BTreeMap<String, (String, Vec<String>)>,
    webhooks: BTreeMap<String, Value>,
    subscriptions: BTreeMap<String, Value>,
    messages: Vec<StoredMessage>,
    /// 1:1 conversation id → its original pair (names) and the agents
    /// added to it besides them (`POST /v1/dm/{id}/participants`), as
    /// (name, id). The id is only a lookup key: names may hold `_`.
    added_participants: BTreeMap<String, ((String, String), Vec<(String, String)>)>,
    /// relayfile-cloud subscriptions by id.
    relayfile: BTreeMap<String, Value>,
    files: BTreeMap<String, FakeFile>,
    /// Agent names whose deletion fails with 503.
    undeletable: Vec<String>,
    /// Deliveries whose ack and fail answer 503.
    unsettleable: Vec<String>,
    /// `METHOD /path` requests that answer 503; a trailing `*` matches any
    /// rest of the path.
    failing: Vec<String>,
    /// relaygate's side of the agents enrolled through `POST /v1/register`.
    gate: Gate,
    /// `GET /v1/workspace/leaders`'s data, once set; 404 before.
    leaders: Option<Value>,
}

/// What the fake relaygate keeps: each enrolled name's recovery proof and
/// gid, and when each `rg_` token it issued expires. A token not current
/// for its agent (renewed, expired, or the agent deleted) is answered 401
/// `relaygate_unauthenticated` on every path.
#[derive(Default)]
struct Gate {
    recoveries: BTreeMap<String, (String, u64)>,
    expiries: BTreeMap<String, chrono::DateTime<chrono::Utc>>,
    /// How long an issued token lives; one hour when unset.
    ttl: Option<chrono::TimeDelta>,
    next_gid: u64,
    /// Registers are carried out, then answered 503 as if the answer was
    /// lost on the way back.
    lose_register_replies: bool,
    /// Name-scoped Gate registration-row IDs; authenticated/conversation actors keep Agent.id.
    registration_agent_ids: BTreeMap<String, String>,
}

#[derive(Default)]
struct Shared {
    behaviour: Behaviour,
    base_url: String,
    requests: Vec<Recorded>,
    frames: Vec<Value>,
    sockets: Vec<mpsc::UnboundedSender<SocketCommand>>,
    socket_queries: Vec<String>,
    /// Upgrades refused with `socket_status`.
    refused_upgrades: u32,
    /// Sockets the client closed before the server did.
    client_closes: u32,
    minted: u32,
    world: World,
    /// `METHOD /path` requests that wait for `true` before they are
    /// answered.
    holds: BTreeMap<String, watch::Receiver<bool>>,
    /// How many requests each hold has parked.
    held: BTreeMap<String, u32>,
    /// Explicit API errors for pacing tests; healthy routes are unchanged.
    api_errors: BTreeMap<String, (u16, String)>,
    /// Finite per-request error sequence, consumed only by actual HTTP routing.
    api_error_sequences: BTreeMap<String, std::collections::VecDeque<(u16, String)>>,
    /// The `Retry-After` every error from `api_errors` carries, if any.
    api_retry_after: Option<String>,
    /// Test-only Cloud answer for the post-send Skip voice attestation route.
    voice_attestation: Option<Value>,
}

enum SocketCommand {
    Send(Value),
    /// Close, with this close code if any.
    Close(Option<u16>),
}

pub struct FakeRelaycast {
    pub base_url: String,
    shared: Arc<Mutex<Shared>>,
    task: JoinHandle<()>,
}

impl Drop for FakeRelaycast {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn delivery_by_id(world: &World, id: &str) -> Option<QueuedDelivery> {
    world
        .deliveries
        .values()
        .flatten()
        .find(|delivery| delivery.item["id"] == id)
        .cloned()
}

// The public fixture override and handler regression use this same operation.
// The exact canonical message must retain explicit null after delivery pruning.
fn clear_message_delivery_channel(world: &mut World, id: &str) {
    let message_id = {
        let delivery = world
            .deliveries
            .values_mut()
            .flatten()
            .find(|d| d.item["id"] == id)
            .expect("delivery exists");
        let message_id = delivery.item["message_id"]
            .as_str()
            .expect("delivery message ID")
            .to_string();
        delivery.item["channel_id"] = Value::Null;
        delivery.item["message"]["channel_id"] = Value::Null;
        message_id
    };
    if let Some(message) = world.messages.iter_mut().find(|m| m.id == message_id) {
        message.channel_id = None;
        message.null_channel = true;
    }
}

impl FakeRelaycast {
    pub async fn start(behaviour: Behaviour) -> FakeRelaycast {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let shared = Arc::new(Mutex::new(Shared {
            behaviour,
            base_url: base_url.clone(),
            ..Shared::default()
        }));
        let accept_shared = shared.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(serve(stream, accept_shared.clone()));
            }
        });
        FakeRelaycast {
            base_url,
            shared,
            task,
        }
    }

    pub fn set_node_token_status(&self, status: u16) {
        self.shared.lock().unwrap().behaviour.node_token_status = status;
    }

    pub fn set_socket_status(&self, status: u16) {
        self.shared.lock().unwrap().behaviour.socket_status = status;
    }

    pub fn set_socket_retry_after(&self, retry_after: Option<&str>) {
        self.shared.lock().unwrap().behaviour.socket_retry_after = retry_after.map(str::to_string);
    }

    pub fn set_refuse_register(&self, refuse: Option<&str>) {
        let refuse = refuse.map(str::to_string);
        self.shared.lock().unwrap().behaviour.refuse_register = refuse;
    }

    pub fn set_close_after_register(&self, code: Option<u16>) {
        self.shared.lock().unwrap().behaviour.close_after_register = code;
    }

    /// Sockets the client closed before the server did.
    pub fn client_closes(&self) -> u32 {
        self.shared.lock().unwrap().client_closes
    }

    /// Upgrades refused so far.
    pub fn refused_upgrades(&self) -> u32 {
        self.shared.lock().unwrap().refused_upgrades
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.shared.lock().unwrap().requests.clone()
    }

    pub fn set_voice_attestation(&self, response: Value) {
        self.shared.lock().unwrap().voice_attestation = Some(response);
    }

    /// Requests to `method path`.
    pub fn calls(&self, method: &str, path: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.method == method && r.path == path)
            .collect()
    }

    /// Own a live recorded log, including after this fake is dropped. Drop
    /// stops the accept task but does not join connection handlers: a held
    /// request released later can still append. Callers must separately prove
    /// relevant requests completed before treating a snapshot as final.
    pub fn call_recorder(&self) -> impl Fn(&str, &str) -> Vec<Recorded> + Send + 'static {
        let shared = self.shared.clone();
        move |method, path| {
            shared
                .lock()
                .unwrap()
                .requests
                .iter()
                .filter(|call| call.method == method && call.path == path)
                .cloned()
                .collect()
        }
    }

    pub fn minted(&self) -> u32 {
        self.shared.lock().unwrap().minted
    }

    /// Emulate a server that can confirm agent presence on the node socket.
    pub fn acknowledge_presence(&self, enabled: bool) {
        self.shared.lock().unwrap().behaviour.acknowledge_presence = enabled;
    }

    /// Frames every socket has sent the fake, in arrival order.
    pub fn frames(&self) -> Vec<Value> {
        self.shared.lock().unwrap().frames.clone()
    }

    pub fn socket_queries(&self) -> Vec<String> {
        self.shared.lock().unwrap().socket_queries.clone()
    }

    /// Sends `frame` on the newest open socket.
    pub fn push(&self, frame: Value) {
        if let Some(socket) = self.shared.lock().unwrap().sockets.last() {
            let _ = socket.send(SocketCommand::Send(frame));
        }
    }

    /// Closes the newest open socket from the server side.
    pub fn close_socket(&self) {
        if let Some(socket) = self.shared.lock().unwrap().sockets.last() {
            let _ = socket.send(SocketCommand::Close(None));
        }
    }

    /// Closes the newest open socket from the server side with `code`.
    pub fn close_socket_with(&self, code: u16) {
        if let Some(socket) = self.shared.lock().unwrap().sockets.last() {
            let _ = socket.send(SocketCommand::Close(Some(code)));
        }
    }

    /// Waits until `condition` holds, polling the recorded state.
    pub async fn wait_for(&self, what: &str, condition: impl Fn(&FakeRelaycast) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !condition(self) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    // The world.

    pub fn agent(&self, name: &str) -> Option<Agent> {
        self.shared.lock().unwrap().world.agents.get(name).cloned()
    }

    pub fn agent_names(&self) -> Vec<String> {
        self.shared
            .lock()
            .unwrap()
            .world
            .agents
            .keys()
            .cloned()
            .collect()
    }

    /// Adds an agent registered elsewhere (a teammate, a person).
    pub fn seed_agent(&self, name: &str, kind: &str, metadata: Value) -> Agent {
        let mut shared = self.shared.lock().unwrap();
        create_agent(&mut shared.world, name, "elsewhere", metadata, kind)
    }

    /// Sets the presence Relaycast reports for `name`.
    pub fn set_presence(&self, name: &str, status: &str, last_seen: &str, hosted: bool) {
        let mut shared = self.shared.lock().unwrap();
        let agent = shared.world.agents.get_mut(name).expect("a seeded agent");
        agent.status = status.into();
        agent.last_seen = last_seen.into();
        agent.hosted = hosted;
    }

    /// Marks `name`'s queued deliveries handed to its host, unacknowledged.
    pub fn hand_over(&self, name: &str) {
        let mut shared = self.shared.lock().unwrap();
        for delivery in shared.world.deliveries.get_mut(name).into_iter().flatten() {
            if delivery.state == "queued" {
                delivery.state = "delivered".into();
            }
        }
    }

    /// Settles `name`'s deliveries as its host acknowledging them would.
    pub fn acknowledge_all(&self, name: &str) {
        let mut shared = self.shared.lock().unwrap();
        for delivery in shared.world.deliveries.get_mut(name).into_iter().flatten() {
            delivery.state = "acked".into();
        }
    }

    /// Queues a DM from `sender` to `recipient` as Relaycast would,
    /// returning `(delivery id, message id)`.
    /// Records a 1:1 conversation between `a` and `b`, as if they had
    /// messaged, without queueing anything.
    pub fn seed_conversation(&self, a: &str, b: &str) {
        let mut shared = self.shared.lock().unwrap();
        store_message(&mut shared.world, a, b, "(earlier)", None);
    }

    /// Adds `third` to the 1:1 conversation of `a` and `b`, as Relaycast's
    /// `POST /v1/dm/{id}/participants` does without checking its type.
    pub fn add_dm_participant(&self, a: &str, b: &str, third: &str) {
        add_participant(&self.shared, a, b, third);
    }

    /// [`FakeRelaycast::add_dm_participant`], usable from another task.
    pub fn participant_adder(&self) -> impl Fn(&str, &str, &str) + Send + Sync + 'static {
        let shared = self.shared.clone();
        move |a, b, third| add_participant(&shared, a, b, third)
    }

    pub fn send_dm(&self, sender: &str, recipient: &str, text: &str) -> (String, String) {
        self.queue(recipient, "dm", None, sender, text)
    }

    /// [`FakeRelaycast::send_dm`] carrying its 1:1 conversation's channel
    /// (`dmch_<key>` for conversation `dm_<key>`), as Relaycast's queue does:
    /// what a reply beneath it is checked against (relay#2331).
    pub fn send_private_dm(&self, sender: &str, recipient: &str, text: &str) -> (String, String) {
        let conversation = conversation_id(sender, recipient);
        let channel = format!("dmch_{}", &conversation["dm_".len()..]);
        self.queue(recipient, "dm", Some(&channel), sender, text)
    }

    /// Queues DMs from `sender` to `recipient` together, so no fetch sees
    /// only some of them; returns each `(delivery id, message id)` in order.
    pub fn send_dms(&self, sender: &str, recipient: &str, texts: &[&str]) -> Vec<(String, String)> {
        let mut shared = self.shared.lock().unwrap();
        texts
            .iter()
            .map(|text| {
                let message = store_message(&mut shared.world, sender, recipient, text, None);
                let id = queue(&mut shared.world, recipient, &message, "dm", None);
                (id, message.id)
            })
            .collect()
    }

    /// Queues a delivery for `agent`, returning `(delivery id, message id)`.
    pub fn queue(
        &self,
        agent: &str,
        reason: &str,
        channel_id: Option<&str>,
        sender: &str,
        text: &str,
    ) -> (String, String) {
        let mut shared = self.shared.lock().unwrap();
        let message = store_message(&mut shared.world, sender, agent, text, None);
        let id = queue(&mut shared.world, agent, &message, reason, channel_id);
        (id, message.id)
    }

    /// [`FakeRelaycast::queue`], usable while the harness is borrowed.
    pub fn queuer(&self) -> impl Fn(&str, &str, Option<&str>, &str, &str) -> (String, String) {
        let shared = self.shared.clone();
        move |agent, reason, channel_id, sender, text| {
            let mut shared = shared.lock().unwrap();
            let message = store_message(&mut shared.world, sender, agent, text, None);
            let id = queue(&mut shared.world, agent, &message, reason, channel_id);
            (id, message.id)
        }
    }

    /// Queues a channel post in the thread beneath `thread` for `agent`,
    /// returning `(delivery id, message id)`.
    pub fn queue_in_thread(
        &self,
        agent: &str,
        channel_id: &str,
        sender: &str,
        text: &str,
        thread: &str,
    ) -> (String, String) {
        let mut shared = self.shared.lock().unwrap();
        let message = store_message(&mut shared.world, sender, agent, text, Some(thread.into()));
        let id = queue(
            &mut shared.world,
            agent,
            &message,
            "message",
            Some(channel_id),
        );
        (id, message.id)
    }

    /// A completed file, as if another agent had uploaded it; its id.
    pub fn seed_file(&self, filename: &str, content_type: &str, bytes: &[u8]) -> String {
        let mut shared = self.shared.lock().unwrap();
        shared.world.next += 1;
        let id = format!("file_{}", shared.world.next);
        shared.world.files.insert(
            id.clone(),
            FakeFile {
                id: id.clone(),
                filename: filename.into(),
                content_type: content_type.into(),
                size_bytes: bytes.len() as u64,
                status: "complete".into(),
                bytes: Some(bytes.to_vec()),
                put_content_type: None,
            },
        );
        id
    }

    pub fn file(&self, id: &str) -> Option<FakeFile> {
        self.shared.lock().unwrap().world.files.get(id).cloned()
    }

    /// A channel with the named agents already joined.
    pub fn seed_channel(&self, name: &str, members: &[&str]) {
        self.shared.lock().unwrap().world.channels.insert(
            name.to_string(),
            (
                format!("ch_{name}"),
                members.iter().map(|member| member.to_string()).collect(),
            ),
        );
    }

    /// Queues a DM carrying `files` (ids) as Relaycast would.
    pub fn send_dm_with_files(
        &self,
        sender: &str,
        recipient: &str,
        text: &str,
        files: &[&str],
    ) -> (String, String) {
        let mut shared = self.shared.lock().unwrap();
        let attachments = files
            .iter()
            .filter_map(|id| attachment_json(&shared.world, id))
            .collect();
        let mut message = store_message(&mut shared.world, sender, recipient, text, None);
        message.attachments = attachments;
        if let Some(last) = shared.world.messages.last_mut() {
            last.attachments = message.attachments.clone();
        }
        let id = queue(&mut shared.world, recipient, &message, "dm", None);
        (id, message.id)
    }

    pub fn set_native_settlement(&self, enabled: bool) {
        self.shared.lock().unwrap().world.native_settlement = enabled;
    }

    pub fn delivery_state(&self, id: &str) -> Option<QueuedDelivery> {
        delivery_by_id(&self.shared.lock().unwrap().world, id)
    }

    /// A passive snapshot reader owned by a restart edit callback.
    pub fn delivery_state_observer(
        &self,
        id: &str,
    ) -> impl Fn() -> Option<QueuedDelivery> + Send + Sync + 'static {
        let shared = self.shared.clone();
        let id = id.to_string();
        move || delivery_by_id(&shared.lock().unwrap().world, &id)
    }

    /// Removes a delivery as Relaycast does after its queue lifetime ends.
    pub fn expire_delivery(&self, id: &str) -> bool {
        let mut shared = self.shared.lock().unwrap();
        let before: usize = shared.world.deliveries.values().map(Vec::len).sum();
        for deliveries in shared.world.deliveries.values_mut() {
            deliveries.retain(|delivery| delivery.item["id"] != id);
        }
        shared
            .world
            .deliveries
            .values()
            .map(Vec::len)
            .sum::<usize>()
            != before
    }

    /// Sets a delivery's state; a delivery not `queued` is left out of
    /// queue reads.
    pub fn set_delivery_state(&self, id: &str, state: &str) {
        let mut shared = self.shared.lock().unwrap();
        for delivery in shared.world.deliveries.values_mut().flatten() {
            if delivery.item["id"] == id {
                delivery.state = state.into();
            }
        }
    }

    /// Make a fixture a one-to-one DM, whose channel id is null in Relaycast.
    pub fn clear_delivery_channel(&self, id: &str) {
        let mut shared = self.shared.lock().unwrap();
        clear_message_delivery_channel(&mut shared.world, id);
    }

    /// Removes Relaycast's authenticated sender attribution from a queued
    /// item, for malformed-delivery coverage.
    pub fn clear_delivery_sender(&self, id: &str) {
        let mut shared = self.shared.lock().unwrap();
        let delivery = shared
            .world
            .deliveries
            .values_mut()
            .flatten()
            .find(|delivery| delivery.item["id"] == id)
            .expect("delivery exists");
        delivery.item["message"]["agent_name"] = Value::Null;
        delivery.item["message"]["agent_address"] = Value::Null;
    }

    pub fn messages(&self) -> Vec<StoredMessage> {
        self.shared.lock().unwrap().world.messages.clone()
    }

    pub fn channels(&self) -> Vec<String> {
        self.shared
            .lock()
            .unwrap()
            .world
            .channels
            .keys()
            .cloned()
            .collect()
    }

    pub fn channel_members(&self, name: &str) -> Vec<String> {
        self.shared
            .lock()
            .unwrap()
            .world
            .channels
            .get(name)
            .map(|(_, members)| members.clone())
            .unwrap_or_default()
    }

    pub fn webhook_ids(&self) -> Vec<String> {
        self.shared
            .lock()
            .unwrap()
            .world
            .webhooks
            .keys()
            .cloned()
            .collect()
    }

    pub fn subscription_ids(&self) -> Vec<String> {
        self.shared
            .lock()
            .unwrap()
            .world
            .subscriptions
            .keys()
            .cloned()
            .collect()
    }

    pub fn relayfile_subscriptions(&self) -> Vec<Value> {
        self.shared
            .lock()
            .unwrap()
            .world
            .relayfile
            .values()
            .cloned()
            .collect()
    }

    /// Makes deleting these agents fail with 503.
    pub fn set_undeletable(&self, names: &[&str]) {
        self.shared.lock().unwrap().world.undeletable =
            names.iter().map(|n| n.to_string()).collect();
    }

    /// Parks every `METHOD /path` request matching `request` until the
    /// returned sender sends `true`; the request is answered only then.
    pub fn hold(&self, request: &str) -> watch::Sender<bool> {
        let (release, hold) = watch::channel(false);
        self.shared
            .lock()
            .unwrap()
            .holds
            .insert(request.into(), hold);
        release
    }

    /// How many requests the hold on `request` has parked.
    pub fn held(&self, request: &str) -> u32 {
        self.shared
            .lock()
            .unwrap()
            .held
            .get(request)
            .copied()
            .unwrap_or_default()
    }

    /// Forgets an agent as if Relaycast had already deleted it.
    pub fn forget_agent(&self, name: &str) {
        self.shared.lock().unwrap().world.agents.remove(name);
    }

    /// What `GET /v1/workspace/leaders` answers as its data, with the
    /// workspace key; `None` answers 404, as an engine without leaders.
    pub fn set_leaders(&self, data: Option<Value>) {
        self.shared.lock().unwrap().world.leaders = data;
    }

    /// Makes these `METHOD /path` requests fail with 503; `METHOD
    /// /path?query` fails only that query.
    pub fn set_failing(&self, requests: &[&str]) {
        self.shared.lock().unwrap().world.failing =
            requests.iter().map(|n| n.to_string()).collect();
    }

    pub fn set_api_error_sequence(&self, request: &str, errors: &[(u16, &str)]) {
        self.shared.lock().unwrap().api_error_sequences.insert(
            request.into(),
            errors
                .iter()
                .map(|(status, code)| (*status, (*code).into()))
                .collect(),
        );
    }

    pub fn set_api_error(&self, request: &str, error: Option<(u16, &str)>) {
        let mut shared = self.shared.lock().unwrap();
        if let Some((status, code)) = error {
            shared
                .api_errors
                .insert(request.into(), (status, code.into()));
        } else {
            shared.api_errors.remove(request);
        }
    }

    /// The `Retry-After` header each error set with `set_api_error` carries.
    pub fn set_api_retry_after(&self, retry_after: Option<&str>) {
        self.shared.lock().unwrap().api_retry_after = retry_after.map(str::to_string);
    }

    /// How long the `rg_` tokens the fake relaygate issues from now on live.
    pub fn set_gate_ttl(&self, ttl: Duration) {
        self.shared.lock().unwrap().world.gate.ttl =
            Some(chrono::TimeDelta::from_std(ttl).unwrap());
    }

    /// Opt one named agent in to distinct Gate registration and conversation identities.
    pub fn set_gate_registration_id(&self, name: &str, id: Option<&str>) {
        let mut shared = self.shared.lock().unwrap();
        match id {
            Some(id) => {
                shared
                    .world
                    .gate
                    .registration_agent_ids
                    .insert(name.into(), id.into());
            }
            None => {
                shared.world.gate.registration_agent_ids.remove(name);
            }
        }
    }

    /// Carries out each `POST /v1/register` but answers it 503, as if the
    /// answer was lost on the way back.
    pub fn lose_gate_register_replies(&self, lose: bool) {
        self.shared.lock().unwrap().world.gate.lose_register_replies = lose;
    }

    /// Invalidates the old fixture token without changing the agent's identity.
    pub fn expire_agent_token(&self, name: &str) {
        let mut shared = self.shared.lock().unwrap();
        let agent = shared.world.agents.get_mut(name).unwrap();
        agent.token.push_str("-rotated");
    }

    /// Expires `name`'s current `rg_` token now, as if its lifetime ran out.
    pub fn expire_gate_token(&self, name: &str) {
        let mut shared = self.shared.lock().unwrap();
        let world = &mut shared.world;
        if let Some(agent) = world.agents.get(name) {
            world.gate.expiries.insert(
                agent.token.clone(),
                chrono::Utc::now() - chrono::TimeDelta::seconds(1),
            );
        }
    }

    /// Enrols `name` with `recovery` as a device would have before this
    /// test began; returns its agent id and `rg_` token.
    pub fn seed_gate_agent(&self, name: &str, recovery: &str) -> (String, String) {
        let mut shared = self.shared.lock().unwrap();
        let (status, answer) = gate_register(
            &mut shared.world,
            "sh_at_seeded",
            &json!({"name": name, "recovery": recovery}),
        );
        assert_eq!(status, 200, "{answer}");
        (
            answer["agent_id"].as_str().unwrap().into(),
            answer["token"].as_str().unwrap().into(),
        )
    }

    /// The recovery proof relaygate holds for `name`, if it enrolled.
    pub fn gate_recovery(&self, name: &str) -> Option<String> {
        let shared = self.shared.lock().unwrap();
        shared
            .world
            .gate
            .recoveries
            .get(name)
            .map(|(recovery, _)| recovery.clone())
    }

    /// Makes acks and fails of these deliveries fail with 503.
    pub fn set_unsettleable(&self, ids: &[&str]) {
        self.shared.lock().unwrap().world.unsettleable =
            ids.iter().map(|n| n.to_string()).collect();
    }
}

fn create_agent(world: &mut World, name: &str, prefix: &str, metadata: Value, kind: &str) -> Agent {
    world.next += 1;
    let id = format!("agent_{}", world.next);
    let agent = Agent {
        id: id.clone(),
        name: name.into(),
        token: format!("at_live_{prefix}_{name}_{}", world.next),
        address: format!("{name}@{prefix}-{id}"),
        metadata,
        kind: kind.into(),
        status: "active".into(),
        // Seen as it registers, as Relaycast records it.
        last_seen: chrono::Utc::now().to_rfc3339(),
        hosted: true,
    };
    world.agents.insert(name.into(), agent.clone());
    agent
}

/// Whether `token` is an `rg_` token relaygate issued that is still its
/// agent's current one and has not expired.
fn gate_token_current(world: &World, token: &str) -> bool {
    world.agents.values().any(|a| a.token == token)
        && world
            .gate
            .expiries
            .get(token)
            .is_some_and(|expires| *expires > chrono::Utc::now())
}

/// `POST /v1/register` as relaygate answers it: a device token (`sh_at_`)
/// enrols `name`; the same name with the same recovery proof gets the same
/// agent id and a new token, and the previous token stops working.
fn gate_register(world: &mut World, bearer: &str, body: &Value) -> (u16, Value) {
    if !bearer.starts_with("sh_at_") {
        return error(401, "relaygate_unauthenticated");
    }
    let name = body["name"].as_str().unwrap_or_default().to_string();
    let recovery = body["recovery"].as_str().unwrap_or_default().to_string();
    if name.starts_with("ctl:") {
        return error(403, "relaygate_name_scope");
    }
    let gid = match world.gate.recoveries.get(&name) {
        Some((held, _)) if *held != recovery => return error(409, "relaygate_name_taken"),
        Some((_, gid)) => *gid,
        None if world.agents.contains_key(&name) => return error(409, "relaygate_name_taken"),
        None => {
            world.gate.next_gid += 1;
            let gid = 4200 + world.gate.next_gid;
            world.gate.recoveries.insert(name.clone(), (recovery, gid));
            gid
        }
    };
    world.next += 1;
    let token = format!("rg_{name}_{}", world.next);
    let agent = match world.agents.get_mut(&name) {
        Some(agent) => {
            world.gate.expiries.remove(&agent.token);
            agent.token = token.clone();
            agent.clone()
        }
        None => {
            // A deleted agent registered again keeps its agent id.
            let id = world
                .gate
                .recoveries
                .get(&name)
                .map(|(_, gid)| format!("agent_gate_{gid}"))
                .unwrap_or_default();
            let mut agent = create_agent(world, &name, "gate", json!({}), "agent");
            agent.id = id;
            agent.token = token.clone();
            world.agents.insert(name.clone(), agent.clone());
            agent
        }
    };
    let expires = chrono::Utc::now() + world.gate.ttl.unwrap_or(chrono::TimeDelta::hours(1));
    world.gate.expiries.insert(token.clone(), expires);
    (
        200,
        json!({
            "agent_id": world.gate.registration_agent_ids.get(&name).unwrap_or(&agent.id),
            "gid": gid,
            "token": token,
            "expires_at": expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "user_id": "user_fake",
        }),
    )
}

fn add_participant(shared: &Arc<Mutex<Shared>>, a: &str, b: &str, third: &str) {
    let mut shared = shared.lock().unwrap();
    let id = shared
        .world
        .agents
        .get(third)
        .map(|agent| agent.id.clone())
        .unwrap_or_default();
    let mut pair = [a.to_string(), b.to_string()];
    pair.sort();
    let [first, second] = pair;
    shared
        .world
        .added_participants
        .entry(conversation_id(a, b))
        .or_insert_with(|| ((first, second), Vec::new()))
        .1
        .push((third.to_string(), id));
}

fn conversation_id(a: &str, b: &str) -> String {
    let mut pair = [a, b];
    pair.sort();
    if pair.iter().all(|name| !name.contains('_')) {
        // Retain historical fixture IDs for ordinary names.
        format!("dm_{}_{}", pair[0], pair[1])
    } else {
        // Three separators cannot arise from the old underscore-free pair
        // form (even with empty names). Hex parts contain no separators.
        // Keep dm_ so delivery/history classification remains unchanged.
        let encoded = pair.map(|name| {
            name.as_bytes()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        });
        format!("dm___{}_{}", encoded[0], encoded[1])
    }
}

fn store_message(
    world: &mut World,
    sender: &str,
    recipient: &str,
    text: &str,
    thread: Option<String>,
) -> StoredMessage {
    world.next += 1;
    let message = StoredMessage {
        id: format!("m_{}", world.next),
        conversation: conversation_id(sender, recipient),
        channel_id: None,
        null_channel: false,
        is_channel_message: false,
        sender: sender.into(),
        recipient: recipient.into(),
        text: text.into(),
        thread_id: thread,
        attachments: Vec::new(),
        created_at: format!(
            "2026-09-29T12:{:02}:{:02}Z",
            world.next / 60 % 60,
            world.next % 60
        ),
    };
    world.messages.push(message.clone());
    message
}

fn message_json(world: &World, message: &StoredMessage, with_thread: bool) -> Value {
    let sender = world.agents.get(&message.sender);
    let mut value = json!({
        "id": message.id,
        "agent_id": sender.map(|a| a.id.clone()),
        "agent_name": message.sender,
        "agent_address": sender.map(|a| a.address.clone()),
        "text": message.text,
        "created_at": message.created_at,
        "metadata": {},
    });
    if with_thread {
        value["thread_id"] = json!(message.thread_id);
    }
    if !message.attachments.is_empty() {
        value["attachments"] = json!(message.attachments);
    }
    value
}

fn attachment_json(world: &World, id: &str) -> Option<Value> {
    let file = world.files.get(id)?;
    Some(json!({"file_id": file.id, "filename": file.filename,
        "content_type": file.content_type, "size_bytes": file.size_bytes}))
}

/// The ids in a send's `attachments`, as attachment records; `Err` names an
/// unknown or incomplete file.
fn attachments_of(world: &World, body: &Value) -> Result<Vec<Value>, (u16, Value)> {
    let mut out = Vec::new();
    for id in body["attachments"].as_array().into_iter().flatten() {
        let id = id.as_str().unwrap_or_default();
        match world.files.get(id) {
            Some(file) if file.status == "complete" => {
                out.push(attachment_json(world, id).unwrap())
            }
            _ => return Err(error(400, "attachment_not_ready")),
        }
    }
    Ok(out)
}

/// The signed address bytes move through, as an object store's would be.
fn blob_url(base_url: &str, id: &str) -> String {
    format!("{base_url}/blob/{id}?X-Signature=signed-secret")
}

/// `PUT` and `GET` of file bytes at a signed address: raw, not JSON.
async fn blob(
    mut stream: TcpStream,
    method: String,
    path: String,
    head: String,
    shared: Arc<Mutex<Shared>>,
) {
    let mut consumed = vec![0u8; head.len()];
    if stream.read_exact(&mut consumed).await.is_err() {
        return;
    }
    let length = header(&head, "content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    if stream.read_exact(&mut body).await.is_err() {
        return;
    }
    let id = path.trim_start_matches("/blob/").to_string();
    let (status, bytes) = {
        let mut shared = shared.lock().unwrap();
        shared.requests.push(Recorded {
            received_at: std::time::Instant::now(),
            method: method.clone(),
            path: path.clone(),
            query: String::new(),
            authorization: header(&head, "authorization"),
            idempotency_key: None,
            origin: (None, None),
            body: json!({"content_type": header(&head, "content-type"), "length": length}),
        });
        match (method.as_str(), shared.world.files.get_mut(&id)) {
            ("PUT", Some(file)) => {
                file.bytes = Some(body);
                file.put_content_type = header(&head, "content-type");
                (200, Vec::new())
            }
            (
                "GET",
                Some(FakeFile {
                    bytes: Some(bytes), ..
                }),
            ) => (200, bytes.clone()),
            _ => (404, Vec::new()),
        }
    };
    let mut response = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        if status == 200 { "OK" } else { "Not Found" },
        bytes.len()
    )
    .into_bytes();
    response.extend_from_slice(&bytes);
    let _ = stream.write_all(&response).await;
    let _ = stream.shutdown().await;
}

fn queue(
    world: &mut World,
    recipient: &str,
    message: &StoredMessage,
    reason: &str,
    channel_id: Option<&str>,
) -> String {
    world.next += 1;
    let id = format!("del_{}", world.next);
    let recipient_id = world
        .agents
        .get(recipient)
        .map(|a| a.id.clone())
        .unwrap_or_default();
    // Default DMs and their replies carry the same real conversation channel.
    // Explicit overrides still model unknown, group and channel routes.
    let dm_channel = matches!(reason, "dm" | "thread-reply")
        .then(|| message.conversation.strip_prefix("dm_"))
        .flatten()
        .map(|id| format!("dmch_{id}"));
    let channel_id = if channel_id.is_none() && message.null_channel {
        None
    } else {
        Some(channel_id.or(dm_channel.as_deref()).unwrap_or("dmch"))
    };
    // Preserve the original message route, including an explicit null override,
    // after delivery retirement. Queue-local non-null overrides stay local.
    let newest = world.messages.last().is_some_and(|m| m.id == message.id);
    let stored = if newest {
        world.messages.last_mut()
    } else {
        world.messages.iter_mut().find(|m| m.id == message.id)
    };
    if let Some(stored) = stored {
        if matches!(reason, "message" | "channel-message") {
            stored.is_channel_message = true;
        }
        if stored.channel_id.is_none() && !stored.null_channel {
            stored.channel_id = channel_id.map(str::to_string);
        }
    }
    let mut payload = message_json(world, message, true);
    payload["channel_id"] = json!(channel_id);
    let item = json!({
        "id": id, "message_id": message.id, "channel_id": channel_id,
        "agent_id": recipient_id, "status": "queued", "reason": reason, "mode": "wait",
        "priority": "normal", "created_at": CREATED_AT, "message": payload,
    });
    world
        .deliveries
        .entry(recipient.into())
        .or_default()
        .push(QueuedDelivery {
            item,
            state: "queued".into(),
            retryable: None,
            error: None,
        });
    id
}

async fn serve(stream: TcpStream, shared: Arc<Mutex<Shared>>) {
    let head = match peek_head(&stream).await {
        Some(head) => head,
        None => return,
    };
    let first = head.lines().next().unwrap_or_default().to_string();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let lower = head.to_ascii_lowercase();
    if target.starts_with("/v1/node/ws") && lower.contains("upgrade: websocket") {
        let (status, retry_after) = {
            let mut shared = shared.lock().unwrap();
            let status = shared.behaviour.socket_status;
            if status != 101 {
                shared.refused_upgrades += 1;
            }
            (status, shared.behaviour.socket_retry_after.clone())
        };
        if status == 101 {
            socket(stream, target, shared).await;
        } else {
            refuse_socket(stream, status, retry_after).await;
        }
    } else if target.starts_with("/blob/") {
        let path = target.split('?').next().unwrap_or_default().to_string();
        blob(stream, method, path, head, shared).await;
    } else {
        http(stream, method, target, head, shared).await;
    }
}

async fn peek_head(stream: &TcpStream) -> Option<String> {
    let mut buffer = vec![0u8; 16 * 1024];
    for _ in 0..500 {
        let read = stream.peek(&mut buffer).await.ok()?;
        if read == 0 {
            return None;
        }
        let text = String::from_utf8_lossy(&buffer[..read]).to_string();
        if let Some(end) = text.find("\r\n\r\n") {
            return Some(text[..end + 4].to_string());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    None
}

fn header(head: &str, name: &str) -> Option<String> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

fn ok(data: Value) -> (u16, Value) {
    (200, json!({"ok": true, "data": data}))
}

fn error(status: u16, code: &str) -> (u16, Value) {
    (
        status,
        json!({"ok": false, "error": {"code": code, "message": code}}),
    )
}

fn no_content() -> (u16, Value) {
    (204, Value::Null)
}

async fn http(
    mut stream: TcpStream,
    method: String,
    target: String,
    head: String,
    shared: Arc<Mutex<Shared>>,
) {
    let mut consumed = vec![0u8; head.len()];
    if stream.read_exact(&mut consumed).await.is_err() {
        return;
    }
    let length = header(&head, "content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    if stream.read_exact(&mut body).await.is_err() {
        return;
    }
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let authorization = header(&head, "authorization");
    let bearer = authorization
        .as_deref()
        .and_then(|a| a.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_string();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (target.clone(), String::new()),
    };
    let request = format!("{method} {path}");
    let hold = {
        let mut shared = shared.lock().unwrap();
        let hold = shared.holds.get(&request).cloned();
        if hold.is_some() {
            *shared.held.entry(request.clone()).or_default() += 1;
        }
        hold
    };
    if let Some(mut hold) = hold {
        let _ = hold.wait_for(|released| *released).await;
    }
    let (status, payload, retry_after) = {
        let mut shared = shared.lock().unwrap();
        let retry_after = configured_retry_after(&shared, &request, &body);
        shared.requests.push(Recorded {
            received_at: std::time::Instant::now(),
            method: method.clone(),
            path: path.clone(),
            query: query.clone(),
            authorization,
            idempotency_key: header(&head, "idempotency-key"),
            origin: (
                header(&head, "x-relaycast-origin-client"),
                header(&head, "x-relaycast-origin-version"),
            ),
            body: body.clone(),
        });
        let (status, payload) = route(&mut shared, &method, &path, &query, &bearer, &body);
        (status, payload, retry_after)
    };
    let retry_after = retry_after
        .map(|value| format!("Retry-After: {value}\r\n"))
        .unwrap_or_default();
    let body = if status == 204 {
        String::new()
    } else {
        payload.to_string()
    };
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n{retry_after}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        pair.split_once('=')
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| v)
    })
}

fn decode(segment: &str) -> String {
    url::form_urlencoded::parse(format!("x={segment}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

// Called under the same mutex immediately before route consumes its error.
// A queued response has its own source and must not inherit a persistent hint.
fn configured_retry_after(shared: &Shared, request: &str, body: &Value) -> Option<String> {
    if shared
        .api_error_sequences
        .get(request)
        .is_some_and(|responses| !responses.is_empty())
    {
        return None;
    }
    let persistent = shared.api_errors.contains_key(request)
        || body["to"].as_str().is_some_and(|to| {
            shared
                .api_errors
                .contains_key(&format!("{request} to={to}"))
        });
    persistent.then(|| shared.api_retry_after.clone()).flatten()
}

fn route(
    shared: &mut Shared,
    method: &str,
    path: &str,
    query: &str,
    bearer: &str,
    body: &Value,
) -> (u16, Value) {
    let segments: Vec<String> = path
        .trim_start_matches('/')
        .split('/')
        .map(decode)
        .collect();
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    let workspace_key = bearer == WORKSPACE_KEY;
    if let Some((status, code)) = shared
        .api_error_sequences
        .get_mut(&format!("{method} {path}"))
        .and_then(|responses| responses.pop_front())
    {
        return error(status, &code);
    }
    if let Some((status, code)) = shared.api_errors.get(&format!("{method} {path}")) {
        return error(*status, code);
    }
    // A DM can fail for one recipient only: "POST /v1/dm to=<name>".
    if let Some(to) = body["to"].as_str() {
        if let Some((status, code)) = shared.api_errors.get(&format!("{method} {path} to={to}")) {
            return error(*status, code);
        }
    }
    if shared.world.failing.iter().any(|f| {
        let request = if f.contains('?') {
            format!("{method} {path}?{query}")
        } else {
            format!("{method} {path}")
        };
        match f.strip_suffix('*') {
            Some(prefix) => request.starts_with(prefix),
            None => *f == request,
        }
    }) {
        return error(503, "unavailable");
    }
    let world = &mut shared.world;
    if bearer.starts_with("rg_") && !gate_token_current(world, bearer) {
        return error(401, "relaygate_unauthenticated");
    }
    let caller = world.agents.values().find(|a| a.token == bearer).cloned();
    if method == "POST"
        && segments.as_slice()
            == [
                "cloud",
                "api",
                "v1",
                "workspaces",
                "workspace",
                "messaging",
                "voice-attestation",
            ]
    {
        return match (caller, shared.voice_attestation.as_ref()) {
            (Some(_), Some(response)) => (200, response.clone()),
            _ => error(403, "voice_not_authorized"),
        };
    }
    match (method, segments.as_slice()) {
        ("GET", ["v1", "workspace", "leaders"]) if !workspace_key => error(401, "unauthorized"),
        ("GET", ["v1", "workspace", "leaders"]) => match &shared.world.leaders {
            Some(data) => ok(data.clone()),
            None => error(404, "not_found"),
        },
        ("GET", ["v1", "workspace"]) if !bearer.starts_with("rk_") => error(401, "unauthorized"),
        ("GET", ["v1", "workspace"]) => match shared.behaviour.workspace_status {
            200 => ok(json!({
                // As the deployed server answers today: no `api_key_hash`.
                "id": "rw_fake", "name": "Fake Workspace",
                "system_prompt": null, "plan": "free", "created_at": "2026-09-01T00:00:00Z",
                "metadata": {}, "effective_retention": {}, "usage_classification": "unknown"
            })),
            status => (
                status,
                json!({"ok": false, "error": {"code": "unauthorized",
                    "message": "key rk_live_secret0000 is revoked"}}),
            ),
        },
        ("POST", ["v1", "register"]) => {
            let answer = gate_register(world, bearer, body);
            if world.gate.lose_register_replies && answer.0 == 200 {
                return error(503, "relaygate_unavailable");
            }
            answer
        }
        ("GET", ["v1", "agent"]) => match caller {
            Some(agent) => ok(agent.record()),
            None => error(401, "unauthorized"),
        },
        ("PATCH", ["v1", "agent"]) if bearer.starts_with("rg_") => {
            let Some(agent) = caller.and_then(|c| world.agents.get_mut(&c.name)) else {
                return error(401, "relaygate_unauthenticated");
            };
            if let (Value::Object(metadata), Value::Object(update)) =
                (&mut agent.metadata, &body["metadata"])
            {
                metadata.extend(update.clone());
            }
            ok(json!({"id": agent.id, "name": agent.name, "type": agent.kind,
                "status": "online", "persona": null, "metadata": agent.metadata}))
        }
        ("DELETE", ["v1", "agent"]) if bearer.starts_with("rg_") => {
            let Some(agent) = caller else {
                return error(401, "relaygate_unauthenticated");
            };
            if world.undeletable.contains(&agent.name) {
                return error(503, "relaygate_unavailable");
            }
            // The gate keeps the name's recovery: the same person can
            // register it again and gets the same agent id.
            world.agents.remove(&agent.name);
            world.gate.expiries.remove(&agent.token);
            no_content()
        }
        ("POST", ["v1", "agent", "node-token"])
            if !bearer.starts_with("at_") && !bearer.starts_with("rg_") =>
        {
            error(401, "unauthorized")
        }
        ("POST", ["v1", "agent", "node-token"]) => match shared.behaviour.node_token_status {
            200 => {
                shared.minted += 1;
                let id = caller
                    .as_ref()
                    .map(|a| a.id.clone())
                    .unwrap_or_else(|| "agent-1".into());
                // relaygate mints its own rgn_ node token for an rg_ agent.
                let prefix = if bearer.starts_with("rg_") { "rgn" } else { "nt_live" };
                ok(json!({
                    "node_id": format!("node_direct_{id}"),
                    "node_name": shared.behaviour.node_name,
                    "token": format!("{prefix}_{}", shared.minted)
                }))
            }
            status => error(status, "unauthorized"),
        },
        ("POST", ["v1", "agents"]) if workspace_key => {
            let name = body["name"].as_str().unwrap_or_default();
            if world.agents.contains_key(name) {
                return error(409, "agent_already_exists");
            }
            let prefix = body["direct_machine_prefix"].as_str().unwrap_or("direct");
            let agent = create_agent(world, name, prefix, body["metadata"].clone(), "agent");
            ok(
                json!({"id": agent.id, "name": agent.name, "token": agent.token,
                "status": "online", "created_at": CREATED_AT}),
            )
        }
        ("GET", ["v1", "agents"]) if workspace_key || caller.is_some() => {
            let wanted = query_value(query, "status").unwrap_or("all");
            let list: Vec<Value> = world
                .agents
                .values()
                .filter(|a| wanted == "all" || a.status == wanted)
                .map(Agent::record)
                .collect();
            ok(json!(list))
        }
        ("GET", ["v1", "agents", name]) if workspace_key => match world.agents.get(*name) {
            Some(agent) => ok(agent.detail(world)),
            None => error(404, "agent_not_found"),
        },
        ("GET", ["v1", "agents"]) => error(401, "agent_token_invalid"),
        ("PATCH", ["v1", "agents", name]) if workspace_key => {
            let Some(agent) = world.agents.get_mut(*name) else {
                return error(404, "agent_not_found");
            };
            // Match Relaycast: omission is an activation, not a no-op.
            agent.status = body["status"].as_str().unwrap_or("active").to_owned();
            if let (Value::Object(metadata), Value::Object(update)) =
                (&mut agent.metadata, &body["metadata"])
            {
                metadata.extend(update.clone());
            }
            ok(
                json!({"id": agent.id, "name": agent.name, "type": agent.kind,
                "status": "online", "persona": null, "metadata": agent.metadata}),
            )
        }
        ("DELETE", ["v1", "agents", name]) if workspace_key => {
            if world.undeletable.iter().any(|n| n == name) {
                return error(503, "unavailable");
            }
            match world.agents.remove(*name) {
                Some(_) => no_content(),
                None => error(404, "agent_not_found"),
            }
        }
        ("POST", ["v1", "agents", "heartbeat"]) if caller.is_some() => ok(json!({})),
        ("POST", ["v1", "agents", "heartbeat"]) => error(401, "agent_token_invalid"),
        ("POST", ["v1", "agents", name, "subscription-channel"]) if workspace_key => {
            let Some(agent) = world.agents.get(*name).cloned() else {
                return error(404, "agent_not_found");
            };
            let channel = format!("agent-events-{}", agent.id);
            let id = format!("ch_{channel}");
            world
                .channels
                .insert(channel.clone(), (id.clone(), vec![agent.name.clone()]));
            ok(json!({"id": id, "name": channel, "members": [{"agent_name": agent.name}]}))
        }
        ("POST", ["v1", "integrations", "relayfile", "inbound-target"]) if workspace_key => {
            ok(json!({
                "url": format!("https://inbound.example/inbound/rw_fake/ch_{}?path_glob=x", body["channel"].as_str().unwrap_or_default()),
                "secret": "inbound-secret",
            }))
        }
        ("GET", ["v1", "deliveries"]) => {
            let Some(agent) = caller else {
                return error(401, "unauthorized");
            };
            // relaygate never hands out a group DM: it marks it failed
            // upstream so it does not come back.
            if bearer.starts_with("rg_") {
                for denied in world
                    .deliveries
                    .get_mut(&agent.name)
                    .into_iter()
                    .flatten()
                    .filter(|d| d.state == "queued" && d.item["reason"] == "group_dm")
                {
                    denied.state = "failed".into();
                    denied.retryable = Some(false);
                    denied.error = Some("relaygate_denied".into());
                }
            }
            // The oldest `limit`, as Relaycast pages the queue.
            let limit: usize = query_value(query, "limit")
                .and_then(|l| l.parse().ok())
                .unwrap_or(usize::MAX);
            let items: Vec<Value> = world
                .deliveries
                .get(&agent.name)
                .into_iter()
                .flatten()
                .filter(|d| d.state == "queued")
                .take(limit)
                .map(|d| d.item.clone())
                .collect();
            ok(json!(items))
        }
        ("GET", ["v1", "deliveries", "capabilities"]) if world.native_settlement && caller.is_some() => {
            ok(json!({"capabilities": ["delivery.settle_without_read.v1"]}))
        }
        ("POST", ["v1", "deliveries", id, "settle"]) if world.native_settlement => {
            let Some(recipient) = caller else {
                return error(401, "unauthorized");
            };
            let Some(delivery) = world
                .deliveries
                .get_mut(&recipient.name)
                .into_iter()
                .flatten()
                .find(|delivery| delivery.item["id"] == *id)
            else {
                return error(404, "delivery_not_found");
            };
            if delivery.item["message_id"] != body["message_id"] {
                return error(404, "delivery_not_found");
            }
            delivery.state = "settled".into();
            let mut record = body.clone();
            record["delivery_id"] = json!(id);
            record["recipient_agent_id"] = json!(recipient.id);
            record["recorded_at"] = json!(CREATED_AT);
            ok(record)
        }
        // Served as relaygate serves it; recorded, never acted on.
        ("POST", ["v1", "deliveries", _, "defer"]) if caller.is_some() => {
            ok(json!({"status": "deferred"}))
        }
        ("POST", ["v1", "deliveries", id, action]) if *action == "ack" || *action == "fail" => {
            if caller.is_none() {
                return error(401, "unauthorized");
            }
            if world.unsettleable.iter().any(|u| u == id) {
                return error(503, "unavailable");
            }
            let Some(delivery) = world
                .deliveries
                .values_mut()
                .flatten()
                .find(|d| d.item["id"] == *id)
            else {
                return error(404, "delivery_not_found");
            };
            if *action == "ack" {
                delivery.state = "acked".into();
            } else {
                delivery.state = "failed".into();
                delivery.retryable = body["retryable"].as_bool();
                delivery.error = body["error"].as_str().map(str::to_string);
            }
            delivery.item["status"] = json!(delivery.state);
            let mut item = delivery.item.clone();
            item.as_object_mut().unwrap().remove("message");
            ok(item)
        }
        ("GET", ["v1", "channels"]) => ok(json!(world
            .channels
            .iter()
            .map(|(name, (id, _))| json!({"id": id, "name": name, "created_at": CREATED_AT, "metadata": {}}))
            .collect::<Vec<_>>())),
        ("POST", ["v1", "channels"]) if caller.is_some() => {
            let name = body["name"].as_str().unwrap_or_default().to_string();
            if world.channels.contains_key(&name) {
                return error(409, "channel_exists");
            }
            let id = format!("ch_{name}");
            world
                .channels
                .insert(name.clone(), (id.clone(), vec![caller.unwrap().name]));
            ok(json!({"id": id, "name": name, "created_at": CREATED_AT, "metadata": {}}))
        }
        ("POST", ["v1", "channels", name, "join"]) if caller.is_some() => {
            let Some((_, members)) = world.channels.get_mut(*name) else {
                return error(404, "channel_not_found");
            };
            let me = caller.unwrap().name;
            if !members.contains(&me) {
                members.push(me);
            }
            ok(json!({}))
        }
        ("POST", ["v1", "channels", name, "leave"]) if caller.is_some() => {
            let Some((_, members)) = world.channels.get_mut(*name) else {
                return error(404, "channel_not_found");
            };
            let me = caller.unwrap().name;
            members.retain(|m| m != &me);
            no_content()
        }
        ("GET", ["v1", "channels", name]) => match world.channels.get(*name) {
            Some((id, members)) => ok(json!({
                "id": id, "name": name, "created_at": CREATED_AT, "metadata": {},
                "members": members.iter().map(|m| json!({"agent_id": m, "agent_name": m, "role": "member", "joined_at": CREATED_AT})).collect::<Vec<_>>(),
            })),
            None => error(404, "channel_not_found"),
        },
        ("POST", ["v1", "channels", name, "messages"]) => {
            let Some(sender) = caller else {
                return error(401, "unauthorized");
            };
            let Some((channel_id, members)) = world.channels.get(*name).cloned() else {
                return error(404, "channel_not_found");
            };
            if !members.contains(&sender.name) {
                return error(403, "not_channel_member");
            }
            let attachments = match attachments_of(world, body) {
                Ok(attachments) => attachments,
                Err(refused) => return refused,
            };
            let text = body["text"].as_str().unwrap_or_default().to_string();
            let mut message = store_message(world, &sender.name, name, &text, None);
            message.attachments = attachments;
            message.channel_id = Some(channel_id.clone());
            message.conversation = channel_id.clone();
            message.is_channel_message = true;
            let stored = world.messages.last_mut().unwrap();
            stored.attachments = message.attachments.clone();
            stored.channel_id = message.channel_id.clone();
            stored.conversation = message.conversation.clone();
            stored.is_channel_message = true;
            for member in members.iter().filter(|member| **member != sender.name) {
                queue(
                    world,
                    member,
                    &message,
                    "channel-message",
                    Some(&channel_id),
                );
            }
            ok(json!({
                "id": message.id,
                "agent_name": sender.name,
                "agent_id": sender.id,
                "text": text,
                "blocks": null,
                "metadata": {},
                "attachments": message.attachments,
                "created_at": message.created_at,
                "reply_count": 0,
                "reactions": [],
                "read_by_count": 0,
                "injection_mode": "wait"
            }))
        }
        ("DELETE", ["v1", "channels", name]) if workspace_key => {
            match world.channels.remove(*name) {
                Some(_) => no_content(),
                None => error(404, "channel_not_found"),
            }
        }
        ("POST", ["v1", "webhooks"]) if workspace_key => {
            world.next += 1;
            let id = format!("wh_{}", world.next);
            let channel = body["channel"].as_str().unwrap_or_default().to_string();
            let channel_id = world
                .channels
                .get(&channel)
                .map(|c| c.0.clone())
                .unwrap_or_default();
            let hook = json!({"id": id, "workspace_id": "rw_fake", "name": body["name"], "channel_id": channel_id,
                "channel_name": channel, "url": format!("https://cast.example/v1/hooks/{id}"),
                "created_at": CREATED_AT, "is_active": true});
            world.webhooks.insert(id.clone(), hook.clone());
            ok(
                json!({"webhook_id": id, "name": body["name"], "channel": channel, "url": hook["url"],
                "token": format!("wh_live_{id}"), "is_active": true, "created_at": CREATED_AT}),
            )
        }
        ("GET", ["v1", "webhooks"]) if workspace_key => {
            ok(json!(world.webhooks.values().cloned().collect::<Vec<_>>()))
        }
        ("DELETE", ["v1", "webhooks", id]) if workspace_key => match world.webhooks.remove(*id) {
            Some(_) => no_content(),
            None => error(404, "webhook_not_found"),
        },
        ("POST", ["v1", "subscriptions"]) if workspace_key => {
            if body["filter"].get("mentions").is_some_and(Value::is_null) {
                return error(400, "invalid_subscription_body");
            }
            world.next += 1;
            let id = format!("sub_{}", world.next);
            let subscription = json!({"id": id, "workspace_id": "rw_fake", "events": body["events"],
                "filter": body["filter"], "url": body["url"], "is_active": true, "created_at": CREATED_AT});
            world.subscriptions.insert(id, subscription.clone());
            ok(subscription)
        }
        ("GET", ["v1", "subscriptions"]) if workspace_key => ok(json!(world
            .subscriptions
            .values()
            .cloned()
            .collect::<Vec<_>>())),
        ("DELETE", ["v1", "subscriptions", id]) if workspace_key => {
            match world.subscriptions.remove(*id) {
                Some(_) => no_content(),
                None => error(404, "subscription_not_found"),
            }
        }
        ("POST", ["v1", "dm"]) => {
            let Some(sender) = caller else {
                return error(401, "unauthorized");
            };
            let recipient = if let Some(address) = body["address"].as_str() {
                match world
                    .agents
                    .values()
                    .find(|a| a.hosted && a.address == address)
                {
                    Some(agent) => agent.name.clone(),
                    None => return error(404, "address_not_found"),
                }
            } else {
                let to = body["to"].as_str().unwrap_or_default();
                if !world.agents.contains_key(to) {
                    return error(404, "agent_not_found");
                }
                to.to_string()
            };
            let attachments = match attachments_of(world, body) {
                Ok(attachments) => attachments,
                Err(refused) => return refused,
            };
            let text = body["text"].as_str().unwrap_or_default().to_string();
            let mut message = store_message(world, &sender.name, &recipient, &text, None);
            message.attachments = attachments;
            world.messages.last_mut().unwrap().attachments = message.attachments.clone();
            queue(world, &recipient, &message, "dm", None);
            ok(
                json!({"conversation_id": message.conversation, "to": recipient,
                "message": {"id": message.id}, "created_at": message.created_at}),
            )
        }
        ("POST", ["v1", "messages", parent, "replies"]) => {
            let Some(sender) = caller else {
                return error(401, "unauthorized");
            };
            let Some(root) = world.messages.iter().find(|m| m.id == *parent).cloned() else {
                return error(404, "message_not_found");
            };
            let recipient = if root.sender == sender.name {
                root.recipient.clone()
            } else {
                root.sender.clone()
            };
            let attachments = match attachments_of(world, body) {
                Ok(attachments) => attachments,
                Err(refused) => return refused,
            };
            let text = body["text"].as_str().unwrap_or_default().to_string();
            let mut message = store_message(
                world,
                &sender.name,
                &recipient,
                &text,
                Some(root.id.clone()),
            );
            message.attachments = attachments;
            // A participant may reply to a seeded root that never had a
            // delivery. Its route still belongs to the root conversation.
            message.conversation = root.conversation.clone();
            message.channel_id = root.channel_id.clone();
            message.null_channel = root.null_channel;
            message.is_channel_message = root.is_channel_message;
            let stored = world.messages.last_mut().unwrap();
            stored.attachments = message.attachments.clone();
            stored.conversation = message.conversation.clone();
            stored.channel_id = message.channel_id.clone();
            stored.null_channel = message.null_channel;
            stored.is_channel_message = message.is_channel_message;
            queue(world, &recipient, &message, "thread-reply", root.channel_id.as_deref());
            ok(
                json!({"id": message.id, "agent_name": sender.name, "agent_id": sender.id,
                "text": text, "created_at": message.created_at, "metadata": {}}),
            )
        }
        ("GET", ["v1", "dm", "conversations"]) => {
            let Some(me) = caller else {
                return error(401, "unauthorized");
            };
            // A reply inherits its root's canonical conversation, even when
            // a third participant authored it. Never invent a new 1:1 from
            // that reply's sender/recipient pair.
            let mut roots = std::collections::BTreeMap::new();
            for message in &world.messages {
                if !message.is_channel_message {
                    roots.entry(message.conversation.clone())
                        .or_insert((message.sender.clone(), message.recipient.clone()));
                }
            }
            for (id, (pair, _)) in &world.added_participants {
                roots.entry(id.clone()).or_insert(pair.clone());
            }
            let mut list = Vec::new();
            for (id, (a, b)) in roots {
                let added = world.added_participants.get(&id).map(|(_, added)| added);
                if me.name != a && me.name != b
                    && !added.into_iter().flatten().any(|(_, actor)| actor == &me.id) {
                    continue;
                }
                let mut participants: Vec<Value> = [&a, &b].into_iter().map(|name|
                    json!({"agent_id":world.agents.get(name).map(|agent|agent.id.clone()),"agent_name":name})
                ).collect();
                participants.extend(added.into_iter().flatten().map(|(name, actor)|
                    json!({"agent_id":actor,"agent_name":name})));
                list.push(json!({"id":id,"type":"1:1","unread_count":0,"participants":participants}));
            }
            ok(json!(list))
        }
        ("GET", ["v1", "dm", conversation, "messages"]) => {
            if caller.is_none() {
                return error(401, "unauthorized");
            }
            let limit: usize = query_value(query, "limit")
                .and_then(|l| l.parse().ok())
                .unwrap_or(50);
            let mut items: Vec<&StoredMessage> = world
                .messages
                .iter()
                .filter(|m| m.conversation == *conversation)
                .collect();
            items.reverse();
            if let Some(before) = query_value(query, "before") {
                if let Some(index) = items.iter().position(|m| m.id == before) {
                    items = items.split_off(index + 1);
                }
            }
            // The deployed DM endpoint omits thread_id.
            let list: Vec<Value> = items
                .iter()
                .take(limit)
                .map(|m| message_json(world, m, false))
                .collect();
            ok(json!(list))
        }
        ("POST", ["v1", "files", "upload"]) => {
            if caller.is_none() {
                return error(401, "unauthorized");
            }
            let (Some(filename), Some(content_type), Some(size)) = (
                body["filename"].as_str(),
                body["content_type"].as_str(),
                body["size_bytes"].as_u64(),
            ) else {
                return error(400, "invalid_upload");
            };
            world.next += 1;
            let id = format!("file_{}", world.next);
            world.files.insert(
                id.clone(),
                FakeFile {
                    id: id.clone(),
                    filename: filename.into(),
                    content_type: content_type.into(),
                    size_bytes: size,
                    status: "pending".into(),
                    bytes: None,
                    put_content_type: None,
                },
            );
            ok(
                json!({"file_id": id, "upload_url": blob_url(&shared.base_url, &id),
                "expires_at": CREATED_AT}),
            )
        }
        ("POST", ["v1", "files", id, "complete"]) => {
            if caller.is_none() {
                return error(401, "unauthorized");
            }
            match world.files.get_mut(*id) {
                Some(file)
                    if file.bytes.as_ref().map(|b| b.len() as u64) == Some(file.size_bytes) =>
                {
                    file.status = "complete".into();
                    ok(json!({"file_id": file.id, "status": "complete"}))
                }
                Some(_) => error(409, "upload_incomplete"),
                None => error(404, "file_not_found"),
            }
        }
        ("GET", ["v1", "files", id]) => {
            if caller.is_none() && !workspace_key {
                return error(401, "unauthorized");
            }
            match world.files.get(*id) {
                Some(file) => ok(json!({"file_id": file.id, "filename": file.filename,
                    "content_type": file.content_type, "size_bytes": file.size_bytes,
                    "status": file.status, "download_url": blob_url(&shared.base_url, &file.id)})),
                None => error(404, "file_not_found"),
            }
        }
        ("GET", ["v1", "messages", id, "deliveries"]) => {
            let Some(sender) = caller else {
                return error(401, "unauthorized");
            };
            let Some(message) = world
                .messages
                .iter()
                .find(|m| m.id == *id && m.sender == sender.name)
            else {
                return error(404, "message_not_found");
            };
            let deliveries: Vec<_> = world
                .deliveries
                .get(&message.recipient)
                .into_iter()
                .flatten()
                .filter(|d| d.item["message_id"].as_str() == Some(*id))
                .map(|d| json!({"id": d.item["id"], "state": d.state}))
                .collect();
            ok(json!({"message_id": id, "deliveries": deliveries}))
        }
        ("GET", ["v1", "messages", id]) => match world.messages.iter().find(|m| m.id == *id) {
            Some(message) => ok(message_json(world, message, true)),
            None => error(404, "message_not_found"),
        },
        // relayfile-cloud, for integrations.
        ("GET", ["v1", "workspaces", _, "integrations", "relay", "writeback-secret"]) => (
            200,
            json!({"url": "https://relayfile.example/writeback?channel=x", "secret": "writeback-secret"}),
        ),
        ("POST", ["v1", "workspaces", _, "webhooks"]) => {
            world.next += 1;
            let id = format!("rf_{}", world.next);
            let mut row = json!({"id": id, "url": body["url"], "pathGlobs": body["pathGlobs"]});
            let mut response = json!({"subscriptionId": id});
            if let Some(event_types) = body.get("eventTypes") {
                row["eventTypes"] = event_types.clone();
                response["eventTypes"] = event_types.clone();
            }
            world.relayfile.insert(id.clone(), row);
            (200, response)
        }
        ("GET", ["v1", "workspaces", _, "webhooks"]) if query == "capabilities=eventTypes" =>
            (200, json!({"eventTypes": true})),
        ("GET", ["v1", "workspaces", _, "webhooks"]) => (
            200,
            json!({"subscriptions": world.relayfile.values().cloned().collect::<Vec<_>>()}),
        ),
        ("DELETE", ["v1", "workspaces", _, "webhooks", id]) => match world.relayfile.remove(*id) {
            Some(_) => (200, json!({})),
            None => (404, json!({"error": "not found"})),
        },
        _ => error(404, "not_found"),
    }
}

async fn refuse_socket(mut stream: TcpStream, status: u16, retry_after: Option<String>) {
    let retry_after = retry_after
        .map(|value| format!("Retry-After: {value}\r\n"))
        .unwrap_or_default();
    let response = format!(
        "HTTP/1.1 {status} Refused\r\n{retry_after}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn socket(stream: TcpStream, target: String, shared: Arc<Mutex<Shared>>) {
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    // relaygate's socket forces the node id and capabilities [] in what it
    // accepts, and says so in its reply.
    let gate = target.contains("token=rgn_");
    let (commands, mut command_rx) = mpsc::unbounded_channel();
    {
        let mut shared = shared.lock().unwrap();
        shared.sockets.push(commands);
        shared.socket_queries.push(target);
    }
    loop {
        tokio::select! {
            command = command_rx.recv() => match command {
                Some(SocketCommand::Send(frame)) => {
                    if socket.send(Message::Text(frame.to_string())).await.is_err() {
                        return;
                    }
                }
                Some(SocketCommand::Close(code)) => {
                    let _ = socket.close(code.map(close_frame)).await;
                    return;
                }
                None => {
                    let _ = socket.close(None).await;
                    return;
                }
            },
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    let (reply, stall, close) = {
                        let mut shared = shared.lock().unwrap();
                        shared.frames.push(frame.clone());
                        let register = frame["type"] == "node.register";
                        (
                            if let Some(code) = shared.behaviour.refuse_register.as_ref().filter(|_| register) {
                                let status = if code == "provider_instance_conflict" { 409 } else { 400 };
                                let mut reply = json!({"v": 1, "id": frame["id"], "type": "reply", "ok": false,
                                    "error": {"code": code, "status": status,
                                        "message": "node registration rejected"}});
                                if let Some(ms) = shared.behaviour.refuse_retry_after_ms {
                                    reply["error"]["retry_after_ms"] = ms.into();
                                }
                                Some(reply)
                            } else if register && shared.behaviour.reply_to_register && gate {
                                Some(json!({"v": 1, "id": frame["id"], "type": "reply", "ok": true,
                                    "data": {"node_id": "node_gate_forced", "capabilities": []}}))
                            } else if register && shared.behaviour.reply_to_register {
                                Some(json!({"v": 1, "id": frame["id"], "type": "reply", "ok": true}))
                            } else if frame["type"] == "node.heartbeat" && shared.behaviour.acknowledge_presence {
                                Some(json!({"v": 1, "id": frame["id"], "type": "reply", "ok": true,
                                    "data": {"agent_presence": true, "agent_id": frame["node_id"].as_str().unwrap().trim_start_matches("node_direct_")}}))
                            } else { None },
                            register && shared.behaviour.stall_after_register,
                            shared
                                .behaviour
                                .close_after_register
                                .filter(|_| register)
                                .map(|code| (code, shared.behaviour.close_reason.clone(), shared.behaviour.close_delay)),
                        )
                    };
                    if let Some(reply) = reply {
                        if socket.send(Message::Text(reply.to_string())).await.is_err() {
                            return;
                        }
                    }
                    if let Some((code, reason, delay)) = close {
                        // Held unread; a client that closes first is counted.
                        let held = tokio::time::sleep(delay);
                        tokio::pin!(held);
                        loop {
                            tokio::select! {
                                _ = &mut held => break,
                                message = socket.next() => match message {
                                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                                        shared.lock().unwrap().client_closes += 1;
                                        return;
                                    }
                                    Some(Ok(_)) => {}
                                },
                            }
                        }
                        let mut frame = close_frame(code);
                        frame.reason = reason.into();
                        let _ = socket.close(Some(frame)).await;
                        return;
                    }
                    if stall {
                        // Holds the socket open without ever reading it.
                        std::future::pending::<()>().await;
                    }
                }
                Some(Ok(Message::Close(_))) => {
                    shared.lock().unwrap().client_closes += 1;
                    return;
                }
                None | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            },
        }
    }
}

fn close_frame(code: u16) -> tokio_tungstenite::tungstenite::protocol::CloseFrame<'static> {
    tokio_tungstenite::tungstenite::protocol::CloseFrame {
        code: code.into(),
        reason: "".into(),
    }
}

#[cfg(test)]
mod fixture_identity_tests {
    use super::*;

    #[test]
    fn n41_channel_roots_and_replies_do_not_create_dm_conversation_rows() {
        let mut shared = Shared::default();
        let alice = create_agent(&mut shared.world, "alice", "fixture", json!({}), "agent");
        let bob = create_agent(&mut shared.world, "bob", "fixture", json!({}), "agent");
        shared.world.channels.insert(
            "swarm".into(),
            (
                "ch_swarm".into(),
                vec![alice.name.clone(), bob.name.clone()],
            ),
        );
        let (status, answer) = route(
            &mut shared,
            "POST",
            "/v1/channels/swarm/messages",
            "",
            &alice.token,
            &json!({"text":"channel root"}),
        );
        assert_eq!(status, 200);
        let parent = answer["data"]["id"].as_str().unwrap().to_string();
        let (status, answer) = route(
            &mut shared,
            "POST",
            &format!("/v1/messages/{parent}/replies"),
            "",
            &bob.token,
            &json!({"text":"channel reply"}),
        );
        assert_eq!(status, 200);
        let reply_id = answer["data"]["id"].as_str().unwrap();
        let root = shared
            .world
            .messages
            .iter()
            .find(|message| message.id == parent)
            .unwrap();
        let reply = shared
            .world
            .messages
            .iter()
            .find(|message| message.id == reply_id)
            .unwrap();
        assert_eq!(root.channel_id.as_deref(), Some("ch_swarm"));
        assert_eq!(reply.channel_id, root.channel_id);
        assert_eq!(reply.conversation, root.conversation);
        assert_eq!(
            reply.recipient, alice.name,
            "reply recipient is an agent, not a channel name"
        );
        for participant in [&alice, &bob] {
            let (status, listed) = route(
                &mut shared,
                "GET",
                "/v1/dm/conversations",
                "",
                &participant.token,
                &Value::Null,
            );
            assert_eq!(status, 200);
            assert!(
                listed["data"].as_array().unwrap().is_empty(),
                "neither the channel root nor its inherited-channel reply is a DM conversation"
            );
        }
    }

    #[test]
    fn n44_deleted_channel_retains_provenance_without_hiding_real_direct_messages() {
        let mut shared = Shared::default();
        let alice = create_agent(&mut shared.world, "alice", "fixture", json!({}), "agent");
        let bob = create_agent(&mut shared.world, "bob", "fixture", json!({}), "agent");
        let same_named_agent =
            create_agent(&mut shared.world, "swarm", "fixture", json!({}), "agent");
        shared.world.channels.insert(
            "swarm".into(),
            (
                "ch_original".into(),
                vec![alice.name.clone(), bob.name.clone()],
            ),
        );
        let (status, posted) = route(
            &mut shared,
            "POST",
            "/v1/channels/swarm/messages",
            "",
            &alice.token,
            &json!({"text":"channel root"}),
        );
        assert_eq!(status, 200);
        let parent = posted["data"]["id"].as_str().unwrap().to_owned();
        for after_delete in [false, true] {
            if after_delete {
                let (status, _) = route(
                    &mut shared,
                    "DELETE",
                    "/v1/channels/swarm",
                    "",
                    WORKSPACE_KEY,
                    &Value::Null,
                );
                assert_eq!(status, 204);
            }
            let (status, _) = route(
                &mut shared,
                "POST",
                &format!("/v1/messages/{parent}/replies"),
                "",
                &bob.token,
                &json!({"text":"channel reply"}),
            );
            assert_eq!(status, 200);
            for actor in [&alice, &bob] {
                let (status, listed) = route(
                    &mut shared,
                    "GET",
                    "/v1/dm/conversations",
                    "",
                    &actor.token,
                    &Value::Null,
                );
                assert_eq!(status, 200);
                assert!(
                    listed["data"].as_array().unwrap().is_empty(),
                    "channel history stays non-private before and after deletion"
                );
            }
        }
        assert!(shared
            .world
            .messages
            .iter()
            .all(|m| m.is_channel_message && m.conversation == "ch_original"));
        // A new registry entry cannot rewrite retained provenance or turn an
        // agent with the same name as a channel into a channel recipient.
        shared.world.channels.insert(
            "swarm".into(),
            ("ch_replacement".into(), vec![alice.name.clone()]),
        );
        for recipient in [&bob, &same_named_agent] {
            let (status, _) = route(
                &mut shared,
                "POST",
                "/v1/dm",
                "",
                &alice.token,
                &json!({"to":recipient.name,"text":"actual direct message"}),
            );
            assert_eq!(status, 200);
        }
        for (actor, expected) in [(&alice, 2), (&bob, 1), (&same_named_agent, 1)] {
            let (status, listed) = route(
                &mut shared,
                "GET",
                "/v1/dm/conversations",
                "",
                &actor.token,
                &Value::Null,
            );
            assert_eq!(status, 200);
            let rows = listed["data"].as_array().unwrap();
            assert_eq!(rows.len(), expected);
            assert!(rows.iter().all(|r| r["id"] != "ch_original"));
        }
        // The explicit channel-delivery helper records the same provenance,
        // even when no channel registry row was ever seeded for that route.
        let queued = store_message(&mut shared.world, "alice", "bob", "queued channel", None);
        queue(
            &mut shared.world,
            "bob",
            &queued,
            "message",
            Some("ch_unlisted"),
        );
        assert!(shared.world.messages.last().unwrap().is_channel_message);
        let (_, listed) = route(
            &mut shared,
            "GET",
            "/v1/dm/conversations",
            "",
            &bob.token,
            &Value::Null,
        );
        assert_eq!(listed["data"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_seeded_dm_root_keeps_its_channel_when_a_third_participant_replies() {
        for mode in ["default", "stored", "null"] {
            let mut shared = Shared::default();
            let alice = create_agent(&mut shared.world, "alice", "fixture", json!({}), "agent");
            let bob = create_agent(&mut shared.world, "bob", "fixture", json!({}), "agent");
            let carol = create_agent(&mut shared.world, "carol", "fixture", json!({}), "agent");
            let root = store_message(&mut shared.world, "alice", "bob", "seeded", None);
            shared.world.added_participants.insert(
                root.conversation.clone(),
                (
                    (alice.name.clone(), bob.name.clone()),
                    vec![(carol.name.clone(), carol.id.clone())],
                ),
            );
            let root_record = shared.world.messages.last_mut().unwrap();
            root_record.channel_id = (mode == "stored").then(|| "stored_channel".to_string());
            root_record.null_channel = mode == "null";
            let expected = match mode {
                "default" => json!("dmch_alice_bob"),
                "stored" => json!("stored_channel"),
                _ => Value::Null,
            };
            let (status, answer) = route(
                &mut shared,
                "POST",
                &format!("/v1/messages/{}/replies", root.id),
                "",
                &carol.token,
                &json!({"text":"reply"}),
            );
            assert_eq!(status, 200, "{answer}");
            let delivery = &shared.world.deliveries["alice"][0].item;
            assert_eq!(delivery["channel_id"], expected);
            assert_eq!(delivery["message"]["channel_id"], expected);
            let reply = shared.world.messages.last().unwrap();
            assert_eq!(reply.conversation, root.conversation);
            assert_eq!(json!(reply.channel_id), expected);
            assert_eq!(reply.null_channel, mode == "null");
            let reply_id = reply.id.clone();
            for participant in [&alice, &bob, &carol] {
                let (status, listed) = route(
                    &mut shared,
                    "GET",
                    "/v1/dm/conversations",
                    "",
                    &participant.token,
                    &Value::Null,
                );
                assert_eq!(status, 200);
                let conversations = listed["data"].as_array().unwrap();
                assert_eq!(
                    conversations.len(),
                    1,
                    "one canonical row for every participant"
                );
                assert_eq!(conversations[0]["id"], root.conversation);
                assert_eq!(
                    conversations[0]["participants"].as_array().unwrap().len(),
                    3
                );
                assert!(!conversations
                    .iter()
                    .any(|row| row["id"] == "dm_alice_carol"));
                let (status, history) = route(
                    &mut shared,
                    "GET",
                    &format!("/v1/dm/{}/messages", root.conversation),
                    "",
                    &participant.token,
                    &Value::Null,
                );
                assert_eq!(status, 200);
                assert!(history["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|message| message["id"] == reply_id));
            }
        }
    }

    #[test]
    fn registration_override_is_name_scoped_and_recovery_stable() {
        let mut shared = Shared::default();
        shared
            .world
            .gate
            .registration_agent_ids
            .insert("alice".into(), "gate_alice_only".into());
        let register = |shared: &mut Shared, name: &str| {
            let (status, answer) = gate_register(
                &mut shared.world,
                "sh_at_fixture",
                &json!({"name":name,"recovery":"fixture-recovery"}),
            );
            assert_eq!(status, 200);
            answer
        };
        let alice = register(&mut shared, "alice");
        let bob = register(&mut shared, "bob");
        assert_eq!(alice["agent_id"], "gate_alice_only");
        assert_ne!(alice["agent_id"], bob["agent_id"]);
        assert_ne!(alice["gid"], bob["gid"]);
        assert_eq!(bob["agent_id"], shared.world.agents["bob"].id);
        assert_ne!(alice["agent_id"], shared.world.agents["alice"].id);
        let renewed = register(&mut shared, "alice");
        assert_eq!(renewed["agent_id"], alice["agent_id"]);
        assert_eq!(renewed["gid"], alice["gid"]);
        assert_ne!(renewed["token"], alice["token"]);
        assert!(!gate_token_current(
            &shared.world,
            alice["token"].as_str().unwrap()
        ));
        assert!(gate_token_current(
            &shared.world,
            renewed["token"].as_str().unwrap()
        ));
    }

    #[test]
    fn default_dm_thread_reply_preserves_parent_channel_and_explicit_overrides() {
        let mut shared = Shared::default();
        let alice = create_agent(&mut shared.world, "alice", "fixture", json!({}), "agent");
        let bob = create_agent(&mut shared.world, "bob", "fixture", json!({}), "agent");
        let (status, answer) = route(
            &mut shared,
            "POST",
            "/v1/dm",
            "",
            &alice.token,
            &json!({"to":"bob","text":"parent"}),
        );
        assert_eq!(status, 200, "{answer}");
        let parent = answer["data"]["message"]["id"].as_str().unwrap();
        let parent_channel = shared.world.deliveries["bob"][0].item["channel_id"].clone();
        assert!(parent_channel.as_str().unwrap().starts_with("dmch_"));
        let (status, answer) = route(
            &mut shared,
            "POST",
            &format!("/v1/messages/{parent}/replies"),
            "",
            &bob.token,
            &json!({"text":"reply"}),
        );
        assert_eq!(status, 200, "{answer}");
        let reply = &shared.world.deliveries["alice"][0].item;
        assert_eq!(reply["reason"], "thread-reply");
        assert_eq!(reply["channel_id"], parent_channel);
        assert_eq!(reply["message"]["channel_id"], parent_channel);
        assert_eq!(reply["message"]["thread_id"], parent);
        let stored = shared.world.messages.last().unwrap().clone();
        let override_id = queue(
            &mut shared.world,
            "alice",
            &stored,
            "thread-reply",
            Some("channel_explicit"),
        );
        let overridden = shared.world.deliveries["alice"]
            .iter()
            .find(|d| d.item["id"] == override_id)
            .unwrap();
        assert_eq!(overridden.item["channel_id"], "channel_explicit");
        let non_dm_id = queue(&mut shared.world, "alice", &stored, "channel", None);
        let non_dm = shared.world.deliveries["alice"]
            .iter()
            .find(|d| d.item["id"] == non_dm_id)
            .unwrap();
        assert_eq!(non_dm.item["channel_id"], "dmch");
    }

    #[test]
    fn thread_reply_route_preserves_channel_and_dm_roots_after_delivery_history_retirement() {
        for channel_root in [false, true] {
            for retire_parent_delivery in [false, true] {
                let mut shared = Shared::default();
                let alice = create_agent(&mut shared.world, "alice", "fixture", json!({}), "agent");
                let bob = create_agent(&mut shared.world, "bob", "fixture", json!({}), "agent");
                shared.world.channels.insert(
                    "general".into(),
                    ("ch_general".into(), vec!["alice".into(), "bob".into()]),
                );
                let root_path = if channel_root {
                    "/v1/channels/general/messages"
                } else {
                    "/v1/dm"
                };
                let (status, answer) = route(
                    &mut shared,
                    "POST",
                    root_path,
                    "",
                    &alice.token,
                    &json!({"to":"bob", "text":"root"}),
                );
                assert_eq!(
                    status, 200,
                    "channel={channel_root}/retired={retire_parent_delivery}: {answer}"
                );
                let parent = if channel_root {
                    &answer["data"]["id"]
                } else {
                    &answer["data"]["message"]["id"]
                }
                .as_str()
                .unwrap()
                .to_string();
                let root_delivery = &shared.world.deliveries["bob"][0].item;
                let root_channel = root_delivery["channel_id"].as_str().unwrap().to_string();
                let expected: String = if channel_root {
                    "ch_general".into()
                } else {
                    "dmch_alice_bob".into()
                };
                assert_eq!(root_channel, expected);
                assert_eq!(root_delivery["message"]["channel_id"], root_channel);
                assert_eq!(
                    shared
                        .world
                        .messages
                        .iter()
                        .find(|m| m.id == parent)
                        .unwrap()
                        .channel_id
                        .as_deref(),
                    Some(root_channel.as_str())
                );
                if retire_parent_delivery {
                    shared.world.deliveries.get_mut("bob").unwrap().clear();
                }
                let (status, answer) = route(
                    &mut shared,
                    "POST",
                    &format!("/v1/messages/{parent}/replies"),
                    "",
                    &bob.token,
                    &json!({"text":"reply"}),
                );
                assert_eq!(
                    status, 200,
                    "channel={channel_root}/retired={retire_parent_delivery}: {answer}"
                );
                let reply_id = answer["data"]["id"].as_str().unwrap();
                let replies = &shared.world.deliveries["alice"];
                assert_eq!(replies.len(), 1);
                let reply = &replies[0].item;
                assert_eq!(reply["reason"], "thread-reply");
                assert_eq!(reply["message_id"], reply_id);
                assert_eq!(
                    reply["channel_id"], root_channel,
                    "channel={channel_root}/retired={retire_parent_delivery}"
                );
                assert_eq!(reply["message"]["channel_id"], root_channel);
                assert_eq!(reply["message"]["thread_id"], parent);
                assert_eq!(
                    shared.world.messages.last().unwrap().channel_id.as_deref(),
                    Some(root_channel.as_str())
                );
            }
        }
    }
    #[test]
    fn explicit_null_dm_reply_route_survives_delivery_retirement_without_changing_default_or_channel_routes(
    ) {
        for kind in ["null-dm", "default-dm", "channel"] {
            for retire in [false, true] {
                let mut shared = Shared::default();
                let alice = create_agent(&mut shared.world, "alice", "fixture", json!({}), "agent");
                let bob = create_agent(&mut shared.world, "bob", "fixture", json!({}), "agent");
                shared.world.channels.insert(
                    "general".into(),
                    ("ch_general".into(), vec!["alice".into(), "bob".into()]),
                );
                let path = if kind == "channel" {
                    "/v1/channels/general/messages"
                } else {
                    "/v1/dm"
                };
                let (status, answer) = route(
                    &mut shared,
                    "POST",
                    path,
                    "",
                    &alice.token,
                    &json!({"to":"bob", "text":"root"}),
                );
                assert_eq!(status, 200, "kind={kind}/retire={retire}: {answer}");
                let parent = if kind == "channel" {
                    &answer["data"]["id"]
                } else {
                    &answer["data"]["message"]["id"]
                }
                .as_str()
                .unwrap()
                .to_string();
                let delivery_id = shared.world.deliveries["bob"][0].item["id"]
                    .as_str()
                    .unwrap()
                    .to_string();
                if kind == "null-dm" {
                    clear_message_delivery_channel(&mut shared.world, &delivery_id);
                }
                let expected = match kind {
                    "null-dm" => Value::Null,
                    "default-dm" => json!("dmch_alice_bob"),
                    _ => json!("ch_general"),
                };
                let root = shared
                    .world
                    .messages
                    .iter()
                    .find(|m| m.id == parent)
                    .unwrap();
                assert_eq!(json!(root.channel_id), expected);
                assert_eq!(root.null_channel, kind == "null-dm");
                assert_eq!(
                    shared.world.deliveries["bob"][0].item["channel_id"],
                    expected
                );
                assert_eq!(
                    shared.world.deliveries["bob"][0].item["message"]["channel_id"],
                    expected
                );
                if retire {
                    shared.world.deliveries.get_mut("bob").unwrap().clear();
                }
                let (status, answer) = route(
                    &mut shared,
                    "POST",
                    &format!("/v1/messages/{parent}/replies"),
                    "",
                    &bob.token,
                    &json!({"text":"reply"}),
                );
                assert_eq!(status, 200, "kind={kind}/retire={retire}: {answer}");
                let replies = &shared.world.deliveries["alice"];
                assert_eq!(replies.len(), 1);
                assert_eq!(
                    replies[0].item["channel_id"], expected,
                    "kind={kind}/retire={retire}"
                );
                assert_eq!(replies[0].item["message"]["channel_id"], expected);
                assert_eq!(replies[0].item["message"]["thread_id"], parent);
                let reply = shared.world.messages.last().unwrap();
                assert_eq!(json!(reply.channel_id), expected);
                assert_eq!(reply.null_channel, kind == "null-dm");
            }
        }
    }
}

#[cfg(test)]
mod retry_source_tests {
    use super::*;
    #[test]
    fn queued_error_never_inherits_the_persistent_retry_after_hint() {
        for recipient_specific in [false, true] {
            for queued_status in [429, 503] {
                let mut shared = Shared::default();
                let request = "POST /v1/dm";
                let persistent = if recipient_specific {
                    "POST /v1/dm to=alice"
                } else {
                    request
                };
                shared
                    .api_errors
                    .insert(persistent.into(), (429, "persistent".into()));
                shared.api_retry_after = Some("7".into());
                shared
                    .api_error_sequences
                    .insert(request.into(), [(queued_status, "queued".into())].into());
                let body = json!({"to":"alice","text":"fixture"});
                let first_hint = configured_retry_after(&shared, request, &body);
                let first = route(&mut shared, "POST", "/v1/dm", "", "", &body);
                assert_eq!(first.0, queued_status);
                assert_eq!(first.1["error"]["code"], "queued");
                assert!(
                    first_hint.is_none(),
                    "a queued response did not configure persistent pacing"
                );
                let second_hint = configured_retry_after(&shared, request, &body);
                let second = route(&mut shared, "POST", "/v1/dm", "", "", &body);
                assert_eq!(second.0, 429);
                assert_eq!(second.1["error"]["code"], "persistent");
                assert_eq!(second_hint.as_deref(), Some("7"));
                shared.api_errors.clear();
                assert!(configured_retry_after(&shared, request, &body).is_none());
            }
        }
    }

    #[test]
    fn distinct_underscore_dm_pairs_keep_listing_history_participants_and_reply_routes_separate() {
        assert_eq!(conversation_id("alice", "bob"), "dm_alice_bob");
        assert_eq!(conversation_id("bob", "alice"), "dm_alice_bob");
        assert_eq!(conversation_id("", ""), "dm__");
        assert_ne!(conversation_id("", "_"), conversation_id("_", "_"));
        assert_ne!(conversation_id("a", "b_c"), conversation_id("a_b", "c"));
        assert_eq!(conversation_id("a", "b_c"), conversation_id("b_c", "a"));
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (a, bc, ab, c, third) = {
            let mut held = shared.lock().unwrap();
            let mut agent =
                |name: &str| create_agent(&mut held.world, name, "fixture", json!({}), "agent");
            (
                agent("a"),
                agent("b_c"),
                agent("a_b"),
                agent("c"),
                agent("third_pair"),
            )
        };
        let (first_root, first_id) = {
            let (status, answer) = route(
                &mut shared.lock().unwrap(),
                "POST",
                "/v1/dm",
                "",
                &a.token,
                &json!({"to":bc.name,"text":"first pair root"}),
            );
            assert_eq!(status, 200);
            (
                answer["data"]["message"]["id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                answer["data"]["conversation_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        };
        let (second_root, second_id) = {
            let (status, answer) = route(
                &mut shared.lock().unwrap(),
                "POST",
                "/v1/dm",
                "",
                &ab.token,
                &json!({"to":c.name,"text":"second pair root"}),
            );
            assert_eq!(status, 200);
            (
                answer["data"]["message"]["id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                answer["data"]["conversation_id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        };
        assert_ne!(first_id, second_id);
        assert!(first_id.starts_with("dm___") && second_id.starts_with("dm___"));
        add_participant(&shared, &a.name, &bc.name, &third.name);
        let (status, replied) = route(
            &mut shared.lock().unwrap(),
            "POST",
            &format!("/v1/messages/{first_root}/replies"),
            "",
            &third.token,
            &json!({"text":"third participant reply"}),
        );
        assert_eq!(status, 200);
        let reply_id = replied["data"]["id"].as_str().unwrap().to_string();
        for (actor, expected_id, expected_count) in [
            (&a, &first_id, 3),
            (&bc, &first_id, 3),
            (&third, &first_id, 3),
            (&ab, &second_id, 2),
            (&c, &second_id, 2),
        ] {
            let (status, listed) = route(
                &mut shared.lock().unwrap(),
                "GET",
                "/v1/dm/conversations",
                "",
                &actor.token,
                &Value::Null,
            );
            assert_eq!(status, 200);
            let listed = listed["data"].as_array().unwrap();
            assert_eq!(
                listed.len(),
                1,
                "each participant discovers only its own canonical pair"
            );
            assert_eq!(listed[0]["id"], expected_id.as_str());
            assert_eq!(
                listed[0]["participants"].as_array().unwrap().len(),
                expected_count
            );
            let (status, history) = route(
                &mut shared.lock().unwrap(),
                "GET",
                &format!("/v1/dm/{expected_id}/messages"),
                "",
                &actor.token,
                &Value::Null,
            );
            assert_eq!(status, 200);
            let ids: Vec<&str> = history["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|message| message["id"].as_str().unwrap())
                .collect();
            if expected_id == &first_id {
                assert_eq!(ids, vec![reply_id.as_str(), first_root.as_str()]);
            } else {
                assert_eq!(ids, vec![second_root.as_str()]);
            }
        }
        let held = shared.lock().unwrap();
        let root = held
            .world
            .messages
            .iter()
            .find(|m| m.id == first_root)
            .unwrap();
        let reply = held
            .world
            .messages
            .iter()
            .find(|m| m.id == reply_id)
            .unwrap();
        assert_eq!(reply.conversation, first_id);
        assert_eq!(reply.channel_id, root.channel_id);
        assert_ne!(reply.conversation, conversation_id(&third.name, &a.name));
        assert_eq!(
            held.world.deliveries[&a.name][0].item["channel_id"],
            held.world.deliveries[&bc.name][0].item["channel_id"]
        );
        assert_ne!(
            held.world.deliveries[&bc.name][0].item["channel_id"],
            held.world.deliveries[&c.name][0].item["channel_id"]
        );
    }
}
