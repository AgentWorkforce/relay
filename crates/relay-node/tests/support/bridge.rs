//! A bridge client and the in-process plugins the agent runtime is tested
//! with: sessions, an injector and Agent Relay Cloud, all fakes. No broker,
//! PTY runtime or agent harness is started.

#![allow(dead_code)]

use agent_relay_node::relay::claude::inbox::Tail;
use agent_relay_node::relay::cloud_http::Answer;
use agent_relay_node::relay::cloud_session::{CloudAccess, CloudAccount, CloudError};
use agent_relay_node::relay::inject::{InjectOutcome, Injector};
use agent_relay_node::relay::managed_sessions::ManagedAuthority;
use agent_relay_node::relay::process::ProcessInfo;
use agent_relay_node::relay::sessions::{
    CallerMiss, Contest, DiscoveredSession, SessionDirectory, UnreadableSessionFile,
};
use agent_relay_node::relay::store::{SessionKind, Target};
use agent_relay_node::relay::transport::{CoreReadHalf, CoreStream, CoreWriteHalf};
use agent_relay_node::relay::workspace::Secret;
use futures_util::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub const WAIT: Duration = Duration::from_secs(10);

pub struct Client {
    reader: BufReader<CoreReadHalf>,
    writer: CoreWriteHalf,
    next_id: u64,
    pub events: Vec<Value>,
}

impl Client {
    pub async fn connect(socket: &Path) -> Client {
        let stream = CoreStream::connect(socket).await.unwrap();
        let (read, writer) = stream.into_split();
        let mut client = Client {
            reader: BufReader::new(read),
            writer,
            next_id: 0,
            events: Vec::new(),
        };
        let hello = client.call("hello", json!({"bridge_version": 2})).await;
        assert!(hello.get("result").is_some(), "{hello}");
        client
    }

    async fn line(&mut self) -> Option<Value> {
        let mut line = String::new();
        let read = tokio::time::timeout(WAIT, self.reader.read_line(&mut line))
            .await
            .expect("the daemon answers")
            .unwrap();
        (read > 0).then(|| serde_json::from_str(&line).unwrap())
    }

    /// The whole response line.
    pub async fn call(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.writer
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = self.line().await.expect("a response before close");
            if line.get("id") == Some(&json!(id)) {
                return line;
            }
            self.events.push(line);
        }
    }

    /// The result, asserting there was no error.
    pub async fn ok(&mut self, method: &str, params: Value) -> Value {
        let response = self.call(method, params).await;
        assert!(
            response.get("error").is_none(),
            "{method} failed: {response}"
        );
        response["result"].clone()
    }

    /// The error's kind, asserting there was one.
    pub async fn error(&mut self, method: &str, params: Value) -> (String, String) {
        let response = self.call(method, params).await;
        let error = &response["error"];
        assert!(error.is_object(), "{method} succeeded: {response}");
        (
            error["data"]["kind"].as_str().unwrap().to_string(),
            error["message"].as_str().unwrap().to_string(),
        )
    }
}

/// Sessions on a pretend computer: what discovery finds (`.0`), which
/// session each calling pid runs inside (`.1`), the fleet's ownership
/// (`.2`: the owned targets, or the error reading the fleet), the running
/// sessions whose registry file does not parse (`.3`, by the pid calling
/// from inside each), and the live probe-owned authority of each managed
/// target (`.4`).
pub struct FakeSessions(
    pub Mutex<Vec<DiscoveredSession>>,
    pub Mutex<HashMap<i32, DiscoveredSession>>,
    pub Mutex<Result<Vec<Target>, String>>,
    pub Mutex<HashMap<i32, UnreadableSessionFile>>,
    pub Mutex<Vec<(Target, ManagedAuthority)>>,
    /// How long listing the sessions takes: a computer whose discovery waits
    /// on the Codex app or a fleet broker.
    pub Mutex<Duration>,
    /// The targets their provider records as archived.
    pub Mutex<HashSet<Target>>,
    /// Listed sessions that require manual activation.
    pub Mutex<HashSet<Target>>,
    /// Sessions the per-session activation check (`auto_activates`) admits,
    /// when they are live and in a known folder.
    pub Mutex<HashSet<Target>>,
    /// Inputs accepted by the fake kernel-authenticated Copilot hook.
    pub Mutex<Vec<Value>>,
    /// Identity contexts the pretend native runtime acknowledged.
    pub Mutex<HashSet<(String, String)>>,
    /// Pauses a native receipt lookup after the hook has returned its claim.
    pub Mutex<Option<CopilotReceiptGate>>,
    /// The native hook's already-claimed message, when a fixture supplies one.
    pub Mutex<Value>,
    /// Pids under a host process holding several sessions: their caller is
    /// unattributed, and these are the sessions that host holds.
    pub Mutex<HashMap<i32, Vec<DiscoveredSession>>>,
    /// The live route binding a registration of each target is pinned to.
    pub Mutex<HashMap<Target, String>>,
    /// A specific native caller failure, before any registration lookup.
    pub Mutex<HashMap<i32, CallerMiss>>,
    /// The pretend kernel identity of a pid, overridden when it is reused.
    pub Mutex<HashMap<i32, ProcessInfo>>,
    /// Stops one caller lookup so a test can replace its process.
    pub Mutex<HashMap<i32, CallerGate>>,
    /// The core's answer to which Aside chats a message may open Aside for.
    pub Mutex<Option<agent_relay_node::relay::aside::MayOpen>>,
    /// Why this pretend computer has no Aside.
    pub Mutex<Option<&'static str>>,
    /// Verified predecessor and successor pairs from a Claude `/clear`.
    pub Mutex<Vec<(Target, Target, i64)>>,
    /// The messages and threads the pretend Aside chats have in a turn.
    pub Mutex<HashSet<String>>,
);

pub struct CallerGate {
    pub entered: std::sync::mpsc::Sender<()>,
    pub resume: std::sync::mpsc::Receiver<()>,
}

pub struct CopilotReceiptGate {
    pub entered: std::sync::mpsc::Sender<()>,
    pub resume: std::sync::mpsc::Receiver<()>,
}

impl Default for FakeSessions {
    fn default() -> FakeSessions {
        FakeSessions::with(Vec::new())
    }
}

impl FakeSessions {
    pub fn with(sessions: Vec<DiscoveredSession>) -> FakeSessions {
        FakeSessions(
            Mutex::new(sessions),
            Mutex::default(),
            Mutex::new(Ok(Vec::new())),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
            Mutex::default(),
        )
    }

    fn process_at(&self, pid: i32) -> ProcessInfo {
        self.16
            .lock()
            .unwrap()
            .get(&pid)
            .copied()
            .unwrap_or(ProcessInfo {
                pid,
                parent: 1,
                uid: 501,
                start: 1,
            })
    }

    pub fn replace_process(&self, pid: i32) {
        let mut process = self.process_at(pid);
        process.start += 1;
        self.16.lock().unwrap().insert(pid, process);
    }

    pub fn hold_caller(
        &self,
        pid: i32,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered, observed) = std::sync::mpsc::channel();
        let (resume, released) = std::sync::mpsc::channel();
        self.17.lock().unwrap().insert(
            pid,
            CallerGate {
                entered,
                resume: released,
            },
        );
        (observed, resume)
    }

    /// Makes `reference` the live route binding of `target`, as a Pi
    /// session's extension registry gives one.
    pub fn bind_route(&self, target: Target, reference: &str) {
        self.14.lock().unwrap().insert(target, reference.into());
    }

    /// Makes `pid` a process under a host holding `held`, so its caller is
    /// unattributed unless a send token names one of them.
    pub fn call_from_host(&self, pid: i32, held: Vec<DiscoveredSession>) {
        self.13.lock().unwrap().insert(pid, held);
    }

    /// Makes the caller `pid` contested between `sessions` sessions at the
    /// first look.
    pub fn contest(&self, pid: i32, sessions: usize) {
        let caller = self.process_at(pid);
        let contest = Contest {
            caller,
            host: caller,
            child: caller,
            sessions: vec!["session".into(); sessions],
        };
        let miss = CallerMiss::Contested(Box::new(contest));
        self.15.lock().unwrap().insert(pid, miss);
    }

    /// Makes the provider record `target` as archived.
    pub fn archive(&self, target: Target) {
        self.6.lock().unwrap().insert(target);
    }

    /// Makes `pid` a process inside `session`.
    pub fn call_from(&self, pid: i32, session: DiscoveredSession) {
        self.1.lock().unwrap().insert(pid, session);
    }

    /// Makes `pid` a process inside a running session whose registry file
    /// is `file`, which does not parse.
    pub fn call_from_unreadable(&self, pid: i32, file: UnreadableSessionFile) {
        self.3.lock().unwrap().insert(pid, file);
    }
}

impl SessionDirectory for FakeSessions {
    fn route_binding(&self, target: &Target) -> Option<String> {
        self.14.lock().unwrap().get(target).cloned()
    }

    fn copilot_context_accepted(&self, sid: &str, context: &str) -> bool {
        let gate = self.11.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.entered.send(()).unwrap();
            gate.resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        self.10
            .lock()
            .unwrap()
            .contains(&(sid.into(), context.into()))
    }

    fn copilot_hook(&self, pid: i32, input: &Value) -> Option<Value> {
        let caller = self.1.lock().unwrap().get(&pid)?.clone();
        if caller.target.kind != SessionKind::Copilot
            || input["sessionId"] != caller.target.id
            || !agent_relay_node::relay::store::is_uuid(&caller.target.id)
            || !matches!(
                input["relayEvent"].as_str(),
                Some("start" | "before" | "tool" | "stop")
            )
        {
            return None;
        }
        self.9.lock().unwrap().push(input.clone());
        let answer = self.12.lock().unwrap().clone();
        Some(if answer.is_null() { json!({}) } else { answer })
    }

    fn sessions(&self) -> Vec<DiscoveredSession> {
        let delay = *self.5.lock().unwrap();
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
        self.0.lock().unwrap().clone()
    }

    fn auto_activation_sessions(&self) -> Vec<DiscoveredSession> {
        let excluded = self.7.lock().unwrap();
        self.sessions()
            .into_iter()
            .filter(|s| s.live && !excluded.contains(&s.target))
            .collect()
    }

    fn set_title(&self, source: &str, id: &str, title: &str) -> Result<String, String> {
        let mut sessions = self.0.lock().unwrap();
        let session = sessions
            .iter_mut()
            .find(|s| s.target.kind.source() == source && s.target.id == id)
            .ok_or("session missing")?;
        session.title = title.to_owned();
        Ok(title.to_owned())
    }

    fn archived(&self, targets: &[Target]) -> HashSet<Target> {
        let archived = self.6.lock().unwrap();
        targets
            .iter()
            .filter(|target| archived.contains(*target))
            .cloned()
            .collect()
    }

    fn cleared(&self, targets: &[Target]) -> Vec<(Target, Target, i64)> {
        self.20
            .lock()
            .unwrap()
            .iter()
            .filter(|(old, _, _)| targets.contains(old))
            .cloned()
            .collect()
    }

    fn caller(&self, pid: i32) -> Result<DiscoveredSession, CallerMiss> {
        let gate = self.17.lock().unwrap().remove(&pid);
        if let Some(gate) = gate {
            gate.entered.send(()).unwrap();
            gate.resume.recv().unwrap();
        }
        if let Some(miss) = self.15.lock().unwrap().get(&pid) {
            return Err(miss.clone());
        }
        if let Some(file) = self.3.lock().unwrap().get(&pid) {
            return Err(CallerMiss::Unreadable(file.clone()));
        }
        if self.13.lock().unwrap().contains_key(&pid) {
            return Err(CallerMiss::Unattributed);
        }
        self.1
            .lock()
            .unwrap()
            .get(&pid)
            .cloned()
            .ok_or(CallerMiss::NotASession)
    }

    fn caller_process(&self, pid: i32) -> Option<ProcessInfo> {
        Some(self.process_at(pid))
    }

    /// Each look rules out one of the sessions; `call_from` names the last.
    fn caller_again(&self, contest: &Contest) -> Result<DiscoveredSession, CallerMiss> {
        if self.process_at(contest.caller.pid) != contest.caller {
            return Err(CallerMiss::Unattributed);
        }
        let mut contest = contest.clone();
        contest.sessions.pop();
        if contest.sessions.len() > 1 {
            return Err(CallerMiss::Contested(Box::new(contest)));
        }
        let sessions = self.1.lock().unwrap();
        sessions
            .get(&contest.caller.pid)
            .cloned()
            .ok_or(CallerMiss::Unattributed)
    }

    fn caller_among_held(
        &self,
        original: ProcessInfo,
        claimed: &Target,
    ) -> Option<DiscoveredSession> {
        if self.process_at(original.pid) != original {
            return None;
        }
        let found = self
            .13
            .lock()
            .unwrap()
            .get(&original.pid)?
            .iter()
            .find(|session| &session.target == claimed)
            .cloned();
        (self.process_at(original.pid) == original)
            .then_some(found)
            .flatten()
    }

    /// The Aside chats the daemon above `pid` is running (`.13`).
    fn aside_bridge_caller(&self, pid: i32, session_id: &str) -> Option<DiscoveredSession> {
        self.caller_among_held(
            self.process_at(pid),
            &Target::new(SessionKind::Aside, session_id),
        )
    }

    fn aside_was_shown(&self, _session_id: &str, parent: &str) -> bool {
        self.21.lock().unwrap().contains(parent)
    }

    fn aside_bridge_unsupported(&self) -> Option<&'static str> {
        *self.19.lock().unwrap()
    }

    fn aside_opens_for(&self, may: agent_relay_node::relay::aside::MayOpen) {
        *self.18.lock().unwrap() = Some(may);
    }

    /// Activation admits a session the test names (`.8`) once it is live
    /// and its folder is known, as the real check needs.
    fn auto_activates(&self, session: &DiscoveredSession) -> bool {
        session.live
            && session.directory.is_some()
            && self.8.lock().unwrap().contains(&session.target)
    }

    /// A process inside a Codex session holds that session's thread.
    fn holds_codex_thread(&self, pid: i32, thread: &str) -> bool {
        self.1.lock().unwrap().get(&pid).is_some_and(|session| {
            session.target.kind == agent_relay_node::relay::store::SessionKind::Codex
                && session.target.id.eq_ignore_ascii_case(thread)
        })
    }

    fn unreadable_session_files(&self) -> Vec<UnreadableSessionFile> {
        let mut files: Vec<_> = self.3.lock().unwrap().values().cloned().collect();
        files.sort_by_key(|file| file.pid);
        files
    }

    fn fleet_owned(&self, target: &Target) -> Result<bool, String> {
        self.2
            .lock()
            .unwrap()
            .as_ref()
            .map(|owned| owned.contains(target))
            .map_err(Clone::clone)
    }

    fn managed_authority(&self, target: &Target) -> Option<ManagedAuthority> {
        self.4
            .lock()
            .unwrap()
            .iter()
            .find(|(managed, _)| managed == target)
            .map(|(_, authority)| authority.clone())
    }
}

pub fn session(
    kind: agent_relay_node::relay::store::SessionKind,
    id: &str,
    directory: &str,
) -> DiscoveredSession {
    DiscoveredSession {
        target: Target::new(kind, id),
        title: "Fix tests".into(),
        directory: Some(directory.into()),
        updated_at_ms: None,
        live: true,
        host: None,
        holder: None,
    }
}

#[derive(Clone, Debug)]
pub struct Injected {
    pub target: Target,
    pub message_id: String,
    pub text: String,
}

/// Records every injection; answers with queued outcomes (then
/// `Delivered`). `hold` blocks an injection until released.
#[derive(Default)]
pub struct FakeInjector {
    pub injected: Mutex<Vec<Injected>>,
    pub outcomes: Mutex<VecDeque<InjectOutcome>>,
    /// A provider's current result for a particular message, until changed.
    pub message_outcomes: Mutex<HashMap<String, InjectOutcome>>,
    pub connect_observed: Mutex<Vec<String>>,
    pub hint: Mutex<Option<String>>,
    pub reply_socket: Mutex<Option<PathBuf>>,
    pub note: Mutex<Option<String>>,
    /// The longest prompt a session takes, in bytes; `None` for any length.
    pub longest_prompt: Mutex<Option<usize>>,
    pub answers: Mutex<HashMap<String, String>>,
    pub hold: AtomicBool,
    pub holding: AtomicBool,
    pub cancelled: Mutex<Vec<(Target, String)>>,
    /// The Claude Code transcript every terminal Claude session shows the
    /// inbox check; `None` reads as unreadable.
    pub transcript: Mutex<Option<Vec<u8>>>,
    /// Every `note_pending`: the target and the message ids still queued
    /// (`None` for a read that was not whole).
    pub pending: Mutex<Vec<(Target, Option<Vec<String>>)>>,
    pub codex_stall: Mutex<Option<agent_relay_node::relay::claude::inbox::InboxStall>>,
}

impl FakeInjector {
    pub fn injected(&self) -> Vec<Injected> {
        self.injected.lock().unwrap().clone()
    }

    pub fn then(&self, outcome: InjectOutcome) {
        self.outcomes.lock().unwrap().push_back(outcome);
    }

    pub fn set_message_outcome(&self, message: &str, outcome: InjectOutcome) {
        self.message_outcomes
            .lock()
            .unwrap()
            .insert(message.into(), outcome);
    }

    pub fn cancelled(&self) -> Vec<(Target, String)> {
        self.cancelled.lock().unwrap().clone()
    }
}

impl Injector for FakeInjector {
    fn codex_inbox_stall(
        &self,
        _: &Target,
    ) -> Option<agent_relay_node::relay::claude::inbox::InboxStall> {
        self.codex_stall.lock().unwrap().clone()
    }
    fn inject(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.injected.lock().unwrap().push(Injected {
            target: target.clone(),
            message_id: message_id.into(),
            text: text.into(),
        });
        while self.hold.load(Ordering::SeqCst) {
            self.holding.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
        }
        self.holding.store(false, Ordering::SeqCst);
        if let Some(outcome) = self.message_outcomes.lock().unwrap().get(message_id) {
            return outcome.clone();
        }
        self.outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(InjectOutcome::Delivered)
    }

    fn observe_connect(&self, target: &Target, message_id: &str, text: &str) -> InjectOutcome {
        self.connect_observed
            .lock()
            .unwrap()
            .push(message_id.into());
        self.inject(target, message_id, text)
    }

    fn note_pending(
        &self,
        target: &Target,
        _source: &str,
        _queues: &[String],
        message_ids: Option<&[String]>,
    ) {
        self.pending
            .lock()
            .unwrap()
            .push((target.clone(), message_ids.map(<[String]>::to_vec)));
    }

    fn cancel(&self, target: &Target, message_id: &str) {
        self.cancelled
            .lock()
            .unwrap()
            .push((target.clone(), message_id.into()));
    }

    fn prompt_fits(&self, _: &Target, text: &str) -> bool {
        let longest = *self.longest_prompt.lock().unwrap();
        longest.is_none_or(|longest| text.len() <= longest)
    }

    fn host_note(&self, _: &Target) -> Option<String> {
        self.note.lock().unwrap().clone()
    }

    fn reply_hint(
        &self,
        target: &Target,
        to: Option<&str>,
        address: Option<&str>,
        reply_to: &str,
    ) -> Option<String> {
        if let Some(hint) = self.hint.lock().unwrap().as_ref() {
            return Some(format!(
                "{hint} to={} address={} reply_to={reply_to}",
                to.unwrap_or("-"),
                address.unwrap_or("-")
            ));
        }
        self.reply_hint_with_token(target, to, address, reply_to, None)
    }

    fn relay_socket(&self, _: &Target) -> Option<(PathBuf, bool)> {
        self.reply_socket
            .lock()
            .unwrap()
            .clone()
            .map(|path| (path, false))
    }

    fn final_answer(&self, _: &Target, message_ref: &str) -> Option<String> {
        self.answers.lock().unwrap().get(message_ref).cloned()
    }

    fn inbox_transcript_tail(&self, _: &Target, _: u64) -> Option<Tail> {
        let bytes = self.transcript.lock().unwrap().clone()?;
        Some(Tail {
            bytes,
            ..Tail::default()
        })
    }
}

/// Agent Relay Cloud for a signed-in person: canned answers by
/// `METHOD path`, every call recorded.
pub struct FakeCloud {
    pub account: Mutex<Option<CloudAccount>>,
    /// Whether the attached install includes a Cloud workspace for its owner.
    pub owner_has_workspace: AtomicBool,
    /// What `identity_sync_generation` answers: a new sign-in raises it.
    pub sync_generation: AtomicU64,
    pub answers: Mutex<HashMap<String, Result<Value, CloudError>>>,
    pub pinned_answer: Mutex<Option<Answer>>,
    pub calls: Mutex<Vec<(String, String, Option<Value>)>>,
    /// What `device_token` hands out; `None` reads as signed out.
    pub device_token: Mutex<Option<Secret>>,
    /// Runs as the request `METHOD path` arrives, before it is answered:
    /// what changes while that request is in flight.
    #[allow(clippy::type_complexity)]
    pub during: Mutex<HashMap<String, Box<dyn Fn() + Send + Sync>>>,
}

impl FakeCloud {
    pub fn new(user_id: &str) -> FakeCloud {
        FakeCloud {
            account: Mutex::new(Some(CloudAccount {
                site_url: "https://agentrelay.com".into(),
                workspace_id: "50587328-441d-4acb-b8f3-dbe1b3c5de99".into(),
                user_id: Some(user_id.into()),
            })),
            owner_has_workspace: AtomicBool::new(true),
            sync_generation: AtomicU64::new(0),
            answers: Mutex::new(HashMap::new()),
            pinned_answer: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
            device_token: Mutex::new(None),
            during: Mutex::new(HashMap::new()),
        }
    }

    pub fn answer(&self, method: &str, path: &str, answer: Result<Value, CloudError>) {
        self.answers
            .lock()
            .unwrap()
            .insert(format!("{method} {path}"), answer);
    }

    pub fn paths(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(m, p, _)| format!("{m} {p}"))
            .collect()
    }
}

impl CloudAccess for FakeCloud {
    /// A signed-in harness has its install attached.
    fn agent_owner(&self) -> Option<agent_relay_node::relay::cloud_session::AgentOwner> {
        let account = self.account()?;
        Some(agent_relay_node::relay::cloud_session::AgentOwner {
            user_id: account.user_id?,
            workspace_id: self
                .owner_has_workspace
                .load(Ordering::SeqCst)
                .then_some(account.workspace_id),
        })
    }

    fn account(&self) -> Option<CloudAccount> {
        self.account.lock().unwrap().clone()
    }

    fn identity_sync_generation(&self) -> u64 {
        self.sync_generation.load(Ordering::SeqCst)
    }

    fn request(
        &self,
        method: &'static str,
        path: String,
        body: Option<Value>,
    ) -> BoxFuture<'_, Result<Value, CloudError>> {
        self.calls
            .lock()
            .unwrap()
            .push((method.into(), path.clone(), body));
        if let Some(during) = self.during.lock().unwrap().get(&format!("{method} {path}")) {
            during();
        }
        let answer = self
            .answers
            .lock()
            .unwrap()
            .get(&format!("{method} {path}"))
            .cloned()
            .unwrap_or(Err(CloudError::Status {
                status: 404,
                message: None,
                code: None,
            }));
        Box::pin(async move { answer })
    }

    fn request_for_account<'a>(
        &'a self,
        account: &'a CloudAccount,
        generation: u64,
        method: &'static str,
        path: String,
        body: Value,
    ) -> BoxFuture<'a, Result<Answer, CloudError>> {
        if self.account().as_ref() != Some(account) || self.identity_sync_generation() != generation
        {
            return Box::pin(async { Err(CloudError::Rejected) });
        }
        if let Some(answer) = self.pinned_answer.lock().unwrap().clone() {
            self.calls
                .lock()
                .unwrap()
                .push((method.into(), path, Some(body)));
            return Box::pin(async move { Ok(answer) });
        }
        Box::pin(async move {
            self.request(method, path, Some(body))
                .await
                .map(|body| Answer {
                    status: 200,
                    body,
                    retry_after_secs: None,
                })
        })
    }

    fn device_token(&self) -> BoxFuture<'_, Option<Secret>> {
        let token = self.device_token.lock().unwrap().clone();
        Box::pin(async move { token })
    }
}

/// Waits until discovery has published whether `target` runs: delivery
/// passes act on the sessions discovery publishes, on its own cadence.
#[allow(dead_code)]
pub async fn discovery_published(
    core: &std::sync::Arc<agent_relay_node::relay::daemon::Core>,
    target: &Target,
    live: bool,
) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let listed = agent_relay_node::relay::local_methods::sessions_list(core).await;
        if listed
            .sessions
            .iter()
            .any(|row| &row.target == target && row.live)
            == live
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for discovery to publish {target:?} live={live}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Polls `condition` until it holds.
pub async fn eventually(what: &str, condition: impl Fn() -> bool) {
    eventually_for(what, WAIT, condition).await;
}

/// Polls `condition` with an explicit margin for integration paths that must
/// cross a daemon restart while the test suite is running in parallel.
pub async fn eventually_for(what: &str, wait: Duration, condition: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + wait;
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
