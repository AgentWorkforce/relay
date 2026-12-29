#![cfg(all(target_os = "linux", feature = "production-binaries"))]

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, oneshot};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::Message;

const RECEIVER_TOKEN: &str = "nt_hook_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const INSTALLATION_ID: &str = "33333333-3333-4333-8333-333333333333";
const SILENT: &str = "silent\tAgent Relay inbox has no pending messages\n";
const WAKE: &str = "wake\tAgent Relay inbox has pending messages\t{}\n";
const DRY_RUN: &str = "silent\tDry run leaves the Agent Relay receiver and inbox untouched\n";

#[derive(Default)]
struct Queue {
    messages: Vec<Value>,
    reads: usize,
    acks: usize,
    denied: bool,
}

struct Install {
    temp: tempfile::TempDir,
    core: PathBuf,
    state: PathBuf,
    hook: PathBuf,
    runtime: PathBuf,
}

impl Install {
    fn new(cloud: String) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let core = temp.path().join(".local/bin/agent-relay-node");
        std::fs::create_dir_all(core.parent().unwrap()).unwrap();
        std::fs::copy(env!("CARGO_BIN_EXE_agent-relay-node"), &core).unwrap();
        let hook = temp.path().join("hooks/scripts/agent-relay-inbox.sh");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/muse-ai-relay-hook.sh"),
            &hook,
        )
        .unwrap();
        let runtime = temp.path().join("hook-runtime.sh");
        std::fs::write(
            &runtime,
            r#"
wake() {
    [[ $# == 2 ]] || return 1
    printf 'wake\t%s\t%s\n' "$1" "$2"
}
silent() {
    [[ $# == 1 ]] || return 1
    printf 'silent\t%s\n' "$1"
}
"#,
        )
        .unwrap();
        let state = temp.path().join(".local/state/agent-relay/muse-hooks");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("device.json"),
            json!({
                "identity": { "workspace_id": "fixture", "grant_id": "fixture", "agent_id": "123" },
                "install_id": INSTALLATION_ID,
                "session": { "siteURL": cloud, "accessToken": "test-device-fixture" }
            })
            .to_string(),
        )
        .unwrap();
        Self {
            temp,
            core,
            state,
            hook,
            runtime,
        }
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(&self.core);
        command
            .args(["muse-hooks"])
            .args(arguments)
            .env("HOME", self.temp.path());
        command
    }

    fn status(&self) -> Value {
        let output = self.command(&["status"]).output().unwrap();
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn tick(&self) -> String {
        self.run_hook(false)
    }

    fn run_hook(&self, dry_run: bool) -> String {
        let output = Command::new("/bin/bash")
            .arg(&self.hook)
            .env("HOME", self.temp.path().join("hook-runner-home"))
            .env("HATCH_HOOK_RUNTIME", &self.runtime)
            .env("HATCH_HOOK_DRY_RUN", if dry_run { "1" } else { "0" })
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    }

    fn take(&self) -> Output {
        self.command(&["take"]).output().unwrap()
    }

    fn stop(&self) {
        if let Some(pid) = self.status()["pid"].as_i64() {
            // SAFETY: this pid is from the running receiver in this exclusive
            // temporary installation, which this test started.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        }
    }
}

impl Drop for Install {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn until(mut predicate: impl FnMut() -> bool) {
    for _ in 0..200 {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("receiver did not reach the expected state");
}

async fn read_request(stream: &mut BufReader<TcpStream>) -> Option<(String, Value)> {
    let mut request_line = String::new();
    if stream.read_line(&mut request_line).await.unwrap() == 0 {
        return None;
    }
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        if line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.unwrap();
    Some((request_line, serde_json::from_slice(&bytes).unwrap()))
}

async fn cloud_request(stream: TcpStream, relay: String, queue: Arc<Mutex<Queue>>, state: PathBuf) {
    let mut stream = BufReader::new(stream);
    let Some((request_line, body)) = read_request(&mut stream).await else {
        return;
    };
    assert!(request_line.starts_with("POST /cloud/api/v1/muse-hooks "));
    assert_eq!(body["identity"]["agent_id"], "123");
    assert_eq!(body["receiver_id"], INSTALLATION_ID);
    let mut status = "200 OK";
    let response = match body["operation"].as_str().unwrap() {
        "describe" => {
            json!({ "agent_id": "123", "name": "test-muse", "address": "test-muse@cloud-123",
            "relay_workspace_id": "fixture", "base_url": relay })
        }
        "mint" => {
            json!({ "node_id": "node_direct_123", "node_name": "direct-test", "token": RECEIVER_TOKEN })
        }
        "queue" => {
            let mut queue = queue.lock().unwrap();
            queue.reads += 1;
            if queue.denied {
                status = "403 Forbidden";
                json!({ "error": "This Muse hook no longer owns its inbox queue." })
            } else {
                json!(queue.messages)
            }
        }
        "ack" => {
            // The receiver has already committed a whole message locally.
            assert!(["pending", "in-flight", "handled"].iter().any(|directory| {
                std::fs::read_dir(state.join("inbox").join(directory))
                    .unwrap()
                    .any(|entry| {
                        entry
                            .unwrap()
                            .path()
                            .extension()
                            .is_some_and(|suffix| suffix == "json")
                    })
            }));
            let mut queue = queue.lock().unwrap();
            queue.messages.retain(|message| {
                !body["delivery_ids"]
                    .as_array()
                    .unwrap()
                    .contains(&message["delivery_id"])
            });
            queue.acks += 1;
            json!({ "acknowledged": true })
        }
        operation => panic!("Unexpected Cloud operation: {operation}"),
    };
    respond(&mut stream, status, response).await;
}

async fn respond(stream: &mut BufReader<TcpStream>, status: &str, response: Value) {
    let response = response.to_string();
    let headers = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", response.len());
    stream
        .get_mut()
        .write_all(headers.as_bytes())
        .await
        .unwrap();
    stream
        .get_mut()
        .write_all(response.as_bytes())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn sigterm_waits_for_a_rotated_cloud_device_session_to_be_saved() {
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let installed = Install::new(format!("http://{}", http.local_addr().unwrap()));
    let device = installed.state.join("device.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&device).unwrap()).unwrap();
    config["session"]["accessTokenExpiresAt"] = json!("2000-01-01T00:00:00Z");
    config["session"]["refreshToken"] = json!("expired-session-refresh-fixture");
    std::fs::write(&device, config.to_string()).unwrap();

    let (requested, refresh_arrived) = oneshot::channel();
    let (release, respond_to_refresh) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = http.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let (request_line, body) = read_request(&mut stream).await.unwrap();
        assert!(request_line.starts_with("POST /cloud/api/v1/auth/token/refresh "));
        assert_eq!(body["refreshToken"], "expired-session-refresh-fixture");
        requested.send(()).unwrap();
        respond_to_refresh.await.unwrap();
        respond(
            &mut stream,
            "200 OK",
            json!({
                "accessToken": "new-access-fixture", "refreshToken": "rotated-refresh-fixture"
            }),
        )
        .await;
    });

    assert_eq!(installed.tick(), SILENT);
    tokio::time::timeout(Duration::from_secs(5), refresh_arrived)
        .await
        .unwrap()
        .unwrap();
    installed.stop();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(installed.status()["running"], true);
    release.send(()).unwrap();
    server.await.unwrap();
    until(|| installed.status()["running"] == false).await;
    let saved: Value = serde_json::from_slice(&std::fs::read(&device).unwrap()).unwrap();
    assert_eq!(saved["session"]["accessToken"], "new-access-fixture");
    assert_eq!(saved["session"]["refreshToken"], "rotated-refresh-fixture");
}

async fn socket(stream: TcpStream, mut pushes: broadcast::Receiver<()>) {
    let mut socket =
        tokio_tungstenite::accept_hdr_async(stream, |request: &Request, response: Response| {
            assert_eq!(
                request.headers().get("authorization").unwrap(),
                format!("Bearer {RECEIVER_TOKEN}").as_str()
            );
            assert!(!request.uri().query().unwrap_or_default().contains("token="));
            Ok(response)
        })
        .await
        .unwrap();
    let register = socket.next().await.unwrap().unwrap();
    let register: Value = serde_json::from_str(register.to_text().unwrap()).unwrap();
    assert_eq!(register["machine_id"], "cloud-123");
    assert_eq!(register["type"], "node.register");
    socket
        .send(Message::Text(
            json!({
                "v": 1, "type": "reply", "id": register["id"], "ok": true,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    loop {
        tokio::select! {
            pushed = pushes.recv() => {
                if pushed.is_err() || socket.send(Message::Text(json!({
                    "v": 1, "type": "deliver"
                }).to_string().into())).await.is_err() {
                    break;
                }
            }
            read = socket.next() => {
                if read.is_none_or(|message| message.is_err() || message.as_ref().unwrap().is_close()) {
                    break;
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn installed_hook_spools_on_push_and_restarts_without_replaying() {
    let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let installed = Install::new(format!("http://{}", http.local_addr().unwrap()));
    let relay = format!("http://{}", ws.local_addr().unwrap());
    let state = installed.state.clone();
    let queue = Arc::new(Mutex::new(Queue::default()));
    let queue_for_server = queue.clone();
    let cloud_server = tokio::spawn(async move {
        loop {
            let (stream, _) = http.accept().await.unwrap();
            cloud_request(
                stream,
                relay.clone(),
                queue_for_server.clone(),
                state.clone(),
            )
            .await;
        }
    });
    let (push, _) = broadcast::channel(8);
    let push_for_server = push.clone();
    let ws_server = tokio::spawn(async move {
        loop {
            let (stream, _) = ws.accept().await.unwrap();
            tokio::spawn(socket(stream, push_for_server.subscribe()));
        }
    });

    assert_eq!(installed.run_hook(true), DRY_RUN);
    assert!(!installed.state.join("receiver.lock").exists());
    assert_eq!(installed.tick(), SILENT);
    until(|| installed.status()["transport"] == "live" && queue.lock().unwrap().reads == 1).await;
    let first_pid = installed.status()["pid"].clone();
    assert_eq!(installed.tick(), SILENT);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(queue.lock().unwrap().reads, 1);

    let message = json!({
        "id": "message-123", "delivery_id": "del_fixture", "from": "peer", "sender_id": "456", "sender_proof": "fixture-proof",
        "text": "hello\nthere", "reason": "dm", "channel_id": null, "channel_name": null, "thread_id": null
    });
    queue.lock().unwrap().messages.push(message.clone());
    assert!(push.send(()).is_ok());
    until(|| queue.lock().unwrap().acks == 1).await;
    assert_eq!(installed.run_hook(true), DRY_RUN);
    assert_eq!(installed.tick(), WAKE);
    let taken = installed.take();
    let record: Value = serde_json::from_slice(&taken.stdout).unwrap();
    assert_eq!(record["id"], "message-123");
    assert_eq!(record["text"], "hello\nthere");
    assert_eq!(record["sender_proof"], "fixture-proof");
    assert_eq!(record["ref"].as_str().unwrap().len(), 12);
    assert_eq!(installed.tick(), SILENT);
    assert!(installed
        .command(&["finish", "--id", "message-123"])
        .status()
        .unwrap()
        .success());

    installed.stop();
    until(|| installed.status()["running"] == false).await;
    queue.lock().unwrap().messages.push(message);
    assert_eq!(installed.tick(), SILENT);
    until(|| installed.status()["transport"] == "live" && queue.lock().unwrap().acks == 2).await;
    assert_ne!(installed.status()["pid"], first_pid);
    assert!(installed.take().stdout.is_empty());
    assert_eq!(installed.tick(), SILENT);

    queue.lock().unwrap().denied = true;
    assert!(push.send(()).is_ok());
    until(|| {
        let state = installed.status();
        state["running"] == false && state["transport"] == "setup-required"
    })
    .await;
    let reads = queue.lock().unwrap().reads;
    assert_eq!(installed.tick(), SILENT);
    assert_eq!(installed.status()["running"], false);
    assert_eq!(queue.lock().unwrap().reads, reads);
    cloud_server.abort();
    ws_server.abort();
}
