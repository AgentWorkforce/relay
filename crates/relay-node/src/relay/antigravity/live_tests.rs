//! Live checks against a real `agy` turn on this Mac or Linux machine. They spend a little of
//! the signed-in Antigravity account's quota, so they are ignored unless run
//! on purpose:
//!
//! ```sh
//! AGY_LIVE=1 cargo test --manifest-path crates/relay-node/Cargo.toml --lib \
//!   antigravity::live_tests -- --ignored --nocapture --test-threads=1
//! ```
//!
//! (from the repository root; drop `--manifest-path` in `crates/relay-node`).
//! `AGY_BIN` names another `agy` than `~/.local/bin/agy`. Once `AGY_LIVE=1`
//! opts in, a missing `agy` fails the tests rather than skipping them.
//!
//! Each test runs `agy` in a scratch workspace whose `.agents/hooks.json`
//! holds the managed Agent Relay entry, pointing at a small compiled stand-in
//! for the hook helper. The core's own proof then judges the real processes:
//! `agy`'s Google signature (file and live code), the conversation database
//! and presence lock it holds, the hook's parent, working folder, environment
//! and terminal. Only the stand-in's own signature check (that it is this
//! build's signed helper) is stubbed, since a test cannot be signed as the
//! shipped helper. The workspace's hooks folder plays `~/.gemini/config`:
//! `agy` runs every `hooks.json` command in the folder that holds it.
//!
//! The global `~/.gemini/config/hooks.json` is read too, so the installed
//! Agent Relay's helper also runs; that core does not know the CLI yet and
//! answers nothing.
use super::*;
use crate::relay::process::{
    CommandLine, OpenedFile, ProcessInfo, ProcessTable, StartClock, SystemProcesses,
};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The real process table, except that the stand-in helper counts as this
/// build's signed hook helper.
struct LiveTable {
    inner: SystemProcesses,
    helper: PathBuf,
}

impl ProcessTable for LiveTable {
    fn process(&self, pid: i32) -> Option<ProcessInfo> {
        self.inner.process(pid)
    }
    fn process_gone(&self, pid: i32) -> bool {
        self.inner.process_gone(pid)
    }
    fn zombie(&self, pid: i32) -> bool {
        self.inner.zombie(pid)
    }
    fn all_pids(&self) -> Vec<i32> {
        self.inner.all_pids()
    }
    fn executable(&self, pid: i32) -> Option<PathBuf> {
        self.inner.executable(pid)
    }
    fn is_trusted_codex(&self, executable: &Path) -> bool {
        self.inner.is_trusted_codex(executable)
    }
    fn is_trusted_antigravity(&self, pid: i32, executable: &Path) -> bool {
        self.inner.is_trusted_antigravity(pid, executable)
    }
    fn is_trusted_antigravity_bundle(&self, bundle: &Path) -> bool {
        self.inner.is_trusted_antigravity_bundle(bundle)
    }
    fn is_trusted_antigravity_cli(&self, pid: i32, executable: &Path) -> bool {
        self.inner.is_trusted_antigravity_cli(pid, executable)
    }
    fn is_trusted_antigravity_helper(&self, pid: i32, executable: &Path) -> bool {
        self.inner.executable(pid).as_deref() == Some(executable) && executable == self.helper
    }
    fn command_line(&self, pid: i32) -> CommandLine {
        self.inner.command_line(pid)
    }
    fn environment_readable(&self, pid: i32) -> bool {
        self.inner.environment_readable(pid)
    }
    fn open_files(&self, pid: i32) -> Vec<PathBuf> {
        self.inner.open_files(pid)
    }
    fn opened_files(&self, pid: i32) -> Vec<OpenedFile> {
        self.inner.opened_files(pid)
    }
    fn cwd(&self, pid: i32) -> Option<PathBuf> {
        self.inner.cwd(pid)
    }
    fn has_terminal(&self, pid: i32) -> bool {
        self.inner.has_terminal(pid)
    }
    fn terminal_path(&self, pid: i32) -> Option<PathBuf> {
        self.inner.terminal_path(pid)
    }
    fn start_clock(&self) -> StartClock {
        self.inner.start_clock()
    }
}

/// The stand-in hook helper: for `stop` it saves its input as
/// `<dir>/stop-<pid>.json`, waits for `<dir>/answer-<pid>` and prints it, as
/// the real helper prints the core's answer; other events answer `{}`.
const HELPER_SOURCE: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    static char input[1 << 20];
    size_t n = fread(input, 1, sizeof input - 1, stdin);
    input[n] = 0;
    if (argc < 4 || strcmp(argv[3], "stop") != 0) { puts("{}"); return 0; }
    char path[4096], tmp[4096];
    snprintf(tmp, sizeof tmp, "%s/.stop-%d.json", DIR, getpid());
    snprintf(path, sizeof path, "%s/stop-%d.json", DIR, getpid());
    FILE *f = fopen(tmp, "w"); fwrite(input, 1, n, f); fclose(f); rename(tmp, path);
    snprintf(path, sizeof path, "%s/answer-%d", DIR, getpid());
    for (int i = 0; i < 1800; i++) {
        FILE *a = fopen(path, "r");
        if (a) {
            static char out[1 << 16];
            size_t m = fread(out, 1, sizeof out - 1, a);
            out[m] = 0; fclose(a);
            fputs(out, stdout); fputc('\n', stdout); fflush(stdout);
            return 0;
        }
        usleep(100000);
    }
    puts("{}");
    return 0;
}
"#;

struct Live {
    _scratch: tempfile::TempDir,
    workspace: PathBuf,
    exchange: PathBuf,
    config: AntigravityConfig,
    table: LiveTable,
    uid: u32,
}

/// The `agy` to run, or `None` (skip) unless `AGY_LIVE=1` opts in. Once it
/// does, a missing `agy` fails the test.
fn agy() -> Option<PathBuf> {
    if std::env::var("AGY_LIVE").ok().as_deref() != Some("1") {
        eprintln!("skipped: set AGY_LIVE=1 to run against a real agy");
        return None;
    }
    let path = std::env::var_os("AGY_BIN")
        .map(PathBuf::from)
        .or_else(|| {
            crate::relay::paths::home()
                .ok()
                .map(|h| h.join(".local/bin/agy"))
        })
        .expect("AGY_LIVE=1 but no AGY_BIN and no home folder to find agy in");
    assert!(
        path.is_file(),
        "AGY_LIVE=1 but there is no agy at {}",
        path.display()
    );
    Some(path)
}

/// A running `agy`, killed and reaped when dropped, so a failed assertion
/// does not leave it running (spending quota, holding its chat open).
struct Agy(Child);

impl std::ops::Deref for Agy {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Agy {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Agy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn live() -> Live {
    let scratch = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(scratch.path()).unwrap();
    let workspace = root.join("workspace");
    let home = crate::relay::paths::home().unwrap();
    let hooks = workspace.join(".agents");
    let exchange = root.join("exchange");
    let bin = root.join("bin");
    for dir in [&hooks, &exchange, &bin] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let source = bin.join("helper.c");
    std::fs::write(&source, HELPER_SOURCE).unwrap();
    let helper = bin.join("agent-relay-probe");
    let built = Command::new("cc")
        .arg(format!("-DDIR=\"{}\"", exchange.display()))
        .arg("-o")
        .arg(&helper)
        .arg(&source)
        .status()
        .unwrap();
    assert!(built.success(), "could not compile the stand-in helper");
    let mut config = AntigravityConfig::from_env(&|_| None, &root.join("home"));
    config.cli_data_dir = home.join(".gemini/antigravity-cli");
    config.config_dir = hooks;
    let settings = AntigravitySettings::new(&config, helper.clone());
    settings.set_enabled(true).unwrap();
    Live {
        _scratch: scratch,
        workspace,
        exchange,
        config,
        table: LiveTable {
            inner: SystemProcesses::default(),
            helper,
        },
        uid: crate::relay::peer::current_uid(),
    }
}

impl Live {
    /// The next Stop hook the stand-in is waiting in: its pid and input.
    fn next_stop(&self, seen: &mut Vec<i32>, within: Duration) -> Option<(i32, Value)> {
        let until = Instant::now() + within;
        while Instant::now() < until {
            for entry in std::fs::read_dir(&self.exchange).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(pid) = name
                    .strip_prefix("stop-")
                    .and_then(|n| n.strip_suffix(".json"))
                    .and_then(|n| n.parse::<i32>().ok())
                else {
                    continue;
                };
                if !seen.contains(&pid) {
                    seen.push(pid);
                    let input =
                        serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap();
                    return Some((pid, input));
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        None
    }

    fn release(&self, pid: i32, answer: &Value) {
        let path = self.exchange.join(format!("answer-{pid}"));
        let tmp = self.exchange.join(format!(".answer-{pid}"));
        std::fs::write(&tmp, answer.to_string()).unwrap();
        std::fs::rename(tmp, path).unwrap();
    }

    /// The relay's form of a hook input, as `antigravity-hook` sends it.
    fn relay_payload(input: &Value, binding: &str) -> Value {
        json!({
            "relayEvent": "stop",
            "conversationId": input["conversationId"],
            "cwd": input["cwd"],
            "transcriptPath": input["transcriptPath"],
            "workspacePaths": input["workspacePaths"],
            "lastUserInput": input["lastUserInput"].as_str().map(|s| s.chars().take(128).collect::<String>()),
            "terminationReason": input["terminationReason"],
            "relayBinding": binding,
        })
    }

    fn live_ids(&self) -> Vec<String> {
        discover(&self.config, &self.table, self.uid)
            .expect("discovery reads")
            .into_iter()
            .filter(|row| row.host.as_deref() == Some("Antigravity CLI"))
            .map(|row| row.target.id)
            .collect()
    }
}

fn wait_exit(child: &mut Child, within: Duration) -> bool {
    let until = Instant::now() + within;
    while Instant::now() < until {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// A headless `agy -p` turn: discovered as a CLI chat with a proven caller
/// while it runs, a relay message reaches it through the waiting Stop hook
/// and it answers, the receipt and reply are read from its transcript, and
/// it is offline once `agy` exits.
#[test]
#[ignore = "spends Antigravity quota; run with AGY_LIVE=1"]
fn a_print_mode_agy_turn_receives_a_relay_message_through_its_stop_hook() {
    let Some(agy) = agy() else {
        return;
    };
    let live = live();
    let mut child = Command::new(&agy)
        .args([
            "-p",
            "Reply with exactly: READY. Do not use any tools.",
            "--output-format",
            "json",
        ])
        .current_dir(&live.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map(Agy)
        .unwrap();
    let mut seen = Vec::new();
    let (hook, input) = live
        .next_stop(&mut seen, Duration::from_secs(150))
        .expect("agy ran the Stop hook");
    let sid = input["conversationId"].as_str().unwrap().to_owned();
    let agy_pid = child.id() as i32;

    // The hook's parent is the agy we started, and the core trusts it.
    let hook_process = live.table.process(hook).unwrap();
    assert_eq!(
        hook_process.parent, agy_pid,
        "hooks.json commands exec under agy"
    );
    let (runtime, host) = proof::host(&live.table, agy_pid, live.uid).expect("agy is trusted");
    assert_eq!(host, Host::Cli);
    assert!(proof::held(&live.config, &live.table, agy_pid, live.uid).contains(&sid));
    assert!(
        live.live_ids().contains(&sid),
        "the running chat is discovered"
    );
    let row = session(&live.config, &live.table, live.uid, &sid).expect("live session");
    assert_eq!(row.host.as_deref(), Some("Antigravity CLI"));
    // A process under agy (the waiting hook stands in for a tool) is
    // attributed to the one chat agy holds.
    assert_eq!(
        caller::identify(
            &live.config,
            &live.table,
            live.uid,
            hook,
            runtime,
            Some(hook_process)
        )
        .as_deref(),
        Some(sid.as_str())
    );

    // A relay message waits for the chat and is handed over by its Stop hook.
    let binding = "agent-live:1";
    let msg_ref = crate::relay::delivery::policy::MessageRef::of("live-msg-1");
    let text =
        format!("[via Agent Relay ref {msg_ref}]\nReply with exactly: PONG. Do not use any tools.");
    assert!(matches!(
        send(
            &live.config,
            &live.table,
            live.uid,
            &sid,
            binding,
            "live-msg-1",
            &text
        ),
        crate::relay::inject::InjectOutcome::Waiting(_)
    ));
    let answer = hook_answer(
        &live.config,
        &live.table,
        live.uid,
        hook,
        &Live::relay_payload(&input, binding),
        &|| true,
    )
    .expect("the core accepts agy's Stop hook");
    assert_eq!(answer["decision"], "continue");
    assert!(answer["reason"].as_str().unwrap().contains("PONG"));
    live.release(hook, &answer);

    // agy continues the turn with the message; its next Stop has nothing.
    if let Some((next, _)) = live.next_stop(&mut seen, Duration::from_secs(150)) {
        live.release(next, &json!({}));
    }
    assert!(
        wait_exit(&mut child, Duration::from_secs(150)),
        "agy -p exits"
    );
    let mut output = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut().unwrap(), &mut output).unwrap();
    eprintln!("agy output: {output}");
    let printed: Value = serde_json::from_str(output.trim()).unwrap();
    assert_eq!(printed["conversation_id"], sid.as_str());
    assert!(printed["response"].as_str().unwrap().contains("PONG"));

    // The transcript records the message (Delivered) and the reply after it.
    assert!(matches!(
        send(
            &live.config,
            &live.table,
            live.uid,
            &sid,
            binding,
            "live-msg-1",
            &text
        ),
        crate::relay::inject::InjectOutcome::Delivered
    ));
    assert!(final_answer(&live.config, &sid, &msg_ref)
        .expect("reply after the ref")
        .contains("PONG"));

    // agy has exited: the chat is offline and its hook is refused.
    assert!(!live.live_ids().contains(&sid));
    assert!(session(&live.config, &live.table, live.uid, &sid).is_none());
}

/// A long-lived headless chat (`agy -p= --input-format stream-json`, one
/// turn per input line, the chat open between them): a relay message queued
/// while its Stop hook waits is handed over live, the chat stays live while
/// idle between turns (when `agy` keeps only its presence lock), and it is
/// offline once `agy` exits.
///
/// Interactive `agy -i` holds a chat the same way, but it needs a terminal,
/// a one-time Terms of Service consent and a trusted folder before it reads
/// a workspace's hooks, none of which a test should give on the user's
/// behalf; its idle hold (presence lock without the database) was observed
/// by hand on this Mac.
#[test]
#[ignore = "spends Antigravity quota; run with AGY_LIVE=1"]
fn a_long_lived_headless_agy_chat_takes_a_message_while_idle_and_goes_offline_on_exit() {
    let Some(agy) = agy() else {
        return;
    };
    let live = live();
    let mut child = Command::new(&agy)
        .args([
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "-p=",
        ])
        .current_dir(&live.workspace)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map(Agy)
        .unwrap();
    let agy_pid = child.id() as i32;
    let stdout = child.stdout.take().unwrap();
    let printed = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut { stdout }, &mut text);
        text
    });
    let mut stdin = child.stdin.take().unwrap();
    let say = |stdin: &mut std::process::ChildStdin, text: &str| {
        let line = json!({"event": "user", "message": {"content": text}});
        std::io::Write::write_all(stdin, format!("{line}\n").as_bytes()).unwrap();
        std::io::Write::flush(stdin).unwrap();
    };
    say(&mut stdin, "Reply with exactly: HI. Do not use any tools.");

    let mut seen = Vec::new();
    let (hook, input) = live
        .next_stop(&mut seen, Duration::from_secs(150))
        .expect("agy ran the Stop hook");
    let sid = input["conversationId"].as_str().unwrap().to_owned();
    assert_eq!(live.table.process(hook).unwrap().parent, agy_pid);
    assert_eq!(
        proof::host(&live.table, agy_pid, live.uid).map(|(_, h)| h),
        Some(Host::Cli)
    );
    assert!(live.live_ids().contains(&sid));

    // Nothing queued: the core says to keep waiting, as the helper's loop
    // does for up to an hour.
    let binding = "agent-live:2";
    let payload = Live::relay_payload(&input, binding);
    let answer = hook_answer(&live.config, &live.table, live.uid, hook, &payload, &|| {
        true
    })
    .expect("the core accepts the waiting Stop hook");
    assert_eq!(answer, json!({}));

    // A message arriving while the chat waits is handed over at once.
    let msg_ref = crate::relay::delivery::policy::MessageRef::of("live-msg-2");
    let text =
        format!("[via Agent Relay ref {msg_ref}]\nReply with exactly: PONG. Do not use any tools.");
    assert!(matches!(
        send(
            &live.config,
            &live.table,
            live.uid,
            &sid,
            binding,
            "live-msg-2",
            &text
        ),
        crate::relay::inject::InjectOutcome::Waiting(_)
    ));
    let answer = hook_answer(&live.config, &live.table, live.uid, hook, &payload, &|| {
        true
    })
    .expect("the core accepts the waiting Stop hook");
    assert_eq!(answer["decision"], "continue");
    live.release(hook, &answer);
    let (next, _) = live
        .next_stop(&mut seen, Duration::from_secs(150))
        .expect("agy continued the turn with the message");
    live.release(next, &json!({}));

    // Idle between turns: live throughout, with agy holding the presence
    // lock (and, for a while, the database).
    let db = live
        .config
        .conversations_of(Host::Cli)
        .join(format!("{sid}.db"));
    let lock = live
        .config
        .presence_of(Host::Cli)
        .unwrap()
        .join(format!("{sid}.lock"));
    let until = Instant::now() + Duration::from_secs(120);
    let mut database_closed = false;
    std::thread::sleep(Duration::from_secs(5));
    while Instant::now() < until {
        let files = live.table.opened_files(agy_pid);
        assert!(
            files.iter().any(|f| f.path == lock),
            "agy holds the presence lock"
        );
        let lock_only = !files.iter().any(|f| f.path == db);
        assert!(live.live_ids().contains(&sid), "the idle chat stays live");
        if lock_only {
            database_closed = true;
            break;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    // The lock-only hold is the state this test is for: without it, the
    // database alone could have kept the chat live.
    assert!(
        database_closed,
        "agy closed the conversation database while idle, keeping only the presence lock"
    );
    assert!(session(&live.config, &live.table, live.uid, &sid).is_some());
    assert!(matches!(
        send(
            &live.config,
            &live.table,
            live.uid,
            &sid,
            binding,
            "live-msg-2",
            &text
        ),
        crate::relay::inject::InjectOutcome::Delivered
    ));

    // Ending the input ends agy, and with it the chat.
    drop(stdin);
    assert!(wait_exit(&mut child, Duration::from_secs(60)), "agy exits");
    let printed = printed.join().unwrap();
    assert!(
        printed.contains("PONG"),
        "agy answered the relay message: {printed}"
    );
    assert!(!live.live_ids().contains(&sid), "offline once agy exits");
    assert!(session(&live.config, &live.table, live.uid, &sid).is_none());
}

/// The stand-in helper for tickets. The call hook, the command that presents
/// a ticket and the command each chat is asked to run each write a file named
/// for what they are and their pid, wait for its answer and print it.
const CALL_HELPER_SOURCE: &str = r#"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
static char input[1 << 20];
int main(int argc, char **argv) {
    const char *kind = NULL;
    size_t n = 0;
    if (argc >= 4 && strcmp(argv[1], "antigravity-hook") == 0) {
        n = fread(input, 1, sizeof input - 1, stdin);
        if (strcmp(argv[3], "call") != 0 || !strstr(input, argv[0])) { puts("{}"); return 0; }
        kind = "call";
    } else if (argc >= 2 && strcmp(argv[1], "antigravity-call") == 0) {
        kind = "present";
    } else if (argc >= 2 && strcmp(argv[1], "whoami") == 0) {
        kind = "whoami";
        const char *tag = getenv("ANTIGRAVITY_CONVERSATION_ID");
        const char *meta = getenv("ANTIGRAVITY_SOURCE_METADATA");
        n = snprintf(input, sizeof input, "%s %s", tag ? tag : "", meta ? meta : "");
    } else return 2;
    char path[4096], tmp[4096];
    snprintf(tmp, sizeof tmp, "%s/.%s-%d", DIR, kind, getpid());
    snprintf(path, sizeof path, "%s/%s-%d", DIR, kind, getpid());
    FILE *f = fopen(tmp, "w"); fwrite(input, 1, n, f); fclose(f); rename(tmp, path);
    snprintf(path, sizeof path, "%s/answer-%d", DIR, getpid());
    /* Past the 180 s to collect the callers and both looks at them. */
    for (int i = 0; i < 6000; i++) {
        FILE *a = fopen(path, "r");
        if (a) {
            static char out[1 << 17];
            size_t m = fread(out, 1, sizeof out - 1, a);
            out[m] = 0; fclose(a); remove(path);
            if (strcmp(kind, "present") != 0) puts(out);
            return 0;
        }
        usleep(50000);
    }
    return 3;
}
"#;

/// One `agy acp`, which runs all its sessions in one process.
struct Acp {
    child: Agy,
    stdin: std::process::ChildStdin,
    lines: std::sync::mpsc::Receiver<Value>,
    next: i64,
}

impl Acp {
    fn start(agy: &Path, workspace: &Path) -> Self {
        let mut child = Command::new(agy)
            .arg("acp")
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(Agy)
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(value) = serde_json::from_str(&line) {
                    if send.send(value).is_err() {
                        break;
                    }
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            next: 0,
        }
    }

    fn write(&mut self, message: &Value) {
        use std::io::Write;
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn ask(&mut self, method: &str, params: Value) -> i64 {
        self.next += 1;
        let id = self.next;
        self.write(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        id
    }

    fn answer(&mut self, id: i64) -> Value {
        let until = Instant::now() + Duration::from_secs(90);
        while Instant::now() < until {
            if let Ok(line) = self.lines.recv_timeout(Duration::from_millis(500)) {
                if line["id"] == id && line.get("method").is_none() {
                    assert!(line.get("error").is_none(), "agy acp: {line}");
                    return line["result"].clone();
                }
            }
        }
        panic!("agy acp did not answer request {id}");
    }

    /// Allows this test's own command, once, and refuses any other.
    fn allow(&mut self, helper: &str) {
        while let Ok(line) = self.lines.try_recv() {
            if line["method"] != "session/request_permission" {
                continue;
            }
            let own = line["params"]["toolCall"].to_string().contains(helper);
            let kind = if own { "allow_once" } else { "reject_once" };
            let option = line["params"]["options"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|option| option["kind"] == kind)
                .map(|option| option["optionId"].clone());
            let outcome = match option {
                Some(option) => json!({"outcome":"selected","optionId":option}),
                None => json!({"outcome":"cancelled"}),
            };
            eprintln!("permission asked: {kind}");
            self.write(&json!({"jsonrpc":"2.0","id":line["id"],"result":{"outcome":outcome}}));
        }
    }
}

/// #2557 against a real `agy`: one, two and three chats of one process run
/// the same command, all held in it at once, for longer than a command stays
/// in the foreground. Each is named as its own chat, and a core without
/// tickets names none of several wrongly.
#[test]
#[ignore = "spends Antigravity quota; run with AGY_LIVE=1"]
fn chats_of_one_agy_running_one_command_together_are_told_apart_by_tickets() {
    let Some(agy) = agy() else {
        return;
    };
    let live = live();
    build_call_helper(&live);
    for count in 1..=3 {
        overlap(&agy, &live, count);
    }
}

fn build_call_helper(live: &Live) {
    let built = {
        let source = live.table.helper.with_extension("call.c");
        std::fs::write(&source, CALL_HELPER_SOURCE).unwrap();
        Command::new("cc")
            .arg(format!("-DDIR=\"{}\"", live.exchange.display()))
            .arg("-o")
            .arg(&live.table.helper)
            .arg(&source)
            .status()
            .unwrap()
    };
    assert!(built.success(), "could not compile the stand-in helper");
}

/// What a test chat is asked to do.
fn whoami_prompt(live: &Live) -> String {
    format!(
        "Use run_command exactly once to run this exact command and nothing else: {} whoami\n\
         Then reply with exactly what it printed.",
        live.table.helper.display()
    )
}

fn overlap(agy: &Path, live: &Live, count: usize) {
    let mut acp = Acp::start(agy, &live.workspace);
    let runtime = acp.child.id() as i32;
    let id = acp.ask(
        "initialize",
        json!({"protocolVersion":1,"clientCapabilities":
            {"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}}),
    );
    acp.answer(id);
    let sessions: Vec<Value> = (0..count)
        .map(|_| {
            let params = json!({"cwd":live.workspace,"mcpServers":[]});
            let id = acp.ask("session/new", params);
            acp.answer(id)["sessionId"].clone()
        })
        .collect();
    for session in &sessions {
        let text = whoami_prompt(live);
        acp.ask(
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":text}]}),
        );
    }
    told_apart(live, runtime, count, &mut || acp.allow("agent-relay-probe"));
}

/// Answers the hooks and tickets of `count` chats of `runtime` until each runs
/// the command, then names every one of them, with tickets and without.
fn told_apart(live: &Live, runtime: i32, count: usize, meanwhile: &mut dyn FnMut()) {
    let look = |config: &AntigravityConfig, pid: i32| {
        let host = live.table.process(runtime).unwrap();
        // The command replaced its shell, or runs under it.
        let process = live.table.process(pid).unwrap();
        let child = if process.parent == runtime {
            process
        } else {
            live.table.process(process.parent).unwrap()
        };
        assert_eq!(child.parent, runtime, "started by the runtime itself");
        caller::name(config, &live.table, live.uid, host, Some(child), &[])
    };
    let mut without = AntigravityConfig::from_env(&|_| None, &live.config.home);
    without.cli_data_dir = live.config.cli_data_dir.clone();
    without.data_dir = live.config.data_dir.clone();
    without.config_dir = live.config.config_dir.clone();
    without.set_helper(live.table.helper.clone());

    let mut callers: Vec<(i32, String)> = Vec::new();
    let until = Instant::now() + Duration::from_secs(180);
    while callers.len() < count && Instant::now() < until {
        meanwhile();
        for entry in std::fs::read_dir(&live.exchange).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((kind, pid)) = name.split_once('-') else {
                continue;
            };
            let Ok(pid) = pid.parse::<i32>() else {
                continue;
            };
            if kind == "answer" || kind.starts_with('.') {
                continue;
            }
            // Read once: the next round looks in the same folder.
            let text = std::fs::read_to_string(entry.path()).unwrap();
            std::fs::remove_file(entry.path()).unwrap();
            match kind {
                "call" => {
                    let input: Value = serde_json::from_str(&text).unwrap();
                    let payload = json!({
                        "relayEvent": "call",
                        "conversationId": input["conversationId"],
                        "transcriptPath": input["transcriptPath"],
                        "toolCall": input["toolCall"],
                    });
                    let answer =
                        hook_answer(&live.config, &live.table, live.uid, pid, &payload, &|| true)
                            .expect("the core accepts the call hook");
                    assert!(answer["overwrite"]["CommandLine"].is_string(), "{answer}");
                    live.release(pid, &answer);
                }
                "present" => {
                    let bound = call::present(&live.config, &live.table, live.uid, pid);
                    eprintln!("{count} chats: ticket bound: {bound}");
                    live.release(pid, &json!({}));
                }
                "whoami" => callers.push((pid, text)),
                other => panic!("{other}"),
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(callers.len(), count, "every chat runs the command at once");

    let (mut right, mut wrong, mut missed) = (0, 0, Vec::new());
    let (mut refused, mut wrong_without) = (0, 0);
    let mut distinct = true;
    // At once, and again once the commands moved to the background.
    for wait in [Duration::ZERO, Duration::from_secs(20)] {
        std::thread::sleep(wait);
        let mut names = std::collections::HashSet::new();
        for (pid, tagged) in &callers {
            // What Antigravity itself told the command, which is honest here.
            match look(&live.config, *pid) {
                Ok(named) if tagged.contains(&named) => {
                    right += 1;
                    names.insert(named);
                }
                Ok(_) => wrong += 1,
                Err(miss) => missed.push(miss.to_string()),
            }
            match look(&without, *pid) {
                Ok(named) if !tagged.contains(&named) => wrong_without += 1,
                Ok(_) => {}
                Err(_) => refused += 1,
            }
        }
        distinct &= names.len() == count;
    }
    for (pid, _) in &callers {
        live.release(*pid, &json!({"done": true}));
    }
    // Each removes its answer once read, before this folder may go.
    let until = Instant::now() + Duration::from_secs(5);
    let waiting = |(pid, _): &(i32, String)| live.exchange.join(format!("answer-{pid}")).exists();
    while callers.iter().any(waiting) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!(
        "{count} chats, {} lookups: with tickets {right} right, {wrong} WRONG, {} refused {missed:?}; \
         without {refused} refused, {wrong_without} WRONG",
        count * 2,
        missed.len()
    );
    assert_eq!((wrong, wrong_without), (0, 0), "WRONG NAME");
    assert_eq!(right, count * 2, "refused: {missed:?}");
    assert!(distinct, "each its own chat");
}

#[cfg(target_os = "macos")]
mod app_tests;
