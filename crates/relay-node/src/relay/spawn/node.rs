//! This computer's spawn node: one Relaycast node socket, enrolled with the
//! workspace key as a broker-role node, that offers `spawn:<harness>` and
//! `release` capacity and hosts the agents it starts.
//!
//! The node is enrolled once and its id and token are kept in the app data
//! directory (`spawn-node.json`, 0600), so it is the same node across
//! restarts. The id is chosen and saved before the first enrollment is
//! asked for, so every attempt asks for the same node (`Pending`). A token
//! Relaycast stops accepting is rotated with the current one as proof,
//! always under the same id, so the agents spawned on the node stay bound
//! to it (`rotate`); a proof Relaycast refuses `TOKEN_REFUSALS` times in a
//! row is dead, and the node stops and says so, forgetting the enrollment
//! so the next start enrolls a new node rather than asking forever. A name
//! another node holds (another computer of the same name in the workspace,
//! or this computer's own node from an install whose `spawn-node.json` is
//! gone) is never retried: the node is enrolled as `<name>-<4 hex>`
//! instead, saved with it so every restart uses that name
//! (`enroll_named`).
//!
//! Requests the core makes on the socket (`agent.register`) are answered by
//! id. Actions run as their own tasks, so a slow launch never holds up the
//! heartbeat, and their results are kept until Relaycast took them, across
//! connections and restarts (`control_retry::Results`). A `deliver` frame
//! only wakes the agent's delivery: messages are read and acknowledged over
//! HTTP with the agent's own token, as every other agent's are.

mod connection;
mod control_retry;
mod enroll;
mod enrollment;
mod handshake;
pub(crate) use control_retry::Asked;
pub(crate) use control_retry::Results;
pub(crate) use control_retry::KEEP as RESULT_KEEP;
pub(crate) use enroll::GATE_ONLY_UNAVAILABLE;
#[cfg(test)]
use enroll::{
    enroll_named, rename, replay_rename, rotate, saved, wanted_name, Refused, ALTERNATES,
    RENAME_UNAVAILABLE,
};
#[cfg(test)]
use enrollment::{
    alternate, fingerprint, forget, load, node_file, pending, pending_file, read, save,
    save_pending, Enrollment, Pending,
};
pub(crate) use enrollment::{enrolled_name, enrolled_node, node_token};
#[cfg(test)]
use handshake::settle_name;

use super::wire::{self, Advertisement, HarnessId, InventoryAgent, Invoke};
#[cfg(test)]
use crate::relay::state::SpawnState;
use crate::relay::state::SpawnStatus;
use crate::relay::workspace::Secret;
use futures_util::future::BoxFuture;
#[cfg(test)]
use futures_util::SinkExt;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
#[cfg(test)]
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
#[cfg(test)]
use tokio_tungstenite::tungstenite::{self, Message};

pub const NODE_FILE: &str = "spawn-node.json";
/// The node being enrolled, until it is (`enrollment::Pending`).
pub const PENDING_FILE: &str = "spawn-node.pending.json";

/// How many rotations in a row Relaycast refuses the node's token as proof
/// of before the token is taken as dead and the node given up.
const TOKEN_REFUSALS: u32 = 3;
/// Why a bridged node stopped: Control answered its socket with `401`, the
/// install's relay-node credential refused.
const BRIDGE_CREDENTIAL_REFUSED: &str = "Spawning is unavailable on this computer: Agent Relay's Control refused this install's relay-node credential.";

/// What a node is started with; a change starts a new one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeConfig {
    pub base_url: String,
    pub workspace_key: Secret,
    /// The Control origin that brokers a node-scoped `workspace_key`'s
    /// node lookup and enrolment (`<control_url>/relay-node/v1/nodes`);
    /// `None` for a workspace key, whose calls go to `base_url`.
    pub control_url: Option<String>,
    /// The name Cloud lists as the spawn target, and the machine half of
    /// every spawned agent's address, unless another node held it when this
    /// one enrolled: the node then has an alternate of it (`NodeInfo`).
    pub node_name: String,
    pub version: String,
    pub app_data_dir: PathBuf,
    pub harnesses: Vec<HarnessId>,
    /// Owner/name keys sent as `repo_keys`, which Relaycast reads only at
    /// `node.register`: a change reconnects the node. Everything else the
    /// node advertises is read again for each heartbeat.
    pub repositories: Vec<String>,
    /// Whether `workspace_key` is a gate-only desktop's relay-node
    /// credential (`CloudAccess::relay_node_credential`), which the desktop
    /// mints again when told. Control refusing it (`401`, `token_invalid`)
    /// at enrolment, the saved node's lookup or the bridge stops the node
    /// with `credential_refused` set, never retried with the same one.
    pub desktop_credential: bool,
    /// The name chosen in Settings (`spawn_node_name`), which the node is
    /// renamed to under its own id once enrolled; `None` for the computer's
    /// own, `node_name`. A node-scoped credential is bound to its name by
    /// Control, so such a node is not renamed and says so (`name_note`).
    pub chosen_name: Option<String>,
}

/// The node as Relaycast enrolled it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeInfo {
    pub node_id: String,
    pub node_name: String,
}

/// What the node needs from the core.
pub trait NodeHost: Send + Sync + 'static {
    /// Answers one action with its `action.result` frame.
    fn invoke(&self, link: NodeLink, invoke: Invoke) -> BoxFuture<'static, Value>;
    /// The agents this node hosts that run now.
    fn inventory(&self, node: &NodeInfo) -> Vec<InventoryAgent>;
    /// A `deliver` frame for one of them.
    fn deliver(&self, agent: &str, frame: Value);
    fn state(&self, status: SpawnStatus);
    /// What to advertise in the next frame: the configured facts and the
    /// live ones measured now.
    fn advertisement(&self, harnesses: &[HarnessId], repositories: &[String]) -> Advertisement;
    /// Prepares any blocking inputs for the next advertisement off the async
    /// runtime. The default is sufficient for hosts with no such inputs.
    fn prepare_advertisement(&self) {}
    /// A heartbeat was written: evidence the node reaches Agent Relay.
    fn heartbeat_sent(&self);
    /// Notified when places change, for an inventory and a heartbeat at
    /// once rather than at the next tick.
    fn changed(&self) -> Arc<Notify>;
    /// The node is registered on `link`. The connection is serviced while
    /// this runs (heartbeats, replies to requests sent on `link`); actions
    /// and deliveries wait for it, and its first inventory follows it.
    fn connected(&self, _link: NodeLink) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    /// The node is about to register with `token`: claim it for the
    /// signed-in person if it is not yet. Also called every minute while
    /// connected.
    fn claim(&self, _node: &NodeInfo, _token: &Secret) {}
    /// Notified when the claim should be checked at once (a sign-in).
    fn claim_now(&self) -> Arc<Notify> {
        Arc::default()
    }
    /// Relaycast refused something the node sent; `message` says what.
    fn refused(&self, _message: String) {}
    /// `frame` was written to Relaycast. An agent kept listed until its
    /// release result is sent stops being listed after it.
    fn sent(&self, _frame: &Value) {}
}

/// The live socket, as an action sees it: frames to send, and requests
/// answered by id.
#[derive(Clone)]
pub struct NodeLink {
    pub node: NodeInfo,
    /// This connection's Relaycast takes `error_details` on `action.result`
    /// (its register reply named `wire::ERROR_DETAILS_CAPABILITY` as the
    /// contract); learned again on every connection.
    pub error_details: bool,
    outgoing: mpsc::UnboundedSender<Value>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    results: Arc<Mutex<Results>>,
}

/// Ends the requests still waiting on a connection once it closes: their
/// answers could only come on its socket, so each waiter learns at once
/// (`Asked::Closed`) instead of waiting out its time while the actions
/// holding the link keep its waits alive.
struct EndsWaits(Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>);

impl Drop for EndsWaits {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

impl NodeLink {
    /// Creates a link paired with its outgoing frame receiver.
    fn channel(
        node: NodeInfo,
        error_details: bool,
        results: Arc<Mutex<Results>>,
    ) -> (NodeLink, mpsc::UnboundedReceiver<Value>) {
        let (outgoing, queued) = mpsc::unbounded_channel();
        let link = NodeLink {
            node,
            error_details,
            outgoing,
            pending: Arc::default(),
            results,
        };
        (link, queued)
    }

    /// Ends any pending requests waiting on this link when dropped.
    fn ends_waits(&self) -> EndsWaits {
        EndsWaits(self.pending.clone())
    }

    /// The requests waiting for their answer. A lock poisoned by a panic
    /// elsewhere still gives them: each change to them is whole.
    fn pending(&self) -> MutexGuard<'_, HashMap<String, oneshot::Sender<Value>>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A link to no socket, and the frames sent on it.
    #[cfg(test)]
    pub(crate) fn detached(node: NodeInfo) -> (NodeLink, mpsc::UnboundedReceiver<Value>) {
        let (outgoing, sent) = mpsc::unbounded_channel();
        let link = NodeLink {
            node,
            error_details: false,
            outgoing,
            pending: Arc::default(),
            results: Arc::default(),
        };
        (link, sent)
    }

    /// Hands a frame to the request waiting for it; false when none is.
    pub(crate) fn answer(&self, frame: &Value) -> bool {
        let Some(id) = frame["id"].as_str() else {
            return false;
        };
        let waiting = self.pending().remove(id);
        match waiting {
            Some(sender) => {
                let _ = sender.send(frame.clone());
                true
            }
            None => false,
        }
    }
}

/// A running node; stopping it closes the socket.
pub struct SpawnNode {
    config: NodeConfig,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl SpawnNode {
    #[cfg(test)]
    pub(crate) fn start(config: NodeConfig, host: Arc<dyn NodeHost>) -> SpawnNode {
        SpawnNode::start_with(config, host, Arc::default())
    }

    /// Starts the node; `results` holds the results still owed, kept across
    /// nodes so a restarted one sends them too.
    pub(crate) fn start_with(
        config: NodeConfig,
        host: Arc<dyn NodeHost>,
        results: Arc<Mutex<Results>>,
    ) -> SpawnNode {
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(connection::run(config.clone(), host, stopped, results));
        SpawnNode { config, stop, task }
    }

    pub fn config(&self) -> &NodeConfig {
        &self.config
    }

    pub async fn stop(self) {
        let _ = self.stop.send(true);
        let _ = self.task.await;
    }
}

#[cfg(test)]
mod name_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod results_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::harness::codex;
    use std::path::Path;

    fn config(directory: &Path) -> NodeConfig {
        NodeConfig {
            base_url: "https://cast.example".into(),
            workspace_key: Secret::new("rk_live_one".to_string()),
            control_url: None,
            node_name: "mac-desktop".into(),
            version: "1.0.0".into(),
            app_data_dir: directory.to_path_buf(),
            harnesses: vec![codex::ID],
            repositories: Vec::new(),
            desktop_credential: false,
            chosen_name: None,
        }
    }

    #[test]
    fn an_enrollment_is_reused_only_for_the_same_workspace_origin_and_name() {
        let folder = tempfile::tempdir().unwrap();
        let config = config(folder.path());
        let enrollment = Enrollment {
            node_id: "node_desktop_1".into(),
            node_name: "mac-desktop".into(),
            token: Secret::new("nt_live_x".to_string()),
            base_url: config.base_url.clone(),
            workspace: fingerprint(&config.workspace_key),
            rotation_key: None,
            bridged: false,
            chosen: false,
            renamed_from: None,
        };
        save(&node_file(&config), &enrollment).unwrap();
        assert_eq!(load(&config), Some(enrollment));
        // Windows has no mode bits; the private folder's access list applies.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(node_file(&config))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let other_key = NodeConfig {
            workspace_key: Secret::new("rk_live_two".to_string()),
            ..config.clone()
        };
        assert_eq!(load(&other_key), None);
        let other_name = NodeConfig {
            node_name: "other".into(),
            ..config
        };
        assert_eq!(load(&other_name), None);
    }

    /// The report-back requester of a node-scoped workspace asks with the
    /// saved node's token, and only when that node was enrolled at the same
    /// origin with the same workspace credential.
    #[test]
    fn the_node_token_is_read_only_for_the_enrolling_origin_and_credential() {
        let folder = tempfile::tempdir().unwrap();
        let config = config(folder.path());
        assert!(node_token(folder.path(), &config.base_url, &config.workspace_key).is_none());
        let enrollment = Enrollment {
            node_id: "node_desktop_1".into(),
            node_name: "mac-desktop".into(),
            token: Secret::new("nt_live_x".to_string()),
            base_url: config.base_url.clone(),
            workspace: fingerprint(&config.workspace_key),
            rotation_key: None,
            bridged: false,
            chosen: false,
            renamed_from: None,
        };
        save(&node_file(&config), &enrollment).unwrap();
        let node = enrolled_node(folder.path(), &config.base_url, &config.workspace_key);
        assert_eq!(node.unwrap().node_id, "node_desktop_1");
        let other = Secret::new("rk_live_other".to_string());
        assert_eq!(enrolled_node(folder.path(), &config.base_url, &other), None);
        let token = node_token(folder.path(), &config.base_url, &config.workspace_key).unwrap();
        assert_eq!(token.expose(), "nt_live_x");
        assert!(node_token(
            folder.path(),
            "https://other.example",
            &config.workspace_key
        )
        .is_none());
        assert!(node_token(
            folder.path(),
            &config.base_url,
            &Secret::new("sh_wk_other".to_string())
        )
        .is_none());
    }

    /// A record without a token (which no core writes) is not an
    /// enrollment: its id is not sent as this computer's node without the
    /// token as proof.
    #[test]
    fn a_record_without_a_token_is_not_an_enrollment() {
        let folder = tempfile::tempdir().unwrap();
        let config = config(folder.path());
        std::fs::write(
            node_file(&config),
            format!(
                r#"{{"nodeID":"node_desktop_1","nodeName":"mac-desktop","baseURL":"https://cast.example","workspace":"{}"}}"#,
                fingerprint(&config.workspace_key)
            ),
        )
        .unwrap();
        assert_eq!(load(&config), None);
        assert_eq!(read(&config), None);
    }

    /// The node being enrolled is kept beside the enrollment, not in its
    /// place, so an enrollment of another key stays until a new one
    /// replaces it.
    #[test]
    fn a_pending_node_is_kept_in_its_own_file() {
        let folder = tempfile::tempdir().unwrap();
        let config = config(folder.path());
        let asked = Pending::new(&config, "mac-desktop");
        save_pending(&pending_file(&config), &asked).unwrap();
        assert!(!node_file(&config).exists());
        assert_eq!(load(&config), None);
        assert_eq!(pending(&config), Some(asked.clone()));
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(pending_file(&config)).unwrap()).unwrap();
        assert_eq!(written["nodeID"], asked.node_id.as_str());
        assert!(written.get("token").is_none(), "{written}");
        // Forgotten, with or without a file to forget.
        forget(&pending_file(&config)).unwrap();
        assert_eq!(pending(&config), None);
        forget(&pending_file(&config)).unwrap();
    }

    /// Answers one `GET` with `status` and `body`; returns the request.
    fn answering_relaycast(
        status: &'static str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            while !String::from_utf8_lossy(&request).contains("\r\n\r\n") {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });
        (base_url, server)
    }

    /// `mac-desktop` saved with `rk_live_one`, read with `rk_live_two`.
    fn saved_under_an_old_key(base_url: String, folder: &Path) -> (NodeConfig, Enrollment) {
        let old = NodeConfig {
            base_url,
            ..config(folder)
        };
        let enrollment = Enrollment {
            node_id: "node_desktop_1".into(),
            node_name: "mac-desktop".into(),
            token: Secret::new("nt_live_x".to_string()),
            base_url: old.base_url.clone(),
            workspace: fingerprint(&old.workspace_key),
            rotation_key: None,
            bridged: false,
            chosen: false,
            renamed_from: None,
        };
        save(&node_file(&old), &enrollment).unwrap();
        let current = NodeConfig {
            workspace_key: Secret::new("rk_live_two".to_string()),
            ..old
        };
        (current, enrollment)
    }

    #[tokio::test]
    async fn a_new_workspace_key_keeps_the_node_relaycast_lists_under_its_name() {
        let folder = tempfile::tempdir().unwrap();
        let (base_url, server) = answering_relaycast(
            "200 OK",
            r#"{"ok":true,"data":{"id":"node_desktop_1","name":"mac-desktop"}}"#,
        );
        let (config, enrollment) = saved_under_an_old_key(base_url, folder.path());
        let kept = saved(&config).await.unwrap().expect("the node is kept");
        assert_eq!(kept.node_id, enrollment.node_id);
        assert_eq!(kept.token, enrollment.token);
        // Recorded under the new key, so the next start asks nothing.
        assert_eq!(load(&config), Some(kept));
        let request = server.join().unwrap();
        assert!(
            request.starts_with("GET /v1/nodes/mac-desktop "),
            "{request}"
        );
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer rk_live_two"));
    }

    #[tokio::test]
    async fn a_name_held_by_another_node_is_not_this_computers_node() {
        let folder = tempfile::tempdir().unwrap();
        let (base_url, server) = answering_relaycast(
            "200 OK",
            r#"{"ok":true,"data":{"id":"node_desktop_2","name":"mac-desktop"}}"#,
        );
        let (config, _) = saved_under_an_old_key(base_url, folder.path());
        assert_eq!(saved(&config).await, Ok(None));
        assert_eq!(load(&config), None);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn a_name_no_node_holds_enrolls_a_new_node() {
        let folder = tempfile::tempdir().unwrap();
        let (base_url, server) = answering_relaycast(
            "404 Not Found",
            r#"{"ok":false,"error":{"code":"node_not_found","message":"Node not found"}}"#,
        );
        let (config, _) = saved_under_an_old_key(base_url, folder.path());
        assert_eq!(saved(&config).await, Ok(None));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn an_unanswered_check_keeps_the_saved_node_for_the_next_attempt() {
        let folder = tempfile::tempdir().unwrap();
        let (base_url, server) = answering_relaycast(
            "503 Service Unavailable",
            r#"{"ok":false,"error":{"code":"unavailable","message":"try later"}}"#,
        );
        let (config, enrollment) = saved_under_an_old_key(base_url, folder.path());
        assert!(saved(&config).await.is_err());
        assert_eq!(read(&config), Some(enrollment));
        server.join().unwrap();
    }

    /// Answers `count` requests with Relaycast's refusal of a rotation whose
    /// token proof is not the node's current one; returns each request.
    fn refusing_relaycast(count: usize) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            (0..count)
                .map(|_| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut request = Vec::new();
                    let mut buffer = [0_u8; 4096];
                    while !String::from_utf8_lossy(&request).contains("\r\n\r\n{") {
                        let read = stream.read(&mut buffer).unwrap();
                        if read == 0 {
                            break;
                        }
                        request.extend_from_slice(&buffer[..read]);
                    }
                    let body = r#"{"ok":false,"error":{"code":"node_token_proof_required","message":"Node token changed before enrollment completed; retry with the current node token"}}"#;
                    write!(
                        stream,
                        "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    String::from_utf8_lossy(&request).to_lowercase()
                })
                .collect()
        });
        (base_url, server)
    }

    fn idempotency_key(request: &str) -> Option<String> {
        request
            .lines()
            .find_map(|line| line.strip_prefix("idempotency-key: "))
            .map(|key| key.trim().to_string())
    }

    #[tokio::test]
    async fn a_refused_rotation_keeps_the_node_and_retries_with_the_same_key() {
        let folder = tempfile::tempdir().unwrap();
        let (base_url, server) = refusing_relaycast(2);
        let config = NodeConfig {
            base_url,
            ..config(folder.path())
        };
        let enrollment = Enrollment {
            node_id: "node_desktop_1".into(),
            node_name: "mac-desktop".into(),
            token: Secret::new("nt_live_x".to_string()),
            base_url: config.base_url.clone(),
            workspace: fingerprint(&config.workspace_key),
            rotation_key: None,
            bridged: false,
            chosen: false,
            renamed_from: None,
        };
        save(&node_file(&config), &enrollment).unwrap();
        assert!(rotate(&config, &enrollment).await.is_err());
        // Still this computer's node: its agents stay on it.
        let kept = load(&config).expect("the node is kept");
        assert_eq!(kept.node_id, enrollment.node_id);
        assert_eq!(kept.token, enrollment.token);
        assert!(rotate(&config, &kept).await.is_err());
        let requests = server.join().unwrap();
        let keys: Vec<Option<String>> = requests.iter().map(|r| idempotency_key(r)).collect();
        // The same key both times, so a rotation whose answer was lost is
        // recovered by Relaycast's replay rather than refused.
        assert!(
            keys[0].as_ref().is_some_and(|key| key.len() >= 32),
            "{keys:?}"
        );
        assert_eq!(keys[0], keys[1]);
        assert!(requests[0].contains("x-relaycast-node-token: nt_live_x"));
        assert!(requests[0].contains("\"node_id\":\"node_desktop_1\""));
        assert_eq!(load(&config).unwrap().node_id, "node_desktop_1");
    }

    #[tokio::test]
    async fn a_new_node_past_the_plans_device_cap_is_refused_with_the_cap() {
        use crate::relay::contract::plan::PlanLimitKind;
        use std::io::{Read, Write};
        let folder = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 4096];
            while !String::from_utf8_lossy(&request).contains("\r\n\r\n{") {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
            }
            let body = r#"{"ok":false,"error":{"code":"plan_limit_exceeded","message":"Device limit reached","limit":"devices","max":5,"current":5,"plan":"intro","upgrade_url":"https://agentrelay.com/cloud/dashboard/settings#billing"}}"#;
            write!(
                stream,
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            String::from_utf8_lossy(&request).into_owned()
        });
        let config = NodeConfig {
            base_url,
            ..config(folder.path())
        };
        let Err(Refused::PlanLimit(limit)) = enroll_named(&config, None).await else {
            panic!("the device cap is the refusal");
        };
        assert_eq!(limit.limit, PlanLimitKind::Devices);
        assert_eq!((limit.max, limit.current), (5, 5));
        // Not retried under another name, and nothing is enrolled: only
        // the node asked for is kept, for the next attempt.
        assert!(server.join().unwrap().starts_with("POST /v1/nodes "));
        assert_eq!(read(&config), None);
        assert!(pending(&config).is_some());
    }

    #[tokio::test]
    async fn a_request_is_answered_by_the_frame_with_its_id() {
        let (outgoing, mut sent) = mpsc::unbounded_channel();
        let link = NodeLink {
            node: NodeInfo {
                node_id: "n".into(),
                node_name: "mac".into(),
            },
            error_details: false,
            outgoing,
            pending: Arc::default(),
            results: Arc::default(),
        };
        let answering = link.clone();
        let waiter = tokio::spawn(async move {
            answering
                .request(
                    "r1",
                    serde_json::json!({"id": "r1"}),
                    Duration::from_secs(5),
                )
                .await
        });
        assert_eq!(sent.recv().await.unwrap()["id"], "r1");
        assert!(!link.answer(&serde_json::json!({"id": "other"})));
        assert!(link.answer(&serde_json::json!({"id": "r1", "type": "reply", "ok": true})));
        assert_eq!(waiter.await.unwrap().unwrap()["ok"], true);
    }
}
