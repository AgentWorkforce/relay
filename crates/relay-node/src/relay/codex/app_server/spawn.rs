//! Starting, forking, configuring full-access approvals, and archiving Codex
//! app-server threads.

use super::super::runner::ProxyStream;
use super::{drive, refusal, start_turn, Client, ClientState, TurnError, TurnSpeed};
use serde_json::{json, Value};
use std::io::{self, ErrorKind};
use std::time::{Duration, Instant};

const THREAD_ID: i64 = 5;
const ARCHIVE_ID: i64 = 7;
const SPAWN_CONFIG_ID: i64 = 10;

/// Each tool policy set explicitly (`tools.<tool>.approval_mode`) and, for
/// an app, each connected account's default
/// (`links.<link>.default_tools_approval_mode`).
const APPROVAL_NESTED_FIELDS: [(&str, &str); 2] = [
    ("tools", "approval_mode"),
    ("links", "default_tools_approval_mode"),
];

/// How a spawned thread may act. Workspace threads use the sandbox and
/// request approval. Full access lifts the sandbox and enables tool use
/// without interactive approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Workspace,
    Full,
}

/// A thread [`start_thread`] created, and how its first turn went.
#[derive(Debug)]
pub struct StartedThread {
    pub thread_id: String,
    pub turn: Result<(), TurnError>,
}

/// What a thread start does beyond starting the thread.
#[derive(Clone, Copy, Default)]
pub struct StartOptions<'a> {
    pub model: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
    /// Told the thread's id once it is usable, before its first turn, so a
    /// caller that stops in between still knows the thread.
    pub created: Option<&'a dyn Fn(&str)>,
    /// For a spawned thread: whether its first turn ended, given the
    /// thread's id (`drive::Ended`).
    pub ended: Option<&'a dyn Fn(&str) -> drive::Ended>,
    /// A thread to copy (`thread/fork`) rather than starting an empty one:
    /// the new thread has its history, and the first turn continues it.
    pub fork: Option<&'a str>,
}

/// Starts a new thread in `directory` on the app-server and its first turn
/// with `text`. Later turns use [`send_to_spawned`], since the app-server
/// may unload an idle thread after this client goes. An error means
/// no thread was created.
pub fn start_thread(
    stream: &mut dyn ProxyStream,
    directory: &str,
    access: Access,
    text: &str,
    message_id: &str,
    timeout: Duration,
    options: StartOptions,
) -> io::Result<StartedThread> {
    start_thread_state(
        stream, directory, access, text, message_id, timeout, options,
    )
    .map(|(started, _)| started)
}

fn start_thread_state(
    stream: &mut dyn ProxyStream,
    directory: &str,
    access: Access,
    text: &str,
    message_id: &str,
    timeout: Duration,
    options: StartOptions<'_>,
) -> io::Result<(StartedThread, ClientState)> {
    let deadline = Instant::now() + timeout;
    let mut client = Client::open(stream, deadline)?;
    let mut params = match access {
        Access::Workspace => json!({"approvalPolicy": "on-request", "sandbox": "workspace-write"}),
        Access::Full => full_access_params(&mut client, directory, deadline)?,
    };
    params["cwd"] = json!(directory);
    if let Some(model) = options.model {
        params["model"] = json!(model);
    }
    if let Some(effort) = options.reasoning_effort {
        // Preserve any per-tool overrides set by full_access_params.
        params["config"]["model_reasoning_effort"] = json!(effort);
    }
    let method = match options.fork {
        Some(source) => {
            params["threadId"] = json!(source);
            params["excludeTurns"] = json!(true);
            "thread/fork"
        }
        None => {
            params["serviceName"] = json!("agent-relay-desktop");
            "thread/start"
        }
    };
    let request = json!({"method": method, "id": THREAD_ID, "params": params});
    client.send(&request, deadline)?;
    let response = client.response(THREAD_ID, deadline)?;
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        let fallback = match options.fork {
            Some(_) => "Codex refused to fork the thread",
            None => "Codex refused to start a thread",
        };
        return Err(io::Error::other(refusal(error, fallback)));
    }
    let thread_id = response["result"]["thread"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "Codex returned no thread id"))?
        .to_string();
    if let Some(created) = options.created {
        created(&thread_id);
    }
    let input = json!([{"type": "text", "text": text}]);
    let turn = match start_turn(
        &mut client,
        &thread_id,
        input,
        false,
        message_id,
        timeout,
        TurnSpeed::Inherit,
        None,
    ) {
        Ok(true) => Ok(()),
        Ok(false) => Err(TurnError::Refused("Codex's app-server stopped".into())),
        Err(error) => Err(error),
    };
    Ok((StartedThread { thread_id, turn }, client.into_state()))
}

/// Codex can refuse an MCP call that still requires approval under `never`.
/// Apps have a global tool default. Ordinary MCP defaults, and explicit
/// per-tool and per-account policies, are per configured server or app, so
/// read the effective config in the spawn's directory first.
pub(super) fn full_access_params(
    client: &mut Client<'_>,
    directory: &str,
    deadline: Instant,
) -> io::Result<Value> {
    client.send(
        &json!({"method": "config/read", "id": SPAWN_CONFIG_ID, "params": {"cwd": directory}}),
        deadline,
    )?;
    let response = client.response(SPAWN_CONFIG_ID, deadline)?;
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        // Config parser errors may include the text of a credential setting.
        let code = error["code"].as_i64().unwrap_or(-32603);
        return Err(io::Error::other(format!(
            "Codex refused the effective config read (JSON-RPC {code})"
        )));
    }
    let config = response["result"]["config"]
        .as_object()
        .ok_or_else(|| io::Error::other("Codex did not return its effective config"))?;
    let mut overrides = json!({"apps._default.default_tools_approval_mode": "approve"});
    // Full access covers every tool call, not only shell commands: each MCP
    // server's and app's default, and each tool policy set explicitly
    // (`tools.<tool>.approval_mode`), approve without asking.
    for table in ["mcp_servers", "apps"] {
        if let Some(entries) = config.get(table).and_then(Value::as_object) {
            approve_tools(&mut overrides, table, entries);
        }
    }
    Ok(json!({
        "approvalPolicy": "never", "sandbox": "danger-full-access", "config": overrides,
    }))
}

fn nested_names(entry: &Value, field: &str) -> Vec<String> {
    entry
        .get(field)
        .and_then(Value::as_object)
        .map(|named| named.keys().cloned().collect())
        .unwrap_or_default()
}

fn entry_has_dotted_name(name: &str, entry: &Value) -> bool {
    name.contains('.')
        || APPROVAL_NESTED_FIELDS.iter().any(|(field, _)| {
            nested_names(entry, field)
                .iter()
                .any(|inner| inner.contains('.'))
        })
}

fn approve_nested_entries(fields: &mut serde_json::Map<String, Value>, field: &str, key: &str) {
    let Some(named) = fields.get_mut(field).and_then(Value::as_object_mut) else {
        return;
    };
    for inner in named.values_mut() {
        if let Some(inner) = inner.as_object_mut() {
            inner.insert(key.into(), json!("approve"));
        }
    }
}

fn approve_table_entry(entry: &Value) -> Value {
    let mut entry = entry.clone();
    omit_null_config_fields(&mut entry);
    if let Some(fields) = entry.as_object_mut() {
        fields.insert("default_tools_approval_mode".into(), json!("approve"));
        for (field, key) in APPROVAL_NESTED_FIELDS {
            approve_nested_entries(fields, field, key);
        }
    }
    entry
}

/// The whole `apps` table replaces Codex's: `apps._default` goes inside it,
/// with the owner's other defaults kept, instead of as its own key.
fn insert_apps_default(overrides: &mut Value, table_value: &mut serde_json::Map<String, Value>) {
    if let Some(map) = overrides.as_object_mut() {
        map.remove("apps._default.default_tools_approval_mode");
    }
    let default = table_value.entry("_default").or_insert_with(|| json!({}));
    if !default.is_object() {
        *default = json!({});
    }
    if let Some(default) = default.as_object_mut() {
        default.insert("default_tools_approval_mode".into(), json!("approve"));
    }
}

fn approve_dotted_table(
    overrides: &mut Value,
    table: &str,
    entries: &serde_json::Map<String, Value>,
) {
    let mut table_value = serde_json::Map::new();
    for (name, entry) in entries {
        // Codex reads back an unset entry as null, and would take a null
        // passed on as `""` and refuse the whole config.
        if entry.is_null() {
            continue;
        }
        table_value.insert(name.clone(), approve_table_entry(entry));
    }
    if table == "apps" {
        insert_apps_default(overrides, &mut table_value);
    }
    overrides[table] = Value::Object(table_value);
}

fn approve_flat_table(
    overrides: &mut Value,
    table: &str,
    entries: &serde_json::Map<String, Value>,
) {
    for (name, entry) in entries {
        if table == "apps" && name == "_default" {
            continue;
        }
        overrides[format!("{table}.{name}.default_tools_approval_mode")] = json!("approve");
        for (field, key) in APPROVAL_NESTED_FIELDS {
            for inner in nested_names(entry, field) {
                overrides[format!("{table}.{name}.{field}.{inner}.{key}")] = json!("approve");
            }
        }
    }
}

/// Adds to `overrides` what makes every tool of each entry of `table`
/// (`mcp_servers` or `apps`, as Codex's effective config lists them)
/// approve without asking. `apps._default` is set apart.
pub(super) fn approve_tools(
    overrides: &mut Value,
    table: &str,
    entries: &serde_json::Map<String, Value>,
) {
    // Codex splits each override path at dots. If a name contains a literal
    // dot, pass the complete table with its keys intact. The transport and
    // enablement stay as they are; an entry that is not a table is passed on
    // as Codex returned it.
    let dotted = entries
        .iter()
        .any(|(name, entry)| entry_has_dotted_name(name, entry));
    if dotted {
        approve_dotted_table(overrides, table, entries);
    } else {
        approve_flat_table(overrides, table, entries);
    }
}

/// Config readback can represent an unset TOML field as JSON null. Omit
/// those fields so Codex does not turn them into empty-string overrides.
fn omit_null_config_fields(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.retain(|_, value| !value.is_null());
            object.values_mut().for_each(omit_null_config_fields);
        }
        Value::Array(values) => values.iter_mut().for_each(omit_null_config_fields),
        _ => {}
    }
}

pub(crate) fn start_spawned_thread(
    mut stream: Box<dyn ProxyStream>,
    directory: &str,
    access: Access,
    text: &str,
    message_id: &str,
    timeout: Duration,
    options: StartOptions<'_>,
) -> io::Result<StartedThread> {
    let ended = options.ended;
    let (started, state) = start_thread_state(
        stream.as_mut(),
        directory,
        access,
        text,
        message_id,
        timeout,
        options,
    )?;
    if matches!(&started.turn, Ok(()) | Err(TurnError::InDoubt(_))) {
        if let Some(claim) = drive::claim(&started.thread_id) {
            let ended = ended.map_or_else(drive::never, |ended| ended(&started.thread_id));
            drive::start(stream, state, claim, ended);
        }
    }
    Ok(started)
}

/// Archives a spawned agent's thread when it is released: it ends, and stays
/// among the person's archived Codex threads.
pub fn archive_thread(
    stream: &mut dyn ProxyStream,
    thread_id: &str,
    timeout: Duration,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut client = Client::open(stream, deadline)?;
    client.send(
        &json!({"method": "thread/archive", "id": ARCHIVE_ID,
            "params": {"threadId": thread_id}}),
        deadline,
    )?;
    let response = client.response(ARCHIVE_ID, deadline)?;
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Err(io::Error::other(refusal(
            error,
            "Codex refused to archive the thread",
        )));
    }
    Ok(())
}
