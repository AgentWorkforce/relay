//! HTTP transport and MCP session framing.

use super::*;

/// One HTTP reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpReply {
    pub status: u16,
    /// `Mcp-Session-Id`.
    pub session: Option<String>,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Why a POST has no reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostError {
    /// The request certainly never reached the server (nothing listens,
    /// the address cannot be used).
    NotSent(String),
    /// It may have reached the server, which may have acted on it.
    Lost(String),
}

/// POSTs to `/mcp`; the seam the tests replace only to break connections.
pub trait McpHttp: Send + Sync {
    fn post(
        &self,
        url: &str,
        token: &Secret,
        session: Option<&str>,
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpReply, PostError>;
}

/// HTTP/1.1 with `ureq`: no proxy, no redirects.
pub struct SystemMcpHttp;

impl McpHttp for SystemMcpHttp {
    fn post(
        &self,
        url: &str,
        token: &Secret,
        session: Option<&str>,
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpReply, PostError> {
        use std::io::Read;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(timeout.min(Duration::from_secs(5)))
            .timeout(timeout)
            .redirects(0)
            .build();
        let mut request = agent
            .post(url)
            .set("authorization", &format!("Bearer {}", token.expose()))
            .set("content-type", "application/json")
            .set("accept", "application/json, text/event-stream")
            .set("mcp-protocol-version", PROTOCOL_VERSION);
        if let Some(session) = session {
            request = request.set("mcp-session-id", session);
        }
        let response = match request.send_bytes(body) {
            Ok(response) => response,
            Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(transport)) => {
                let message = transport.kind().to_string();
                return Err(match transport.kind() {
                    ureq::ErrorKind::Dns
                    | ureq::ErrorKind::ConnectionFailed
                    | ureq::ErrorKind::InvalidUrl
                    | ureq::ErrorKind::UnknownScheme
                    | ureq::ErrorKind::InsecureRequestHttpsOnly => PostError::NotSent(message),
                    _ => PostError::Lost(message),
                });
            }
        };
        let status = response.status();
        let session = response.header("mcp-session-id").map(str::to_string);
        let content_type = response.content_type().to_string();
        let mut body = Vec::new();
        response
            .into_reader()
            .take(MAX_REPLY)
            .read_to_end(&mut body)
            .map_err(|error| PostError::Lost(error.kind().to_string()))?;
        Ok(HttpReply {
            status,
            session,
            content_type,
            body,
        })
    }
}

/// Why a call to T3 Code failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The request never reached T3 Code: it is not running there.
    NotSent(String),
    /// T3 Code refused the sign-in (401 or 403): nothing was done.
    SignIn(u16),
    /// A preceding sign-in refusal is still in backoff.
    SignInBackoff,
    /// The request may have reached T3 Code and been acted on.
    Lost(String),
    /// T3 Code answered, refusing the request: nothing was done.
    Refused(String),
    /// The tool ran and failed, with T3 Code's code and message.
    Tool { code: String, message: String },
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::NotSent(why) => write!(f, "T3 Code is not reachable ({why})"),
            CallError::SignIn(status) => write!(
                f,
                "T3 Code refused Agent Relay's sign-in (HTTP {status}); connect T3 Code again"
            ),
            CallError::SignInBackoff => f.write_str(SIGN_IN_NEEDED),
            CallError::Lost(why) => write!(f, "T3 Code's answer was lost ({why})"),
            CallError::Refused(why) => write!(f, "T3 Code refused the request ({why})"),
            CallError::Tool { code, message } => write!(f, "T3 Code: {message} ({code})"),
        }
    }
}

impl std::error::Error for CallError {}

/// The JSON-RPC message answering request `id` in a reply body: the body
/// itself, or one of its `text/event-stream` events.
pub fn reply_message(reply: &HttpReply, id: u64) -> Option<Value> {
    let text = String::from_utf8_lossy(&reply.body);
    if !reply.content_type.starts_with("text/event-stream") {
        return matching_message(&text, id);
    }
    let mut data = String::new();
    for line in text.lines() {
        if line.is_empty() {
            if let Some(message) = matching_message(&data, id) {
                return Some(message);
            }
            data.clear();
        } else if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    matching_message(&data, id)
}

fn matching_message(text: &str, id: u64) -> Option<Value> {
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(|message| message.get("id").and_then(Value::as_u64) == Some(id))
}

/// One MCP session with one T3 Code server.
pub struct Connection<'a> {
    http: &'a dyn McpHttp,
    url: String,
    token: Secret,
    session: Option<String>,
    next_id: u64,
    timeout: Duration,
    /// `serverInfo.version`.
    pub version: String,
}

impl<'a> Connection<'a> {
    /// Opens a session: `initialize` then `notifications/initialized`.
    pub fn open(
        http: &'a dyn McpHttp,
        credential: &T3Credential,
        timeout: Duration,
    ) -> Result<Connection<'a>, CallError> {
        let url = loopback_url(&credential.mcp_url).map_err(CallError::Refused)?;
        let mut connection = Connection {
            http,
            url,
            token: credential.token.clone(),
            session: None,
            next_id: 1,
            timeout,
            version: String::new(),
        };
        let initialized = connection.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "agent-relay", "version": env!("CARGO_PKG_VERSION")},
            }),
        )?;
        connection.version = initialized
            .pointer("/serverInfo/version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        connection.notify("notifications/initialized")?;
        Ok(connection)
    }

    fn post(&mut self, body: &Value) -> Result<HttpReply, CallError> {
        let bytes =
            serde_json::to_vec(body).map_err(|error| CallError::Refused(error.to_string()))?;
        let reply = self
            .http
            .post(
                &self.url,
                &self.token,
                self.session.as_deref(),
                &bytes,
                self.timeout,
            )
            .map_err(|error| match error {
                PostError::NotSent(why) => CallError::NotSent(why),
                PostError::Lost(why) => CallError::Lost(why),
            })?;
        if let Some(session) = &reply.session {
            self.session = Some(session.clone());
        }
        match reply.status {
            200..=299 => Ok(reply),
            401 | 403 => Err(CallError::SignIn(reply.status)),
            // A server error may come after the tool acted.
            500..=599 => Err(CallError::Lost(format!("HTTP {}", reply.status))),
            status => Err(CallError::Refused(format!("HTTP {status}"))),
        }
    }

    fn notify(&mut self, method: &str) -> Result<(), CallError> {
        self.post(&json!({"jsonrpc": "2.0", "method": method}))
            .map(|_| ())
    }

    /// One JSON-RPC request's `result`.
    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, CallError> {
        let id = self.next_id;
        self.next_id += 1;
        let reply =
            self.post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let Some(message) = reply_message(&reply, id) else {
            return Err(CallError::Lost(
                "no answer to the request in T3 Code's reply".into(),
            ));
        };
        if let Some(error) = message.get("error") {
            let text = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("JSON-RPC error");
            return Err(CallError::Refused(text.to_string()));
        }
        message
            .get("result")
            .cloned()
            .ok_or_else(|| CallError::Lost("an answer without a result".into()))
    }

    /// Every tool name the server lists.
    pub fn tool_names(&mut self) -> Result<BTreeSet<String>, CallError> {
        let mut names = BTreeSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let page = self.request("tools/list", params)?;
            for tool in page
                .get("tools")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(name) = tool.get("name").and_then(Value::as_str) {
                    names.insert(name.to_string());
                }
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(names)
    }

    /// Calls `tool`: its structured result, or its failure.
    pub fn call(&mut self, tool: &str, arguments: Value) -> Result<Value, CallError> {
        let result = self.request("tools/call", json!({"name": tool, "arguments": arguments}))?;
        let payload = result.get("structuredContent").cloned().or_else(|| {
            result
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .and_then(|text| serde_json::from_str(text).ok())
        });
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            let text = || {
                result
                    .pointer("/content/0/text")
                    .and_then(Value::as_str)
                    .unwrap_or("the tool failed")
                    .to_string()
            };
            let field = |key: &str| {
                payload
                    .as_ref()
                    .and_then(|payload| payload.get(key))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };
            return Err(CallError::Tool {
                code: field("code").unwrap_or_else(|| "tool_failed".into()),
                message: field("message").unwrap_or_else(text),
            });
        }
        payload.ok_or_else(|| CallError::Lost(format!("{tool} answered without a result")))
    }
}
