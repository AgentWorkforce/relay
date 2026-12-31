//! Direct node WebSocket framing, URL builders, and close-frame parsing.

use futures_util::{SinkExt, StreamExt};
use relaycast::types::DirectNodeToken;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    tungstenite::{client::IntoClientRequest, Message},
    MaybeTlsStream, WebSocketStream,
};

/// Seconds between `node.heartbeat` frames on a direct node socket.
pub const NODE_HEARTBEAT_SECONDS: u64 = 15;

/// `{ws|wss}://host/v1/node/ws?token=…&origin_surface=desktop&…` for an
/// already validated origin.
pub fn node_socket_url(base_url: &str, node_token: &str, version: &str) -> String {
    node_socket(base_url, "/v1/node/ws", Some(node_token), version)
}

/// `{ws|wss}://host/v1/node/ws?origin_surface=desktop&…`: the spawn node's
/// socket, whose token goes in the `Authorization` header instead.
pub fn broker_node_socket_url(base_url: &str, version: &str) -> String {
    node_socket(base_url, "/v1/node/ws", None, version)
}

/// `{ws|wss}://host/relay-node/v1/ws?origin_surface=desktop&…`: Control's
/// bridge of the spawn node's socket on a gate-only install, where Control
/// holds the node token. The relay-node credential goes in the
/// `Authorization` header only, never in the URL.
pub fn control_node_socket_url(control_url: &str, version: &str) -> String {
    node_socket(control_url, "/relay-node/v1/ws", None, version)
}

fn node_socket(base_url: &str, path: &str, node_token: Option<&str>, version: &str) -> String {
    let (scheme, host) = match base_url.split_once("://") {
        Some(("http", host)) => ("ws", host),
        Some((_, host)) => ("wss", host),
        None => ("wss", base_url),
    };
    let socket = format!("{scheme}://{}{path}", host.trim_end_matches('/'));
    // A validated origin always forms a URL; anything else is returned as
    // it is, for the connection to refuse, rather than stopping the core.
    let Ok(mut url) = url::Url::parse(&socket) else {
        return socket;
    };
    {
        let mut query = url.query_pairs_mut();
        if let Some(token) = node_token {
            query.append_pair("token", token);
        }
        query
            .append_pair("origin_surface", "desktop")
            .append_pair("origin_client", "relay-desktop")
            .append_pair("origin_version", version);
    }
    url.into()
}

/// The first frame on a direct node socket.
/// `instance_id` names this install's provider for the node, so two
/// installs serving one agent are told apart instead of superseding each
/// other.
pub fn register_frame(
    node: &DirectNodeToken,
    version: &str,
    machine_id: &str,
    instance_id: &str,
) -> Value {
    json!({
        "v": 1,
        "id": format!("register-{}", node.node_id),
        "type": "node.register",
        "node_id": node.node_id,
        "name": node.node_name,
        "machine_id": machine_id,
        "capabilities": [],
        "max_agents": 1,
        "tags": ["implicit", "direct", "sdk"],
        "version": format!("relay-desktop/{version}"),
        "resume_cursor": null,
        "provider": {"name": "default", "instance_id": instance_id},
    })
}

/// The application-level keepalive; there is no WebSocket ping.
pub fn heartbeat_frame(node: &DirectNodeToken, version: &str) -> Value {
    json!({
        "v": 1,
        "type": "node.heartbeat",
        "load": null,
        "active_agents": 1,
        "handlers_live": false,
        "node_id": node.node_id,
        "name": node.node_name,
        "capabilities": [],
        "max_agents": 1,
        "version": format!("relay-desktop/{version}"),
    })
}

/// The agent id a direct node id carries (`node_direct_<agent id>`).
pub fn agent_id_of_node(node_id: &str) -> &str {
    node_id.strip_prefix("node_direct_").unwrap_or(node_id)
}

/// Whether a frame is Relaycast's accepting reply to this socket's
/// `node.register` (a reply echoes the request `id`).
pub fn is_register_reply(frame: &Value) -> bool {
    frame["type"] == "reply"
        && frame["ok"] != false
        && frame["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("register-"))
}

/// Whether a frame is Relaycast refusing this socket's `node.register`.
pub fn is_register_refusal(frame: &Value) -> bool {
    matches!(frame["type"].as_str(), Some("reply" | "error"))
        && frame["ok"] == false
        && frame["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("register-"))
}

/// Whether a register refusal says another install's provider instance
/// holds the node (409 `provider_instance_conflict`).
pub fn is_instance_conflict(frame: &Value) -> bool {
    let code = refusal_code(frame);
    let status = frame["status"]
        .as_u64()
        .or_else(|| frame["error"]["status"].as_u64());
    code == Some("provider_instance_conflict") || status == Some(409)
}

/// The least wait a register refusal asks for: `retry_after_ms`, or
/// `retry_after` in seconds, on the frame or its `error`.
pub fn refusal_retry_after(frame: &Value) -> Option<Duration> {
    retry_after_of(frame).or_else(|| retry_after_of(&frame["error"]))
}

fn retry_after_of(value: &Value) -> Option<Duration> {
    if let Some(ms) = value["retry_after_ms"].as_u64() {
        return Some(Duration::from_millis(ms));
    }
    let seconds = &value["retry_after"];
    seconds.as_u64().map(Duration::from_secs).or_else(|| {
        // A wait too long for a `Duration` (`1e100`) is the longest one,
        // as an integer's would be; callers cap it.
        seconds
            .as_f64()
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            .map(|seconds| {
                Duration::try_from_secs_f64(seconds).unwrap_or(Duration::from_secs(u64::MAX))
            })
    })
}

/// The error code of a register refusal, on the frame or its `error`.
pub fn refusal_code(frame: &Value) -> Option<&str> {
    frame["code"]
        .as_str()
        .or_else(|| frame["error"]["code"].as_str())
}

pub type NodeSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Opens the socket and sends `node.register`. The caller drives the rest.
pub async fn open_node_socket(
    base_url: &str,
    node: &DirectNodeToken,
    version: &str,
    machine_id: &str,
    instance_id: &str,
) -> Result<NodeSocket, tokio_tungstenite::tungstenite::Error> {
    let receive_only = node.token.starts_with("nt_hook_");
    let url = if receive_only {
        broker_node_socket_url(base_url, version)
    } else {
        node_socket_url(base_url, &node.token, version)
    };
    let mut request = url.into_client_request()?;
    if receive_only {
        let bearer = format!("Bearer {}", node.token).parse().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid receiver credential",
            )
        })?;
        request.headers_mut().insert("Authorization", bearer);
    }
    let (mut socket, _) = crate::relay::websocket_tls::connect(request, None).await?;
    let register = register_frame(node, version, machine_id, instance_id);
    send_frame(&mut socket, &register).await?;
    Ok(socket)
}

pub async fn send_frame(
    socket: &mut NodeSocket,
    frame: &Value,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    socket.send(Message::Text(frame.to_string().into())).await
}

/// The next JSON text frame, `None` when the socket ended. Pings are
/// answered by the transport; binary and malformed frames are skipped.
pub async fn next_frame(
    socket: &mut NodeSocket,
) -> Option<Result<Value, tokio_tungstenite::tungstenite::Error>> {
    match next_read(socket).await {
        NodeRead::Frame(value) => Some(Ok(value)),
        NodeRead::Closed(_) => None,
        NodeRead::Failed(error) => Some(Err(error)),
    }
}

/// What the next read of a node socket brought.
pub enum NodeRead {
    Frame(Value),
    /// The socket ended: with the peer's close frame, if it sent one.
    Closed(Option<NodeClose>),
    Failed(tokio_tungstenite::tungstenite::Error),
}

/// The close frame a peer ended a node socket with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeClose {
    pub code: u16,
    pub reason: String,
}

impl NodeClose {
    /// Relaycast closing a socket whose `node.register` lost to another
    /// install's provider instance, or held during a flap: 4009
    /// `provider_instance_conflict`. 4001 (registration rejected) and 4000
    /// (superseded by a newer socket of this instance) are not.
    pub fn is_instance_conflict(&self) -> bool {
        self.code == INSTANCE_CONFLICT_CLOSE
    }

    /// Relaycast's close after any refused `node.register`: 4009 or 4001.
    pub fn is_register_refusal(&self) -> bool {
        matches!(self.code, INSTANCE_CONFLICT_CLOSE | REGISTER_REJECTED_CLOSE)
    }

    /// The least wait the close's reason asks for, when it is a JSON object
    /// with `retry_after_ms` or `retry_after`, or carries
    /// `retry_after_ms=<n>` / `retry_after=<n>`.
    pub fn retry_after(&self) -> Option<Duration> {
        if let Ok(reason) = serde_json::from_str::<Value>(&self.reason) {
            if let Some(wait) = refusal_retry_after(&reason) {
                return Some(wait);
            }
        }
        let number = |key: &str| {
            let at = self.reason.find(key)? + key.len();
            let rest = self.reason[at..].trim_start_matches([' ', '=', ':', '"']);
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u64>().ok()
        };
        number("retry_after_ms")
            .map(Duration::from_millis)
            .or_else(|| {
                // `retry_after_ms` also contains `retry_after`.
                (!self.reason.contains("retry_after_ms"))
                    .then(|| number("retry_after"))
                    .flatten()
                    .map(Duration::from_secs)
            })
    }
}

/// Relaycast's close code for a `provider_instance_conflict` refusal.
pub const INSTANCE_CONFLICT_CLOSE: u16 = 4009;
/// Relaycast's close code for any other refused `node.register`.
pub const REGISTER_REJECTED_CLOSE: u16 = 4001;

/// [`next_frame`], keeping the close frame the peer ended the socket with.
pub async fn next_read(socket: &mut NodeSocket) -> NodeRead {
    loop {
        match socket.next().await {
            None => return NodeRead::Closed(None),
            Some(Ok(Message::Text(text))) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    return NodeRead::Frame(value);
                }
            }
            Some(Ok(Message::Close(frame))) => {
                return NodeRead::Closed(frame.map(|frame| NodeClose {
                    code: u16::from(frame.code),
                    reason: frame.reason.to_string(),
                }))
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return NodeRead::Failed(error),
        }
    }
}
