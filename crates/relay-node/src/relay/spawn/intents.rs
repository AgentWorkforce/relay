//! Spawns in flight, kept on disk until their agent is saved: the core
//! registers the agent on Relaycast and launches it (up to about half a
//! minute) before the registration reaches the store, and a core that
//! restarts in between would otherwise leave a running agent with no row,
//! place or release path. Each spawn writes what it knows as it learns it
//! (`<app data>/spawn-intents.json`, 0600, as it holds agent tokens), and a
//! restarted core settles what is left once its node connects
//! (`recover`).

use super::launch::{SpawnedProcess, TaskHandoff};
use super::wire::HarnessId;
use crate::relay::store::{iso8601_now, Registration, SpawnOrigin, SpawnRequester, Target};
use crate::relay::workspace::Secret;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const INTENTS_FILE: &str = "spawn-intents.json";

/// One file per core; writes are whole and one at a time.
static WRITING: Mutex<()> = Mutex::new(());

/// Records no write could save (`hold`), by app data folder: listed by
/// `load`, so recovery still settles them, until a write persists them.
static HELD: Mutex<Vec<(PathBuf, Intent)>> = Mutex::new(Vec::new());

/// A spawn between the place it took and its saved registration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    #[serde(rename = "invocationID")]
    pub invocation_id: String,
    pub name: String,
    pub harness: HarnessId,
    /// The per-spawn approval policy, kept across a core restart.
    #[serde(
        rename = "approvalProfile",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub approval_profile: Option<super::wire::ApprovalProfile>,
    /// The caller omitted the profile and the node chose `approval_profile`.
    #[serde(
        rename = "approvalProfileDefaulted",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub approval_profile_defaulted: bool,
    /// The launch enabled Codex full access for this spawn. A cold resume
    /// reapplies that policy using this saved value and the worker's folder.
    #[serde(
        rename = "codexFullAccess",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub codex_full_access: bool,
    #[serde(rename = "nodeID")]
    pub node_id: String,
    #[serde(rename = "nodeName")]
    pub node_name: String,
    pub title: String,
    #[serde(rename = "baseURL")]
    pub base_url: String,
    #[serde(rename = "workspaceKey")]
    pub workspace_key: Secret,
    /// The Control origin brokering `workspace_key` when it is node-scoped
    /// (`sh_wk_…`); absent for a workspace key.
    #[serde(
        rename = "controlURL",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub control_url: Option<String>,
    /// The Relaycast workspace id, when the workspace's source records it:
    /// it still names the workspace after its key is rotated.
    #[serde(
        rename = "workspaceID",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_id: Option<String>,
    #[serde(rename = "machinePrefix")]
    pub machine_prefix: String,
    /// Codex's `clientUserMessageId` for the first turn.
    #[serde(rename = "messageID")]
    pub message_id: String,
    /// Claude's `--session-id`, decided before it starts.
    #[serde(rename = "sessionID")]
    pub session_id: String,
    /// When the spawn began, in Unix milliseconds.
    #[serde(rename = "createdMs", default)]
    pub created_ms: i64,
    /// The working folder the agent runs in: the request's, or the machine
    /// default applied in its place. Told to the caller with every answer
    /// to the spawn (`worker_cwd`), so it is kept with the intent.
    #[serde(rename = "workerCwd", default, skip_serializing_if = "Option::is_none")]
    pub worker_cwd: Option<String>,
    /// Ended after a restart: only taking it off the node is left, sent
    /// again on each connection until Relaycast answers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
    /// Set when its launch failed, so recovery never keeps what the launch
    /// left as a successful agent, even without a saved failure receipt.
    #[serde(
        rename = "launchFailed",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub launch_failed: bool,
    /// Its launch registers the agent at relaygate with Control's one-time
    /// launch credential (a gate-only install). The registration lives in
    /// memory alone, so a registration recovered from this intent after a
    /// restart has none: it is marked (`SpawnOrigin::gate_launch`) and
    /// never acts with another token.
    #[serde(
        rename = "gateLaunch",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub gate_launch: bool,
    /// Set once `agent.register` is sent and until Relaycast refuses it:
    /// an agent may be registered whose id never arrived (the answer late,
    /// or the spawn cancelled), and recovery has to find it (`unanswered`).
    #[serde(
        rename = "registerSent",
        default,
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub register_sent: bool,
    /// Set once Relaycast registered the agent.
    #[serde(rename = "agentID", default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<Secret>,
    /// Set once Relaycast named the agent that asked for the spawn, so a
    /// registration saved after a restart is still owed its final answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester: Option<SpawnRequester>,
    /// The participant that invoked the spawn for `requester`, when another
    /// (`SpawnOrigin::launcher`). Absent on intents from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<SpawnRequester>,
    /// Set once the launch started the agent's session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<SpawnedProcess>,
    /// Who spawned the agent, for the task tree (`orchestrator::stamp`):
    /// the input's claim until Relaycast names the requester, then the
    /// stamped result. Absent on intents from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<crate::relay::store::SpawnOrchestrator>,
    /// The Relay task the spawn works on, as its input named it.
    #[serde(rename = "taskID", default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// The login the agent runs under, by its folder's name
    /// (`.claude-2`): the one the spawn named, or the one the host chose
    /// (`account::AccountChooser`). Absent for the default login when
    /// nobody chose it, and on intents from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl Intent {
    /// The registration the spawn saves for its agent, on `node`.
    pub fn registration(
        &self,
        agent_id: &str,
        target: Target,
        process: Option<SpawnedProcess>,
        (node_id, node_name): (&str, &str),
    ) -> Registration {
        // Native Muse uses the same courier as already-open Muse sessions.
        // Pin the actual discovered session, including when recovering an
        // interrupted launch; the preallocated launch id is only a marker.
        let route_binding = (self.harness == crate::relay::harness::muse::ID
            && target.kind == crate::relay::store::SessionKind::MuseOpen)
            .then(|| crate::relay::existing_session::muse_open::courier_reference(&target.id));
        Registration {
            owner_input_generation: None,
            name: self.name.clone(),
            agent_id: agent_id.to_string(),
            target,
            title: self.title.clone(),
            base_url: self.base_url.clone(),
            registered_at: iso8601_now(),
            workspace_key: Some(self.workspace_key.clone()),
            machine_prefix: Some(self.machine_prefix.clone()),
            added_by_session: None,
            auto_activated: None,
            missing_since: None,
            archived_at: None,
            webhook: None,
            reply_with_final_answer: None,
            integration_channel_id: None,
            integration_channel_name: None,
            integrations: None,
            route_binding,
            mcp: None,
            alias: None,
            retired_aliases: None,
            cleared: None,
            registered_target: None,
            gate: None,
            spawn: Some(SpawnOrigin {
                node_id: node_id.to_string(),
                node_name: node_name.to_string(),
                invocation_id: self.invocation_id.clone(),
                harness: self.harness.name().to_string(),
                approval_profile: self.approval_profile,
                approval_profile_defaulted: self.approval_profile_defaulted,
                codex_full_access: self.codex_full_access
                    || (self.harness == crate::relay::harness::codex::ID
                        && self.approval_profile == Some(super::wire::ApprovalProfile::FullAccess)),
                requester: self.requester.clone(),
                launcher: self.launcher.clone(),
                process,
                worker_cwd: self.worker_cwd.clone(),
                // Relaycast's spawn invoke carries no owner it vouches for
                // (only caller-aware `action` capabilities get `caller_id`,
                // and that names the invoking agent, not a person), so the
                // owner stays unknown. Never read from the input.
                owner: None,
                taken_over_at: None,
                // Unconfirmed unless the launch saw the harness take its
                // task (`with_task`): a spawn kept after a restart never
                // saw its launch finish.
                task_unconfirmed: Some(INTERRUPTED.to_string()),
                gate_launch: self.gate_launch,
                orchestrator: self.orchestrator.clone(),
                task_id: self.task_id.clone(),
                account: self.account.clone(),
            }),
            control_url: self.control_url.clone(),
        }
    }
}

/// The verification of a spawn whose launch a restart interrupted.
pub const INTERRUPTED: &str = "interrupted";

/// The registration of a launch that finished, with its first task's
/// handoff as the launch saw it.
pub(super) fn with_task(mut registration: Registration, task: TaskHandoff) -> Registration {
    if let Some(spawn) = registration.spawn.as_mut() {
        spawn.task_unconfirmed = match task {
            TaskHandoff::Confirmed => None,
            TaskHandoff::Unconfirmed(verification) => Some(verification.to_string()),
        };
    }
    registration
}

/// The title a spawned agent's row shows: its task's first line.
pub fn title(task: &str, name: &str) -> String {
    task.lines()
        .next()
        .filter(|line| !line.is_empty())
        .unwrap_or(name)
        .chars()
        .take(70)
        .collect()
}

fn file(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join(INTENTS_FILE)
}

/// The spawns in flight, as last written, with those held in memory; none
/// on disk when the file is missing or unreadable.
pub fn load(app_data_dir: &Path) -> Vec<Intent> {
    let mut intents: Vec<Intent> = std::fs::read(file(app_data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    for (_, kept) in held.iter().filter(|(dir, _)| dir == app_data_dir) {
        intents.retain(|current| !same_attempt(current, kept));
        intents.push(kept.clone());
    }
    intents
}

/// The identity of a spawn in flight that has started `target`'s session
/// (its launch's `started` callback recorded it) but has not saved its
/// registration yet: the registration its intent makes, with the Relaycast
/// agent id and token the spawn registered before launching. The session
/// runs its first task from that moment, before the launch returns and the
/// registration reaches the store; Grok, for one, acknowledges that task
/// only once a question it asks there has returned, so the registration
/// cannot be saved before the question is answered. A call the session
/// makes then (a question, say) is made as this identity instead.
///
/// Only an intent created within `STARTED_UNSAVED_WINDOW` counts: one left
/// unended by a launch that settled as still running, a dropped spawn or a
/// core restart speaks for no session. An intent without the agent's id or
/// token gives none, and neither does a gate launch's: that agent acts only
/// through relaygate, never with the Relaycast token saved beside it.
///
/// A launch that settled as still running (`LaunchFailure::Running`) leaves
/// its intent unended for recovery: for the rest of the window its session
/// still speaks as its own agent, which recovery then takes off the node.
pub fn started_unsaved(app_data_dir: &Path, target: &Target) -> Option<(Registration, Secret)> {
    started_unsaved_at(app_data_dir, target, chrono::Utc::now().timestamp_millis())
}

/// How recently an intent must have been created to speak for a session
/// its spawn has not saved: longer than any harness's launch takes to save
/// its registration.
pub const STARTED_UNSAVED_WINDOW: std::time::Duration = std::time::Duration::from_secs(180);

fn started_unsaved_at(
    app_data_dir: &Path,
    target: &Target,
    now_ms: i64,
) -> Option<(Registration, Secret)> {
    let window = STARTED_UNSAVED_WINDOW.as_millis() as i64;
    load(app_data_dir).into_iter().find_map(|intent| {
        let live = !intent.ended
            && !intent.launch_failed
            && !intent.gate_launch
            && intent.target.as_ref() == Some(target)
            && now_ms.saturating_sub(intent.created_ms) <= window;
        if !live {
            return None;
        }
        let (agent_id, token) = (intent.agent_id.clone()?, intent.token.clone()?);
        let registration = intent.registration(
            &agent_id,
            target.clone(),
            intent.process,
            (&intent.node_id, &intent.node_name),
        );
        Some((registration, token))
    })
}

/// Changes the intents in one whole write. Held records it wrote are on
/// disk now; one it could not write stays held as the change left it.
fn change(app_data_dir: &Path, change: impl FnOnce(&mut Vec<Intent>)) -> std::io::Result<()> {
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut intents = load(app_data_dir);
    change(&mut intents);
    let written = write_all(app_data_dir, &intents);
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    held.retain_mut(|(dir, kept)| {
        if dir != app_data_dir {
            return true;
        }
        match intents.iter().find(|current| same_attempt(current, kept)) {
            Some(current) if written.is_err() => {
                *kept = current.clone();
                true
            }
            _ => false,
        }
    });
    written
}

fn write_all(app_data_dir: &Path, intents: &[Intent]) -> std::io::Result<()> {
    let path = file(app_data_dir);
    if intents.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(app_data_dir)?;
    write(&path, &serde_json::to_vec_pretty(intents)?)
}

/// Keeps `intent` in memory when it cannot be written: listed by `load`
/// for this core's recovery, and persisted by the next write that succeeds.
fn hold(app_data_dir: &Path, intent: &Intent) {
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|(dir, kept)| !(dir == app_data_dir && same_attempt(kept, intent)));
    held.push((app_data_dir.to_path_buf(), intent.clone()));
}

fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let temporary = path.with_extension("json.tmp");
    let mut file = crate::platform::fs::private(
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true),
    )
    .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)
}

/// Records `intent`, replacing what was known of its invocation.
pub fn put(app_data_dir: &Path, intent: &Intent) -> std::io::Result<()> {
    change(app_data_dir, |intents| {
        intents.retain(|kept| kept.invocation_id != intent.invocation_id);
        intents.push(intent.clone());
    })
}

/// Changes only this launch attempt, preserving fields a callback learned
/// since the caller's snapshot. A late callback cannot recreate a settled
/// record or replace a retry under the same invocation id.
pub fn update_attempt(
    app_data_dir: &Path,
    expected: &Intent,
    update: impl FnOnce(&mut Intent),
) -> std::io::Result<Option<Intent>> {
    let mut updated = None;
    change(app_data_dir, |intents| {
        if let Some(current) = intents
            .iter_mut()
            .find(|current| same_attempt(current, expected))
        {
            update(current);
            updated = Some(current.clone());
        }
    })?;
    Ok(updated)
}

/// Replaces `expected`'s attempt with `replacement`, or forgets it with
/// none, in one write and only while `still` holds of it as written. False
/// when a retry replaced it, it is gone, or it could not be written.
pub fn change_attempt(
    app_data_dir: &Path,
    expected: &Intent,
    still: impl Fn(&Intent) -> bool,
    replacement: Option<&Intent>,
) -> bool {
    let mut changed = false;
    let written = change(app_data_dir, |intents| {
        let Some(index) = intents
            .iter()
            .position(|current| same_attempt(current, expected) && still(current))
        else {
            return;
        };
        match replacement {
            Some(replacement) => intents[index] = replacement.clone(),
            None => {
                intents.remove(index);
            }
        }
        changed = true;
    });
    changed && written.is_ok()
}

/// Records `intent` only when no attempt of its invocation is on disk: one
/// whose record went while its agent was still to be taken off. Held in
/// memory when it cannot be written. False when another attempt is there.
pub fn put_if_absent(app_data_dir: &Path, intent: &Intent) -> bool {
    let mut added = false;
    let written = change(app_data_dir, |intents| {
        if !intents
            .iter()
            .any(|kept| kept.invocation_id == intent.invocation_id)
        {
            intents.push(intent.clone());
            added = true;
        }
    });
    if added && written.is_err() {
        hold(app_data_dir, intent);
    }
    added
}

/// Forgets every intent `which` picks, in one write.
pub(super) fn forget(app_data_dir: &Path, which: impl Fn(&Intent) -> bool) -> std::io::Result<()> {
    change(app_data_dir, |intents| intents.retain(|kept| !which(kept)))
}

fn same_attempt(current: &Intent, expected: &Intent) -> bool {
    current.invocation_id == expected.invocation_id && current.session_id == expected.session_id
}

/// Forgets only the attempt whose agent was saved or ended. A cleanup
/// acknowledgement for an older attempt must leave a retry's intent intact.
pub fn remove(app_data_dir: &Path, expected: &Intent) -> std::io::Result<()> {
    change(app_data_dir, |intents| {
        intents.retain(|kept| !same_attempt(kept, expected))
    })
}

/// A spawn's durable recovery record. Cancellation drops this guard too,
/// so only a saved registration or a confirmed deregistration explicitly
/// clears a registered intent.
/// Failed launches remain marked ended until recovery confirms cleanup.
pub(super) struct InFlight {
    pub(super) app_data_dir: PathBuf,
    pub(super) intent: Intent,
}

impl InFlight {
    /// Saves the intent before anything starts. A spawn that cannot save it
    /// must not register or launch: a restart would find nothing to settle.
    pub(super) fn begin(&self) -> std::io::Result<()> {
        put(&self.app_data_dir, &self.intent)
    }

    /// Records what the spawn learned. An error means it is not on disk
    /// (the write failed, or this attempt's record is gone): a spawn must
    /// not go on to start anything on evidence a restart could not find.
    pub(super) fn update(&mut self, update: impl FnOnce(&mut Intent)) -> std::io::Result<()> {
        let expected = self.intent.clone();
        let mut update = Some(update);
        let written = update_attempt(&self.app_data_dir, &expected, |current| {
            // What only memory knows (an identity whose write failed) is
            // written with this change, never dropped by it.
            known(current, &expected);
            if let Some(update) = update.take() {
                update(current);
            }
            self.intent = current.clone();
        });
        // Keep local registration evidence even if persistence failed or a
        // newer attempt replaced this record; Drop still must not erase it.
        if let Some(update) = update {
            update(&mut self.intent);
        }
        match written? {
            Some(_) => Ok(()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "the spawn's recovery record is gone",
            )),
        }
    }

    /// The registration is durable, or the agent confirmed off the node, so
    /// the intent no longer owns recovery.
    pub(super) fn settled(&self) {
        let _ = remove(&self.app_data_dir, &self.intent);
    }

    /// Keeps the record of a registered agent not confirmed off the node,
    /// ended so recovery only takes it off: on disk when it can be written,
    /// held in memory otherwise, never dropped on an unanswered request.
    pub(super) fn leave_for_recovery(&mut self) {
        if self.update(|intent| intent.ended = true).is_err() {
            hold(&self.app_data_dir, &self.intent);
        }
    }
}

/// Fills what `current`, this attempt's record, lacks from `memory`.
fn known(current: &mut Intent, memory: &Intent) {
    current.ended |= memory.ended;
    current.register_sent |= memory.register_sent;
    current.launch_failed |= memory.launch_failed;
    if current.agent_id.is_none() {
        (current.agent_id, current.token) = (memory.agent_id.clone(), memory.token.clone());
    }
    if current.target.is_none() {
        (current.target, current.process) = (memory.target.clone(), memory.process);
    }
    // A verified orchestrator only memory knows outranks an unverified
    // claim on disk; never the other way round.
    let verified =
        |o: &Option<crate::relay::store::SpawnOrchestrator>| o.as_ref().is_some_and(|o| o.verified);
    if current.orchestrator.is_none()
        || (verified(&memory.orchestrator) && !verified(&current.orchestrator))
    {
        current.orchestrator = memory.orchestrator.clone().or(current.orchestrator.take());
    }
    if current.task_id.is_none() {
        current.task_id = memory.task_id.clone();
    }
    if current.account.is_none() {
        current.account = memory.account.clone();
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        // No launch can start before Relaycast returns the agent identity.
        // Once it is asked for, cancellation must leave the last known
        // evidence.
        if !self.intent.register_sent
            && self.intent.agent_id.is_none()
            && self.intent.target.is_none()
        {
            let _ = remove(&self.app_data_dir, &self.intent);
        }
    }
}

#[cfg(test)]
#[path = "intents_attempt_tests.rs"]
mod attempt_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn only_a_recent_unended_intent_holding_the_target_and_its_agent_speaks_for_it() {
        use crate::relay::store::SessionKind;
        let temp = tempfile::tempdir().unwrap();
        let target = Target::new(SessionKind::Grok, "01a2ac49-9115-7c12-84ab-3ea665a6557d");
        let now = 10_000_000_000_i64;
        let mut held = intent("held");
        held.target = Some(target.clone());
        held.created_ms = now - 1_000;
        // Not registered at Relaycast yet: nothing to speak as.
        put(temp.path(), &held).unwrap();
        assert!(started_unsaved_at(temp.path(), &target, now).is_none());
        held.agent_id = Some("agent_held".into());
        held.token = Some(Secret::new("at_live_held"));
        put(temp.path(), &held).unwrap();
        let (registration, token) = started_unsaved_at(temp.path(), &target, now).unwrap();
        assert_eq!(registration.name, "held");
        assert_eq!(registration.agent_id, "agent_held");
        assert_eq!(registration.target, target);
        assert_eq!(token, Secret::new("at_live_held"));
        let other = Target::new(SessionKind::Grok, "01a2ac49-0000-7c12-84ab-3ea665a6557d");
        assert!(started_unsaved_at(temp.path(), &other, now).is_none());
        let stale = now + STARTED_UNSAVED_WINDOW.as_millis() as i64;
        assert!(started_unsaved_at(temp.path(), &target, stale).is_none());
        held.gate_launch = true;
        put(temp.path(), &held).unwrap();
        assert!(
            started_unsaved_at(temp.path(), &target, now).is_none(),
            "gate launch"
        );
        held.gate_launch = false;
        held.ended = true;
        put(temp.path(), &held).unwrap();
        assert!(started_unsaved_at(temp.path(), &target, now).is_none());
        held.ended = false;
        held.launch_failed = true;
        put(temp.path(), &held).unwrap();
        assert!(started_unsaved_at(temp.path(), &target, now).is_none());
    }
    use crate::relay::harness::claude;
    use crate::relay::store::SessionKind;

    pub(crate) fn intent(name: &str) -> Intent {
        Intent {
            invocation_id: format!("inv_{name}"),
            gate_launch: false,
            name: name.into(),
            harness: claude::ID,
            approval_profile: None,
            approval_profile_defaulted: false,
            codex_full_access: false,
            node_id: "node_desktop_1".into(),
            node_name: "test-desk-desktop".into(),
            title: "Fix CI".into(),
            base_url: "https://cast.example".into(),
            workspace_key: Secret::new("rk_live_test0000".to_string()),
            workspace_id: None,
            machine_prefix: "test-desk".into(),
            message_id: format!("spawn-inv_{name}"),
            session_id: "0b6f2d0e-8a51-4a5c-9c3e-5d1f0a2b3c4d".into(),
            created_ms: 0,
            worker_cwd: None,
            ended: false,
            launch_failed: false,
            register_sent: false,
            agent_id: None,
            token: None,
            requester: None,
            launcher: None,
            target: None,
            process: None,
            control_url: None,
            orchestrator: None,
            task_id: None,
            account: None,
        }
    }

    // Older cores neither write nor read `approvalProfileDefaulted`: one
    // without it reads as asked for, and it is written only when true.
    #[test]
    fn whether_the_profile_was_defaulted_reads_and_writes_with_older_records() {
        let mut pending = intent("defaulted");
        let saved = serde_json::to_value(&pending).unwrap();
        assert!(saved.get("approvalProfileDefaulted").is_none());
        pending.approval_profile_defaulted = true;
        let saved = serde_json::to_value(&pending).unwrap();
        assert_eq!(saved["approvalProfileDefaulted"], true);
        let read: Intent = serde_json::from_value(saved.clone()).unwrap();
        assert!(read.approval_profile_defaulted);
        let target = Target::new(SessionKind::Codex, &read.session_id);
        let origin = read
            .registration("worker", target, None, ("node", "desk"))
            .spawn
            .unwrap();
        assert!(origin.approval_profile_defaulted);
        let origin = serde_json::to_value(&origin).unwrap();
        assert_eq!(origin["approvalProfileDefaulted"], true);
        let mut older = origin.clone();
        older
            .as_object_mut()
            .unwrap()
            .remove("approvalProfileDefaulted");
        let older: crate::relay::store::SpawnOrigin = serde_json::from_value(older).unwrap();
        assert!(!older.approval_profile_defaulted);
    }

    // Intents and origins from older cores have no orchestrator or task and
    // still read; newer ones keep both through a restart to the registration.
    #[test]
    fn the_orchestrator_and_task_read_with_older_records_and_reach_the_registration() {
        use crate::relay::store::{AgentRef, SessionRef, SpawnOrchestrator, SpawnOrigin};
        let pending = intent("tree");
        let saved = serde_json::to_value(&pending).unwrap();
        assert!(saved.get("orchestrator").is_none());
        assert!(saved.get("taskID").is_none());
        let older: Intent = serde_json::from_value(saved).unwrap();
        assert_eq!(
            (older.orchestrator.clone(), older.task_id.clone()),
            (None, None)
        );
        let target = Target::new(SessionKind::Codex, &older.session_id);
        let origin = older
            .registration("w", target.clone(), None, ("node", "desk"))
            .spawn
            .unwrap();
        assert_eq!(
            (origin.orchestrator.clone(), origin.task_id.clone()),
            (None, None)
        );
        let mut older_origin = serde_json::to_value(&origin).unwrap();
        assert!(older_origin.get("orchestrator").is_none());
        older_origin.as_object_mut().unwrap().remove("taskID");
        let read: SpawnOrigin = serde_json::from_value(older_origin).unwrap();
        assert_eq!(read.orchestrator, None);

        let mut stamped = intent("tree");
        stamped.orchestrator = Some(SpawnOrchestrator {
            name: Some("lead".into()),
            agent_id: Some("agent_lead".into()),
            agent_ref: Some(AgentRef {
                session: Some(SessionRef {
                    source: "codex".into(),
                    session_id: "thread-1".into(),
                }),
                registration_ref: None,
                relay_address: Some("lead@desk".into()),
            }),
            verified: true,
        });
        stamped.task_id = Some("task-1".into());
        let folder = tempfile::tempdir().unwrap();
        put(folder.path(), &stamped).unwrap();
        let recovered = load(folder.path()).pop().unwrap();
        assert_eq!(recovered, stamped);
        let origin = recovered
            .registration("w", target, None, ("node", "desk"))
            .spawn
            .unwrap();
        assert_eq!(origin.orchestrator, stamped.orchestrator);
        assert_eq!(origin.task_id.as_deref(), Some("task-1"));
        let json = serde_json::to_value(&origin).unwrap();
        assert_eq!(json["taskID"], "task-1");
        assert_eq!(
            json["orchestrator"]["agentRef"]["session"]["sessionId"],
            "thread-1"
        );
        assert_eq!(serde_json::from_value::<SpawnOrigin>(json).unwrap(), origin);
    }

    #[test]
    fn a_rewrite_keeps_a_verified_orchestrator_over_an_unverified_claim() {
        use crate::relay::store::SpawnOrchestrator;
        let claim = SpawnOrchestrator {
            name: Some("lead".into()),
            ..SpawnOrchestrator::default()
        };
        let mut memory = intent("w1");
        memory.orchestrator = Some(SpawnOrchestrator {
            verified: true,
            ..claim.clone()
        });
        memory.task_id = Some("task-1".into());
        let mut current = intent("w1");
        current.orchestrator = Some(claim.clone());
        known(&mut current, &memory);
        assert_eq!(current.orchestrator, memory.orchestrator);
        assert_eq!(current.task_id.as_deref(), Some("task-1"));
        // Never the other way round.
        let mut current = memory.clone();
        let mut unverified = intent("w1");
        unverified.orchestrator = Some(claim);
        known(&mut current, &unverified);
        assert!(current.orchestrator.unwrap().verified);
    }

    #[test]
    fn legacy_full_access_codex_intents_recover_the_explicit_launch_policy() {
        use crate::relay::harness::codex;
        use crate::relay::spawn::wire::ApprovalProfile;
        for (harness, profile, expected) in [
            (codex::ID, Some(ApprovalProfile::FullAccess), true),
            (codex::ID, None, false),
            (claude::ID, Some(ApprovalProfile::FullAccess), false),
        ] {
            let mut pending = intent("legacy-access");
            pending.harness = harness;
            pending.approval_profile = profile;
            let mut saved = serde_json::to_value(&pending).unwrap();
            saved.as_object_mut().unwrap().remove("codexFullAccess");
            let recovered: Intent = serde_json::from_value(saved).unwrap();
            let target = Target::new(SessionKind::Codex, &recovered.session_id);
            let registration = recovered.registration("worker", target, None, ("node", "desk"));
            assert_eq!(registration.spawn.unwrap().codex_full_access, expected);
        }
    }

    #[test]
    fn intents_are_kept_whole_privately_and_removed_when_settled() {
        let folder = tempfile::tempdir().unwrap();
        assert!(load(folder.path()).is_empty());
        let mut first = intent("w1");
        put(folder.path(), &first).unwrap();
        put(folder.path(), &intent("w2")).unwrap();
        first.agent_id = Some("agent_w1".into());
        first.target = Some(Target::new(SessionKind::ClaudeTerminal, &first.session_id));
        put(folder.path(), &first).unwrap();
        let kept = load(folder.path());
        assert_eq!(kept.len(), 2);
        assert_eq!(kept.iter().find(|i| i.name == "w1"), Some(&first));
        // Windows has no mode bits; the private folder's access list applies.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(folder.path().join(INTENTS_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        remove(folder.path(), &first).unwrap();
        remove(folder.path(), &intent("w2")).unwrap();
        assert!(load(folder.path()).is_empty());
        assert!(!folder.path().join(INTENTS_FILE).exists());
    }

    #[test]
    fn native_muse_keeps_its_exact_courier_route_when_saved_or_recovered() {
        use crate::relay::existing_session::muse_open;
        use crate::relay::harness::{codex, devin, grok, muse, opencode};
        let folder = tempfile::tempdir().unwrap();
        let mut pending = intent("native-muse");
        pending.harness = muse::ID;
        // Muse discovers its real session after launch. The launch marker
        // must never become the courier's destination instead.
        let target = Target::new(
            SessionKind::MuseOpen,
            "01a140cb-ff81-7302-806e-2e34501ed437",
        );
        assert_ne!(target.id, pending.session_id);
        let process = Some(SpawnedProcess {
            pid: 12345,
            start: 71,
        });
        pending.target = Some(target.clone());
        pending.process = process;
        put(folder.path(), &pending).unwrap();
        let recovered = load(folder.path()).pop().unwrap();
        for current in [&pending, &recovered] {
            let registration = current.registration(
                "agent-native-muse",
                target.clone(),
                process,
                ("node_desktop_1", "test-desk-desktop"),
            );
            assert_eq!(
                registration.route_binding.as_deref(),
                Some(muse_open::courier_reference(&target.id).as_str())
            );
            assert_eq!(registration.target, target);
            assert_eq!(registration.spawn.unwrap().process, process);
        }
        // Adding Muse must not change the other harnesses' delivery routes,
        // nor pin a mismatched harness/session pair to a Muse courier.
        for (harness, kind) in [
            (codex::ID, SessionKind::Codex),
            (claude::ID, SessionKind::ClaudeTerminal),
            (opencode::ID, SessionKind::OpenCode),
            (grok::ID, SessionKind::Grok),
            (devin::ID, SessionKind::Devin),
            (claude::ID, SessionKind::MuseOpen),
            (muse::ID, SessionKind::ClaudeTerminal),
        ] {
            pending.harness = harness;
            let registration = pending.registration(
                "agent-other",
                Target::new(kind, &target.id),
                process,
                ("node_desktop_1", "test-desk-desktop"),
            );
            assert!(registration.route_binding.is_none());
        }
    }

    #[test]
    fn only_a_launch_that_saw_its_task_taken_is_saved_as_confirmed() {
        let pending = intent("w1");
        let target = Target::new(SessionKind::ClaudeTerminal, &pending.session_id);
        let node = ("node_desktop_1", "test-desk-desktop");
        let task = |registration: Registration| registration.spawn.unwrap().task_unconfirmed;
        // Kept after a restart: its launch was never seen to finish.
        let kept = pending.registration("agent_w1", target.clone(), None, node);
        assert_eq!(task(kept.clone()).as_deref(), Some(INTERRUPTED));
        assert_eq!(task(with_task(kept.clone(), TaskHandoff::Confirmed)), None);
        assert_eq!(
            task(with_task(kept, TaskHandoff::Unconfirmed("in_doubt"))).as_deref(),
            Some("in_doubt")
        );
    }

    #[test]
    fn a_title_is_the_task_s_first_line_or_the_name() {
        assert_eq!(title("Fix CI\nthen deploy", "w1"), "Fix CI");
        assert_eq!(title("", "w1"), "w1");
        assert_eq!(title(&"x".repeat(90), "w1").len(), 70);
    }

    #[test]
    fn a_rewrite_keeps_a_launch_failure_known_only_in_memory() {
        let mut memory = intent("w1");
        memory.launch_failed = true;
        let mut current = intent("w1");
        known(&mut current, &memory);
        assert!(current.launch_failed);
    }
}
