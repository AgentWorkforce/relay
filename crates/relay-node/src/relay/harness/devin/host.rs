//! One persistent, detached ACP connection. Only this process writes provider
//! stdin. Every control-message id is held until this host ends; an uncertain
//! prompt is never re-sent and permission requests cannot hang it.

mod engine;

use super::{mcp, write_record, Record, MARKER};
use crate::relay::process::{ProcessTable, SystemProcesses};
use crate::relay::spawn::launch::SpawnedProcess;
use anyhow::{anyhow, Result};
use engine::{accept_control, Engine};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const FRAME_LIMIT: u64 = 8 * 1024 * 1024;

struct BoundSocket(PathBuf);
impl Drop for BoundSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Provider(Child, PathBuf);
impl Drop for Provider {
    fn drop(&mut self) {
        let _ = self.0.kill();
        if let Ok(status) = self.0.wait() {
            let _ = crate::relay::detach::record_exit(
                &self.1,
                &status
                    .code()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "signal".into()),
            );
        }
    }
}

fn prepare_socket(runtime: &Path, launch_id: &str) -> Result<(UnixListener, BoundSocket, PathBuf)> {
    crate::relay::paths::socket_directory(runtime)?;
    let sockets = PathBuf::from("/tmp").join(format!(
        "agent-relay-devin-{}",
        crate::relay::peer::current_uid()
    ));
    crate::relay::paths::socket_directory(&sockets)?;
    let socket = sockets.join(format!("{launch_id}.sock"));
    // Never unlink a socket that an earlier host might still own.
    let listener = UnixListener::bind(&socket)?;
    let cleanup = BoundSocket(socket.clone());
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok((listener, cleanup, socket))
}

fn initialize_session(
    rx: &Receiver<Value>,
    input: &mut impl Write,
    options: &crate::relay::spawn::wire::ModelOptions,
    directory: &Path,
    runtime: &Path,
    launch_id: &str,
    build: &crate::relay::outbound::Build,
) -> Result<(String, String)> {
    send(
        input,
        json!({"jsonrpc":"2.0","id":"initialize","method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"agent-relay","version":"1"}}}),
    )?;
    let initialized = reply(rx, input, "initialize", Duration::from_secs(10))?;
    if initialized["result"]["protocolVersion"] != 1 {
        return Err(anyhow!("Devin ACP protocol is unsupported"));
    }
    let alias = format!(
        "agent-relay-private-{}",
        crate::relay::store::random_uuid().replace('-', "")
    );
    let server = mcp::definition(&std::env::current_exe()?, &alias, build);
    send(
        input,
        json!({"jsonrpc":"2.0","id":"new","method":"session/new","params":{"cwd":directory,"mcpServers":[server]}}),
    )?;
    let created = reply(rx, input, "new", Duration::from_secs(15))?;
    let session = created["result"]["sessionId"]
        .as_str()
        .filter(|s| crate::relay::devin::is_session_id(s))
        .ok_or_else(|| anyhow!("Devin ACP did not create a session; check Devin sign-in"))?
        .to_string();
    if let Some(effort) = &options.reasoning_effort {
        if let Err(error) = set_effort(rx, input, &created["result"], &session, effort) {
            // Never forward provider text from the detached host's log.
            let _ = std::fs::File::create_new(runtime.join(format!("{launch_id}.effort-refused")));
            return Err(error);
        }
    }
    Ok((session, alias))
}

fn publish_record(
    runtime: &Path,
    launch_id: &str,
    session: &str,
    provider_pid: u32,
    socket: &Path,
    executable: &Path,
) -> Result<()> {
    let table = SystemProcesses::default();
    let host = table
        .process(std::process::id() as i32)
        .map(SpawnedProcess::of)
        .ok_or_else(|| anyhow!("Devin host identity unavailable"))?;
    let child = table
        .process(provider_pid as i32)
        .map(SpawnedProcess::of)
        .ok_or_else(|| anyhow!("Devin ACP process unavailable"))?;
    let record = Record {
        launch_id: launch_id.into(),
        session_id: session.into(),
        host,
        child,
        socket: socket.into(),
        executable: executable.into(),
    };
    write_record(&runtime.join(format!("{session}.json")), &record)?;
    write_record(&runtime.join(format!("{launch_id}.ready.json")), &record)?;
    Ok(())
}

pub fn run(
    options: &crate::relay::spawn::wire::ModelOptions,
    executable: &Path,
    directory: &Path,
    runtime: &Path,
    launch_id: &str,
    full_access: bool,
    build: &crate::relay::outbound::Build,
) -> Result<()> {
    if !crate::relay::store::is_uuid(launch_id)
        || !directory.is_absolute()
        || !executable.is_absolute()
    {
        return Err(anyhow!("Invalid Devin host arguments"));
    }
    let (listener, _cleanup, socket) = prepare_socket(runtime, launch_id)?;
    let (mut provider, mut input, rx) = provider(
        options.model.as_deref(),
        executable,
        directory,
        launch_id,
        full_access,
        &runtime.join(format!("{launch_id}.devin.log")),
    )?;
    let (session, alias) = initialize_session(
        &rx, &mut input, options, directory, runtime, launch_id, build,
    )?;
    publish_record(
        runtime,
        launch_id,
        &session,
        provider.0.id(),
        &socket,
        executable,
    )?;
    // Retain the identity record as evidence for an unreleased, ended worker.
    drive(&listener, &mut provider, &mut input, &rx, &session, &alias)
}

// Only select an effort offered by this session's chosen model. Never
// report readiness or send a task after a refused or ignored selection.
fn set_effort(
    rx: &Receiver<Value>,
    input: &mut impl Write,
    created: &Value,
    session: &str,
    effort: &str,
) -> Result<()> {
    let option = created["configOptions"]
        .as_array()
        .and_then(|items| {
            items.iter().find(|o| {
                o["category"] == "thought_level"
                    || matches!(
                        o["id"].as_str(),
                        Some("reasoning_effort" | "reasoningEffort" | "effort" | "thought_level")
                    )
            })
        })
        .ok_or_else(|| anyhow!("Devin did not offer reasoning effort for this model"))?;
    let id = option["id"]
        .as_str()
        .ok_or_else(|| anyhow!("Missing Devin effort option id"))?;
    if option["currentValue"] == effort {
        return Ok(());
    }
    if !option["options"]
        .as_array()
        .is_some_and(|items| items.iter().any(|v| v["value"] == effort))
    {
        return Err(anyhow!(
            "Devin does not support this effort for the selected model"
        ));
    }
    send(
        input,
        json!({"jsonrpc":"2.0","id":"effort","method":"session/set_config_option","params":{"sessionId":session,"configId":id,"value":effort}}),
    )?;
    let result = reply(rx, input, "effort", Duration::from_secs(5))?;
    if !result["result"]["configOptions"]
        .as_array()
        .is_some_and(|items| {
            items
                .iter()
                .any(|o| o["id"] == id && o["currentValue"] == effort)
        })
    {
        return Err(anyhow!("Devin did not confirm the requested effort"));
    }
    Ok(())
}

fn provider(
    model: Option<&str>,
    executable: &Path,
    directory: &Path,
    launch_id: &str,
    full_access: bool,
    log: &Path,
) -> Result<(Provider, std::process::ChildStdin, Receiver<Value>)> {
    use std::os::unix::fs::OpenOptionsExt;
    let stderr = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(log)?;
    let child = Command::new(executable)
        .args([
            "--permission-mode",
            if full_access {
                "dangerous"
            } else {
                "accept-edits"
            },
            "acp",
        ])
        .args(model.into_iter().flat_map(|id| ["--model", id]))
        .env(MARKER, launch_id)
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr))
        .spawn()?;
    let mut provider = Provider(child, log.with_extension("exit"));
    let input = provider
        .0
        .stdin
        .take()
        .ok_or_else(|| anyhow!("Devin ACP has no input"))?;
    let output = provider
        .0
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Devin ACP has no output"))?;
    let (tx, rx) = mpsc::sync_channel(256);
    std::thread::spawn(move || {
        let mut reader = BufReader::new(output);
        loop {
            let mut line = String::new();
            match (&mut reader).take(FRAME_LIMIT + 1).read_line(&mut line) {
                Ok(n) if n > 0 && n as u64 <= FRAME_LIMIT && line.ends_with('\n') => {
                    if let Ok(frame) = serde_json::from_str::<Value>(&line) {
                        if tx.send(frame).is_err() {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    });
    Ok((provider, input, rx))
}

fn drive(
    listener: &UnixListener,
    provider: &mut Provider,
    input: &mut std::process::ChildStdin,
    rx: &Receiver<Value>,
    session: &str,
    alias: &str,
) -> Result<()> {
    let mut engine = Engine {
        relay_server: Some(alias.into()),
        ..Engine::default()
    };
    let mut gate = mcp::Gate::new(session, alias);
    let mut pending = Vec::new();
    loop {
        while let Ok(frame) = rx.try_recv() {
            engine.observe(&frame);
            if engine.active.is_some() {
                gate.observe(&frame)
            } else {
                gate.clear()
            }
            answer_request(input, &frame, Some(&mut gate))?;
        }
        if provider.0.try_wait()?.is_some() {
            return Err(anyhow!("Devin ACP exited"));
        }
        if accept_control(listener, &mut pending, &mut engine)? {
            return Ok(());
        }
        if let Some(frame) = engine.next(session) {
            gate.clear();
            if send(input, frame).is_err() {
                engine.uncertain();
                return Err(anyhow!("Devin ACP input closed"));
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn send(input: &mut impl Write, frame: Value) -> Result<()> {
    writeln!(input, "{frame}")?;
    input.flush()?;
    Ok(())
}

fn answer_request(
    input: &mut impl Write,
    frame: &Value,
    gate: Option<&mut mcp::Gate>,
) -> Result<()> {
    if frame.get("id").is_some() && frame.get("method").is_some() {
        let response = if frame["method"] == "session/request_permission" {
            let outcome = gate.map_or_else(
                || json!({"outcome":"cancelled"}),
                |gate| gate.outcome(frame),
            );
            json!({"jsonrpc":"2.0","id":frame["id"],"result":{"outcome":outcome}})
        } else {
            json!({"jsonrpc":"2.0","id":frame["id"],"error":{"code":-32601,"message":"Client method unsupported"}})
        };
        send(input, response)?;
    }
    Ok(())
}

fn reply(
    rx: &Receiver<Value>,
    input: &mut impl Write,
    id: &str,
    timeout: Duration,
) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let frame = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| anyhow!("Devin ACP did not answer"))?;
        answer_request(input, &frame, None)?;
        if frame["id"] == id && frame.get("method").is_none() {
            if frame.get("error").is_some() {
                return Err(anyhow!(
                    "Devin ACP refused initialization; check Devin sign-in"
                ));
            }
            return Ok(frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn persistent_host_serializes_turns_and_replays_without_duplicate_prompt() {
        let mut host = Engine::default();
        let request = json!({"op":"prompt","id":"one","text":"hello"});
        let receipt = json!({"op":"receipt","id":"one"});
        assert!(host.request(&receipt)["receipt"].is_null());
        assert!(host.next("session-one").is_none());
        assert_eq!(host.request(&request)["status"], "accepted");
        assert_eq!(host.request(&receipt)["receipt"], "accepted");
        assert_eq!(host.request(&request)["status"], "accepted");
        assert!(host.next("session-one").is_some());
        assert!(host.next("session-one").is_none());
        assert_eq!(host.request(&json!({"op":"status"}))["state"], "working");
        host.observe(&json!({"id":"prompt:one","result":{"stopReason":"end_turn"}}));
        assert_eq!(host.request(&json!({"op":"status"}))["state"], "idle");
        assert_eq!(host.request(&request)["status"], "delivered");
        assert_eq!(host.request(&receipt)["receipt"], "delivered");
        assert!(host.next("session-one").is_none());
        host.request(&json!({"op":"prompt","id":"two","text":"again"}));
        assert_eq!(
            host.next("session-one").unwrap()["params"]["prompt"][0]["text"],
            "again"
        );
    }
    // A spawned Devin's ACP prompt is the core's text as it was handed over,
    // owner line included: the framing reaches the model unchanged.
    #[test]
    fn the_prompt_keeps_the_owner_framing() {
        use crate::relay::delivery::policy::{owner_framed, with_owner_line};
        let owner = with_owner_line(
            "[via Agent Relay — from @ada to @d1 · message m · ref 0123456789ab]\n\nNext step",
        );
        let mut host = Engine::default();
        host.request(&json!({"op":"prompt","id":"one","text":owner}));
        let prompt = host.next("session-one").unwrap();
        let text = prompt["params"]["prompt"][0]["text"].as_str().unwrap();
        assert_eq!(text, owner);
        assert!(owner_framed(text));
    }

    #[test]
    fn changed_duplicate_is_refused_and_uncertain_prompt_is_not_repeated() {
        let mut host = Engine::default();
        host.request(&json!({"op":"prompt","id":"one","text":"hello"}));
        assert_eq!(
            host.request(&json!({"op":"prompt","id":"one","text":"different"}))["status"],
            "refused"
        );
        host.next("session-one");
        host.uncertain();
        assert_eq!(
            host.request(&json!({"op":"prompt","id":"one","text":"hello"}))["status"],
            "in_doubt"
        );
        assert!(host.next("session-one").is_none());
    }
    #[test]
    fn effort_requires_an_offer_and_acknowledgement() {
        let (tx, rx) = mpsc::channel();
        let mut input = Vec::new();
        assert!(set_effort(&rx, &mut input, &json!({}), "s", "high").is_err());
        assert!(input.is_empty());
        let config = json!({"configOptions":[{"id":"effort","currentValue":"low","options":[{"value":"high"}]}]});
        tx.send(json!({"id":"effort","result":config})).unwrap();
        assert!(set_effort(&rx, &mut input, &config, "s", "high").is_err());
        assert!(!input.is_empty());
    }

    #[test]
    fn permission_requests_are_cancelled_and_rpc_errors_fail_closed() {
        let mut input = Vec::new();
        answer_request(
            &mut input,
            &json!({"id":1,"method":"session/request_permission"}),
            None,
        )
        .unwrap();
        let response: Value = serde_json::from_slice(&input).unwrap();
        assert_eq!(response["result"]["outcome"]["outcome"], "cancelled");
        let mut host = Engine::default();
        host.request(&json!({"op":"prompt","id":"one","text":"hello"}));
        host.next("s1");
        host.observe(&json!({"id":"prompt:one","error":{"code":-1}}));
        assert_eq!(
            host.request(&json!({"op":"prompt","id":"one","text":"hello"}))["status"],
            "in_doubt"
        );
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn request(socket: &Path, request: Value) -> Value {
        request_after(socket, request, Duration::ZERO)
    }

    /// A request whose client waits `pause` between connecting and writing.
    fn request_after(socket: &Path, request: Value, pause: Duration) -> Value {
        let mut stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        std::thread::sleep(pause);
        writeln!(stream, "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn mock_acp_process_stays_idle_and_takes_a_second_turn_until_explicit_release() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("devin");
        std::fs::write(
            &executable,
            r#"#!/usr/bin/python3
import sys,json
assert sys.argv[-3:] == ['acp','--model','swe']
effort={'id':'thinking','category':'thought_level','currentValue':'low','options':[{'value':'high'}]}
for line in sys.stdin:
    f=json.loads(line)
    m=f.get('method')
    if m=='initialize': r={'protocolVersion':1}
    elif m=='session/new': r={'sessionId':'mock-spawn-session','configOptions':[effort]}
    elif m=='session/set_config_option':
        assert f['params']=={'sessionId':'mock-spawn-session','configId':'thinking','value':'high'}
        effort['currentValue']='high'
        r={'configOptions':[effort]}
    elif m=='session/prompt':
        assert effort['currentValue']=='high'
        r={'stopReason':'end_turn'}
    else: continue
    print(json.dumps({'jsonrpc':'2.0','id':f['id'],'result':r}),flush=True)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = dir.path().join("runtime");
        let launch_id = crate::relay::store::random_uuid();
        let (cli, cwd, folder, id) = (
            executable.clone(),
            dir.path().to_path_buf(),
            runtime.clone(),
            launch_id.clone(),
        );
        let host = std::thread::spawn(move || {
            run(
                &crate::relay::spawn::wire::ModelOptions {
                    model: Some("swe".into()),
                    reasoning_effort: Some("high".into()),
                },
                &cli,
                &cwd,
                &folder,
                &id,
                false,
                &crate::relay::outbound::Build::Production,
            )
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let record = loop {
            if let Some(record) =
                super::super::read_record(&runtime.join(format!("{launch_id}.ready.json")))
            {
                break record;
            }
            assert!(
                Instant::now() < deadline,
                "mock ACP host did not publish readiness"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        for id in ["first", "second"] {
            let prompt = json!({"op":"prompt","id":id,"text":"hello"});
            assert_eq!(
                request(&record.socket, prompt.clone())["status"],
                "accepted"
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if request(&record.socket, prompt.clone())["status"] == "delivered" {
                    break;
                }
                assert!(Instant::now() < deadline, "mock prompt did not finish");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                request(&record.socket, json!({"op":"status"}))["state"],
                "idle"
            );
        }
        // A client that has connected but not written holds up no one else.
        let silent = UnixStream::connect(&record.socket).unwrap();
        let asked = Instant::now();
        assert_eq!(
            request(&record.socket, json!({"op":"status"}))["state"],
            "idle"
        );
        assert!(
            asked.elapsed() < Duration::from_millis(500),
            "a silent client delayed another request by {:?}",
            asked.elapsed()
        );
        drop(silent);
        // A client that connects before it writes is still answered (macOS
        // once handed the host a non-blocking socket that read nothing).
        assert_eq!(
            request_after(
                &record.socket,
                json!({"op":"status"}),
                Duration::from_millis(200)
            )["state"],
            "idle"
        );
        assert_eq!(
            request(&record.socket, json!({"op":"stop"}))["status"],
            "stopped"
        );
        assert!(host.join().unwrap().is_ok());
        assert!(!record.socket.exists());
        assert!(SystemProcesses::default().process_gone(record.child.pid));
    }
}
