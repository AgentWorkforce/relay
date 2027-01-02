//! `observe` and `serve --observer`, as shipped. In its own test process,
//! like `relay_core_binary`: spawned children briefly inherit descriptors.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(40);

/// A home of its own, with the sockets in it.
struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Home {
        Home(tempfile::Builder::new().prefix("ob").tempdir().unwrap())
    }
    fn socket(&self) -> PathBuf {
        self.0.path().join("core.sock")
    }
    fn observer_socket(&self) -> PathBuf {
        self.0
            .path()
            .join(agent_relay_node::relay::observer::socket_name())
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-relay-node"));
        command
            .env_clear()
            .env("HOME", self.0.path())
            .env("PATH", "/usr/bin:/bin")
            .env("XDG_CONFIG_HOME", self.0.path().join("config"))
            .env("AGENT_RELAY_CORE_SOCKET", self.socket())
            .args(args);
        if cfg!(windows) {
            for key in ["SystemRoot", "SystemDrive", "PATH"] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            command
                .env("USERPROFILE", self.0.path())
                .env("APPDATA", self.0.path().join("roaming"))
                .env("LOCALAPPDATA", self.0.path().join("local"));
        }
        // A killed command cannot remove its private observer's directory.
        for key in ["TMPDIR", "TEMP", "TMP"] {
            command.env(key, self.0.path());
        }
        command
    }
    /// A core that owns messaging, as `relay init` starts it.
    fn full_core(&self) -> Running {
        let child = self
            .command(&[
                "serve",
                "--headless",
                "--cli-managed",
                "--exit-on-stdin-eof",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Running(child)
    }
    fn call(&self, socket: &Path, method: &str) -> std::process::Output {
        self.command(&["call", method, "--json", "--socket"])
            .arg(socket)
            .output()
            .unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // A shared observer outlives the command that started it.
        let _ = self.call(&self.observer_socket(), "daemon.shutdown");
    }
}

/// Stopped when dropped.
struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Running {
    fn ends(&mut self, otherwise: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "{otherwise}");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(
            status.success(),
            "it ends by itself, not in a crash: {status}"
        );
    }
}

struct Observe {
    child: Running,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<Value>,
}

impl Observe {
    fn start(home: &Home, core: &str) -> Observe {
        let mut child = home
            .command(&["observe", "--core", core])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if sender.send(serde_json::from_str(&line).unwrap()).is_err() {
                    return;
                }
            }
        });
        Observe {
            stdin: child.stdin.take(),
            child: Running(child),
            lines,
        }
    }
    /// The next line `wanted` accepts.
    fn until(&self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|error| panic!("no {what}: {error}"));
            if wanted(&line) {
                return line;
            }
        }
    }
    fn connected(&self, source: &str) -> Value {
        self.until(source, |line| {
            line["state"] == "connected" && line["source"] == source
        })
    }
    fn send(&mut self, line: &Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{line}").unwrap();
    }
    fn stops_with_its_stdin(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.child.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "observe outlived its stdin");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn existing_starts_nothing_and_still_answers() {
    let home = Home::new();
    let mut observe = Observe::start(&home, "existing");
    let line = observe.until("a core event", |line| line["event"] == "core");
    assert_eq!(
        line,
        json!({"event": "core", "state": "unavailable", "reason": "not_running"})
    );
    observe
        .send(&json!({"id": "a", "method": "navigation", "target": {"kind": "codex", "id": "x"}}));
    let answer = observe.until("an answer", |line| line["id"] == "a");
    assert_eq!(answer["error"]["kind"], "unavailable");
    observe.send(&json!({"id": 2, "method": "settings.set"}));
    let answer = observe.until("a refusal", |line| line["id"] == 2);
    assert_eq!(answer["error"]["kind"], "invalid_request");
    assert!(!home.observer_socket().exists());
    observe.stops_with_its_stdin();
}

/// The tool first, the core that owns messaging later, and that core gone.
#[test]
fn auto_moves_to_the_core_that_owns_messaging_and_back() {
    let home = Home::new();
    let mut observe = Observe::start(&home, "auto");
    observe.connected("observer");
    observe.until("a first list", |line| line["event"] == "sessions");
    observe.send(&json!({"id": 1, "method": "navigation", "target": {"kind": "codex", "id": "x"}}));
    let answer = observe.until("an answer", |line| line["id"] == 1);
    assert_eq!(answer["result"]["action"], "unavailable");
    let ask = json!({"id": 2, "method": "surfaces", "target": {
        "kind": "codex", "id": "01900000-0000-7000-8000-000000000004"}});
    observe.send(&ask);
    let answer = observe.until("surfaces", |line| line["id"] == 2);
    assert_eq!(answer["result"]["surfaces"][0]["available"], false);

    let core = home.full_core();
    let shared = observe.connected("shared");
    assert_eq!(shared["pid"], core.0.id());

    drop(core);
    let lost = observe.until("a lost core", |line| line["state"] == "unavailable");
    assert_eq!(lost["reason"], "lost");

    // Back within the grace a restart gets: no observer in between.
    let core = home.full_core();
    let next = observe.until("a core", |line| line["state"] == "connected");
    assert_eq!(next["pid"], core.0.id());

    drop(core);
    observe.connected("observer");
    observe.stops_with_its_stdin();
}

/// Everything but what an observer needs is refused and not advertised, and
/// nothing another core reads is written.
#[test]
fn an_observer_only_observes() {
    let home = Home::new();
    let observe = Observe::start(&home, "auto");
    observe.connected("observer");
    let socket = home.observer_socket();
    assert!(home.call(&socket, "sessions.list").status.success());
    for method in [
        "settings.get",
        "agents.list",
        "workspace.get",
        "spawn.targets",
    ] {
        let refused = home.call(&socket, method);
        assert!(!refused.status.success(), "{method} answered");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("no such method"),
            "{method}: {refused:?}"
        );
    }
    let mut found = Vec::new();
    let mut folders = vec![home.0.path().to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                found.push(path);
            }
        }
    }
    for path in found {
        let relative = path.strip_prefix(home.0.path()).unwrap().to_string_lossy();
        assert!(
            relative.contains("observer"),
            "an observer wrote {relative}"
        );
    }
}

#[test]
fn a_private_observer_ends_with_its_command_even_when_killed() {
    let home = Home::new();
    let observe = Observe::start(&home, "private");
    let pid = observe.connected("private")["pid"].as_i64().unwrap() as i32;
    assert!(!home.observer_socket().exists());
    drop(observe);
    let deadline = Instant::now() + WAIT;
    while agent_relay_node::platform::process::exists(pid) {
        assert!(Instant::now() < deadline, "the private observer lives on");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An older app's core speaks another bridge version: it is left alone, and
/// sessions come from an observer beside it.
#[cfg(unix)]
#[test]
fn a_core_too_old_to_report_states_is_left_alone() {
    let home = Home::new();
    let listener = std::os::unix::net::UnixListener::bind(home.socket()).unwrap();
    let (asked, methods) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let mut write = stream.try_clone().unwrap();
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let request: Value = serde_json::from_str(&line).unwrap();
                let _ = asked.send(request["method"].as_str().unwrap().to_string());
                let answer = json!({"jsonrpc": "2.0", "id": request["id"], "error": {
                    "code": -32002, "message": "old",
                    "data": {"kind": "bridge_version_mismatch", "retryable": false}}});
                let _ = writeln!(write, "{answer}");
            }
        }
    });
    let existing = Observe::start(&home, "existing");
    let line = existing.until("a core event", |line| line["event"] == "core");
    assert_eq!(line["reason"], "unsupported");
    let auto = Observe::start(&home, "auto");
    auto.connected("observer");
    auto.until("a first list", |line| line["event"] == "sessions");
    // Long enough for it to have looked at the old core again.
    std::thread::sleep(Duration::from_secs(6));
    assert!(methods.try_iter().all(|method| method == "hello"));
}

/// Tools started together, as at login, end up on one observer.
#[test]
fn tools_that_start_at_once_share_one_observer() {
    let home = Home::new();
    let tools: Vec<_> = (0..4).map(|_| Observe::start(&home, "auto")).collect();
    let pids: std::collections::HashSet<_> = tools
        .iter()
        .map(|tool| tool.connected("observer")["pid"].as_i64().unwrap())
        .collect();
    assert_eq!(pids.len(), 1, "{pids:?}");
}

/// Whatever it is told, an observer never opens another core's data.
#[test]
fn an_observer_refuses_another_cores_data_directory() {
    let home = Home::new();
    let refused = home
        .command(&[
            "serve",
            "--observer",
            "--app-data-dir",
            "com.agentrelay.desktop",
        ])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("must be a folder named"),
        "{refused:?}"
    );
    assert_eq!(std::fs::read_dir(home.0.path()).unwrap().count(), 0);
}

/// The same directory under an observer's name is still another core's.
#[cfg(unix)]
#[test]
fn an_observer_refuses_a_link_to_another_cores_data() {
    let home = Home::new();
    let messaging = home.0.path().join("com.agentrelay.desktop");
    std::fs::create_dir(&messaging).unwrap();
    let link = home
        .0
        .path()
        .join(agent_relay_node::relay::observer::DATA_DIR);
    std::os::unix::fs::symlink(&messaging, &link).unwrap();
    for end in ["", "/", "/."] {
        let refused = home
            .command(&["serve", "--observer", "--app-data-dir"])
            .arg(format!("{}{end}", link.display()))
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("must be a folder named"),
            "{end:?}: {refused:?}"
        );
        assert_eq!(std::fs::read_dir(&messaging).unwrap().count(), 0);
    }
}

/// A tool may stop reading and only then close stdin.
#[test]
fn it_stops_with_stdin_even_when_its_output_is_not_read() {
    let home = Home::new();
    let mut child = Running(
        home.command(&["observe", "--core", "existing"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut stdin = child.0.stdin.take().unwrap();
    // Each is refused with its id: far more than any pipe holds.
    let id = "x".repeat(8 * 1024);
    for _ in 0..200 {
        writeln!(stdin, "{}", json!({ "id": id })).unwrap();
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.0.try_wait().unwrap().is_none());
    drop(stdin);
    child.ends("it waits for its reader");
}

/// Nor do requests pile up without end.
#[test]
fn it_stops_when_too_many_requests_wait() {
    let home = Home::new();
    let mut child = Running(
        home.command(&["observe", "--core", "existing"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut stdin = child.0.stdin.take().unwrap();
    let request = json!({ "id": "x".repeat(8 * 1024) }).to_string();
    // On its own thread, as it blocks if `observe` lives on but reads no more.
    // Fails once `observe` has gone; until then stdin stays open.
    std::thread::spawn(move || while writeln!(stdin, "{request}").is_ok() {});
    child.ends("it takes requests without end");
}

/// Hermes is only asked whether its API answers, so an observer lists it.
#[cfg(unix)]
#[test]
fn an_observer_lists_a_running_hermes() {
    let home = Home::new();
    let profile = home.0.path().join(".hermes/profiles/relay");
    std::fs::create_dir_all(&profile).unwrap();
    let api = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = api.local_addr().unwrap().port();
    std::fs::write(
        profile.join(".env"),
        format!(
            "API_SERVER_ENABLED=true\nAPI_SERVER_KEY=test-key-0123456789\nAPI_SERVER_PORT={port}\n"
        ),
    )
    .unwrap();
    let (asked, requests) = mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in api.incoming().map_while(Result::ok) {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            let _ = reader.read_line(&mut request);
            let mut header = String::from("-");
            while !header.trim().is_empty() {
                header.clear();
                let _ = reader.read_line(&mut header);
            }
            let _ = asked.send(request);
            let body =
                json!({"features": {"runs_idempotency": {"supported": true, "durable": true}}})
                    .to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let observe = Observe::start(&home, "private");
    observe.until("Hermes", |line| {
        line["sessions"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["target"]["kind"] == "hermes"))
    });
    assert!(requests
        .try_iter()
        .all(|request| request.starts_with("GET /v1/capabilities ")));
}
